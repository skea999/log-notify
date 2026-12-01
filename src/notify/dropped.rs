//! Dropped-event log.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;

use super::types::DroppedEvent;
use super::util::one_line;

/// Append-only log for dropped notifications.
#[derive(Debug)]
pub struct DroppedLog {
    writer: Mutex<DroppedWriter>,
    identity: Option<(u64, u64)>,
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
            .custom_flags(
                (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW)
                    .bits()
                    .cast_signed(),
            )
            .open(path)
        {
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
                Self {
                    writer: Mutex::new(DroppedWriter::File(BufWriter::new(file))),
                    identity: Some((metadata.dev(), metadata.ino())),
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
        self.identity
    }

    /// Log dropped events to stderr.
    #[must_use]
    pub fn stderr() -> Self {
        Self {
            writer: Mutex::new(DroppedWriter::Stderr),
            identity: None,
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
