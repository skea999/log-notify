//! Bounded, file-backed per-source notification queue.
//!
//! The JSON file is the source of truth. The queue does not keep event bodies
//! in memory: push, peek, ack, and length all read or rewrite the file. A
//! write is atomic (temporary file, fsync, rename, directory fsync), so a
//! power loss leaves either the previous or the new queue, never a partial
//! JSON document.
//!
//! Delivery is crash-precise: the worker marks an event `inflight` before
//! sending and acknowledges after. A crash leaves `inflight`; the next start
//! records it as `delivery_unconfirmed` and does not retry it.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::dropped::DroppedLog;
use super::types::{DropReason, DroppedEvent, NotificationEvent};

const QUEUE_VERSION: u32 = 1;
pub(crate) const DEFAULT_QUEUE_DIR: &str = "log-notify";
const DEFAULT_QUEUE_FILE: &str = "queue.json";

/// Queue file failure.
#[derive(Debug, Error)]
pub enum QueueError {
    /// The queue file could not be read or written.
    #[error("queue I/O {path}: {source}")]
    Io {
        /// Queue path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The queue JSON is invalid.
    #[error("queue JSON {path}: {source}")]
    Json {
        /// Queue path.
        path: PathBuf,
        /// Underlying JSON error.
        #[source]
        source: serde_json::Error,
    },
    /// The queue path is a symlink or not a regular file.
    #[error("queue path is not a regular file: {path}")]
    NotRegular {
        /// Queue path.
        path: PathBuf,
    },
    /// The queue version is not supported.
    #[error("unsupported queue version {version} in {path}")]
    UnsupportedVersion {
        /// Queue path.
        path: PathBuf,
        /// Version found.
        version: u32,
    },
    /// No state directory is available for the default queue path.
    #[error("cannot determine a state directory for the queue")]
    NoStateDir,
}

#[derive(Debug, Serialize, Deserialize)]
struct QueueFile {
    version: u32,
    next_id: u64,
    events: VecDeque<QueueItem>,
}

impl Default for QueueFile {
    fn default() -> Self {
        Self {
            version: QUEUE_VERSION,
            next_id: 1,
            events: VecDeque::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct QueueItem {
    id: u64,
    #[serde(default)]
    state: ItemState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    drop_reason: Option<DropReason>,
    event: NotificationEvent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum ItemState {
    #[default]
    Pending,
    Inflight,
    /// Terminal drop; the dropped-event record still has to be written.
    DropPending,
}

#[derive(Debug)]
struct QueueState {
    shutdown: bool,
    stopped: bool,
}

/// Bounded per-source queue persisted as one JSON file.
#[derive(Debug)]
pub struct EventQueue {
    path: PathBuf,
    capacities: Vec<usize>,
    active_paths: Vec<PathBuf>,
    dropped: Arc<DroppedLog>,
    state: Mutex<QueueState>,
    ready: Condvar,
    stopped: Arc<AtomicBool>,
}

impl EventQueue {
    /// Open or create the queue file and remap persisted events to the current
    /// source order by path. Events whose source no longer exists are dropped
    /// with reason `source_removed`. A corrupt JSON file is preserved as
    /// `<queue>.corrupt` and replaced with an empty queue; other queue errors
    /// stay fatal.
    pub fn open(
        path: PathBuf,
        capacities: Vec<usize>,
        active_paths: Vec<PathBuf>,
        dropped: Arc<DroppedLog>,
    ) -> Result<Self, QueueError> {
        let queue = Self {
            path,
            capacities,
            active_paths,
            dropped,
            state: Mutex::new(QueueState {
                shutdown: false,
                stopped: false,
            }),
            ready: Condvar::new(),
            stopped: Arc::new(AtomicBool::new(false)),
        };
        queue.recover_corrupt_queue()?;
        queue.remap_and_save()?;
        Ok(queue)
    }

    /// Default queue path under `XDG_STATE_HOME`, then `$HOME/.local/state`.
    pub fn default_path() -> Result<PathBuf, QueueError> {
        if let Some(state) = std::env::var_os("XDG_STATE_HOME")
            && !state.is_empty()
        {
            let state = PathBuf::from(state);
            if state.is_absolute() {
                return Ok(state.join(DEFAULT_QUEUE_DIR).join(DEFAULT_QUEUE_FILE));
            }
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Ok(PathBuf::from(home)
                .join(".local/state")
                .join(DEFAULT_QUEUE_DIR)
                .join(DEFAULT_QUEUE_FILE));
        }
        Err(QueueError::NoStateDir)
    }

    /// Enqueue an event, evicting the oldest pending event of the same source
    /// when its capacity is reached. The new event is durable before this
    /// returns. No event leaves the queue before its drop record is durable.
    pub fn push(&self, event: NotificationEvent) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.shutdown || state.stopped {
            drop(state);
            self.dropped.log(&DroppedEvent {
                event,
                reason: DropReason::Shutdown,
                detail: None,
            });
            return;
        }
        let source = event.source;
        let capacity = self.capacities.get(source).copied().unwrap_or(0);
        if capacity == 0 {
            drop(state);
            self.dropped.log(&DroppedEvent {
                event,
                reason: DropReason::QueueFull,
                detail: Some("unknown source index".to_owned()),
            });
            return;
        }

        let mut file = match self.load_or_default() {
            Ok(file) => file,
            Err(error) => {
                drop(state);
                eprintln!("log-notify: cannot read queue: {error}");
                self.dropped.log(&DroppedEvent {
                    event,
                    reason: DropReason::StorageFailed,
                    detail: Some(error.to_string()),
                });
                return;
            }
        };
        let count = file
            .events
            .iter()
            .filter(|item| item.event.source == source)
            .count();
        if count >= capacity {
            let position = file
                .events
                .iter()
                .position(|item| item.event.source == source && item.state == ItemState::Pending);
            let Some(position) = position else {
                drop(state);
                self.dropped.log(&DroppedEvent {
                    event,
                    reason: DropReason::QueueFull,
                    detail: Some("queue holds only in-flight events".to_owned()),
                });
                return;
            };
            let evicted = file.events.get(position).map(|item| item.event.clone());
            let Some(evicted_event) = evicted else {
                drop(state);
                return;
            };
            let evicted = DroppedEvent {
                event: evicted_event,
                reason: DropReason::QueueFull,
                detail: None,
            };
            if !self.dropped.log(&evicted) {
                drop(state);
                self.dropped.log(&DroppedEvent {
                    event,
                    reason: DropReason::QueueFull,
                    detail: Some("dropped-event log unavailable".to_owned()),
                });
                return;
            }
            file.events.remove(position);
        }
        let unsaved = event.clone();
        let id = file.next_id;
        file.next_id = file.next_id.saturating_add(1);
        file.events.push_back(QueueItem {
            id,
            state: ItemState::Pending,
            drop_reason: None,
            event,
        });
        if let Err(error) = self.save(&file) {
            drop(state);
            eprintln!("log-notify: cannot persist queue: {error}");
            self.dropped.log(&DroppedEvent {
                event: unsaved,
                reason: DropReason::StorageFailed,
                detail: Some(error.to_string()),
            });
            return;
        }
        drop(state);
        self.ready.notify_one();
    }

    /// Return the oldest event without removing it. Blocks until an event is
    /// available or shutdown is requested.
    pub fn peek(&self) -> Option<(u64, NotificationEvent)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if state.stopped {
                return None;
            }
            let file = match self.load_or_default() {
                Ok(file) => file,
                Err(error) => {
                    eprintln!("log-notify: cannot read queue: {error}");
                    return None;
                }
            };
            if let Some(item) = file
                .events
                .iter()
                .find(|item| item.state == ItemState::Pending)
            {
                return Some((item.id, item.event.clone()));
            }
            if state.shutdown {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Mark an event as in flight before delivering it. If the process dies
    /// before acknowledgement, the next start logs it as
    /// `delivery_unconfirmed` and does not retry it.
    pub fn claim(&self, id: u64) -> bool {
        let Some((_state, mut file)) = self.load_for_update("claim") else {
            return false;
        };
        let Some(item) = file
            .events
            .iter_mut()
            .find(|item| item.id == id && item.state == ItemState::Pending)
        else {
            return false;
        };
        item.state = ItemState::Inflight;
        if let Err(error) = self.save(&file) {
            eprintln!("log-notify: cannot persist queue claim: {error}");
            return false;
        }
        true
    }

    /// Remove a delivered or terminally dropped event.
    pub fn ack(&self, id: u64) {
        let Some((_state, mut file)) = self.load_for_update("ack") else {
            return;
        };
        let before = file.events.len();
        file.events.retain(|item| item.id != id);
        if file.events.len() == before {
            return;
        }
        if let Err(error) = self.save(&file) {
            eprintln!("log-notify: cannot persist queue ack: {error}");
        }
    }

    fn load_for_update(
        &self,
        operation: &str,
    ) -> Option<(std::sync::MutexGuard<'_, QueueState>, QueueFile)> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let file = match self.load_or_default() {
            Ok(file) => file,
            Err(error) => {
                eprintln!("log-notify: cannot read queue for {operation}: {error}");
                return None;
            }
        };
        Some((state, file))
    }

    /// Wake the worker and stop accepting events. Queued events remain on disk.
    pub fn shutdown(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.shutdown = true;
        self.ready.notify_all();
    }

    /// Wake the worker immediately and stop accepting events. Queued events
    /// remain on disk for the next daemon start.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.stopped = true;
        state.shutdown = true;
        self.ready.notify_all();
    }

    /// Token shared with the worker to cancel in-flight retries.
    #[must_use]
    pub fn stop_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stopped)
    }

