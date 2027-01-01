//! CLI flags and lifecycle tests.
#![allow(clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{TestDir, append};
use rustix::process::{Pid, Signal, kill_process};

fn config_with(
    dir: &TestDir,
    pattern: &str,
    summary: &str,
    dropped: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    config_with_cap(dir, pattern, summary, dropped, 8192)
}

fn config_with_cap(
    dir: &TestDir,
    pattern: &str,
    summary: &str,
    dropped: &std::path::Path,
    line_cap: usize,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let log = dir.file("app.log");
    fs::write(&log, b"").expect("create log");
    let config = dir.file("log-notify.toml");
    let summary = summary.replace('\\', "\\\\").replace('\n', "\\n");
    let text = format!(
        r#"
[general]
line_cap_bytes = {}
dropped_log = "{}"

[[source]]
path = "{}"
pattern = "{}"
summary = "{}"
body = "{{line}}"
urgency = "critical"
"#,
        line_cap,
        dropped.display(),
        log.display(),
        pattern,
        summary
    );
    fs::write(&config, text).expect("write config");
    (config, log)
}

fn config_for(dir: &TestDir, pattern: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dropped = dir.file("dropped.log");
    config_with(dir, pattern, "found", &dropped)
}

fn run_dry_once(
    dir: &TestDir,
    config: &std::path::Path,
    log: &std::path::Path,
) -> (ExitStatus, String, String) {
    let child = spawn_notify(dir, config, &["--dry-run", "--once"]);
    thread::sleep(Duration::from_millis(750));
    append(log, b"FOUND\n");
    wait_with_timeout(child, Duration::from_secs(10))
}

fn wait_with_timeout(mut child: Child, timeout: Duration) -> (ExitStatus, String, String) {
    let mut stdout = child.stdout.take().expect("child stdout");
    let mut stderr = child.stderr.take().expect("child stderr");
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            let mut out = String::new();
            stdout.read_to_string(&mut out).expect("read stdout");
            let mut err = String::new();
            stderr.read_to_string(&mut err).expect("read stderr");
            return (status, out, err);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("child did not exit within {timeout:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_notify(dir: &TestDir, config: &std::path::Path, args: &[&str]) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_log-notify"));
    command
        .arg("--config")
        .arg(config)
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for arg in args {
        command.arg(arg);
    }
    command.spawn().expect("spawn binary")
}

fn run_config(dir: &TestDir, config: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_log-notify"))
        .arg("--config")
        .arg(config)
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .output()
        .expect("run binary")
}

fn start_notify(dir: &TestDir, config: &std::path::Path) -> Child {
    let child = spawn_notify(dir, config, &[]);
    thread::sleep(Duration::from_millis(750));
    child
}

#[test]
fn rejects_unknown_flag() {
    let output = Command::new(env!("CARGO_BIN_EXE_log-notify"))
        .arg("--bogus")
        .output()
        .expect("run binary");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unexpected argument"), "{stderr}");
}

#[test]
fn reports_missing_explicit_config() {
    let dir = TestDir::new("cli");
    let path = dir.file("missing.toml");
    let output = Command::new(env!("CARGO_BIN_EXE_log-notify"))
        .arg("--config")
        .arg(&path)
        .output()
        .expect("run binary");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("missing.toml"), "{stderr}");
}

#[test]
fn dry_run_once_prints_first_match() {
    let dir = TestDir::new("cli");
    let (config, log) = config_for(&dir, "FOUND$");
    let (status, stdout, stderr) = run_dry_once(&dir, &config, &log);
    assert!(status.success(), "{stderr}");
    assert!(stdout.contains("found"), "{stdout}");
    assert!(stdout.contains("FOUND"), "{stdout}");
}

#[test]
fn dry_run_once_keeps_sanitized_summary_on_one_line() {
    let dir = TestDir::new("cli");
    let dropped = dir.file("dropped.log");
    let (config, log) = config_with(&dir, "FOUND$", "line one\nline two", &dropped);
    let (status, stdout, stderr) = run_dry_once(&dir, &config, &log);
    assert!(status.success(), "{stderr}");
    assert_eq!(stdout.lines().count(), 1, "{stdout:?}");
    assert!(stdout.contains("line one line two"), "{stdout:?}");
}

