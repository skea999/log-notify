//! Configuration loading and validation.
//!
//! TOML sources, queue capacities, and the dropped-event log are validated at
//! startup. Errors carry the config file, line, and reason.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use toml::Spanned;

use crate::pattern::{CompiledPattern, PatternError};

/// Default maximum bytes considered per log line.
pub const DEFAULT_LINE_CAP_BYTES: usize = 8192;
/// Maximum bytes considered per log line.
pub const MAX_LINE_CAP_BYTES: usize = 1_048_576;
/// Default dropped-event log path.
pub const DEFAULT_DROPPED_LOG: &str = "/var/log/log-notify.log";
pub(crate) const DEFAULT_QUEUE_DIR: &str = "log-notify";
const DEFAULT_DROPPED_FILE: &str = "dropped.log";

/// Resolve the default dropped-event log like the queue path resolver.
///
/// `$XDG_STATE_HOME/log-notify/dropped.log`, then
/// `$HOME/.local/state/log-notify/dropped.log`; the compiled-in absolute
/// default stays as the last resort (system deployments).
pub fn resolve_default_dropped_log() -> PathBuf {
    if let Some(state) = std::env::var_os("XDG_STATE_HOME")
        && !state.is_empty()
    {
        let state = PathBuf::from(state);
        if state.is_absolute() {
            return state.join(DEFAULT_QUEUE_DIR).join(DEFAULT_DROPPED_FILE);
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".local/state")
            .join(DEFAULT_QUEUE_DIR)
            .join(DEFAULT_DROPPED_FILE);
    }
    PathBuf::from(DEFAULT_DROPPED_LOG)
}
/// Default pending notification capacity per source.
pub const DEFAULT_QUEUE_CAPACITY: usize = 10;
/// Maximum pending notification capacity per source.
pub const MAX_QUEUE_CAPACITY: usize = 100;
/// Default dropped-event log rotation threshold in bytes (1 MiB); 0 disables rotation.
pub const DEFAULT_DROPPED_LOG_MAX_BYTES: usize = 1_048_576;
/// Maximum allowed dropped-event log rotation threshold in bytes (64 MiB).
pub const MAX_DROPPED_LOG_MAX_BYTES: usize = 67_108_864;
/// Default number of rotated dropped-event log backups to keep.
pub const DEFAULT_DROPPED_LOG_BACKUPS: usize = 3;
/// Maximum allowed number of rotated dropped-event log backups.
pub const MAX_DROPPED_LOG_BACKUPS: usize = 10;
/// System-wide config path.
pub const SYSTEM_CONFIG_PATH: &str = "/etc/log-notify/log-notify.toml";

/// Fully validated runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Global settings.
    pub general: General,
    /// Configured log sources, in file order.
    pub sources: Vec<Source>,
}

/// Global settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct General {
    /// Maximum bytes considered per line.
    pub line_cap_bytes: usize,
    /// File for undeliverable and overflow events.
    pub dropped_log: PathBuf,
    /// Rotate the dropped-event log before a write would exceed this size;
    /// 0 disables rotation.
    pub dropped_log_max_bytes: usize,
    /// Rotated dropped-event log backups to keep (`.1` newest .. `.N` oldest);
    /// 0 truncates in place without backups.
    pub dropped_log_backups: usize,
}

/// One configured log source.
#[derive(Debug, Clone)]
pub struct Source {
    /// Log file path.
    pub path: PathBuf,
    /// Compiled regex and templates.
    pub compiled: CompiledPattern,
    /// Notification urgency.
    pub urgency: Urgency,
    /// Per-source suppression window after enqueue.
    pub cooldown_secs: u64,
    /// Maximum pending notifications for this source.
    pub queue_capacity: usize,
    /// Whether the source is tailed.
    pub enabled: bool,
}

/// Notification urgency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Urgency {
    /// Low importance.
    Low,
    /// Normal importance.
    #[default]
    Normal,
    /// Critical importance; never expires.
    Critical,
}

impl Urgency {
    /// Freedesktop urgency hint byte.
    #[must_use]
    pub const fn hint(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::Normal => 1,
            Self::Critical => 2,
        }
    }

    /// Freedesktop expiry: critical never expires, low/normal use daemon policy.
    #[must_use]
    pub const fn expire_timeout(self) -> i32 {
        match self {
            Self::Critical => 0,
            Self::Low | Self::Normal => -1,
        }
    }
}