    /// Current number of queued events.
    #[must_use]
    pub fn len(&self) -> usize {
        match self.load_or_default() {
            Ok(file) => file.events.len(),
            Err(error) => {
                eprintln!("log-notify: cannot read queue length: {error}");
                0
            }
        }
    }

    /// Whether the queue is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Preserve a corrupt JSON queue and let startup continue with an empty
    /// one. An I/O error, an unsupported version, or a non-regular path is not
    /// corruption: those stay fatal so a valid queue is never discarded.
    fn recover_corrupt_queue(&self) -> Result<(), QueueError> {
        if !self.path.exists() {
            return Ok(());
        }
        let Err(error @ QueueError::Json { .. }) = self.load() else {
            return Ok(());
        };
        let backup = self.corrupt_backup_path();
        fs::rename(&self.path, &backup).map_err(|source| QueueError::Io {
            path: self.path.clone(),
            source,
        })?;
        fs::set_permissions(&backup, Permissions::from_mode(0o600)).map_err(|source| {
            QueueError::Io {
                path: backup.clone(),
                source,
            }
        })?;
        File::open(&backup)
            .and_then(|file| file.sync_all())
            .map_err(|source| QueueError::Io {
                path: backup.clone(),
                source,
            })?;
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            File::open(parent)
                .and_then(|directory| directory.sync_all())
                .map_err(|source| QueueError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
        }
        eprintln!(
            "log-notify: {error}; preserved as {}; starting with an empty queue",
            backup.display()
        );
        Ok(())
    }

