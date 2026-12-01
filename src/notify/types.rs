//! Notification types and traits.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::Urgency;

/// One notification to deliver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationEvent {
    /// Source index.
    pub source: usize,
    /// Source log path.
    pub source_path: std::path::PathBuf,
    /// Notification title.
    pub summary: String,
    /// Notification body.
    pub body: String,
    /// Notification urgency.
    pub urgency: Urgency,
}

/// Why an event was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    /// The per-source queue was full.
    QueueFull,
    /// No notification service is available.
    NoService,
    /// Retries were exhausted.
    NotifyFailed,
    /// The daemon stopped before delivery.
    Shutdown,
    /// The source disappeared while the event was queued.
    SourceRemoved,
    /// The process crashed while the event was in flight; delivery cannot be
    /// confirmed and the event is not retried to avoid a duplicate.
    DeliveryUnconfirmed,
    /// The queue or the dropped-event log could not be written. The event was
    /// not processed and is recorded when the storage recovers.
    StorageFailed,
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
            Self::SourceRemoved => "source_removed",
            Self::DeliveryUnconfirmed => "delivery_unconfirmed",
            Self::StorageFailed => "storage_failed",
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
/// service.
pub trait Notifier: Send {
    /// Send the event, replacing `replaces_id` when non-zero.
    fn notify(&mut self, event: &NotificationEvent, replaces_id: u32) -> Result<u32, NotifyError>;
}
