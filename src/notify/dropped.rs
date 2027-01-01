//! Dropped-event log.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::config::{DEFAULT_DROPPED_LOG_BACKUPS, DEFAULT_DROPPED_LOG_MAX_BYTES};

use super::types::DroppedEvent;
use super::util::one_line;

/// Rotation policy for the dropped-event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DroppedLogPolicy {
    /// Rotate before an append would exceed this many bytes; 0 disables
    /// rotation.
    pub max_bytes: usize,
    /// Number of rotated backups to keep (`.1` newest .. `.N` oldest); 0
    /// truncates the log in place without keeping backups.
    pub backups: usize,
}

impl Default for DroppedLogPolicy {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_DROPPED_LOG_MAX_BYTES,
            backups: DEFAULT_DROPPED_LOG_BACKUPS,
        }
    }
}

impl DroppedLogPolicy {
    fn should_rotate(&self, current_size: u64, line_len: usize) -> bool {
        if self.max_bytes == 0 || current_size == 0 {
            return false;
        }
        let max = u64::try_from(self.max_bytes).unwrap_or(u64::MAX);
        let line_len = u64::try_from(line_len).unwrap_or(u64::MAX);
        current_size.saturating_add(line_len) > max
    }
}

/// Append-only log for dropped notifications.
#[derive(Debug)]
pub struct DroppedLog {
    writer: Mutex<DroppedWriter>,
    identity: Mutex<Option<(u64, u64)>>,
    path: Option<PathBuf>,
    policy: DroppedLogPolicy,
}

#[derive(Debug)]
enum DroppedWriter {
    File(BufWriter<File>),
    Stderr,
}

impl DroppedLog {
    /// Open the configured dropped-event log with the default rotation
    /// policy. On failure, warn once and use stderr; the daemon keeps running.
    #[must_use]
    pub fn open(path: &Path) -> Self {
        Self::open_with_policy(path, DroppedLogPolicy::default())
    }

