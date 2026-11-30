//! Notification worker and retry policy.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::dropped::DroppedLog;
use super::queue::EventQueue;
use super::types::{DropReason, DroppedEvent, NotificationEvent, Notifier, NotifyError};

/// Retry delays after a transient D-Bus failure.
pub const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// Sleep abstraction so retry tests never wait.
pub trait Sleep: Send + Sync {
    /// Sleep for the requested duration.
    fn sleep(&self, duration: Duration);
}

/// Real sleeper used by the daemon.
#[derive(Debug, Default)]
pub struct SystemSleep;

impl Sleep for SystemSleep {
    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// Notifier worker handle.
#[derive(Debug)]
pub struct Worker {
    queue: Arc<EventQueue>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    /// Spawn the notification worker.
    pub fn spawn(
        queue: Arc<EventQueue>,
        notifier: Box<dyn Notifier>,
        dropped: Arc<DroppedLog>,
        sleeper: Arc<dyn Sleep>,
    ) -> Self {
        let worker_queue = Arc::clone(&queue);
        let stopped = queue.stop_token();
        let handle = thread::spawn(move || {
            run_worker(
                worker_queue.as_ref(),
                notifier,
                dropped.as_ref(),
                sleeper.as_ref(),
                stopped.as_ref(),
            );
        });
        Self {
            queue,
            handle: Some(handle),
        }
    }

    /// Stop accepting events, drain queued events, and join the worker.
    pub fn drain(&mut self) {
        self.queue.shutdown();
        self.join();
    }

    /// Stop immediately, discard queued events, and join the worker.
    pub fn stop(&mut self) {
        self.queue.stop();
        self.join();
    }

    fn join(&mut self) {
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            eprintln!("log-notify: notifier worker panicked");
            self.queue.stop();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_worker(
    queue: &EventQueue,
    mut notifier: Box<dyn Notifier>,
    dropped: &DroppedLog,
    sleeper: &dyn Sleep,
    stopped: &AtomicBool,
) {
    let mut replaces: HashMap<usize, u32> = HashMap::new();
    while let Some(event) = queue.pop() {
        let source = event.source;
        let critical = event.urgency == crate::config::Urgency::Critical;
        let replaces_id = if critical {
            0
        } else {
            replaces.get(&source).copied().unwrap_or(0)
        };
        match deliver_event(
            notifier.as_mut(),
            dropped,
            sleeper,
            event,
            replaces_id,
            stopped,
        ) {
            Some(id) => {
                if critical {
                    replaces.remove(&source);
                } else if id != 0 {
                    replaces.insert(source, id);
                }
            }
            None => {
                replaces.remove(&source);
            }
        }
    }
}

/// Deliver one event with the retry policy. Public for `--once`.
///
/// Returns the notification ID on success. A transient failure resets the
/// replacement ID to zero before retrying. `stopped` cancels retries promptly.
pub fn deliver_event(
    notifier: &mut dyn Notifier,
    dropped: &DroppedLog,
    sleeper: &dyn Sleep,
    event: NotificationEvent,
    replaces_id: u32,
    stopped: &AtomicBool,
) -> Option<u32> {
    let mut retry = 0;
    let mut current_id = replaces_id;
    loop {
        if stopped.load(Ordering::Acquire) {
            dropped.log(&DroppedEvent {
                event,
                reason: DropReason::Shutdown,
                detail: None,
            });
            return None;
        }
        match notifier.notify(&event, current_id) {
            Ok(id) => return Some(id),
            Err(NotifyError::NoService(detail)) => {
                dropped.log(&DroppedEvent {
                    event,
                    reason: DropReason::NoService,
                    detail: Some(detail),
                });
                return None;
            }
            Err(NotifyError::Transient(detail)) => {
                let Some(delay) = RETRY_DELAYS.get(retry) else {
                    dropped.log(&DroppedEvent {
                        event,
                        reason: DropReason::NotifyFailed,
                        detail: Some(detail),
                    });
                    return None;
                };
                current_id = 0;
                sleeper.sleep(*delay);
                retry += 1;
            }
        }
    }
}