#[test]
fn once_without_session_bus_fails() {
    let dir = TestDir::new("cli");
    let (config, log) = config_for(&dir, "FOUND$");
    let child = {
        let mut command = Command::new(env!("CARGO_BIN_EXE_log-notify"));
        command
            .arg("--config")
            .arg(&config)
            .arg("--once")
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_STATE_HOME", dir.path())
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", dir.file("no-bus").display()),
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.spawn().expect("spawn binary")
    };
    thread::sleep(Duration::from_millis(750));
    append(&log, b"FOUND\n");
    let (status, _stdout, stderr) = wait_with_timeout(child, Duration::from_secs(10));
    assert!(!status.success(), "{stderr}");
    assert!(stderr.contains("not delivered"), "{stderr}");
    let dropped = fs::read_to_string(dir.file("dropped.log")).expect("dropped log");
    assert!(dropped.contains("no_service"), "{dropped}");
}

#[test]
fn dry_run_does_not_create_the_dropped_log() {
    let dir = TestDir::new("cli");
    let dropped = dir.file("dropped.log");
    let (config, log) = config_with(&dir, "FOUND$", "found", &dropped);
    let (status, _stdout, stderr) = run_dry_once(&dir, &config, &log);
    assert!(status.success(), "{stderr}");
    assert!(!dropped.exists(), "dry-run must not create the dropped log");
}

#[test]
fn dry_run_reload_does_not_create_the_dropped_log() {
    let dir = TestDir::new("cli");
    let first = dir.file("dropped-a.log");
    let second = dir.file("dropped-b.log");
    let (config, _log) = config_with(&dir, "FOUND$", "found", &first);
    let child = spawn_notify(&dir, &config, &["--dry-run"]);
    thread::sleep(Duration::from_millis(750));

    let text = fs::read_to_string(&config).expect("read config");
    let text = text.replace(&first.display().to_string(), &second.display().to_string());
    fs::write(&config, text).expect("rewrite config");
    let pid = Pid::from_child(&child);
    kill_process(pid, Signal::HUP).expect("send SIGHUP");
    thread::sleep(Duration::from_millis(500));
    kill_process(pid, Signal::TERM).expect("send SIGTERM");
    let (status, _stdout, stderr) = wait_with_timeout(child, Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.contains("config reloaded"), "{stderr}");
    assert!(!first.exists(), "dry-run created the first dropped log");
    assert!(!second.exists(), "dry-run created the reloaded dropped log");
}

#[test]
fn relative_xdg_runtime_dir_is_rejected() {
    let dir = TestDir::new("cli");
    let (config, _log) = config_for(&dir, "FOUND$");
    let output = Command::new(env!("CARGO_BIN_EXE_log-notify"))
        .arg("--config")
        .arg(&config)
        .env("XDG_RUNTIME_DIR", "relative-runtime")
        .output()
        .expect("run binary");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("XDG_RUNTIME_DIR must be absolute"),
        "{stderr}"
    );
}

#[test]
fn unsafe_xdg_runtime_dir_is_rejected() {
    let dir = TestDir::new("cli");
    let (config, _log) = config_for(&dir, "FOUND$");
    let runtime = dir.file("runtime");
    fs::create_dir(&runtime).expect("create runtime dir");
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o777)).expect("chmod 0777");
    let output = Command::new(env!("CARGO_BIN_EXE_log-notify"))
        .arg("--config")
        .arg(&config)
        .env("XDG_RUNTIME_DIR", &runtime)
        .output()
        .expect("run binary");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unsafe runtime directory"), "{stderr}");
}

