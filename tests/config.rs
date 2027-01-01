//! Config parsing and validation tests.

use std::path::{Path, PathBuf};

use log_notify::config::{
    Config, ConfigError, DEFAULT_DROPPED_LOG_BACKUPS, DEFAULT_DROPPED_LOG_MAX_BYTES,
    DEFAULT_LINE_CAP_BYTES, DEFAULT_QUEUE_CAPACITY, MAX_DROPPED_LOG_BACKUPS,
    MAX_DROPPED_LOG_MAX_BYTES, MAX_LINE_CAP_BYTES, MAX_QUEUE_CAPACITY, SYSTEM_CONFIG_PATH, Urgency,
    default_paths, load, load_from, resolve_default_dropped_log,
};

const FULL_CONFIG: &str = r#"
[general]
line_cap_bytes = 4096
dropped_log = "/var/log/custom-dropped.log"
dropped_log_max_bytes = 2048
dropped_log_backups = 2

[[source]]
path = "/var/log/fail2ban.log"
pattern = ' Ban [0-9]+\.[0-9]+\.[0-9]+\.[0-9]+ '
summary = "fail2ban ban"
body = "{line}"
urgency = "critical"
cooldown_secs = 60
queue_capacity = 20
enabled = false

[[source]]
path = "/var/log/clamav/clamd.log"
pattern = ' FOUND$'
summary = "clamav detection"
"#;

#[test]
fn parses_all_fields_and_preserves_source_order() {
    let config = Config::parse(Path::new("test.toml"), FULL_CONFIG).expect("valid config");

    assert_eq!(config.general.line_cap_bytes, 4096);
    assert_eq!(
        config.general.dropped_log,
        PathBuf::from("/var/log/custom-dropped.log")
    );
    assert_eq!(config.general.dropped_log_max_bytes, 2048);
    assert_eq!(config.general.dropped_log_backups, 2);
    assert_eq!(config.sources.len(), 2);
    assert_eq!(
        config.sources[0].path,
        PathBuf::from("/var/log/fail2ban.log")
    );
    assert_eq!(config.sources[0].urgency, Urgency::Critical);
    assert_eq!(config.sources[0].cooldown_secs, 60);
    assert_eq!(config.sources[0].queue_capacity, 20);
    assert!(!config.sources[0].enabled);
    assert_eq!(
        config.sources[1].path,
        PathBuf::from("/var/log/clamav/clamd.log")
    );
}

#[test]
fn applies_documented_defaults() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#;
    let config = Config::parse(Path::new("test.toml"), text).expect("valid config");

    assert_eq!(config.general.line_cap_bytes, DEFAULT_LINE_CAP_BYTES);
    assert_eq!(config.general.dropped_log, resolve_default_dropped_log());
    assert_eq!(
        config.general.dropped_log_max_bytes,
        DEFAULT_DROPPED_LOG_MAX_BYTES
    );
    assert_eq!(
        config.general.dropped_log_backups,
        DEFAULT_DROPPED_LOG_BACKUPS
    );
    let source = &config.sources[0];
    assert_eq!(source.urgency, Urgency::Normal);
    assert_eq!(source.cooldown_secs, 0);
    assert_eq!(source.queue_capacity, DEFAULT_QUEUE_CAPACITY);
    assert!(source.enabled);
}

#[test]
fn rejects_unknown_fields() {
    let text = r#"
[general]
bogus = 1

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("unknown field");

    assert!(matches!(err, ConfigError::Parse { .. }));
    assert!(format!("{err}").contains("unknown field"));
}

#[test]
fn rejects_missing_required_field() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "x"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("missing summary");

    assert!(matches!(err, ConfigError::Parse { .. }));
    assert!(format!("{err}").contains("missing field"));
}

#[test]
fn rejects_bad_urgency() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
urgency = "urgent"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("bad urgency");

    assert!(matches!(err, ConfigError::Parse { .. }));
    assert!(format!("{err}").contains("unknown variant"));
}

