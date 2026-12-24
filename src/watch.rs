//! Directory watches and the file-event loop.
//!
//! Sources are watched through their nearest existing ancestor directory. This
//! covers missing files, copytruncate, inode replacement, and delete/recreate
//! without a separate file watch.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fd::OwnedFd;
use rustix::pipe::{PipeFlags, pipe_with};

use crate::tail::{Line, READ_BUDGET_BYTES, TailError, Tailer};

const MAX_RETIRED_INODES: usize = 4;
/// How often `wait` re-checks the deferred sources that have no inotify
/// watch (the retry path for sources whose ancestor directory did not
/// exist / was not readable at startup): a stat-level check every few
/// seconds, no busy loop.
const DEFERRED_RETRY_SECS: i64 = 5;

/// One line emitted by a watched source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailedLine {
    /// Index into the path list passed to [`Watcher::new`].
    pub source: usize,
    /// Complete line.
    pub line: Line,
}

/// Result of waiting for file events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake {
    /// Lines ready for matching.
    Lines(Vec<TailedLine>),
    /// An event was processed but produced no complete line.
    Idle,
    /// SIGHUP requested a config reload.
    Reload,
    /// Shutdown was requested.
    Shutdown,
}

/// Handle that wakes a blocking [`Watcher::wait`].
#[derive(Debug, Clone)]
pub struct ShutdownHandle {
    writer: Arc<OwnedFd>,
}

impl ShutdownHandle {
    /// Request shutdown. Best effort; repeated calls are harmless.
    pub fn trigger(&self) {
        let _ = rustix::io::write(&*self.writer, &[1]);
    }
}

/// Handle that requests a config reload.
#[derive(Debug, Clone)]
pub struct ReloadHandle {
    writer: Arc<OwnedFd>,
}

impl ReloadHandle {
    /// Request reload. Best effort; repeated calls are harmless.
    pub fn trigger(&self) {
        let _ = rustix::io::write(&*self.writer, &[1]);
    }
}

/// Per-source watch state.
///
/// `draining` holds retired inodes while their unread bytes are delivered.
/// Whenever a retired inode is present, the source is also in `Watcher::pending`.
#[derive(Debug)]
struct SourceState {
    path: PathBuf,
    resolved: Option<PathBuf>,
    tailer: Option<Tailer>,
    draining: VecDeque<Tailer>,
}

/// Watches sources and turns file events into complete lines.
#[derive(Debug)]
pub struct Watcher {
    inotify: Inotify,
    sources: Vec<SourceState>,
    dir_watches: HashMap<PathBuf, WatchDescriptor>,
    pending_ignores: HashSet<WatchDescriptor>,
    pending: HashSet<usize>,
    warnings: Vec<String>,
    shutdown_reader: OwnedFd,
    shutdown_writer: Arc<OwnedFd>,
    reload_reader: OwnedFd,
    reload_writer: Arc<OwnedFd>,
    line_cap: usize,
    /// The poll timeout used while a deferred source has no inotify watch
    /// (see `DEFERRED_RETRY_SECS`); tests shorten it.
    deferred_retry: rustix::time::Timespec,
}

