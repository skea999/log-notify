//! Directory watch and rotation tests.
#![allow(clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::path::PathBuf;

use common::{TestDir, append, line};
use log_notify::watch::{TailedLine, Wake, Watcher};

fn new_watcher(paths: &[PathBuf]) -> Watcher {
    Watcher::new(paths, 8192).expect("create watcher")
}

fn ready_watcher(dir: &TestDir) -> (PathBuf, Watcher) {
    let path = dir.file("app.log");
    fs::write(&path, b"old\n").expect("create file");
    let watcher = new_watcher(std::slice::from_ref(&path));
    (path, watcher)
}

fn two_sources(dir: &TestDir) -> (PathBuf, PathBuf) {
    let first = dir.file("first.log");
    let second = dir.file("second.log");
    fs::write(&first, b"").expect("create first");
    fs::write(&second, b"").expect("create second");
    (first, second)
}

fn lines(wake: Wake) -> Vec<TailedLine> {
    match wake {
        Wake::Lines(lines) => lines,
        other => panic!("expected lines, got {other:?}"),
    }
}

fn expect_line(wake: Wake, expected: &str) {
    assert_eq!(
        lines(wake),
        vec![TailedLine {
            source: 0,
            line: line(expected, false),
        }]
    );
}

fn expect_line_eventually(watcher: &mut Watcher, expected: &str) {
    for _ in 0..5 {
        match watcher.wait().expect("wait for line") {
            Wake::Lines(lines) => {
                assert_eq!(
                    lines,
                    vec![TailedLine {
                        source: 0,
                        line: line(expected, false),
                    }]
                );
                return;
            }
            Wake::Idle => {}
            other => panic!("unexpected wake: {other:?}"),
        }
    }
    panic!("line {expected:?} was not delivered");
}

fn open_late_source(watcher: &mut Watcher, path: &std::path::Path) {
    fs::write(path, b"old\n").expect("create source");
    assert_eq!(watcher.wait().expect("creation event"), Wake::Idle);

    append(path, b"new\n");
    expect_line(watcher.wait().expect("new line"), "new");
}

fn first_line(watcher: &mut Watcher, path: &std::path::Path) {
    append(path, b"one\n");
    expect_line(watcher.wait().expect("first line"), "one");
}

fn delete_and_recreate(path: &std::path::Path, watcher: &mut Watcher) {
    fs::remove_file(path).expect("remove file");
    assert_eq!(watcher.wait().expect("delete event"), Wake::Idle);
    fs::write(path, b"new\n").expect("recreate file");
}

fn trigger_shutdown_after(watcher: &Watcher, seconds: u64) {
    let handle = watcher.shutdown_handle();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(seconds));
        handle.trigger();
    });
}

fn drain_all(watcher: &mut Watcher, total_lines: usize) -> (usize, usize) {
    let mut seen = 0;
    let mut first_batch = None;
    while seen < total_lines {
        match watcher.wait().expect("drain old inode") {
            Wake::Lines(lines) => {
                first_batch.get_or_insert(lines.len());
                seen += lines.len();
            }
            other => panic!("unexpected wake before drain completed: {other:?}"),
        }
    }
    (first_batch.expect("first batch"), seen)
}

fn replace_with_empty(dir: &TestDir, path: &std::path::Path) {
    let replacement = dir.file("replacement.log");
    fs::write(&replacement, b"").expect("create replacement");
    fs::rename(&replacement, path).expect("replace file");
}

#[test]
fn emits_appended_line() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);

    append(&path, b"hello\n");
    expect_line(watcher.wait().expect("wait for line"), "hello");
}

#[test]
fn missing_source_is_watched_and_opened_at_end() {
    let dir = TestDir::new("watch");
    let path = dir.file("missing.log");
    let mut watcher = new_watcher(std::slice::from_ref(&path));

    let warnings = watcher.take_warnings();
    assert!(warnings.iter().any(|warning| warning.contains("not found")));

    open_late_source(&mut watcher, &path);
}