#[test]
fn rejects_empty_source_list() {
    let text = r"
[general]
line_cap_bytes = 1024
";
    let err = Config::parse(Path::new("test.toml"), text).expect_err("no sources");

    assert!(matches!(err, ConfigError::Validation { line: 1, .. }));
    assert!(format!("{err}").contains("at least one [[source]]"));
}

#[test]
fn rejects_out_of_range_queue_capacity() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
queue_capacity = 101
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("queue too large");

    assert!(matches!(err, ConfigError::Validation { .. }));
    let message = format!("{err}");
    assert!(message.contains(":6:"), "{message}");
    assert!(
        message.contains(&MAX_QUEUE_CAPACITY.to_string()),
        "{message}"
    );
}

#[test]
fn rejects_empty_required_text() {
    let text = r#"
[[source]]
path = ""
pattern = "x"
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("empty path");

    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("path must not be empty"));
}

#[test]
fn rejects_empty_dropped_log() {
    let text = r#"
[general]
dropped_log = ""

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("empty dropped log");

    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("dropped_log must not be empty"));
}

#[test]
fn rejects_zero_line_cap() {
    let text = r#"
[general]
line_cap_bytes = 0

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("zero line cap");

    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("line_cap_bytes must be between 1"));
}

#[test]
fn reports_io_error_for_missing_file() {
    let path = Path::new("artifacts/tests/config/does-not-exist.toml");
    let err = load(path).expect_err("missing file");

    assert!(matches!(err, ConfigError::Read { .. }));
}

#[test]
fn explicit_path_bypasses_default_resolution() {
    let path = Path::new("artifacts/tests/config/explicit-missing.toml");
    let err = load_from(Some(path)).expect_err("missing explicit path");

    assert!(matches!(err, ConfigError::Read { .. }));
    assert!(format!("{err}").contains("explicit-missing.toml"));
}

#[test]
fn reports_toml_syntax_error_with_location() {
    let text = "[general\nline_cap_bytes = 1024\n";
    let err = Config::parse(Path::new("test.toml"), text).expect_err("bad TOML");

    assert!(matches!(err, ConfigError::Parse { .. }));
    let message = format!("{err}");
    assert!(message.contains("line 1"), "{message}");
}

#[test]
fn rejects_invalid_regex_at_config_load() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "("
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("invalid regex");

    assert!(matches!(err, ConfigError::Validation { .. }));
    let message = format!("{err}");
    assert!(message.contains(":4:"), "{message}");
    assert!(message.contains("pattern"), "{message}");
}

#[test]
fn rejects_unknown_template_placeholder_at_config_load() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "{missing}"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("unknown placeholder");

    assert!(matches!(err, ConfigError::Validation { .. }));
    let message = format!("{err}");
    assert!(message.contains(":5:"), "{message}");
    assert!(message.contains("unknown placeholder"), "{message}");
}

#[test]
fn rejects_reserved_line_capture_at_config_load() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = '(?P<line>\w+)'
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("reserved capture");

    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("reserved capture"));
}

#[test]
fn rejects_duplicate_source_paths() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"

[[source]]
path = "/var/log/a.log"
pattern = "y"
summary = "t"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("duplicate path");

    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("duplicate path"));
}

#[test]
fn rejects_dropped_log_equal_to_source_path() {
    let text = r#"
[general]
dropped_log = "/var/log/a.log"

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("drop log collision");

    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("must not equal source path"));
}

#[test]
fn rejects_parent_dir_source_alias() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
[[source]]
path = "/var/log/sub/../a.log"
pattern = "y"
summary = "t"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("aliased source");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("duplicate path"));
}

#[test]
fn rejects_parent_dir_dropped_log_alias() {
    let text = r#"
[general]
dropped_log = "/var/log/sub/../a.log"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("aliased dropped log");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("must not equal source path"));
}