impl Watcher {
    /// Create a watcher for the given source paths.
    ///
    /// Missing sources are recorded as warnings and their nearest existing
    /// ancestor is watched. Permission and other open errors are fatal.
    pub fn new(paths: &[PathBuf], line_cap: usize) -> Result<Self, TailError> {
        let inotify = Inotify::init().map_err(inotify_error)?;
        let (shutdown_reader, shutdown_writer) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(errno_error)?;
        let (reload_reader, reload_writer) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(errno_error)?;

        let mut watcher = Self {
            inotify,
            sources: Vec::with_capacity(paths.len()),
            dir_watches: HashMap::new(),
            pending_ignores: HashSet::new(),
            pending: HashSet::new(),
            warnings: Vec::new(),
            shutdown_reader,
            shutdown_writer: Arc::new(shutdown_writer),
            reload_reader,
            reload_writer: Arc::new(reload_writer),
            line_cap,
            deferred_retry: rustix::time::Timespec {
                tv_sec: DEFERRED_RETRY_SECS,
                tv_nsec: 0,
            },
        };

        for path in paths {
            watcher.add_source(path)?;
        }
        for index in 0..watcher.sources.len() {
            watcher.ensure_watch(index);
            if watcher
                .sources
                .get(index)
                .is_some_and(|source| source.tailer.is_none())
            {
                let Some(path) = watcher.sources.get(index).map(|source| source.path.clone())
                else {
                    continue;
                };
                let has_watch = watcher.sources.get(index).is_some_and(|source| {
                    source_directories(source)
                        .iter()
                        .any(|directory| watcher.dir_watches.contains_key(directory))
                });
                if !has_watch {
                    // A deferred source with NO watchable ancestor must not
                    // kill the daemon. Measured (FeralOS run
                    // 2026-12-21T01-09-52Z): auditd segfaulted at boot, so
                    // /var/log/audit was never created; the nearest ancestor
                    // (/var/log, hardened 0750 root) is not readable by the
                    // user-session daemon — every inotify add failed and the
                    // daemon died with "cannot watch any ancestor". Warn and
                    // leave it deferred: it attaches on a later reconfigure
                    // (SIGHUP) or restart, exactly like the not-found sources.
                    watcher.warnings.push(format!(
                        "source {} has no watchable ancestor; deferring until a later reload",
                        path.display()
                    ));
                }
            }
        }

        Ok(watcher)
    }