#[test]
fn intermediate_directories_are_followed() {
    let dir = TestDir::new("watch");
    let path = dir.path().join("nested/deep/app.log");
    let mut watcher = new_watcher(std::slice::from_ref(&path));

    fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
    open_late_source(&mut watcher, &path);
}

#[test]
fn copytruncate_resets_and_reads_new_content() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);

    fs::write(&path, b"x\n").expect("truncate");
    expect_line(watcher.wait().expect("truncate event"), "x");
}

#[test]
fn truncate_and_refill_past_old_offset_resets() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);

    fs::write(&path, b"replacement-line\n").expect("replace content");
    expect_line(
        watcher.wait().expect("replacement content"),
        "replacement-line",
    );
}

#[test]
fn inode_replacement_reopens_at_end() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);

    let replacement = dir.file("replacement.log");
    fs::write(&replacement, b"new\n").expect("create replacement");
    fs::rename(&replacement, &path).expect("replace file");
    assert_eq!(watcher.wait().expect("replacement event"), Wake::Idle);

    append(&path, b"two\n");
    expect_line(watcher.wait().expect("line after replacement"), "two");
}

#[test]
fn inode_replacement_drains_unread_old_lines() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);

    append(&path, b"old-tail\n");
    let replacement = dir.file("replacement.log");
    fs::write(&replacement, b"new\n").expect("create replacement");
    fs::rename(&replacement, &path).expect("replace file");
    expect_line(watcher.wait().expect("drain old inode"), "old-tail");

    append(&path, b"two\n");
    expect_line(watcher.wait().expect("line after replacement"), "two");
}

#[test]
fn delete_and_recreate_recovers() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    delete_and_recreate(&path, &mut watcher);
    assert_eq!(watcher.wait().expect("create event"), Wake::Idle);

    append(&path, b"next\n");
    expect_line(watcher.wait().expect("line after recreate"), "next");
}

#[test]
fn symlink_retarget_to_new_directory_is_watched() {
    let dir = TestDir::new("watch");
    let first = dir.file("first.log");
    fs::write(&first, b"").expect("create first target");
    let second_dir = dir.path().join("second");
    fs::create_dir(&second_dir).expect("create second dir");
    let second = second_dir.join("target.log");
    fs::write(&second, b"").expect("create second target");

    let links = dir.path().join("links");
    fs::create_dir(&links).expect("create links dir");
    let link = links.join("app.log");
    std::os::unix::fs::symlink(&first, &link).expect("symlink first");

    let mut watcher = new_watcher(std::slice::from_ref(&link));
    fs::remove_file(&link).expect("remove link");
    std::os::unix::fs::symlink(&second, &link).expect("symlink second");
    assert_eq!(watcher.wait().expect("retarget event"), Wake::Idle);
    trigger_shutdown_after(&watcher, 1);
    append(&second, b"second-target\n");
    expect_line_eventually(&mut watcher, "second-target");
}

#[test]
fn shutdown_is_observed_while_lines_are_pending() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    let handle = watcher.shutdown_handle();
    let mut bulk = String::new();
    for _ in 0..100_000 {
        bulk.push_str("0123456789\n");
    }
    append(&path, bulk.as_bytes());
    let first = watcher.wait().expect("first pending batch");
    assert!(matches!(first, Wake::Lines(_)));
    handle.trigger();
    assert_eq!(watcher.wait().expect("shutdown wins"), Wake::Shutdown);
}

#[test]
fn reload_preserves_a_pending_unread_line() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);
    append(&path, b"unread\n");
    watcher
        .reconfigure(std::slice::from_ref(&path), 8192)
        .expect("reconfigure");

    trigger_shutdown_after(&watcher, 1);
    expect_line_eventually(&mut watcher, "unread");
}

#[test]
fn symlinked_source_receives_target_appends() {
    let dir = TestDir::new("watch");
    let target = dir.file("target.log");
    fs::write(&target, b"").expect("create target");
    let links = dir.path().join("links");
    fs::create_dir(&links).expect("create links dir");
    let link = links.join("app.log");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    let mut watcher = new_watcher(std::slice::from_ref(&link));
    append(&target, b"via-target\n");
    expect_line(watcher.wait().expect("target append"), "via-target");
}