    /// Open the configured dropped-event log with an explicit rotation policy.
    #[must_use]
    pub fn open_with_policy(path: &Path, policy: DroppedLogPolicy) -> Self {
        let existed = path.exists();
        // The state directories may not exist yet on a fresh user home —
        // create them so the very first run can open the file (the queue
        // does the same for its own path).
        if let Some(parent) = path.parent()
            && let Err(error) = fs::create_dir_all(parent)
        {
            eprintln!(
                "log-notify: cannot create dropped log directory {}: {error}; using stderr",
                parent.display()
            );
            return Self::stderr();
        }
        match open_file(path) {
            Ok(file) => {
                let metadata = match file.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        eprintln!(
                            "log-notify: cannot inspect dropped log {}: {error}; using stderr",
                            path.display()
                        );
                        return Self::stderr();
                    }
                };
                if !metadata.is_file() {
                    eprintln!(
                        "log-notify: dropped log {} is not a regular file; using stderr",
                        path.display()
                    );
                    return Self::stderr();
                }
                if !existed {
                    sync_parent(path);
                }
                Self {
                    writer: Mutex::new(DroppedWriter::File(BufWriter::new(file))),
                    identity: Mutex::new(Some((metadata.dev(), metadata.ino()))),
                    path: Some(path.to_path_buf()),
                    policy,
                }
            }
            Err(error) => {
                eprintln!(
                    "log-notify: cannot open dropped log {}: {error}; using stderr",
                    path.display()
                );
                Self::stderr()
            }
        }
    }

    /// Force mode 0600. On failure, stop writing sensitive lines to this file.
    #[must_use]
    pub fn secure(self) -> Self {
        let result = {
            let writer = self
                .writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*writer {
                DroppedWriter::File(file) => file
                    .get_ref()
                    .set_permissions(Permissions::from_mode(0o600)),
                DroppedWriter::Stderr => Ok(()),
            }
        };
        match result {
            Ok(()) => self,
            Err(error) => {
                eprintln!("log-notify: cannot set dropped log mode to 0600: {error}; using stderr");
                Self::stderr()
            }
        }
    }

    /// Device and inode of the open dropped log, when it is a real file.
    #[must_use]
    pub fn identity(&self) -> Option<(u64, u64)> {
        *self
            .identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Log dropped events to stderr.
    #[must_use]
    pub fn stderr() -> Self {
        Self {
            writer: Mutex::new(DroppedWriter::Stderr),
            identity: Mutex::new(None),
            path: None,
            policy: DroppedLogPolicy::default(),
        }
    }

    /// Write one dropped event and make it durable before returning.
    ///
    /// Returns `true` when the record is durably in the dropped-event log. When
    /// the log file cannot be written, the same line is written to stderr and
    /// `false` is returned so the caller keeps the event for a later attempt.
    /// In stderr mode the return value reports whether stderr accepted the line.
    pub fn log(&self, dropped: &DroppedEvent) -> bool {
        let line = format_dropped(dropped);
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(&*writer, DroppedWriter::File(_))
            && let Some(path) = self.path.as_deref()
        {
            let current_size = match self.refresh_if_rotated(path, &mut writer) {
                Ok(size) => size,
                Err(error) => {
                    drop(writer);
                    write_stderr(&format!(
                        "log-notify: cannot reopen rotated dropped log: {error}; event kept for retry\n"
                    ));
                    write_stderr(&line);
                    return false;
                }
            };
            if self.policy.should_rotate(current_size, line.len())
                && let Err(error) = self.rotate(path, &mut writer)
            {
                write_stderr(&format!(
                    "log-notify: cannot rotate dropped log: {error}; appending to the current file\n"
                ));
            }
        }
        match &mut *writer {
            DroppedWriter::File(file) => {
                let result = file
                    .write_all(line.as_bytes())
                    .and_then(|()| file.flush())
                    .and_then(|()| file.get_ref().sync_data());
                match result {
                    Ok(()) => true,
                    Err(error) => {
                        drop(writer);
                        write_stderr(&format!(
                            "log-notify: cannot write dropped event to log: {error}; event kept for retry\n"
                        ));
                        write_stderr(&line);
                        false
                    }
                }
            }
            DroppedWriter::Stderr => write_stderr(&line),
        }
    }

    /// Follow a renamed or recreated dropped log. `logrotate` without
    /// `copytruncate` leaves the old inode unlinked; new records must go to the
    /// new file or they can be deleted with the old one. Returns the current
    /// size of the log file.
    fn refresh_if_rotated(&self, path: &Path, writer: &mut DroppedWriter) -> io::Result<u64> {
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dropped log is not a regular file",
            ));
        }
        let current = (metadata.dev(), metadata.ino());
        if self.identity() == Some(current) {
            return Ok(metadata.len());
        }
        let file = open_file(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dropped log is not a regular file",
            ));
        }
        file.set_permissions(Permissions::from_mode(0o600))?;
        *writer = DroppedWriter::File(BufWriter::new(file));
        *self
            .identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((metadata.dev(), metadata.ino()));
        Ok(metadata.len())
    }

    /// Rotate the dropped-event log: shift backups (or truncate when no
    /// backups are configured) and reopen the fresh log. On failure the writer
    /// is left usable where possible and the caller keeps appending with a
    /// warning; a dropped event must not be lost because rotation failed.
    fn rotate(&self, path: &Path, writer: &mut DroppedWriter) -> io::Result<()> {
        let DroppedWriter::File(file) = writer else {
            return Ok(());
        };
        file.flush()?;
        if self.policy.backups == 0 {
            let file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(
                    (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW)
                        .bits()
                        .cast_signed(),
                )
                .open(path)?;
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.sync_all()?;
            return Ok(());
        }

        let oldest = backup_path(path, self.policy.backups);
        match fs::remove_file(&oldest) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        for index in (1..self.policy.backups).rev() {
            let from = backup_path(path, index);
            let to = backup_path(path, index + 1);
            match fs::rename(&from, &to) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        let first = backup_path(path, 1);
        fs::rename(path, &first)?;
        let file = match open_file(path) {
            Ok(file) => file,
            Err(error) => {
                let _ = fs::rename(&first, path);
                return Err(error);
            }
        };
        if let Err(error) = file.set_permissions(Permissions::from_mode(0o600)) {
            drop(file);
            let _ = fs::rename(&first, path);
            return Err(error);
        }
        let metadata = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                drop(file);
                let _ = fs::remove_file(path);
                let _ = fs::rename(&first, path);
                return Err(error);
            }
        };
        *writer = DroppedWriter::File(BufWriter::new(file));
        *self
            .identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((metadata.dev(), metadata.ino()));
        sync_parent(path);
        Ok(())
    }
}

fn backup_path(path: &Path, index: usize) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn open_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(
            (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW)
                .bits()
                .cast_signed(),
        )
        .open(path)
}

fn write_stderr(text: &str) -> bool {
    let stderr = io::stderr();
    let mut stderr = stderr.lock();
    stderr
        .write_all(text.as_bytes())
        .and_then(|()| stderr.flush())
        .is_ok()
}

/// Make a newly created log file's directory entry durable.
fn sync_parent(path: &Path) {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return;
    };
    if let Err(error) = File::open(parent).and_then(|directory| directory.sync_all()) {
        eprintln!(
            "log-notify: cannot sync dropped log directory {}: {error}",
            parent.display()
        );
    }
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
