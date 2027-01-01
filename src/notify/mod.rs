//! Notification queue, worker, dropped-event log, and backend.
//!
//! The main loop enqueues events. A dedicated worker owns the D-Bus connection
//! and drains the bounded per-source queue.

mod backend;
mod dropped;
pub(crate) mod queue;
mod types;
mod util;
mod worker;

pub use backend::{DryRunNotifier, ZbusNotifier};
pub use dropped::{DroppedLog, DroppedLogPolicy};
pub use queue::{EventQueue, QueueError};
pub use types::{DropReason, DroppedEvent, NotificationEvent, Notifier, NotifyError};
/// Sanitize one line for stderr/journal output.
pub(crate) fn one_line(text: &str) -> String {
    util::one_line(text)
}
pub use worker::{
    Delivery, DeliveryState, RETRY_DELAYS, Sleep, SystemSleep, Worker, deliver_event,
};