    /// Clone a handle that wakes [`Watcher::wait`] and returns [`Wake::Shutdown`].
    #[must_use]
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            writer: Arc::clone(&self.shutdown_writer),
        }
    }

    /// Clone a handle that wakes [`Watcher::wait`] and returns [`Wake::Reload`].
    #[must_use]
    pub fn reload_handle(&self) -> ReloadHandle {
        ReloadHandle {
            writer: Arc::clone(&self.reload_writer),
        }
    }

    /// Take accumulated warnings for the caller to log.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// Block until a file event produces lines or shutdown is requested.
    pub fn wait(&mut self) -> Result<Wake, TailError> {
        loop {
            if let Some(wake) = self.poll_control()? {
                return Ok(wake);
            }
            if !self.pending.is_empty() {
                let pending = std::mem::take(&mut self.pending);
                let mut lines = Vec::new();
                for index in pending {
                    self.reconcile_one(index, &mut lines);
                }
                if !lines.is_empty() {
                    return Ok(Wake::Lines(lines));
                }
                return Ok(Wake::Idle);
            }

            // Deferred sources with NO inotify watch (their ancestor
            // directory did not exist or was not readable at startup —
            // e.g. auditd dead, /var/log/audit never created; FeralOS run
            // 2026-12-21T01-09-52Z) can never be woken by an event: poll
            // with a timeout while any exists and retry the watch + the
            // open on every timeout, so the source attaches by itself the
            // moment it appears — the daemon works without the logs.
            let timeout = self.has_unwatched_sources().then_some(self.deferred_retry);
            let (inotify_ready, shutdown_ready, reload_ready, timed_out) =
                self.poll(timeout.as_ref())?;
            if timed_out {
                let mut lines = Vec::new();
                for index in 0..self.sources.len() {
                    if self
                        .sources
                        .get(index)
                        .is_some_and(|source| source.tailer.is_none())
                    {
                        self.reconcile_one(index, &mut lines);
                    }
                }
                if !lines.is_empty() {
                    return Ok(Wake::Lines(lines));
                }
                continue;
            }
            if shutdown_ready {
                self.drain_shutdown()?;
                return Ok(Wake::Shutdown);
            }
            if reload_ready {
                self.drain_reload()?;
                return Ok(Wake::Reload);
            }
            if !inotify_ready {
                continue;
            }

            let mut buffer = [0_u8; 4096];
            let mut events = Vec::new();
            let mut overflow = false;
            {
                let raw = match self.inotify.read_events(&mut buffer) {
                    Ok(events) => events,
                    Err(source) if source.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(source) => return Err(inotify_error(source)),
                };
                for event in raw {
                    if event.mask.contains(EventMask::Q_OVERFLOW) {
                        overflow = true;
                    }
                    events.push((event.wd, event.mask, event.name.map(OsString::from)));
                }
            }
            if overflow {
                self.warnings
                    .push("inotify queue overflow; re-reading from offsets".to_owned());
            }

            let mut targets = HashSet::new();
            let mut reconcile_all = overflow;
            for (watch, mask, name) in events {
                if mask
                    .intersects(EventMask::DELETE_SELF | EventMask::MOVE_SELF | EventMask::IGNORED)
                {
                    if mask.contains(EventMask::IGNORED) && self.pending_ignores.remove(&watch) {
                        continue;
                    }
                    self.dir_watches.retain(|_, current| current != &watch);
                    reconcile_all = true;
                    continue;
                }
                let Some(directory) = self
                    .dir_watches
                    .iter()
                    .find(|(_, current)| **current == watch)
                    .map(|(directory, _)| directory.clone())
                else {
                    reconcile_all = true;
                    continue;
                };
                let changed = name
                    .as_ref()
                    .map_or_else(|| directory.clone(), |name| directory.join(name));
                for (index, source) in self.sources.iter().enumerate() {
                    let matches_path = source.path.starts_with(&changed);
                    let matches_target = source
                        .resolved
                        .as_ref()
                        .is_some_and(|resolved| resolved.starts_with(&changed));
                    if matches_path || matches_target {
                        targets.insert(index);
                    }
                }
            }
            if reconcile_all {
                targets.extend(0..self.sources.len());
            }

            let mut lines = Vec::new();
            for index in targets {
                self.reconcile_one(index, &mut lines);
            }
            if lines.is_empty() {
                if self.pending.is_empty() {
                    return Ok(Wake::Idle);
                }
                continue;
            }
            return Ok(Wake::Lines(lines));
        }
    }

    fn add_source(&mut self, path: &Path) -> Result<(), TailError> {
        let tailer = open_tailer(path, self.line_cap, &mut self.warnings)?;
        self.sources.push(SourceState {
            path: path.to_path_buf(),
            resolved: std::fs::canonicalize(path).ok(),
            tailer,
            draining: VecDeque::new(),
        });
        Ok(())
    }

    fn poll_control(&self) -> Result<Option<Wake>, TailError> {
        let shutdown_fd = self.shutdown_reader.as_fd();
        let reload_fd = self.reload_reader.as_fd();
        let mut fds = [
            PollFd::new(&shutdown_fd, PollFlags::IN),
            PollFd::new(&reload_fd, PollFlags::IN),
        ];
        let ready = match poll(&mut fds, Some(&rustix::time::Timespec::default())) {
            Ok(ready) => ready,
            Err(rustix::io::Errno::INTR) => return Ok(None),
            Err(error) => return Err(errno_error(error)),
        };
        if ready == 0 {
            return Ok(None);
        }
        let [shutdown_poll, reload_poll] = fds;
        if poll_failed(shutdown_poll.revents()) || poll_failed(reload_poll.revents()) {
            return Err(TailError::Inotify {
                source: io::Error::other("control pipe error or hangup"),
            });
        }
        if shutdown_poll.revents().contains(PollFlags::IN) {
            self.drain_shutdown()?;
            return Ok(Some(Wake::Shutdown));
        }
        if reload_poll.revents().contains(PollFlags::IN) {
            self.drain_reload()?;
            return Ok(Some(Wake::Reload));
        }
        Ok(None)
    }

    fn poll(
        &self,
        timeout: Option<&rustix::time::Timespec>,
    ) -> Result<(bool, bool, bool, bool), TailError> {
        let inotify_fd = self.inotify.as_fd();
        let shutdown_fd = self.shutdown_reader.as_fd();
        let reload_fd = self.reload_reader.as_fd();
        let mut fds = [
            PollFd::new(&inotify_fd, PollFlags::IN),
            PollFd::new(&shutdown_fd, PollFlags::IN),
            PollFd::new(&reload_fd, PollFlags::IN),
        ];
        let ready = match poll(&mut fds, timeout) {
            Ok(ready) => ready,
            Err(rustix::io::Errno::INTR) => return Ok((false, false, false, false)),
            Err(error) => return Err(errno_error(error)),
        };
        if ready == 0 {
            // the timeout elapsed: no fd is ready (the deferred-source
            // retry path in `wait` — None = block forever, never timed out)
            return Ok((false, false, false, true));
        }
        let [inotify_poll, shutdown_poll, reload_poll] = fds;
        if poll_failed(inotify_poll.revents()) {
            return Err(TailError::Inotify {
                source: io::Error::other("inotify poll error or hangup"),
            });
        }
        if poll_failed(shutdown_poll.revents()) || poll_failed(reload_poll.revents()) {
            return Err(TailError::Inotify {
                source: io::Error::other("control pipe error or hangup"),
            });
        }
        Ok((
            inotify_poll.revents().contains(PollFlags::IN),
            shutdown_poll.revents().contains(PollFlags::IN),
            reload_poll.revents().contains(PollFlags::IN),
            false,
        ))
    }

    /// True while at least one deferred source (no tailer) has NO inotify
    /// watch on any of its directories — such a source can never be woken
    /// by an event, so `wait` polls with a timeout and retries it.
    fn has_unwatched_sources(&self) -> bool {
        self.sources.iter().any(|source| {
            source.tailer.is_none()
                && source_directories(source)
                    .iter()
                    .all(|directory| !self.dir_watches.contains_key(directory))
        })
    }

    fn drain_shutdown(&self) -> Result<(), TailError> {
        drain_pipe(&self.shutdown_reader)
    }

    fn drain_reload(&self) -> Result<(), TailError> {
        drain_pipe(&self.reload_reader)
    }

    /// Replace the source list, preserving offsets for paths that remain.
    ///
    /// New paths are opened before any state changes. Unopenable sources
    /// (missing, unreadable) are deferred with a warning and retried by the
    /// polling path; only non-open errors abort the reload.
    pub fn reconfigure(&mut self, paths: &[PathBuf], line_cap: usize) -> Result<(), TailError> {
        let mut existing_paths: HashSet<PathBuf> = HashSet::new();
        let mut canonical_keys: HashMap<PathBuf, PathBuf> = HashMap::new();
        for source in &self.sources {
            if source.tailer.is_none() && source.draining.is_empty() {
                continue;
            }
            existing_paths.insert(source.path.clone());
            if let Ok(canonical) = std::fs::canonicalize(&source.path) {
                existing_paths.insert(canonical.clone());
                canonical_keys
                    .entry(canonical)
                    .or_insert_with(|| source.path.clone());
            }
        }
        let mut opened: HashMap<PathBuf, Option<Tailer>> = HashMap::new();
        for path in paths {
            let equivalent = existing_paths.contains(path)
                || std::fs::canonicalize(path)
                    .is_ok_and(|canonical| existing_paths.contains(&canonical));
            if equivalent {
                continue;
            }
            match Tailer::open(path, line_cap) {
                Ok(tailer) => {
                    opened.insert(path.clone(), Some(tailer));
                }
                Err(TailError::Open { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                    self.warnings.push(format!(
                        "source {} not found; watching nearest ancestor",
                        path.display()
                    ));
                    opened.insert(path.clone(), None);
                }
                Err(TailError::Open { source, .. }) => {
                    // Permission denied and friends: defer like NotFound. The
                    // source may become readable later (boot-time grant
                    // races, auditd recreating its log); the deferred
                    // reattach path retries whenever the file becomes
                    // statable or is written again. A single unreadable
                    // source must never kill the daemon — startup aborted on
                    // audit.log EACCES when auditd created it before the
                    // session (FeralOS run 2026-12-20T16-42-08Z).
                    self.warnings.push(format!(
                        "source {} unreadable ({}); deferring until it opens",
                        path.display(),
                        source
                    ));
                    opened.insert(path.clone(), None);
                }
                Err(error) => return Err(error),
            }
        }

        let old = std::mem::take(&mut self.sources);
        let mut existing: HashMap<PathBuf, SourceState> = old
            .into_iter()
            .map(|source| (source.path.clone(), source))
            .collect();

        let mut sources = Vec::with_capacity(paths.len());
        for path in paths {
            let key = if existing.contains_key(path) {
                Some(path.clone())
            } else {
                std::fs::canonicalize(path)
                    .ok()
                    .and_then(|canonical| canonical_keys.get(&canonical).cloned())
            };
            if let Some(mut source) = key.and_then(|key| existing.remove(&key)) {
                source.path.clone_from(path);
                source.resolved = std::fs::canonicalize(path).ok();
                if source.tailer.is_none() && source.draining.is_empty() {
                    source.tailer = opened.remove(path).flatten();
                }
                if let Some(tailer) = source.tailer.as_mut() {
                    tailer.set_line_cap(line_cap);
                }
                for tailer in &mut source.draining {
                    tailer.set_line_cap(line_cap);
                }
                sources.push(source);
            } else {
                let tailer = opened.remove(path).flatten();
                sources.push(SourceState {
                    path: path.clone(),
                    resolved: std::fs::canonicalize(path).ok(),
                    tailer,
                    draining: VecDeque::new(),
                });
            }
        }

        self.sources = sources;
        self.line_cap = line_cap;
        self.pending = (0..self.sources.len()).collect();

        self.prune_dir_watches();
        for index in 0..self.sources.len() {
            self.ensure_watch(index);
        }
        Ok(())
    }

    fn prune_dir_watches(&mut self) {
        let required: HashSet<PathBuf> = self.sources.iter().flat_map(source_directories).collect();
        let stale: Vec<PathBuf> = self
            .dir_watches
            .keys()
            .filter(|directory| !required.contains(*directory))
            .cloned()
            .collect();
        for directory in stale {
            if let Some(watch) = self.dir_watches.remove(&directory) {
                self.pending_ignores.insert(watch.clone());
                let _ = self.inotify.watches().remove(watch);
            }
        }
    }

    /// Identities of the files currently open for tailing or draining.
    #[must_use]
    pub fn source_identities(&self) -> Vec<(PathBuf, u64, u64)> {
        let mut identities = Vec::new();
        for source in &self.sources {
            if let Some(tailer) = &source.tailer {
                identities.push((source.path.clone(), tailer.dev(), tailer.ino()));
            }
            for tailer in &source.draining {
                identities.push((source.path.clone(), tailer.dev(), tailer.ino()));
            }
        }
        identities
    }

    fn ensure_watch(&mut self, index: usize) {
        let Some(source) = self.sources.get(index) else {
            return;
        };
        let directories = source_directories(source);
        for directory in directories {
            if self.dir_watches.contains_key(&directory) {
                continue;
            }
            match self.inotify.watches().add(&directory, directory_mask()) {
                Ok(watch) => {
                    self.dir_watches.insert(directory, watch);
                }
                Err(source) => {
                    self.warnings
                        .push(format!("cannot watch {}: {source}", directory.display()));
                }
            }
        }
    }

    fn set_state(&mut self, index: usize, tailer: Option<Tailer>, draining: VecDeque<Tailer>) {
        if let Some(source) = self.sources.get_mut(index) {
            source.tailer = tailer;
            source.draining = draining;
        }
    }

    fn refresh_resolved(&mut self, index: usize, path: &Path) {
        if let Some(source) = self.sources.get_mut(index) {
            source.resolved = std::fs::canonicalize(path).ok();
        }
        self.prune_dir_watches();
        self.ensure_watch(index);
    }

    fn reconcile_one(&mut self, index: usize, lines: &mut Vec<TailedLine>) {
        self.pending.remove(&index);
        let Some(source) = self.sources.get(index) else {
            return;
        };
        let path = source.path.clone();
        let mut tailer = self
            .sources
            .get_mut(index)
            .and_then(|source| source.tailer.take());
        let mut draining = self
            .sources
            .get_mut(index)
            .map(|source| std::mem::take(&mut source.draining))
            .unwrap_or_default();
        let mut warnings = Vec::new();
        let mut needs_watch = false;
        let mut resolved_changed = false;

        if let Some(mut old) = draining.pop_front() {
            match old.read_new_lines_budget(READ_BUDGET_BYTES) {
                Ok((found, more)) => {
                    lines.extend(found.into_iter().map(|line| TailedLine {
                        source: index,
                        line,
                    }));
                    if more {
                        draining.push_front(old);
                    }
                }
                Err(error) => warnings.push(format!("{error}")),
            }
        }

        if let Some(mut current) = tailer.take() {
            match std::fs::metadata(&path) {
                Ok(metadata) => {
                    if metadata.dev() != current.dev() || metadata.ino() != current.ino() {
                        warnings.push(format!(
                            "source {} replaced; draining old inode and reopening at end",
                            path.display()
                        ));
                        draining.push_back(current);
                        if draining.len() > MAX_RETIRED_INODES {
                            draining.pop_front();
                            warnings.push(format!(
                                "source {} has more than {MAX_RETIRED_INODES} retired inodes; dropped the oldest",
                                path.display()
                            ));
                        }
                        match Tailer::open(&path, self.line_cap) {
                            Ok(new_tailer) => {
                                tailer = Some(new_tailer);
                                resolved_changed = true;
                            }
                            Err(error) => {
                                warnings.push(format!("{error}"));
                                needs_watch = true;
                            }
                        }
                    } else {
                        let fingerprint_changed = match current.current_fingerprint() {
                            Ok(fingerprint) => fingerprint != current.fingerprint(),
                            Err(error) => {
                                warnings.push(format!("{error}"));
                                false
                            }
                        };
                        if metadata.len() < current.offset() || fingerprint_changed {
                            warnings.push(format!(
                                "source {} shrank; resetting offset",
                                path.display()
                            ));
                            if let Err(error) = current.reset_to_start() {
                                warnings.push(format!("{error}"));
                            }
                        }
                        match current.read_new_lines_budget(READ_BUDGET_BYTES) {
                            Ok((found, more)) => {
                                lines.extend(found.into_iter().map(|line| TailedLine {
                                    source: index,
                                    line,
                                }));
                                if more {
                                    self.pending.insert(index);
                                }
                                tailer = Some(current);
                            }
                            Err(error) => {
                                warnings.push(format!("{error}"));
                                tailer = Some(current);
                            }
                        }
                    }
                }
                Err(source) if source.kind() == io::ErrorKind::NotFound => {
                    warnings.push(format!(
                        "source {} disappeared; waiting for recreation",
                        path.display()
                    ));
                    tailer = Some(current);
                    needs_watch = true;
                }
                Err(source) => {
                    warnings.push(format!("cannot stat {}: {source}", path.display()));
                    tailer = Some(current);
                }
            }
        } else if path.is_file() {
            match Tailer::open(&path, self.line_cap) {
                Ok(new_tailer) => {
                    warnings.push(format!(
                        "source {} appeared; opening at end",
                        path.display()
                    ));
                    tailer = Some(new_tailer);
                    needs_watch = true;
                    resolved_changed = true;
                }
                Err(error) => warnings.push(format!("{error}")),
            }
        } else {
            needs_watch = true;
        }

        if !draining.is_empty() {
            self.pending.insert(index);
        }
        self.set_state(index, tailer, draining);
        if resolved_changed {
            self.refresh_resolved(index, &path);
        }
        self.warnings.extend(warnings);
        if needs_watch {
            self.ensure_watch(index);
        }
    }
}

