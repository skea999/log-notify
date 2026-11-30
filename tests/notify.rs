//! Notification queue, worker, retry, and dropped-log tests.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

mod common;

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::TestDir;
use log_notify::config::Urgency;
use log_notify::notify::{DroppedLog, EventQueue, NotificationEvent, NotifyError, Sleep, Worker};

type Calls = Arc<Mutex<Vec<(usize, u32)>>>;

struct FakeNotifier {
    results: VecDeque<Result<u32, NotifyError>>,
    calls: Calls,
}

impl FakeNotifier {
    fn new(results: Vec<Result<u32, NotifyError>>) -> (Self, Calls) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                results: results.into(),
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

impl log_notify::notify::Notifier for FakeNotifier {
    fn notify(&mut self, event: &NotificationEvent, replaces_id: u32) -> Result<u32, NotifyError> {
        self.calls.lock().unwrap().push((event.source, replaces_id));
        self.results.pop_front().unwrap_or(Ok(0))
    }
}

struct FakeSleep {
    sleeps: Arc<Mutex<Vec<Duration>>>,
}

impl FakeSleep {
    fn new() -> (Self, Arc<Mutex<Vec<Duration>>>) {
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                sleeps: Arc::clone(&sleeps),
            },
            sleeps,
        )
    }
}

impl Sleep for FakeSleep {
    fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(duration);
    }
}

fn event(source: usize, body: &str) -> NotificationEvent {
    event_with_urgency(source, body, Urgency::Normal)
}

fn event_with_urgency(source: usize, body: &str, urgency: Urgency) -> NotificationEvent {
    NotificationEvent {
        source,
        source_path: PathBuf::from(format!("/var/log/source-{source}.log")),
        summary: "summary".to_owned(),
        body: body.to_owned(),
        urgency,
    }
}

fn dropped_log(dir: &TestDir) -> (Arc<DroppedLog>, PathBuf) {
    let path = dir.file("dropped.log");
    (Arc::new(DroppedLog::open(&path)), path)
}

fn queue_fixture(dir: &TestDir, capacity: usize) -> (EventQueue, PathBuf) {
    let (dropped, path) = dropped_log(dir);
    (EventQueue::new(vec![capacity], dropped), path)
}

fn push_pair(queue: &EventQueue) {
    queue.push(event(0, "a"));
    queue.push(event(0, "b"));
}

fn read_log(path: &PathBuf) -> String {
    fs::read_to_string(path).expect("read dropped log")
}

type WorkerFixture = (
    Arc<EventQueue>,
    Worker,
    Calls,
    Arc<Mutex<Vec<Duration>>>,
    PathBuf,
);

fn spawn_worker(dir: &TestDir, results: Vec<Result<u32, NotifyError>>) -> WorkerFixture {
    let (dropped, path) = dropped_log(dir);
    let queue = Arc::new(EventQueue::new(vec![4], Arc::clone(&dropped)));
    let (notifier, calls) = FakeNotifier::new(results);
    let (sleeper, sleeps) = FakeSleep::new();
    let worker = Worker::spawn(
        Arc::clone(&queue),
        Box::new(notifier),
        dropped,
        Arc::new(sleeper),
    );
    (queue, worker, calls, sleeps, path)
}

fn worker_with_events(
    dir: &TestDir,
    results: Vec<Result<u32, NotifyError>>,
    events: Vec<NotificationEvent>,
) -> (Worker, Calls) {
    let (queue, worker, calls, _sleeps, _path) = spawn_worker(dir, results);
    for event in events {
        queue.push(event);
    }
    (worker, calls)
}

fn id_results() -> Vec<Result<u32, NotifyError>> {
    vec![Ok(10), Ok(11), Ok(12)]
}

#[test]
fn queue_overflow_drops_oldest_for_the_source() {
    let dir = TestDir::new("notify");
    let (queue, path) = queue_fixture(&dir, 2);

    push_pair(&queue);
    queue.push(event(0, "c"));

    assert_eq!(queue.len(), 2);
    assert_eq!(queue.pop().expect("b").body, "b");
    assert_eq!(queue.pop().expect("c").body, "c");

    let log = read_log(&path);
    assert!(log.contains("queue_full"), "{log}");
    assert!(log.contains("\ta\n"), "{log}");
}

