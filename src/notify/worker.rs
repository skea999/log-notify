//! Notification worker and retry policy.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::dropped::DroppedLog;
use super::queue::EventQueue;
use super::types::{DropReason, DroppedEvent, NotificationEvent, Notifier, NotifyError};
use crate::watch::ShutdownHandle;

/// How long shutdown/reload waits for the worker before detaching it.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// State shared by all workers so a reload cannot split notification IDs.
#[derive(Debug, Default)]
pub struct DeliveryState {
    replaces: Mutex<HashMap<usize, u32>>,
    gate: Mutex<()>,
}

/// Outcome of one delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The notifier accepted the event and returned this notification ID.
    Delivered(u32),
    /// The event was terminally dropped and its record is durable.
    Dropped,
    /// The event was terminally dropped, but its record could not be
    /// persisted. The queue item must stay for a later attempt.
    DroppedUnlogged,
}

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

    /// Sleep unless cancellation is requested. Test sleepers keep one call.
    fn sleep_cancellable(&self, duration: Duration, stopped: &AtomicBool) {
        if !stopped.load(Ordering::Acquire) {
            self.sleep(duration);
        }
    }
}

/// Real sleeper used by the daemon.
#[derive(Debug, Default)]
pub struct SystemSleep;

impl Sleep for SystemSleep {
    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }

    fn sleep_cancellable(&self, duration: Duration, stopped: &AtomicBool) {
        let deadline = Instant::now() + duration;
        while !stopped.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            thread::sleep((deadline - now).min(Duration::from_millis(50)));
        }
    }
}

/// Notifier worker handle.
#[derive(Debug)]
pub struct Worker {
    queue: Arc<EventQueue>,
    handle: Option<JoinHandle<()>>,
    panicked: Arc<AtomicBool>,
    in_flight: Arc<Mutex<Option<NotificationEvent>>>,
    dropped: Arc<DroppedLog>,
}

impl Worker {
    /// Spawn the notification worker.
    pub fn spawn(
        queue: Arc<EventQueue>,
        notifier: Box<dyn Notifier>,
        dropped: Arc<DroppedLog>,
        sleeper: Arc<dyn Sleep>,
        delivery: Arc<DeliveryState>,
        panic_wake: Option<ShutdownHandle>,
        panicked: Arc<AtomicBool>,
    ) -> Self {
        let worker_queue = Arc::clone(&queue);
        let panic_queue = Arc::clone(&queue);
        let stopped = queue.stop_token();
        let panic_flag = Arc::clone(&panicked);
        let in_flight = Arc::new(Mutex::new(None));
        let worker_in_flight = Arc::clone(&in_flight);
        let worker_dropped = Arc::clone(&dropped);
        let handle = thread::spawn(move || {
            let result = match catch_unwind(AssertUnwindSafe(|| {
                run_worker(
                    worker_queue.as_ref(),
                    notifier,
                    dropped.as_ref(),
                    sleeper.as_ref(),
                    stopped.as_ref(),
                    delivery.as_ref(),
                    worker_in_flight.as_ref(),
                )
            })) {
                Ok(Ok(())) => return,
                Ok(Err(error)) => format!("worker failed: {error}"),
                Err(_) => "notifier worker panicked".to_owned(),
            };
            panic_flag.store(true, Ordering::Release);
            eprintln!("log-notify: {result}");
            panic_queue.stop();
            if let Some(wake) = panic_wake {
                wake.trigger();
            }
        });
        Self {
            queue,
            handle: Some(handle),
            panicked,
            in_flight,
            dropped: worker_dropped,
        }
    }