#[test]
fn delete_and_recreate_drains_unread_old_line() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);
    append(&path, b"old-tail\n");
    delete_and_recreate(&path, &mut watcher);
    expect_line(watcher.wait().expect("old tail after recreate"), "old-tail");
    append(&path, b"next\n");
    expect_line(watcher.wait().expect("line after recreate"), "next");
}

#[test]
fn inode_replacement_drain_is_bounded() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);

    let mut bulk = String::with_capacity(1_200_000);
    let total_lines = 20_000;
    for _ in 0..total_lines {
        bulk.push_str("0123456789\n");
    }
    append(&path, bulk.as_bytes());

    replace_with_empty(&dir, &path);

    let (first_batch, seen) = drain_all(&mut watcher, total_lines);
    assert!(first_batch <= 16_384);
    assert_eq!(seen, total_lines);
}

#[test]
fn inode_replacement_honors_byte_budget() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);

    let total_lines = 2000;
    let line_text = format!("{}\n", "x".repeat(2047));
    let mut bulk = String::with_capacity(total_lines * line_text.len());
    for _ in 0..total_lines {
        bulk.push_str(&line_text);
    }
    append(&path, bulk.as_bytes());
    replace_with_empty(&dir, &path);

    let (first_batch, seen) = drain_all(&mut watcher, total_lines);
    assert!(
        first_batch <= 600,
        "byte budget did not split the first batch"
    );
    assert_eq!(seen, total_lines);
}

#[test]
fn reconfigure_rejects_non_regular_new_source() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    let fifo = dir.file("pipe.log");
    common::make_fifo(&fifo);

    let error = watcher
        .reconfigure(&[path.clone(), fifo], 8192)
        .expect_err("FIFO must be rejected");
    assert!(format!("{error}").contains("not a regular file"));

    append(&path, b"still-works\n");
    expect_line(
        watcher.wait().expect("old source still tails"),
        "still-works",
    );
}

#[test]
fn multiple_sources_keep_their_indices() {
    let dir = TestDir::new("watch");
    let (first, second) = two_sources(&dir);
    let mut watcher = new_watcher(&[first.clone(), second.clone()]);
    append(&first, b"one\n");
    append(&second, b"two\n");
    let found = lines(watcher.wait().expect("both lines"));
    assert!(found.contains(&TailedLine {
        source: 0,
        line: line("one", false),
    }));
    assert!(found.contains(&TailedLine {
        source: 1,
        line: line("two", false),
    }));
}

#[test]
fn shutdown_handle_wakes_the_watcher() {
    let mut watcher = new_watcher(&[]);
    let handle = watcher.shutdown_handle();

    handle.trigger();

    assert_eq!(watcher.wait().expect("shutdown wake"), Wake::Shutdown);
}

#[test]
fn reload_handle_wakes_the_watcher() {
    let mut watcher = new_watcher(&[]);
    let handle = watcher.reload_handle();

    handle.trigger();

    assert_eq!(watcher.wait().expect("reload wake"), Wake::Reload);
}

#[test]
fn reconfigure_preserves_offsets_for_unchanged_sources() {
    let dir = TestDir::new("watch");
    let (path, mut watcher) = ready_watcher(&dir);
    first_line(&mut watcher, &path);

    watcher
        .reconfigure(std::slice::from_ref(&path), 8192)
        .expect("reconfigure");
    append(&path, b"two\n");

    expect_line(watcher.wait().expect("line after reload"), "two");
}

#[test]
fn reconfigure_adds_a_new_source() {
    let dir = TestDir::new("watch");
    let (first, second) = two_sources(&dir);
    let mut watcher = new_watcher(std::slice::from_ref(&first));

    watcher
        .reconfigure(&[first, second.clone()], 8192)
        .expect("reconfigure");
    append(&second, b"two\n");
    let found = lines(watcher.wait().expect("new source line"));

    assert!(found.contains(&TailedLine {
        source: 1,
        line: line("two", false),
    }));
}