/// Configuration load or validation failure.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The config file could not be read.
    #[error("cannot read config file {path}: {source}")]
    Read {
        /// Config path.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The TOML syntax or schema is invalid.
    #[error("invalid TOML in {path}: {source}")]
    Parse {
        /// Config path.
        path: PathBuf,
        /// TOML parser error with line and column.
        #[source]
        source: toml::de::Error,
    },
    /// A semantic value is invalid.
    #[error("{path}:{line}:{column}: {message}")]
    Validation {
        /// Config path.
        path: PathBuf,
        /// 1-based line.
        line: usize,
        /// 1-based column.
        column: usize,
        /// Human-readable reason.
        message: String,
    },
    /// No default config file exists.
    #[error("no config file found; tried: {tried}")]
    NotFound {
        /// Comma-separated attempted paths.
        tried: String,
    },
}

impl Config {
    /// Parse and validate config text.
    pub fn parse(path: &Path, text: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_raw(path, text, raw)
    }

    fn from_raw(path: &Path, text: &str, raw: RawConfig) -> Result<Self, ConfigError> {
        let general = raw.general.unwrap_or_default();

        let line_cap_bytes = match general.line_cap_bytes {
            Some(spanned) => {
                let span = spanned.span();
                let value = spanned.into_inner();
                if value == 0 || value > MAX_LINE_CAP_BYTES {
                    return Err(validation(
                        path,
                        text,
                        span,
                        format!(
                            "general.line_cap_bytes must be between 1 and {MAX_LINE_CAP_BYTES}"
                        ),
                    ));
                }
                value
            }
            None => DEFAULT_LINE_CAP_BYTES,
        };

        let mut dropped_log_span = 0..0;
        let dropped_log = match general.dropped_log {
            Some(spanned) => {
                let span = spanned.span();
                dropped_log_span = span.clone();
                let value = spanned.into_inner();
                if value.trim().is_empty() {
                    return Err(validation(
                        path,
                        text,
                        span,
                        "general.dropped_log must not be empty".to_owned(),
                    ));
                }
                PathBuf::from(value)
            }
            None => resolve_default_dropped_log(),
        };

        let dropped_log_max_bytes = match general.dropped_log_max_bytes {
            Some(spanned) => {
                let span = spanned.span();
                let value = spanned.into_inner();
                if value > MAX_DROPPED_LOG_MAX_BYTES {
                    return Err(validation(
                        path,
                        text,
                        span,
                        format!(
                            "general.dropped_log_max_bytes must be 0 (disabled) or between 1 and {MAX_DROPPED_LOG_MAX_BYTES}"
                        ),
                    ));
                }
                value
            }
            None => DEFAULT_DROPPED_LOG_MAX_BYTES,
        };

        let dropped_log_backups = match general.dropped_log_backups {
            Some(spanned) => {
                let span = spanned.span();
                let value = spanned.into_inner();
                if value > MAX_DROPPED_LOG_BACKUPS {
                    return Err(validation(
                        path,
                        text,
                        span,
                        format!(
                            "general.dropped_log_backups must be between 0 and {MAX_DROPPED_LOG_BACKUPS}"
                        ),
                    ));
                }
                value
            }
            None => DEFAULT_DROPPED_LOG_BACKUPS,
        };

        if raw.sources.is_empty() {
            return Err(validation(
                path,
                text,
                0..0,
                "at least one [[source]] is required".to_owned(),
            ));
        }

        let mut sources = Vec::with_capacity(raw.sources.len());
        let mut seen_paths = HashSet::new();
        for (index, raw_source) in raw.sources.into_iter().enumerate() {
            let number = index + 1;
            let path_span = raw_source.path.span();
            let source_path = required_text(path, text, number, "path", raw_source.path, true)?;
            let source_path_buf = PathBuf::from(&source_path);
            if !source_path_buf.is_absolute() {
                return Err(validation(
                    path,
                    text,
                    path_span,
                    format!("source {number}: path must be absolute"),
                ));
            }
            if !seen_paths.insert(normalized_path(&source_path_buf)) {
                return Err(validation(
                    path,
                    text,
                    path_span,
                    format!(
                        "source {number}: duplicate path {}",
                        source_path_buf.display()
                    ),
                ));
            }
            let pattern_span = raw_source.pattern.span();
            let pattern_text =
                required_text(path, text, number, "pattern", raw_source.pattern, false)?;
            let summary_span = raw_source.summary.span();
            let summary_text =
                required_text(path, text, number, "summary", raw_source.summary, true)?;
            let body_span = raw_source.body.as_ref().map(Spanned::span);
            let body_text = raw_source
                .body
                .map_or_else(String::new, Spanned::into_inner);
            let compiled = match CompiledPattern::compile(&pattern_text, &summary_text, &body_text)
            {
                Ok(compiled) => compiled,
                Err(PatternError::Regex(source)) => {
                    return Err(validation(
                        path,
                        text,
                        pattern_span,
                        format!("pattern: {source}"),
                    ));
                }
                Err(PatternError::ReservedCapture { name }) => {
                    return Err(validation(
                        path,
                        text,
                        pattern_span,
                        format!("pattern: `{name}` is a reserved capture name"),
                    ));
                }
                Err(PatternError::Template { field, message }) => {
                    let span = if field == "summary" {
                        summary_span
                    } else {
                        body_span.unwrap_or(0..0)
                    };
                    return Err(validation(path, text, span, format!("{field}: {message}")));
                }
            };
            let urgency = raw_source
                .urgency
                .map_or(Urgency::Normal, Spanned::into_inner);
            let cooldown_secs = raw_source.cooldown_secs.map_or(0, Spanned::into_inner);
            let queue_capacity = match raw_source.queue_capacity {
                Some(spanned) => {
                    let span = spanned.span();
                    let value = spanned.into_inner();
                    if !(1..=MAX_QUEUE_CAPACITY).contains(&value) {
                        return Err(validation(
                            path,
                            text,
                            span,
                            format!(
                                "source {number}: queue_capacity must be 1..={MAX_QUEUE_CAPACITY}"
                            ),
                        ));
                    }
                    value
                }
                None => DEFAULT_QUEUE_CAPACITY,
            };
            let enabled = raw_source.enabled.is_none_or(Spanned::into_inner);

            sources.push(Source {
                path: source_path_buf,
                compiled,
                urgency,
                cooldown_secs,
                queue_capacity,
                enabled,
            });
        }

        if !dropped_log.is_absolute() {
            return Err(validation(
                path,
                text,
                dropped_log_span,
                "general.dropped_log must be an absolute path".to_owned(),
            ));
        }

        if let Some(source) = sources
            .iter()
            .find(|source| normalized_path(&source.path) == normalized_path(&dropped_log))
        {
            return Err(validation(
                path,
                text,
                dropped_log_span,
                format!(
                    "general.dropped_log must not equal source path {}",
                    source.path.display()
                ),
            ));
        }

        Ok(Self {
            general: General {
                line_cap_bytes,
                dropped_log,
                dropped_log_max_bytes,
                dropped_log_backups,
            },
            sources,
        })
    }
}

