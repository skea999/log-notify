//! Notification queue, worker, dropped-event log, and backend.
//!
//! The main loop enqueues events. A dedicated worker owns the D-Bus connection
//! and drains the bounded per-source queue.

mod backend;
mod dropped;
mod queue;
mod types;
mod util;
mod worker;

pub use backend::{DryRunNotifier, ZbusNotifier};
pub use dropped::DroppedLog;
pub use queue::EventQueue;
pub use types::{DropReason, DroppedEvent, NotificationEvent, Notifier, NotifyError};
pub use worker::{RETRY_DELAYS, Sleep, SystemSleep, Worker, deliver_event};