#[test]
fn hardlink_source_alias_is_rejected() {
    let dir = TestDir::new("cli");
    let first = dir.file("first.log");
    let second = dir.file("second.log");
    fs::write(&first, b"").expect("create first");
    fs::hard_link(&first, &second).expect("hardlink source");
    let config = dir.file("log-notify.toml");
    let dropped = dir.file("dropped.log");
    let text = format!(
        r#"
[general]
dropped_log = "{}"
[[source]]
path = "{}"
pattern = "x"
summary = "a"
[[source]]
path = "{}"
pattern = "y"
summary = "b"
"#,
        dropped.display(),
        first.display(),
        second.display()
    );
    fs::write(&config, text).expect("write config");
    let output = run_config(&dir, &config);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("same file"), "{stderr}");
}

#[test]
fn hardlink_dropped_log_alias_is_rejected() {
    let dir = TestDir::new("cli");
    let dropped = dir.file("dropped.log");
    let (config, log) = config_with(&dir, "FOUND$", "found", &dropped);
    let mode_before = fs::metadata(&log)
        .expect("source metadata")
        .permissions()
        .mode()
        & 0o777;
    fs::hard_link(&log, &dropped).expect("hardlink dropped log");
    let output = run_config(&dir, &config);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("aliases source"), "{stderr}");
    let mode_after = fs::metadata(&log)
        .expect("source metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode_after, mode_before,
        "rejected alias changed source mode"
    );
}

#[test]
fn dry_run_marks_a_capped_line_truncated() {
    let dir = TestDir::new("cli");
    let dropped = dir.file("dropped.log");
    let (config, log) = config_with_cap(&dir, "^123", "found", &dropped, 8);
    let child = spawn_notify(&dir, &config, &["--dry-run", "--once"]);
    thread::sleep(Duration::from_millis(750));
    append(&log, b"123456789012\n");
    let (status, stdout, stderr) = wait_with_timeout(child, Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stdout.contains("[truncated]"), "{stdout}");
    assert!(stdout.contains("12345678"), "{stdout}");
    assert!(!stdout.contains("9012"), "{stdout}");
}