fn open_tailer(
    path: &Path,
    line_cap: usize,
    warnings: &mut Vec<String>,
) -> Result<Option<Tailer>, TailError> {
    match Tailer::open(path, line_cap) {
        Ok(tailer) => Ok(Some(tailer)),
        Err(TailError::Open { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            warnings.push(format!(
                "source {} not found; watching nearest ancestor",
                path.display()
            ));
            Ok(None)
        }
        Err(TailError::Open { source, .. }) => {
            // Permission denied and friends: defer like NotFound. The source
            // may become readable later (boot-time grant races, auditd
            // recreating its log); the deferred reattach path retries
            // whenever the file becomes statable or is written again. A
            // single unreadable source must never kill the daemon —
            // startup aborted on audit.log EACCES when auditd created it
            // before the session (FeralOS run 2026-12-20T17-42-06Z: the
            // reconfigure() fix covers reloads, Watcher::new/add_source =
            // THIS path = the actual startup).
            warnings.push(format!(
                "source {} unreadable ({}); deferring until it opens",
                path.display(),
                source
            ));
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn drain_pipe(fd: &OwnedFd) -> Result<(), TailError> {
    let mut buffer = [0_u8; 16];
    loop {
        match rustix::io::read(fd, &mut buffer) {
            Ok(0) | Err(rustix::io::Errno::AGAIN) => return Ok(()),
            Ok(_) => {}
            Err(error) => return Err(errno_error(error)),
        }
    }
}

fn source_directories(source: &SourceState) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(directory) = nearest_existing_dir(&source.path) {
        let directory = canonical_directory(directory);
        if !directories.contains(&directory) {
            directories.push(directory);
        }
    }
    if let Some(resolved) = &source.resolved
        && let Some(directory) = nearest_existing_dir(resolved)
    {
        let directory = canonical_directory(directory);
        if !directories.contains(&directory) {
            directories.push(directory);
        }
    }
    directories
}

fn canonical_directory(directory: PathBuf) -> PathBuf {
    std::fs::canonicalize(&directory).unwrap_or(directory)
}

fn nearest_existing_dir(path: &Path) -> Option<PathBuf> {
    let mut current = path.parent();
    while let Some(directory) = current {
        if directory.is_dir() {
            return Some(directory.to_path_buf());
        }
        current = directory.parent();
    }
    None
}

fn poll_failed(flags: PollFlags) -> bool {
    flags.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
}

fn directory_mask() -> WatchMask {
    WatchMask::MODIFY
        | WatchMask::CLOSE_WRITE
        | WatchMask::CREATE
        | WatchMask::DELETE
        | WatchMask::MOVED_TO
        | WatchMask::MOVED_FROM
        | WatchMask::DELETE_SELF
        | WatchMask::MOVE_SELF
}

fn inotify_error(source: io::Error) -> TailError {
    TailError::Inotify { source }
}

fn errno_error(error: rustix::io::Errno) -> TailError {
    TailError::Inotify {
        source: io::Error::from_raw_os_error(error.raw_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_watcher_dir(tag: &str) -> PathBuf {
        // The clippy.toml policy: runtime temp files go under artifacts/,
        // never the host temp dir.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("artifacts")
            .join("tests")
            .join("watch")
            .join(format!(
                "{}-{}-{}",
                tag,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
        std::fs::create_dir_all(&dir).expect("create the temp dir");
        dir
    }

    /// A deferred source with NO inotify watch must not kill the daemon
    /// and must attach by itself once it appears — the poll-timeout retry
    /// (`FeralOS` run 2026-12-21T01-09-52Z: auditd dead, /var/log/audit
    /// never created, the hardened /var/log unreadable by the user).
    #[test]
    fn unwatched_deferred_source_attaches_on_the_retry() {
        let dir = temp_watcher_dir("unwatched");
        let path = dir.join("late.log");
        let mut watcher = Watcher::new(std::slice::from_ref(&path), 1024).expect("watcher");
        // simulate "no watchable ancestor" (the EACCES case a user session
        // hits on a hardened 0750 /var/log — not reproducible as root):
        // drop every watch
        for watch in watcher.dir_watches.values() {
            let _ = watcher.inotify.watches().remove(watch.clone());
        }
        watcher.dir_watches.clear();
        assert!(watcher.has_unwatched_sources(), "precondition: no watch");
        watcher.deferred_retry.tv_sec = 0;
        watcher.deferred_retry.tv_nsec = 20_000_000; // 20 ms

        // the producer creates the log while NOBODY watches its directory
        std::fs::write(&path, b"first line\n").expect("create the log");

        // shut the watcher down after the retry had time to run: without
        // the retry path `wait` blocks until this trigger and the source
        // stays deferred; with it, the timeout attaches the source first
        let shutdown = watcher.shutdown_handle();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            shutdown.trigger();
        });
        // dropping the watches queues IN_IGNORED events, so the first
        // wake(s) may be Lines/Idle — keep waiting until the shutdown
        let mut wakes = 0;
        loop {
            wakes += 1;
            assert!(wakes < 50, "wait never reached the shutdown trigger");
            if matches!(watcher.wait().expect("wait"), Wake::Shutdown) {
                break;
            }
        }
        trigger.join().expect("trigger thread");
        assert!(
            watcher.sources[0].tailer.is_some(),
            "the retry must have attached the late source without any event"
        );
        assert!(
            !watcher.dir_watches.is_empty(),
            "the retry must have re-armed the watch"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
