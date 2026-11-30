//! Directory watches and the file-event loop.
//!
//! Sources are watched through their nearest existing ancestor directory. This
//! covers missing files, copytruncate, inode replacement, and delete/recreate
//! without a separate file watch.

use std::collections::{HashMap, HashSet};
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
#[derive(Debug)]
struct SourceState {
    path: PathBuf,
    tailer: Option<Tailer>,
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
                let has_watch = nearest_existing_dir(&path)
                    .is_some_and(|directory| watcher.dir_watches.contains_key(&directory));
                if !has_watch {
                    return Err(TailError::CannotWatch { path });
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
            if !self.pending.is_empty() {
                let pending = std::mem::take(&mut self.pending);
                let mut lines = Vec::new();
                for index in pending {
                    self.reconcile_one(index, &mut lines);
                }
                if !lines.is_empty() {
                    return Ok(Wake::Lines(lines));
                }
                if !self.pending.is_empty() {
                    continue;
                }
            }

            let (inotify_ready, shutdown_ready, reload_ready) = self.poll()?;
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
                    if source.path.starts_with(&changed) {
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
                return Ok(Wake::Idle);
            }
            return Ok(Wake::Lines(lines));
        }
    }

    fn add_source(&mut self, path: &Path) -> Result<(), TailError> {
        let tailer = open_tailer(path, self.line_cap, &mut self.warnings, true)?;
        self.sources.push(SourceState {
            path: path.to_path_buf(),
            tailer,
        });
        Ok(())
    }

    fn poll(&self) -> Result<(bool, bool, bool), TailError> {
        let inotify_fd = self.inotify.as_fd();
        let shutdown_fd = self.shutdown_reader.as_fd();
        let reload_fd = self.reload_reader.as_fd();
        let mut fds = [
            PollFd::new(&inotify_fd, PollFlags::IN),
            PollFd::new(&shutdown_fd, PollFlags::IN),
            PollFd::new(&reload_fd, PollFlags::IN),
        ];
        let ready = match poll(&mut fds, None) {
            Ok(ready) => ready,
            Err(rustix::io::Errno::INTR) => return Ok((false, false, false)),
            Err(error) => return Err(errno_error(error)),
        };
        if ready == 0 {
            return Ok((false, false, false));
        }
        let [inotify_poll, shutdown_poll, reload_poll] = fds;
        Ok((
            inotify_poll.revents().contains(PollFlags::IN),
            shutdown_poll.revents().contains(PollFlags::IN),
            reload_poll.revents().contains(PollFlags::IN),
        ))
    }

    fn drain_shutdown(&self) -> Result<(), TailError> {
        drain_pipe(&self.shutdown_reader)
    }

    fn drain_reload(&self) -> Result<(), TailError> {
        drain_pipe(&self.reload_reader)
    }

    /// Replace the source list, preserving offsets for paths that remain.
    pub fn reconfigure(&mut self, paths: &[PathBuf], line_cap: usize) {
        let old = std::mem::take(&mut self.sources);
        let mut existing: HashMap<PathBuf, SourceState> = old
            .into_iter()
            .map(|source| (source.path.clone(), source))
            .collect();

        let mut sources = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(mut source) = existing.remove(path) {
                if let Some(tailer) = source.tailer.as_mut() {
                    tailer.set_line_cap(line_cap);
                }
                sources.push(source);
            } else {
                let tailer = open_tailer(path, line_cap, &mut self.warnings, false).unwrap_or(None);
                sources.push(SourceState {
                    path: path.clone(),
                    tailer,
                });
            }
        }

        self.sources = sources;
        self.line_cap = line_cap;
        self.pending.clear();

        let required: HashSet<PathBuf> = self
            .sources
            .iter()
            .filter_map(|source| nearest_existing_dir(&source.path))
            .collect();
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
        for index in 0..self.sources.len() {
            self.ensure_watch(index);
        }
    }

    fn ensure_watch(&mut self, index: usize) {
        let Some(source) = self.sources.get(index) else {
            return;
        };
        let path = source.path.clone();
        let Some(directory) = nearest_existing_dir(&path) else {
            self.warnings
                .push(format!("no existing ancestor for {}", path.display()));
            return;
        };
        if self.dir_watches.contains_key(&directory) {
            return;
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

    fn set_tailer(&mut self, index: usize, tailer: Tailer) {
        if let Some(source) = self.sources.get_mut(index) {
            source.tailer = Some(tailer);
        }
    }

    fn reconcile_one(&mut self, index: usize, lines: &mut Vec<TailedLine>) {
        self.pending.remove(&index);
        let Some(source) = self.sources.get(index) else {
            return;
        };
        let path = source.path.clone();
        let tailer = self
            .sources
            .get_mut(index)
            .and_then(|source| source.tailer.take());
        let mut warnings = Vec::new();
        let mut needs_watch = false;

        if let Some(mut tailer) = tailer {
            match std::fs::metadata(&path) {
                Ok(metadata) => {
                    if metadata.dev() != tailer.dev() || metadata.ino() != tailer.ino() {
                        warnings.push(format!(
                            "source {} replaced; draining old inode and reopening at end",
                            path.display()
                        ));
                        match tailer.read_new_lines() {
                            Ok(found) => {
                                lines.extend(found.into_iter().map(|line| TailedLine {
                                    source: index,
                                    line,
                                }));
                            }
                            Err(error) => warnings.push(format!("{error}")),
                        }
                        match Tailer::open(&path, self.line_cap) {
                            Ok(new_tailer) => self.set_tailer(index, new_tailer),
                            Err(error) => warnings.push(format!("{error}")),
                        }
                    } else {
                        let fingerprint_changed = match tailer.current_fingerprint() {
                            Ok(fingerprint) => fingerprint != tailer.fingerprint(),
                            Err(error) => {
                                warnings.push(format!("{error}"));
                                false
                            }
                        };
                        if metadata.len() < tailer.offset() || fingerprint_changed {
                            warnings.push(format!(
                                "source {} shrank; resetting offset",
                                path.display()
                            ));
                            if let Err(error) = tailer.reset_to_start() {
                                warnings.push(format!("{error}"));
                            }
                        }
                        match tailer.read_new_lines_budget(READ_BUDGET_BYTES) {
                            Ok((found, more)) => {
                                lines.extend(found.into_iter().map(|line| TailedLine {
                                    source: index,
                                    line,
                                }));
                                if more {
                                    self.pending.insert(index);
                                }
                                self.set_tailer(index, tailer);
                            }
                            Err(error) => {
                                warnings.push(format!("{error}"));
                                self.set_tailer(index, tailer);
                            }
                        }
                    }
                }
                Err(source) if source.kind() == io::ErrorKind::NotFound => {
                    warnings.push(format!(
                        "source {} disappeared; waiting for recreation",
                        path.display()
                    ));
                    needs_watch = true;
                }
                Err(source) => {
                    warnings.push(format!("cannot stat {}: {source}", path.display()));
                    self.set_tailer(index, tailer);
                }
            }
        } else if path.is_file() {
            match Tailer::open(&path, self.line_cap) {
                Ok(tailer) => {
                    warnings.push(format!(
                        "source {} appeared; opening at end",
                        path.display()
                    ));
                    self.set_tailer(index, tailer);
                    needs_watch = true;
                }
                Err(error) => warnings.push(format!("{error}")),
            }
        } else {
            needs_watch = true;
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
    fatal: bool,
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
        Err(error) if fatal => Err(error),
        Err(error) => {
            warnings.push(format!("{error}"));
            Ok(None)
        }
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
