//! Bounded per-source notification queue.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::dropped::DroppedLog;
use super::types::{DropReason, DroppedEvent, NotificationEvent};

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