/// Load and validate a config file.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    Config::parse(path, &text)
}

/// Resolve the user configuration home: absolute `$XDG_CONFIG_HOME`, else
/// `$HOME/.config`; `None` when neither is usable.
fn user_config_home_from(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(config_home) = xdg_config_home
        && !config_home.is_empty()
    {
        let config_home = PathBuf::from(config_home);
        if config_home.is_absolute() {
            return Some(config_home);
        }
    }
    if let Some(home) = home
        && !home.is_empty()
    {
        return Some(PathBuf::from(home).join(".config"));
    }
    None
}

fn user_config_home() -> Option<PathBuf> {
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    user_config_home_from(xdg_config_home.as_deref(), home.as_deref())
}

/// Default config lookup paths, highest precedence first: the user override
/// under `$XDG_CONFIG_HOME/log-notify/log-notify.toml` (or
/// `$HOME/.config/log-notify/log-notify.toml`), then the system default
/// `/etc/log-notify/log-notify.toml`.
fn default_paths_for(user_config_home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(config_home) = user_config_home {
        paths.push(config_home.join("log-notify/log-notify.toml"));
    }
    paths.push(PathBuf::from(SYSTEM_CONFIG_PATH));
    paths
}

/// Paths tried when `--config` is not given: user override first, then the
/// system default.
#[must_use]
pub fn default_paths() -> Vec<PathBuf> {
    let user_config_home = user_config_home();
    default_paths_for(user_config_home.as_deref())
}