    /// Fixed backup path, overwritten on each reset so resets cannot accumulate.
    fn corrupt_backup_path(&self) -> PathBuf {
        let mut backup = self.path.as_os_str().to_os_string();
        backup.push(".corrupt");
        PathBuf::from(backup)
    }

    fn remap_and_save(&self) -> Result<(), QueueError> {
        let mut file = self.load_or_default()?;
        let mut kept = VecDeque::with_capacity(file.events.len());
        while let Some(mut item) = file.events.pop_front() {
            let reason = match item.state {
                ItemState::Inflight => Some(DropReason::DeliveryUnconfirmed),
                ItemState::DropPending => {
                    Some(item.drop_reason.unwrap_or(DropReason::SourceRemoved))
                }
                ItemState::Pending => {
                    if let Some(index) = self
                        .active_paths
                        .iter()
                        .position(|path| path == &item.event.source_path)
                    {
                        item.event.source = index;
                        None
                    } else {
                        Some(DropReason::SourceRemoved)
                    }
                }
            };
            let Some(reason) = reason else {
                kept.push_back(item);
                continue;
            };
            let recorded = self.dropped.log(&DroppedEvent {
                event: item.event.clone(),
                reason,
                detail: None,
            });
            if recorded {
                continue;
            }
            eprintln!(
                "log-notify: cannot record {} for {}; keeping the event queued",
                reason.as_str(),
                item.event.source_path.display()
            );
            item.state = ItemState::DropPending;
            item.drop_reason = Some(reason);
            kept.push_back(item);
        }
        file.events = kept;
        if file.next_id == 0 {
            file.next_id = file
                .events
                .iter()
                .map(|item| item.id)
                .max()
                .map_or(1, |id| id + 1);
        }
        self.save(&file)
    }

    fn load_or_default(&self) -> Result<QueueFile, QueueError> {
        if !self.path.exists() {
            return Ok(QueueFile::default());
        }
        self.load()
    }

    fn load(&self) -> Result<QueueFile, QueueError> {
        let metadata = fs::symlink_metadata(&self.path).map_err(|source| QueueError::Io {
            path: self.path.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(QueueError::NotRegular {
                path: self.path.clone(),
            });
        }
        let bytes = fs::read(&self.path).map_err(|source| QueueError::Io {
            path: self.path.clone(),
            source,
        })?;
        let file: QueueFile =
            serde_json::from_slice(&bytes).map_err(|source| QueueError::Json {
                path: self.path.clone(),
                source,
            })?;
        if file.version != QUEUE_VERSION {
            return Err(QueueError::UnsupportedVersion {
                path: self.path.clone(),
                version: file.version,
            });
        }
        Ok(file)
    }

    fn save(&self, file: &QueueFile) -> Result<(), QueueError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| QueueError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let temporary = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec(file).map_err(|source| QueueError::Json {
            path: self.path.clone(),
            source,
        })?;
        let mut output = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(&temporary)
            .map_err(|source| QueueError::Io {
                path: temporary.clone(),
                source,
            })?;
        output
            .write_all(&bytes)
            .and_then(|()| output.sync_all())
            .map_err(|source| QueueError::Io {
                path: temporary.clone(),
                source,
            })?;
        drop(output);
        fs::rename(&temporary, &self.path).map_err(|source| QueueError::Io {
            path: self.path.clone(),
            source,
        })?;
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|source| QueueError::Io {
                path: parent.to_path_buf(),
                source,
            })
    }
}
