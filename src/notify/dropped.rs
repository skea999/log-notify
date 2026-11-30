//! Dropped-event log.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;

use super::types::DroppedEvent;
use super::util::one_line;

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
