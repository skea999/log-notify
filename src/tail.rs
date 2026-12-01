//! inotify tailer core.
//!
//! Tracks offsets, partial lines, the line cap, and file identity. Every source
//! starts at end of file. File events and rotation attach in later tasks.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use thiserror::Error;

const READ_BUFFER_BYTES: usize = 8192;
/// Maximum bytes read from one source per `wait` cycle.
pub const READ_BUDGET_BYTES: usize = 1_048_576;
/// Maximum lines returned from one source per `wait` cycle.
const MAX_LINES_PER_CYCLE: usize = 4096;

/// One complete log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Line text, with invalid UTF-8 replaced lossily.
    pub text: String,
    /// True when the line exceeded the cap and its tail was discarded.
    pub truncated: bool,
}

/// Tail open or read failure.
#[derive(Debug, Error)]
pub enum TailError {
    /// The source could not be opened.
    #[error("cannot open {path}: {source}")]
    Open {
        /// Source path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The source could not be read.
    #[error("cannot read {path}: {source}")]
    Read {
        /// Source path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The configured line cap is invalid.
    #[error("line cap must be greater than 0")]
    InvalidLineCap,
    /// The configured source is not a regular file.
    #[error("source {path} is not a regular file")]
    NotRegularFile {
        /// Source path.
        path: PathBuf,
    },
    /// The inotify instance failed.
    #[error("inotify error: {source}")]
    Inotify {
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// A configured source could not be opened or watched.
    #[error("cannot watch any ancestor of {path}")]
    CannotWatch {
        /// Source path.
        path: PathBuf,
    },
}

/// Per-source tail state.
#[derive(Debug)]
pub struct Tailer {
    path: PathBuf,
    file: File,
    dev: u64,
    ino: u64,
    offset: u64,
    line_cap: usize,
    fingerprint: u64,
    fingerprint_len: usize,
    partial: Vec<u8>,
    discarding: bool,
}

impl Tailer {
    /// Open a source at end of file.
    pub fn open(path: &Path, line_cap: usize) -> Result<Self, TailError> {
        if line_cap == 0 {
            return Err(TailError::InvalidLineCap);
        }

        let path_buf = path.to_path_buf();
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
            .open(path)
            .map_err(|source| TailError::Open {
                path: path_buf.clone(),
                source,
            })?;
        let metadata = file.metadata().map_err(|source| TailError::Open {
            path: path_buf.clone(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(TailError::NotRegularFile { path: path_buf });
        }
        let offset = file
            .seek(SeekFrom::End(0))
            .map_err(|source| TailError::Open {
                path: path_buf.clone(),
                source,
            })?;
        let fingerprint_len = usize::try_from(offset.min(256)).unwrap_or(256);
        let fingerprint =
            file_fingerprint(&file, fingerprint_len).map_err(|source| TailError::Open {
                path: path_buf.clone(),
                source,
            })?;

        Ok(Self {
            path: path_buf,
            file,
            dev: metadata.dev(),
            ino: metadata.ino(),
            offset,
            line_cap,
            fingerprint,
            fingerprint_len,
            partial: Vec::new(),
            discarding: false,
        })
    }

    /// Current byte offset (next unread byte).
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Device id of the open file.
    #[must_use]
    pub fn dev(&self) -> u64 {
        self.dev
    }

    /// Inode of the open file.
    #[must_use]
    pub fn ino(&self) -> u64 {
        self.ino
    }

    /// Hash of the first bytes of the open file, for copytruncate detection.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Recompute the fingerprint from the current file content.
    pub fn current_fingerprint(&self) -> Result<u64, TailError> {
        file_fingerprint(&self.file, self.fingerprint_len).map_err(|source| TailError::Read {
            path: self.path.clone(),
            source,
        })
    }

    /// Read all bytes currently available and return complete lines.
    ///
    /// A trailing partial line is buffered until its newline arrives. Lines
    /// longer than the cap keep the capped prefix and discard the rest until
    /// the newline; the resulting line is marked truncated.
    pub fn read_new_lines(&mut self) -> Result<Vec<Line>, TailError> {
        self.read_new_lines_budget(usize::MAX)
            .map(|(lines, _more)| lines)
    }

    /// Read up to `budget` bytes. The boolean is true when more bytes remain.
    pub fn read_new_lines_budget(&mut self, budget: usize) -> Result<(Vec<Line>, bool), TailError> {
        let mut buffer = [0_u8; READ_BUFFER_BYTES];
        let mut lines = Vec::new();
        let mut total = 0;

        if budget == 0 {
            return Ok((lines, true));
        }

        loop {
            let read = loop {
                match self.file.read(&mut buffer) {
                    Ok(read) => break read,
                    Err(source) if source.kind() == io::ErrorKind::Interrupted => {}
                    Err(source) => {
                        return Err(TailError::Read {
                            path: self.path.clone(),
                            source,
                        });
                    }
                }
            };
            if read == 0 {
                return Ok((lines, false));
            }
            total += read;
            self.offset += read as u64;
            for &byte in buffer.iter().take(read) {
                self.feed(byte, &mut lines);
            }
            self.refresh_empty_fingerprint()?;
            if lines.len() >= MAX_LINES_PER_CYCLE || total >= budget {
                return Ok((lines, true));
            }
        }
    }

    fn refresh_empty_fingerprint(&mut self) -> Result<(), TailError> {
        if self.fingerprint_len != 0 || self.offset == 0 {
            return Ok(());
        }
        let fingerprint_len = usize::try_from(self.offset.min(256)).unwrap_or(256);
        let fingerprint =
            file_fingerprint(&self.file, fingerprint_len).map_err(|source| TailError::Read {
                path: self.path.clone(),
                source,
            })?;
        self.fingerprint_len = fingerprint_len;
        self.fingerprint = fingerprint;
        Ok(())
    }

    /// Reset to the start of the file after a shrink (copytruncate).
    pub fn reset_to_start(&mut self) -> Result<(), TailError> {
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|source| TailError::Read {
                path: self.path.clone(),
                source,
            })?;
        self.offset = 0;
        self.partial.clear();
        self.discarding = false;
        let size = self.file.metadata().map_err(|source| TailError::Read {
            path: self.path.clone(),
            source,
        })?;
        self.fingerprint_len = usize::try_from(size.len().min(256)).unwrap_or(256);
        self.fingerprint =
            file_fingerprint(&self.file, self.fingerprint_len).map_err(|source| {
                TailError::Read {
                    path: self.path.clone(),
                    source,
                }
            })?;
        Ok(())
    }

    /// Update the line cap without losing the current offset.
    pub fn set_line_cap(&mut self, line_cap: usize) {
        if line_cap == 0 {
            return;
        }
        self.line_cap = line_cap;
        if self.partial.len() > line_cap {
            self.partial.truncate(line_cap);
            self.discarding = true;
        }
    }

    fn feed(&mut self, byte: u8, lines: &mut Vec<Line>) {
        if byte == b'\n' {
            let partial = std::mem::take(&mut self.partial);
            lines.push(Line {
                text: String::from_utf8_lossy(&partial).into_owned(),
                truncated: self.discarding,
            });
            self.discarding = false;
            return;
        }

        if self.discarding {
            return;
        }

        if self.partial.len() < self.line_cap {
            self.partial.push(byte);
        } else {
            self.discarding = true;
        }
    }
}

fn file_fingerprint(file: &File, fingerprint_len: usize) -> io::Result<u64> {
    let mut buffer = [0_u8; 256];
    let read = file.read_at(&mut buffer, 0)?;
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in buffer.iter().take(fingerprint_len.min(read)) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(hash)
}
