//! Bounded notification queue, worker, dropped-event log, and zbus backend.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use thiserror::Error;
use zbus::Variant;

use crate::config::Urgency;

/// Retry delays after a transient D-Bus failure.
pub const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// Timeout for one zbus method call.
pub const METHOD_TIMEOUT: Duration = Duration::from_secs(5);

/// One notification to deliver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEvent {
    /// Source index.
    pub source: usize,
    /// Source log path.
    pub source_path: PathBuf,
    /// Notification title.
    pub summary: String,
    /// Notification body.
    pub body: String,
    /// Notification urgency.
    pub urgency: Urgency,
}

/// Why an event was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// The per-source queue was full.
    QueueFull,
    /// No notification service is available.
    NoService,
    /// Retries were exhausted.
    NotifyFailed,
    /// The daemon stopped before delivery.
    Shutdown,
}

impl DropReason {
    /// Stable reason string for the dropped-event log.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QueueFull => "queue_full",
            Self::NoService => "no_service",
            Self::NotifyFailed => "notify_failed",
            Self::Shutdown => "shutdown",
        }
    }
}

/// One dropped notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedEvent {
    /// The event that was dropped.
    pub event: NotificationEvent,
    /// Drop reason.
    pub reason: DropReason,
    /// Optional backend detail.
    pub detail: Option<String>,
}

/// Notification backend failure.
#[derive(Debug, Error)]
pub enum NotifyError {
    /// The notification service is not available; do not retry.
    #[error("notification service unavailable: {0}")]
    NoService(String),
    /// A transient failure; retry with backoff.
    #[error("notification failed: {0}")]
    Transient(String),
}

/// Deliver one notification. Returns the notification ID assigned by the
/// service, or `None` when the event was dropped.
pub trait Notifier: Send {
    /// Send the event, replacing `replaces_id` when non-zero.
    fn notify(&mut self, event: &NotificationEvent, replaces_id: u32) -> Result<u32, NotifyError>;
}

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

/// Append-only log for dropped notifications.
#[derive(Debug)]
pub struct DroppedLog {
    writer: Mutex<DroppedWriter>,
}

#[derive(Debug)]
enum DroppedWriter {
    File(BufWriter<File>),
    Stderr,
}

impl DroppedLog {
    /// Open the configured dropped-event log. On failure, warn once and use
    /// stderr; the daemon keeps running.
    #[must_use]
    pub fn open(path: &Path) -> Self {
        match OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
        {
            Ok(file) => Self {
                writer: Mutex::new(DroppedWriter::File(BufWriter::new(file))),
            },
            Err(error) => {
                eprintln!(
                    "log-notify: cannot open dropped log {}: {error}; using stderr",
                    path.display()
                );
                Self::stderr()
            }
        }
    }

    /// Log dropped events to stderr.
    #[must_use]
    pub fn stderr() -> Self {
        Self {
            writer: Mutex::new(DroppedWriter::Stderr),
        }
    }

    /// Write one dropped event.
    pub fn log(&self, dropped: &DroppedEvent) {
        let line = format_dropped(dropped);
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match &mut *writer {
            DroppedWriter::File(file) => {
                file.write_all(line.as_bytes()).and_then(|()| file.flush())
            }
            DroppedWriter::Stderr => {
                eprint!("{line}");
                Ok(())
            }
        };
        if let Err(error) = result {
            eprintln!("log-notify: cannot write dropped event: {error}");
        }
    }
}

/// Bounded per-source queue shared by the main loop and the worker.
#[derive(Debug)]
pub struct EventQueue {
    inner: Mutex<QueueInner>,
    ready: Condvar,
    capacities: Vec<usize>,
    stopped: Arc<AtomicBool>,
    dropped: Arc<DroppedLog>,
}

#[derive(Debug)]
struct QueueInner {
    events: VecDeque<NotificationEvent>,
    per_source: Vec<usize>,
    shutdown: bool,
}

impl EventQueue {
    /// Create a queue with one capacity per source.
    #[must_use]
    pub fn new(capacities: Vec<usize>, dropped: Arc<DroppedLog>) -> Self {
        let per_source = vec![0; capacities.len()];
        Self {
            inner: Mutex::new(QueueInner {
                events: VecDeque::new(),
                per_source,
                shutdown: false,
            }),
            ready: Condvar::new(),
            capacities,
            stopped: Arc::new(AtomicBool::new(false)),
            dropped,
        }
    }