#[test]
fn sigterm_exits_cleanly() {
    let dir = TestDir::new("cli");
    let (config, _log) = config_for(&dir, "FOUND$");
    let child = start_notify(&dir, &config);
    let pid = Pid::from_child(&child);
    kill_process(pid, Signal::TERM).expect("send SIGTERM");
    let (status, _stdout, stderr) = wait_with_timeout(child, Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
}

fn start_once(dir: &TestDir, pattern: &str) -> (Child, std::path::PathBuf, std::path::PathBuf) {
    let (config, log) = config_for(dir, pattern);
    let child = spawn_notify(dir, &config, &["--dry-run", "--once"]);
    thread::sleep(Duration::from_millis(750));
    (child, config, log)
}

#[test]
fn sighup_reloads_config() {
    let dir = TestDir::new("cli");
    let (child, config, log) = start_once(&dir, "OLD$");
    let text = fs::read_to_string(&config).expect("read config");
    fs::write(&config, text.replace("OLD$", "NEW$")).expect("rewrite config");
    let pid = Pid::from_child(&child);
    kill_process(pid, Signal::HUP).expect("send SIGHUP");
    thread::sleep(Duration::from_millis(500));
    append(&log, b"NEW\n");
    let (status, stdout, stderr) = wait_with_timeout(child, Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stdout.contains("NEW"), "{stdout}");
}

#[test]
fn invalid_sighup_reload_keeps_the_old_config() {
    let dir = TestDir::new("cli");
    let (child, config, log) = start_once(&dir, "OLD$");
    fs::write(&config, b"this is not toml").expect("corrupt config");
    let pid = Pid::from_child(&child);
    kill_process(pid, Signal::HUP).expect("send SIGHUP");
    thread::sleep(Duration::from_millis(500));
    append(&log, b"OLD\n");
    let (status, stdout, stderr) = wait_with_timeout(child, Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stdout.contains("OLD"), "{stdout}");
}

#[test]
fn second_instance_fails() {
    let dir = TestDir::new("cli");
    let (config, _log) = config_for(&dir, "FOUND$");
    let first = start_notify(&dir, &config);

    let second = Command::new(env!("CARGO_BIN_EXE_log-notify"))
        .arg("--config")
        .arg(&config)
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .output()
        .expect("run second instance");
    assert!(!second.status.success());
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(stderr.contains("already running"), "{stderr}");

    let pid = Pid::from_child(&first);
    kill_process(pid, Signal::TERM).expect("stop first instance");
    let (status, _stdout, stderr) = wait_with_timeout(first, Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
}

fn write_user_config(dir: &TestDir, base: &std::path::Path, summary: &str) -> std::path::PathBuf {
    let log = dir.file("app.log");
    fs::write(&log, b"").expect("create log");
    let config_dir = base.join("log-notify");
    fs::create_dir_all(&config_dir).expect("create config dir");
    let config = config_dir.join("log-notify.toml");
    let dropped = dir.file("dropped.log");
    let text = format!(
        r#"
[general]
line_cap_bytes = 8192
dropped_log = "{}"

[[source]]
path = "{}"
pattern = "FOUND$"
summary = "{}"
body = "{{line}}"
urgency = "critical"
"#,
        dropped.display(),
        log.display(),
        summary
    );
    fs::write(&config, text).expect("write user config");
    config
}

#[test]
fn user_config_overrides_default_lookup_from_xdg_and_home() {
    for use_xdg in [true, false] {
        let dir = TestDir::new("cli");
        let home = dir.file("home");
        let xdg = dir.file("xdg");
        let base = if use_xdg {
            xdg.clone()
        } else {
            home.join(".config")
        };
        let marker = if use_xdg { "from-xdg" } else { "from-home" };
        write_user_config(&dir, &base, marker);
        let log = dir.file("app.log");

        let mut command = Command::new(env!("CARGO_BIN_EXE_log-notify"));
        command
            .args(["--dry-run", "--once"])
            .env("HOME", if use_xdg { dir.path() } else { &home })
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_STATE_HOME", dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if use_xdg {
            command.env("XDG_CONFIG_HOME", &xdg);
        } else {
            command.env_remove("XDG_CONFIG_HOME");
        }
        let child = command.spawn().expect("spawn binary");
        thread::sleep(Duration::from_millis(750));
        append(&log, b"FOUND\n");
        let (status, stdout, stderr) = wait_with_timeout(child, Duration::from_secs(10));
        assert!(status.success(), "{stderr}");
        assert!(stdout.contains(marker), "{stdout}");
    }
}

#[test]
fn invalid_user_config_fails_loud_naming_the_user_path() {
    let dir = TestDir::new("cli");
    let xdg = dir.file("xdg");
    let config_dir = xdg.join("log-notify");
    fs::create_dir_all(&config_dir).expect("create config dir");
    let config = config_dir.join("log-notify.toml");
    fs::write(&config, b"[general\n").expect("write invalid config");

    let output = Command::new(env!("CARGO_BIN_EXE_log-notify"))
        .env("XDG_CONFIG_HOME", &xdg)
        .env("HOME", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .output()
        .expect("run binary");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&config.display().to_string()),
        "stderr should name the user config: {stderr}"
    );
}

#[test]
fn validate_flag_accepts_valid_config_without_runtime_state() {
    let dir = TestDir::new("cli");
    let (config, _log) = config_for(&dir, "FOUND$");
    let output = run_validate(&dir, &config);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("log-notify: config valid"));
    assert!(!dir.path().join("state").exists());
}

#[test]
fn validate_flag_rejects_invalid_config_with_location() {
    let dir = TestDir::new("cli");
    let config = dir.file("invalid.toml");
    fs::write(
        &config,
        r#"
[[source]]
path = "relative.log"
pattern = "("
summary = "bad"
"#,
    )
    .expect("write invalid config");
    let output = run_validate(&dir, &config);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid.toml"), "{stderr}");
    assert!(
        stderr.contains("pattern") || stderr.contains("path"),
        "{stderr}"
    );
}

fn run_validate(dir: &TestDir, config: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_log-notify"))
        .args([
            "--config",
            config.to_str().expect("config path"),
            "--validate",
        ])
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .output()
        .expect("run binary")
}