/// Resolve the first existing default config path.
pub fn resolve_default_path() -> Result<PathBuf, ConfigError> {
    let tried = default_paths();
    if let Some(path) = tried.iter().find(|path| path.is_file()) {
        return Ok(path.clone());
    }
    let tried = tried
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(ConfigError::NotFound { tried })
}

/// Load a config chosen by the caller, or resolve the defaults.
///
/// An explicit path is used as-is; if it is missing, the error names that path.
pub fn load_from(explicit: Option<&Path>) -> Result<Config, ConfigError> {
    explicit.map_or_else(load_default, load)
}

/// Resolve and load the default config.
pub fn load_default() -> Result<Config, ConfigError> {
    let path = resolve_default_path()?;
    load(&path)
}

fn required_text(
    path: &Path,
    text: &str,
    source_number: usize,
    field: &str,
    spanned: Spanned<String>,
    trim: bool,
) -> Result<String, ConfigError> {
    let span = spanned.span();
    let value = spanned.into_inner();
    let empty = if trim {
        value.trim().is_empty()
    } else {
        value.is_empty()
    };
    if empty {
        return Err(validation(
            path,
            text,
            span,
            format!("source {source_number}: {field} must not be empty"),
        ));
    }
    Ok(value)
}

fn normalized_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !normalized.has_root() {
                    normalized.push("..");
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

fn validation(path: &Path, text: &str, span: Range<usize>, message: String) -> ConfigError {
    let (line, column) = line_col(text, span);
    ConfigError::Validation {
        path: path.to_path_buf(),
        line,
        column,
        message,
    }
}

fn line_col(text: &str, span: Range<usize>) -> (usize, usize) {
    let offset = span.start.min(text.len());
    let before = text.get(..offset).unwrap_or(text);
    let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(1, |line| line.chars().count() + 1);
    (line, column)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    general: Option<RawGeneral>,
    #[serde(default, rename = "source")]
    sources: Vec<RawSource>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGeneral {
    #[serde(default)]
    line_cap_bytes: Option<Spanned<usize>>,
    #[serde(default)]
    dropped_log: Option<Spanned<String>>,
    #[serde(default)]
    dropped_log_max_bytes: Option<Spanned<usize>>,
    #[serde(default)]
    dropped_log_backups: Option<Spanned<usize>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSource {
    path: Spanned<String>,
    pattern: Spanned<String>,
    summary: Spanned<String>,
    body: Option<Spanned<String>>,
    urgency: Option<Spanned<Urgency>>,
    cooldown_secs: Option<Spanned<u64>>,
    queue_capacity: Option<Spanned<usize>>,
    enabled: Option<Spanned<bool>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_paths_for_prefers_user_override_then_system() {
        let paths = default_paths_for(Some(Path::new("/home/user/.config")));
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/user/.config/log-notify/log-notify.toml"),
                PathBuf::from(SYSTEM_CONFIG_PATH),
            ]
        );
    }

    #[test]
    fn default_paths_for_without_user_home_uses_system_only() {
        assert_eq!(
            default_paths_for(None),
            vec![PathBuf::from(SYSTEM_CONFIG_PATH)]
        );
    }

    #[test]
    fn user_config_home_uses_absolute_xdg_config_home() {
        let home =
            user_config_home_from(Some(OsStr::new("/x/cfg")), Some(OsStr::new("/home/user")));
        assert_eq!(home, Some(PathBuf::from("/x/cfg")));
    }

    #[test]
    fn user_config_home_falls_back_to_home_config() {
        assert_eq!(
            user_config_home_from(None, Some(OsStr::new("/home/user"))),
            Some(PathBuf::from("/home/user/.config"))
        );
        assert_eq!(
            user_config_home_from(Some(OsStr::new("relative")), Some(OsStr::new("/home/user"))),
            Some(PathBuf::from("/home/user/.config"))
        );
        assert_eq!(
            user_config_home_from(Some(OsStr::new("")), Some(OsStr::new("/home/user"))),
            Some(PathBuf::from("/home/user/.config"))
        );
    }

    #[test]
    fn user_config_home_none_without_usable_env() {
        assert_eq!(user_config_home_from(None, None), None);
        assert_eq!(
            user_config_home_from(Some(OsStr::new("rel")), Some(OsStr::new(""))),
            None
        );
    }
}