    /// Enqueue an event. Overflow drops the oldest event of the same source
    /// and writes it to the dropped-event log.
    pub fn push(&self, event: NotificationEvent) {
        let source = event.source;
        let capacity = self.capacities.get(source).copied().unwrap_or(0);
        if capacity == 0 {
            self.dropped.log(&DroppedEvent {
                event,
                reason: DropReason::QueueFull,
                detail: Some("unknown source index".to_owned()),
            });
            return;
        }

        let mut overflowed = None;
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if inner.shutdown {
                drop(inner);
                self.dropped.log(&DroppedEvent {
                    event,
                    reason: DropReason::Shutdown,
                    detail: None,
                });
                return;
            }

            let count = inner.per_source.get(source).copied().unwrap_or(0);
            if count >= capacity
                && let Some(position) = inner
                    .events
                    .iter()
                    .position(|queued| queued.source == source)
                && let Some(dropped) = inner.events.remove(position)
            {
                if let Some(current) = inner.per_source.get_mut(source) {
                    *current = current.saturating_sub(1);
                }
                overflowed = Some(DroppedEvent {
                    event: dropped,
                    reason: DropReason::QueueFull,
                    detail: None,
                });
            }

            inner.events.push_back(event);
            if let Some(current) = inner.per_source.get_mut(source) {
                *current = current.saturating_add(1);
            }
            self.ready.notify_one();
        }

        if let Some(dropped) = overflowed {
            self.dropped.log(&dropped);
        }
    }

    /// Pop the oldest event, blocking until one exists or shutdown is requested.
    pub fn pop(&self) -> Option<NotificationEvent> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while inner.events.is_empty() && !inner.shutdown {
            inner = self
                .ready
                .wait(inner)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        let event = inner.events.pop_front()?;
        if let Some(current) = inner.per_source.get_mut(event.source) {
            *current = current.saturating_sub(1);
        }
        Some(event)
    }

    /// Wake the worker and stop accepting events. Queued events are processed.
    pub fn shutdown(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.shutdown = true;
        self.ready.notify_all();
    }

    /// Wake the worker and discard queued events, logging each as `shutdown`.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let pending: Vec<NotificationEvent> = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.shutdown = true;
            inner.per_source.fill(0);
            let pending = inner.events.drain(..).collect();
            self.ready.notify_all();
            pending
        };
        for event in pending {
            self.dropped.log(&DroppedEvent {
                event,
                reason: DropReason::Shutdown,
                detail: None,
            });
        }
    }

    /// Token shared with the worker to cancel in-flight retries.
    #[must_use]
    pub fn stop_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stopped)
    }

    /// Current number of queued events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .len()
    }

    /// Whether the queue is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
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

/// Dry-run notifier: print one stable event line, never touch D-Bus.
#[derive(Debug, Default)]
pub struct DryRunNotifier;

impl Notifier for DryRunNotifier {
    fn notify(&mut self, event: &NotificationEvent, _replaces_id: u32) -> Result<u32, NotifyError> {
        println!(
            "[{}] {}: {}",
            event.source_path.display(),
            event.summary,
            one_line(&event.body)
        );
        Ok(0)
    }
}

/// zbus 6.5 notification backend.
#[derive(Debug, Default)]
pub struct ZbusNotifier {
    connection: Option<zbus::Connection>,
}

impl Notifier for ZbusNotifier {
    fn notify(&mut self, event: &NotificationEvent, replaces_id: u32) -> Result<u32, NotifyError> {
        if self.connection.is_none() {
            self.connection = Some(connect()?);
        }
        let Some(connection) = self.connection.as_ref() else {
            return Err(NotifyError::NoService("session bus unavailable".to_owned()));
        };
        let result = send(connection, event, replaces_id);
        if result.is_err() {
            self.connection = None;
        }
        result
    }
}

#[allow(clippy::too_many_arguments)]
#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
}

fn connect() -> Result<zbus::Connection, NotifyError> {
    zbus::block_on(async {
        zbus::connection::Builder::session()
            .method_timeout(METHOD_TIMEOUT)
            .build()
            .await
    })
    .map_err(|error| NotifyError::NoService(error.to_string()))
}

fn send(
    connection: &zbus::Connection,
    event: &NotificationEvent,
    replaces_id: u32,
) -> Result<u32, NotifyError> {
    let proxy =
        zbus::block_on(NotificationsProxy::new(connection)).map_err(|error| classify(&error))?;
    let mut hints = HashMap::new();
    hints.insert("urgency", Variant::U8(event.urgency.hint()));
    zbus::block_on(proxy.notify(
        "log-notify",
        replaces_id,
        "",
        &event.summary,
        &event.body,
        &[],
        hints,
        event.urgency.expire_timeout(),
    ))
    .map_err(|error| classify(&error))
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
        let critical = event.urgency == Urgency::Critical;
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

fn classify(error: &zbus::Error) -> NotifyError {
    if let zbus::Error::FDO(fdo) = error
        && matches!(
            fdo.as_ref(),
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
        )
    {
        return NotifyError::NoService(error.to_string());
    }
    NotifyError::Transient(error.to_string())
}

fn format_dropped(dropped: &DroppedEvent) -> String {
    let timestamp = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_owned());
    let detail = dropped.detail.as_deref().map_or_else(String::new, one_line);
    format!(
        "{timestamp}\t{}\t{}\t{detail}\t{}\t{}\n",
        one_line(&dropped.event.source_path.to_string_lossy()),
        dropped.reason.as_str(),
        one_line(&dropped.event.summary),
        one_line(&dropped.event.body)
    )
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}