#[test]
fn capacities_are_independent_per_source() {
    let dir = TestDir::new("notify");
    let (dropped, path) = dropped_log(&dir);
    let queue = EventQueue::new(vec![1, 1], dropped);

    queue.push(event(0, "a"));
    queue.push(event(0, "b"));
    queue.push(event(1, "c"));

    assert_eq!(queue.pop().expect("b").body, "b");
    assert_eq!(queue.pop().expect("c").body, "c");
    assert!(queue.is_empty());

    let log = read_log(&path);
    assert!(log.contains("queue_full"), "{log}");
    assert!(log.contains("\ta\n"), "{log}");
}

#[test]
fn worker_retries_transient_then_succeeds() {
    let dir = TestDir::new("notify");
    let (queue, mut worker, calls, sleeps, path) = spawn_worker(
        &dir,
        vec![Err(NotifyError::Transient("temporary".to_owned())), Ok(0)],
    );

    queue.push(event(0, "hello"));
    worker.drain();

    assert_eq!(calls.lock().unwrap().len(), 2);
    assert_eq!(*sleeps.lock().unwrap(), vec![Duration::from_secs(1)]);
    assert!(read_log(&path).is_empty());
}

#[test]
fn worker_drops_after_retries_are_exhausted() {
    let dir = TestDir::new("notify");
    let (queue, mut worker, calls, sleeps, path) = spawn_worker(
        &dir,
        vec![
            Err(NotifyError::Transient("one".to_owned())),
            Err(NotifyError::Transient("two".to_owned())),
            Err(NotifyError::Transient("three".to_owned())),
            Err(NotifyError::Transient("four".to_owned())),
        ],
    );

    queue.push(event(0, "hello"));
    worker.drain();

    assert_eq!(calls.lock().unwrap().len(), 4);
    assert_eq!(
        *sleeps.lock().unwrap(),
        vec![
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4)
        ]
    );
    let log = read_log(&path);
    assert!(log.contains("notify_failed"), "{log}");
}

#[test]
fn worker_drops_missing_service_without_retry() {
    let dir = TestDir::new("notify");
    let (queue, mut worker, calls, sleeps, path) = spawn_worker(
        &dir,
        vec![Err(NotifyError::NoService("no session bus".to_owned()))],
    );

    queue.push(event(0, "hello"));
    worker.drain();

    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(sleeps.lock().unwrap().is_empty());
    let log = read_log(&path);
    assert!(log.contains("no_service"), "{log}");
}

#[test]
fn queue_stop_drops_pending_and_logs() {
    let dir = TestDir::new("notify");
    let (queue, path) = queue_fixture(&dir, 2);

    push_pair(&queue);
    queue.stop();
    queue.push(event(0, "c"));

    assert!(queue.is_empty());
    let log = read_log(&path);
    assert!(log.contains("shutdown"), "{log}");
    assert!(log.contains("\ta\n"), "{log}");
    assert!(log.contains("\tb\n"), "{log}");
    assert!(log.contains("\tc\n"), "{log}");
}

#[test]
fn worker_reuses_replaces_id_per_source() {
    let dir = TestDir::new("notify");
    let (mut worker, calls) = worker_with_events(
        &dir,
        id_results(),
        vec![event(0, "a"), event(0, "b"), event(0, "c")],
    );
    worker.drain();

    assert_eq!(*calls.lock().unwrap(), vec![(0, 0), (0, 10), (0, 11)]);
}

#[test]
fn critical_events_do_not_reuse_ids() {
    let dir = TestDir::new("notify");
    let (mut worker, calls) = worker_with_events(
        &dir,
        id_results(),
        vec![
            event(0, "a"),
            event_with_urgency(0, "critical", Urgency::Critical),
            event(0, "c"),
        ],
    );
    worker.drain();

    assert_eq!(*calls.lock().unwrap(), vec![(0, 0), (0, 0), (0, 0)]);
}

#[test]
fn worker_shutdown_without_events_is_immediate() {
    let dir = TestDir::new("notify");
    let (queue, mut worker, calls, _sleeps, path) = spawn_worker(&dir, Vec::new());

    worker.stop();

    assert_eq!(calls.lock().unwrap().len(), 0);
    assert!(read_log(&path).is_empty());
    assert!(queue.is_empty());
}