#[test]
fn rejects_relative_dropped_log() {
    let text = r#"
[general]
dropped_log = "dropped.log"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("relative dropped log");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("must be an absolute path"));
}

#[test]
fn rejects_symlink_source_alias() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("artifacts/tests/config")
        .join(format!("alias-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("create alias dir");
    let target = base.join("target.log");
    std::fs::write(&target, b"").expect("create target");
    let link = base.join("link.log");
    std::os::unix::fs::symlink(&target, &link).expect("symlink source");
    let text = format!(
        r#"
[[source]]
path = "{}"
pattern = "x"
summary = "s"
[[source]]
path = "{}"
pattern = "y"
summary = "t"
"#,
        target.display(),
        link.display()
    );
    let err = Config::parse(Path::new("test.toml"), &text).expect_err("symlink alias");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("duplicate path"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn rejects_root_parent_alias() {
    let text = r#"
[[source]]
path = "/a.log"
pattern = "x"
summary = "s"
[[source]]
path = "/../a.log"
pattern = "y"
summary = "t"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("root alias");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("duplicate path"));
}

#[test]
fn rejects_relative_source_path() {
    let text = r#"
[[source]]
path = "a.log"
pattern = "x"
summary = "s"
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("relative source");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("path must be absolute"));
}

#[test]
fn rejects_zero_queue_capacity() {
    let text = r#"
[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
queue_capacity = 0
"#;
    let err = Config::parse(Path::new("test.toml"), text).expect_err("zero queue");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("queue_capacity must be 1"));
}

#[test]
fn rejects_line_cap_above_max() {
    let text = format!(
        r#"
[general]
line_cap_bytes = {}

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#,
        MAX_LINE_CAP_BYTES + 1
    );
    let err = Config::parse(Path::new("test.toml"), &text).expect_err("line cap too large");

    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("line_cap_bytes must be between 1"));
}

#[test]
fn default_paths_end_with_system_config() {
    let paths = default_paths();

    assert_eq!(paths.last(), Some(&PathBuf::from(SYSTEM_CONFIG_PATH)));
}

#[test]
fn accepts_zero_and_max_dropped_log_rotation_values() {
    let text = r#"
[general]
dropped_log_max_bytes = 0
dropped_log_backups = 0

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#;
    let config = Config::parse(Path::new("test.toml"), text).expect("disabled rotation");
    assert_eq!(config.general.dropped_log_max_bytes, 0);
    assert_eq!(config.general.dropped_log_backups, 0);

    let text = format!(
        r#"
[general]
dropped_log_max_bytes = {MAX_DROPPED_LOG_MAX_BYTES}
dropped_log_backups = {MAX_DROPPED_LOG_BACKUPS}

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#
    );
    let config = Config::parse(Path::new("test.toml"), &text).expect("max rotation");
    assert_eq!(
        config.general.dropped_log_max_bytes,
        MAX_DROPPED_LOG_MAX_BYTES
    );
    assert_eq!(config.general.dropped_log_backups, MAX_DROPPED_LOG_BACKUPS);
}

#[test]
fn rejects_dropped_log_max_bytes_above_max() {
    let text = format!(
        r#"
[general]
dropped_log_max_bytes = {}

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#,
        MAX_DROPPED_LOG_MAX_BYTES + 1
    );
    let err = Config::parse(Path::new("test.toml"), &text).expect_err("max bytes too large");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("dropped_log_max_bytes"));
}

#[test]
fn rejects_dropped_log_backups_above_max() {
    let text = format!(
        r#"
[general]
dropped_log_backups = {}

[[source]]
path = "/var/log/a.log"
pattern = "x"
summary = "s"
"#,
        MAX_DROPPED_LOG_BACKUPS + 1
    );
    let err = Config::parse(Path::new("test.toml"), &text).expect_err("backups too large");
    assert!(matches!(err, ConfigError::Validation { .. }));
    assert!(format!("{err}").contains("dropped_log_backups"));
}