    /// Whether the worker thread panicked.
    #[must_use]
    pub fn has_panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire)
    }

    /// Stop accepting events, drain queued events, and join the worker.
    pub fn drain(&mut self) {
        self.queue.shutdown();
        self.join(DRAIN_TIMEOUT);
    }

    /// Stop immediately, discard queued events, and join the worker.
    pub fn stop(&mut self) {
        self.queue.stop();
        self.join(JOIN_TIMEOUT);
    }

    fn join(&mut self, timeout: Duration) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let deadline = Instant::now() + timeout;
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                let pending = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(event) = pending {
                    self.dropped.log(&DroppedEvent {
                        event,
                        reason: DropReason::Shutdown,
                        detail: Some(format!(
                            "worker did not stop within {}s; delivery uncertain",
                            timeout.as_secs()
                        )),
                    });
                }
                eprintln!(
                    "log-notify: notifier worker did not stop within {}s; cancelling",
                    timeout.as_secs()
                );
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if handle.join().is_err() {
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
    delivery: &DeliveryState,
    in_flight: &Mutex<Option<NotificationEvent>>,
) -> Result<(), String> {
    while let Some((id, event)) = queue.peek() {
        if !queue.claim(id) {
            return Err("cannot claim queued event".to_owned());
        }
        *in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(event.clone());
        let _gate = delivery
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let source = event.source;
        let critical = event.urgency == crate::config::Urgency::Critical;
        let replaces_id = if critical {
            0
        } else {
            delivery
                .replaces
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&source)
                .copied()
                .unwrap_or(0)
        };
        let event_for_log = event.clone();
        let delivered = catch_unwind(AssertUnwindSafe(|| {
            deliver_event(
                notifier.as_mut(),
                dropped,
                sleeper,
                event,
                replaces_id,
                stopped,
            )
        }));
        match delivered {
            Ok(Delivery::Delivered(notification_id)) => {
                let mut replaces = delivery
                    .replaces
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if critical {
                    replaces.remove(&source);
                } else if notification_id != 0 {
                    replaces.insert(source, notification_id);
                }
                drop(replaces);
                queue.ack(id);
            }
            Ok(Delivery::Dropped) => {
                delivery
                    .replaces
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&source);
                queue.ack(id);
            }
            Ok(Delivery::DroppedUnlogged) => {
                *in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                return Err("cannot persist dropped-event record; keeping it queued".to_owned());
            }
            Err(payload) => {
                *in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                dropped.log(&DroppedEvent {
                    event: event_for_log,
                    reason: DropReason::NotifyFailed,
                    detail: Some("notifier worker panicked".to_owned()),
                });
                std::panic::resume_unwind(payload);
            }
        }
        *in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    Ok(())
}

/// Deliver one event with the retry policy. Public for `--once`.
///
/// A transient failure resets the replacement ID to zero before retrying.
/// `stopped` cancels retries promptly. A terminal failure is durably recorded
/// before this returns; if that record cannot be written, the result is
/// [`Delivery::DroppedUnlogged`] so the caller keeps the queue item.
pub fn deliver_event(
    notifier: &mut dyn Notifier,
    dropped: &DroppedLog,
    sleeper: &dyn Sleep,
    event: NotificationEvent,
    replaces_id: u32,
    stopped: &AtomicBool,
) -> Delivery {
    let mut retry = 0;
    let mut current_id = replaces_id;
    loop {
        if stopped.load(Ordering::Acquire) {
            return record_drop(dropped, event, DropReason::Shutdown, None);
        }
        match notifier.notify(&event, current_id) {
            Ok(id) => return Delivery::Delivered(id),
            Err(NotifyError::NoService(detail)) => {
                return record_drop(dropped, event, DropReason::NoService, Some(detail));
            }
            Err(NotifyError::Transient(detail)) => {
                let Some(delay) = RETRY_DELAYS.get(retry) else {
                    return record_drop(dropped, event, DropReason::NotifyFailed, Some(detail));
                };
                current_id = 0;
                sleeper.sleep_cancellable(*delay, stopped);
                retry += 1;
            }
        }
    }
}

fn record_drop(
    dropped: &DroppedLog,
    event: NotificationEvent,
    reason: DropReason,
    detail: Option<String>,
) -> Delivery {
    if dropped.log(&DroppedEvent {
        event,
        reason,
        detail,
    }) {
        Delivery::Dropped
    } else {
        Delivery::DroppedUnlogged
    }
}
