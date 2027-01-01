//! Notification queue, worker, retry, and dropped-log tests.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

mod common;

use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::TestDir;
use log_notify::config::Urgency;
use log_notify::notify::{
    Delivery, DeliveryState, DropReason, DroppedEvent, DroppedLog, DroppedLogPolicy, EventQueue,
    NotificationEvent, Notifier, NotifyError, QueueError, Sleep, Worker, deliver_event,
};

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

impl Notifier for FakeNotifier {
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

struct CancelSleep(Arc<AtomicBool>);

impl Sleep for CancelSleep {
    fn sleep(&self, _duration: Duration) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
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

fn active_paths(count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|source| PathBuf::from(format!("/var/log/source-{source}.log")))
        .collect()
}

fn open_queue(dir: &TestDir, capacities: Vec<usize>, dropped: Arc<DroppedLog>) -> EventQueue {
    let count = capacities.len();
    EventQueue::open(
        dir.file("queue.json"),
        capacities,
        active_paths(count),
        dropped,
    )
    .expect("open queue")
}

fn pop(queue: &EventQueue) -> NotificationEvent {
    let (id, event) = queue.peek().expect("queued event");
    queue.ack(id);
    event
}

fn queue_fixture(dir: &TestDir, capacity: usize) -> (EventQueue, PathBuf) {
    let (dropped, path) = dropped_log(dir);
    (open_queue(dir, vec![capacity], dropped), path)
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
    spawn_worker_with_delivery(dir, results, Arc::new(DeliveryState::default()))
}

fn spawn_worker_with_delivery(
    dir: &TestDir,
    results: Vec<Result<u32, NotifyError>>,
    delivery: Arc<DeliveryState>,
) -> WorkerFixture {
    let (dropped, path) = dropped_log(dir);
    let queue = Arc::new(open_queue(dir, vec![4], Arc::clone(&dropped)));
    let (notifier, calls) = FakeNotifier::new(results);
    let (sleeper, sleeps) = FakeSleep::new();
    let worker = Worker::spawn(
        Arc::clone(&queue),
        Box::new(notifier),
        dropped,
        Arc::new(sleeper),
        delivery,
        None,
        Arc::new(AtomicBool::new(false)),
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
    assert_eq!(pop(&queue).body, "b");
    assert_eq!(pop(&queue).body, "c");

    let log = read_log(&path);
    assert!(log.contains("queue_full"), "{log}");
    assert!(log.contains("\ta\n"), "{log}");
}

#[test]
fn capacities_are_independent_per_source() {
    let dir = TestDir::new("notify");
    let (dropped, path) = dropped_log(&dir);
    let queue = open_queue(&dir, vec![1, 1], dropped);

    queue.push(event(0, "a"));
    queue.push(event(0, "b"));
    queue.push(event(1, "c"));

    assert_eq!(pop(&queue).body, "b");
    assert_eq!(pop(&queue).body, "c");
    assert!(queue.is_empty());

    let log = read_log(&path);
    assert!(log.contains("queue_full"), "{log}");
    assert!(log.contains("\ta\n"), "{log}");
}

#[test]
fn queue_overflow_does_not_evict_inflight_events() {
    let dir = TestDir::new("notify");
    let (queue, path) = queue_fixture(&dir, 1);

    queue.push(event(0, "a"));
    let (id, _) = queue.peek().expect("event");
    assert!(queue.claim(id));
    queue.push(event(0, "b"));

    assert_eq!(queue.len(), 1);
    queue.ack(id);
    assert!(queue.is_empty());

    let log = read_log(&path);
    assert!(log.contains("queue_full"), "{log}");
    assert!(log.contains("in-flight"), "{log}");
    assert!(log.contains("\tb\n"), "{log}");
}

#[test]
fn queue_read_failure_records_the_new_event_as_storage_failed() {
    let dir = TestDir::new("notify");
    let (queue, path) = queue_fixture(&dir, 1);

    fs::write(dir.file("queue.json"), b"{ not json").expect("corrupt queue");
    queue.push(event(0, "unrecorded"));

    let log = read_log(&path);
    assert!(log.contains("storage_failed"), "{log}");
    assert!(log.contains("\tunrecorded\n"), "{log}");
}

#[test]
fn corrupt_queue_is_preserved_and_reset() {
    let dir = TestDir::new("notify");
    let (dropped, _) = dropped_log(&dir);
    let path = dir.file("queue.json");
    let corrupt = b"{ this is not json";
    fs::write(&path, corrupt).expect("write corrupt queue");

    let queue =
        EventQueue::open(path, vec![1], active_paths(1), dropped).expect("reset the corrupt queue");
    assert!(queue.is_empty());

    let backup = dir.file("queue.json.corrupt");
    assert_eq!(fs::read(&backup).expect("read backup"), corrupt);
    let mode = fs::metadata(&backup)
        .expect("backup metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    queue.push(event(0, "after-reset"));
    assert_eq!(queue.len(), 1);
}

#[test]
fn second_corrupt_queue_overwrites_the_backup() {
    let dir = TestDir::new("notify");
    let path = dir.file("queue.json");
    let backup = dir.file("queue.json.corrupt");

    fs::write(&path, b"first corruption").expect("write first corrupt queue");
    let (dropped, _) = dropped_log(&dir);
    let first = EventQueue::open(path.clone(), vec![1], active_paths(1), dropped)
        .expect("reset the first corrupt queue");
    drop(first);

    fs::write(&path, b"second corruption").expect("write second corrupt queue");
    let (dropped, _) = dropped_log(&dir);
    let second = EventQueue::open(path, vec![1], active_paths(1), dropped)
        .expect("reset the second corrupt queue");
    drop(second);

    assert_eq!(
        fs::read(&backup).expect("read backup"),
        b"second corruption"
    );
}

#[test]
fn unsupported_queue_version_fails_without_reset() {
    let dir = TestDir::new("notify");
    let (dropped, _) = dropped_log(&dir);
    let path = dir.file("queue.json");
    let payload = br#"{"version":99,"next_id":1,"events":[]}"#;
    fs::write(&path, payload).expect("write future queue");

    let result = EventQueue::open(path.clone(), vec![1], active_paths(1), dropped);
    assert!(matches!(
        result,
        Err(QueueError::UnsupportedVersion { version: 99, .. })
    ));
    assert_eq!(fs::read(&path).expect("read queue"), payload);
    assert!(!dir.file("queue.json.corrupt").exists());
}

#[test]
fn unreadable_queue_fails_without_reset() {
    let dir = TestDir::new("notify");
    let (dropped, _) = dropped_log(&dir);
    let path = dir.file("queue.json");
    fs::write(&path, br#"{"version":1,"next_id":1,"events":[]}"#).expect("write queue");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod 000");

    let result = EventQueue::open(path.clone(), vec![1], active_paths(1), dropped);
    assert!(matches!(result, Err(QueueError::Io { .. })));
    assert!(path.exists());
    assert!(!dir.file("queue.json.corrupt").exists());

    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("restore mode");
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
fn queue_remaps_persisted_events_by_source_path() {
    let dir = TestDir::new("notify");
    let (dropped, _) = dropped_log(&dir);
    let queue = EventQueue::open(dir.file("queue.json"), vec![1, 1], active_paths(2), dropped)
        .expect("open queue");
    queue.push(event(1, "persisted"));
    drop(queue);

    let (dropped, _) = dropped_log(&dir);
    let reversed = vec![
        PathBuf::from("/var/log/source-1.log"),
        PathBuf::from("/var/log/source-0.log"),
    ];
    let reopened = EventQueue::open(dir.file("queue.json"), vec![1, 1], reversed, dropped)
        .expect("reopen queue");
    let (id, event) = reopened.peek().expect("persisted event");
    assert_eq!(event.source, 0);
    reopened.ack(id);
}

#[test]
fn queue_drops_inflight_events_as_unconfirmed_on_restart() {
    let dir = TestDir::new("notify");
    let (dropped, path) = dropped_log(&dir);
    let queue = open_queue(&dir, vec![1], dropped);
    queue.push(event(0, "uncertain"));
    let (id, _) = queue.peek().expect("event");
    assert!(queue.claim(id));
    drop(queue);

    let (dropped, _) = dropped_log(&dir);
    let reopened = open_queue(&dir, vec![1], dropped);
    assert!(reopened.is_empty());
    let log = read_log(&path);
    assert!(log.contains("delivery_unconfirmed"), "{log}");
    assert!(log.contains("uncertain"), "{log}");
}

#[test]
fn queue_stop_keeps_pending_on_disk() {
    let dir = TestDir::new("notify");
    let (queue, path) = queue_fixture(&dir, 2);

    push_pair(&queue);
    queue.stop();
    queue.push(event(0, "c"));

    assert_eq!(queue.len(), 2);
    let log = read_log(&path);
    assert!(log.contains("shutdown"), "{log}");
    assert!(log.contains("\tc\n"), "{log}");
    assert!(!log.contains("\ta\n"), "{log}");
    assert!(!log.contains("\tb\n"), "{log}");

    let (dropped, _) = dropped_log(&dir);
    let reopened = open_queue(&dir, vec![2], dropped);
    assert_eq!(reopened.len(), 2);
    assert_eq!(pop(&reopened).body, "a");
    assert_eq!(pop(&reopened).body, "b");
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
fn workers_share_replacement_ids_across_reload() {
    let dir = TestDir::new("notify");
    let delivery = Arc::new(DeliveryState::default());
    let (queue_one, mut worker_one, calls_one, _, _) =
        spawn_worker_with_delivery(&dir, vec![Ok(10)], Arc::clone(&delivery));
    queue_one.push(event(0, "first"));
    worker_one.drain();

    let (queue_two, mut worker_two, calls_two, _, _) =
        spawn_worker_with_delivery(&dir, vec![Ok(11)], Arc::clone(&delivery));
    queue_two.push(event(0, "second"));
    worker_two.drain();

    assert_eq!(*calls_one.lock().unwrap(), vec![(0, 0)]);
    assert_eq!(*calls_two.lock().unwrap(), vec![(0, 10)]);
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

#[test]
fn cancelled_delivery_does_not_call_the_notifier() {
    let dir = TestDir::new("notify");
    let (dropped, path) = dropped_log(&dir);
    let (mut notifier, calls) = FakeNotifier::new(vec![Ok(1)]);
    let (sleeper, sleeps) = FakeSleep::new();
    let stopped = AtomicBool::new(true);
    let result = deliver_event(
        &mut notifier,
        &dropped,
        &sleeper,
        event(0, "hello"),
        0,
        &stopped,
    );
    assert!(matches!(result, Delivery::Dropped));
    assert!(calls.lock().unwrap().is_empty());
    assert!(sleeps.lock().unwrap().is_empty());
    assert!(read_log(&path).contains("shutdown"));
}

#[test]
fn cancellation_during_retry_stops_before_next_call() {
    let dir = TestDir::new("notify");
    let (dropped, path) = dropped_log(&dir);
    let (mut notifier, calls) = FakeNotifier::new(vec![
        Err(NotifyError::Transient("temporary".to_owned())),
        Ok(9),
    ]);
    let stopped = Arc::new(AtomicBool::new(false));
    let sleeper = CancelSleep(Arc::clone(&stopped));
    let result = deliver_event(
        &mut notifier,
        &dropped,
        &sleeper,
        event(0, "hello"),
        0,
        &stopped,
    );
    assert!(matches!(result, Delivery::Dropped));
    assert_eq!(calls.lock().unwrap().len(), 1);
    let log = read_log(&path);
    assert!(log.contains("shutdown"), "{log}");
}

#[test]
fn retry_resets_the_replacement_id() {
    let dir = TestDir::new("notify");
    let (dropped, _path) = dropped_log(&dir);
    let (mut notifier, calls) = FakeNotifier::new(vec![
        Err(NotifyError::Transient("temporary".to_owned())),
        Ok(9),
    ]);
    let (sleeper, sleeps) = FakeSleep::new();
    let stopped = AtomicBool::new(false);
    let result = deliver_event(
        &mut notifier,
        &dropped,
        &sleeper,
        event(0, "hello"),
        42,
        &stopped,
    );
    assert_eq!(result, Delivery::Delivered(9));
    assert_eq!(*calls.lock().unwrap(), vec![(0, 42), (0, 0)]);
    assert_eq!(*sleeps.lock().unwrap(), vec![Duration::from_secs(1)]);
}

struct PanicNotifier;

impl Notifier for PanicNotifier {
    fn notify(
        &mut self,
        _event: &NotificationEvent,
        _replaces_id: u32,
    ) -> Result<u32, NotifyError> {
        panic!("notifier panic");
    }
}

fn spawn_panic_worker(
    dir: &TestDir,
    wake: Option<log_notify::watch::ShutdownHandle>,
) -> (Arc<EventQueue>, Worker, Arc<AtomicBool>) {
    let (dropped, _path) = dropped_log(dir);
    let queue = Arc::new(open_queue(dir, vec![4], Arc::clone(&dropped)));
    let panicked = Arc::new(AtomicBool::new(false));
    let worker = Worker::spawn(
        Arc::clone(&queue),
        Box::new(PanicNotifier),
        dropped,
        Arc::new(FakeSleep::new().0),
        Arc::new(DeliveryState::default()),
        wake,
        Arc::clone(&panicked),
    );
    (queue, worker, panicked)
}

#[test]
fn worker_panic_sets_the_flag_and_stops() {
    let dir = TestDir::new("notify");
    let (queue, mut worker, panicked) = spawn_panic_worker(&dir, None);
    queue.push(event(0, "hello"));
    worker.drain();
    assert!(worker.has_panicked());
    assert!(panicked.load(std::sync::atomic::Ordering::Acquire));
    let dropped = fs::read_to_string(dir.file("dropped.log")).expect("dropped log");
    assert!(dropped.contains("notify_failed"), "{dropped}");
    assert!(dropped.contains("panicked"), "{dropped}");
}

#[test]
fn worker_panic_wakes_the_watcher() {
    let dir = TestDir::new("notify");
    let mut watcher = log_notify::watch::Watcher::new(&[], 8192).expect("watcher");
    let (queue, mut worker, panicked) = spawn_panic_worker(&dir, Some(watcher.shutdown_handle()));
    queue.push(event(0, "hello"));
    worker.drain();
    assert!(panicked.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        watcher.wait().expect("panic wake"),
        log_notify::watch::Wake::Shutdown
    );
}

#[test]
fn dropped_log_rejects_fifo_without_blocking() {
    let dir = TestDir::new("notify");
    let path = dir.file("dropped.fifo");
    common::make_fifo(&path);

    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = DroppedLog::open(&path);
        let _ = sender.send(());
    });
    receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("dropped FIFO open must not block");
}

#[test]
fn dropped_log_forces_owner_only_mode() {
    let dir = TestDir::new("notify");
    let path = dir.file("dropped.log");
    fs::write(&path, b"").expect("create dropped log");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    let _dropped = DroppedLog::open(&path).secure();
    let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn dropped_log_follows_rotation_and_secures_the_new_file() {
    let dir = TestDir::new("notify");
    let path = dir.file("dropped.log");
    let dropped = DroppedLog::open(&path).secure();
    assert!(dropped.log(&DroppedEvent {
        event: event(0, "before"),
        reason: DropReason::NotifyFailed,
        detail: None,
    }));

    let old = dir.file("dropped.log.1");
    fs::rename(&path, &old).expect("rotate");
    fs::write(&path, b"").expect("create the new log");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

    assert!(dropped.log(&DroppedEvent {
        event: event(0, "after"),
        reason: DropReason::NotifyFailed,
        detail: None,
    }));

    let current = fs::read_to_string(&path).expect("read the new log");
    assert!(current.contains("after"), "{current}");
    assert!(!current.contains("before"), "{current}");
    let rotated = fs::read_to_string(&old).expect("read the rotated log");
    assert!(rotated.contains("before"), "{rotated}");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn dropped_log_rotation_gap_returns_false_and_recovers() {
    let dir = TestDir::new("notify");
    let path = dir.file("dropped.log");
    let dropped = DroppedLog::open(&path).secure();
    let old = dir.file("dropped.log.1");
    fs::rename(&path, &old).expect("rotate without creating the new file");

    assert!(!dropped.log(&DroppedEvent {
        event: event(0, "lost-gap"),
        reason: DropReason::NotifyFailed,
        detail: None,
    }));

    fs::write(&path, b"").expect("create the new log");
    assert!(dropped.log(&DroppedEvent {
        event: event(0, "after-recovery"),
        reason: DropReason::NotifyFailed,
        detail: None,
    }));
    let current = fs::read_to_string(&path).expect("read the new log");
    assert!(current.contains("after-recovery"), "{current}");
    assert!(!current.contains("lost-gap"), "{current}");
}

fn dropped_event(summary: &str) -> DroppedEvent {
    DroppedEvent {
        event: event(0, summary),
        reason: DropReason::NotifyFailed,
        detail: None,
    }
}

#[test]
fn dropped_log_self_rotates_and_shifts_backups() {
    let dir = TestDir::new("notify");
    let path = dir.file("dropped.log");
    let dropped = DroppedLog::open_with_policy(
        &path,
        DroppedLogPolicy {
            max_bytes: 1,
            backups: 2,
        },
    )
    .secure();
    for marker in ["one", "two", "three", "four"] {
        assert!(dropped.log(&dropped_event(marker)));
    }

    let current = read_log(&path);
    assert!(current.contains("four"), "{current}");
    assert!(!current.contains("three"), "{current}");
    let first = dir.file("dropped.log.1");
    let second = dir.file("dropped.log.2");
    let third = dir.file("dropped.log.3");
    assert!(first.exists());
    assert!(second.exists());
    assert!(!third.exists());
    let newer = read_log(&first);
    assert!(newer.contains("three"), "{newer}");
    assert!(!newer.contains("two"), "{newer}");
    let older = read_log(&second);
    assert!(older.contains("two"), "{older}");
    assert!(!older.contains("one"), "{older}");
    for file in [&path, &first, &second] {
        let mode = fs::metadata(file).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", file.display());
    }
}

#[test]
fn dropped_log_zero_backups_truncates_in_place() {
    let dir = TestDir::new("notify");
    let path = dir.file("dropped.log");
    let dropped = DroppedLog::open_with_policy(
        &path,
        DroppedLogPolicy {
            max_bytes: 1,
            backups: 0,
        },
    )
    .secure();
    assert!(dropped.log(&dropped_event("first")));
    assert!(dropped.log(&dropped_event("second")));

    let current = read_log(&path);
    assert!(current.contains("second"), "{current}");
    assert!(!current.contains("first"), "{current}");
    assert!(!dir.file("dropped.log.1").exists());
}

#[test]
fn dropped_log_zero_max_bytes_disables_rotation() {
    let dir = TestDir::new("notify");
    let path = dir.file("dropped.log");
    let dropped = DroppedLog::open_with_policy(
        &path,
        DroppedLogPolicy {
            max_bytes: 0,
            backups: 2,
        },
    )
    .secure();
    assert!(dropped.log(&dropped_event("first")));
    assert!(dropped.log(&dropped_event("second")));

    let current = read_log(&path);
    assert!(current.contains("first"), "{current}");
    assert!(current.contains("second"), "{current}");
    assert!(!dir.file("dropped.log.1").exists());
}

#[test]
fn dropped_log_rotates_a_preexisting_oversized_file_before_the_next_write() {
    let dir = TestDir::new("notify");
    let path = dir.file("dropped.log");
    fs::write(
        &path,
        b"preexisting record
",
    )
    .expect("seed dropped log");
    let dropped = DroppedLog::open_with_policy(
        &path,
        DroppedLogPolicy {
            max_bytes: 1,
            backups: 1,
        },
    )
    .secure();
    assert!(dropped.log(&dropped_event("new")));

    let current = read_log(&path);
    assert!(current.contains("new"), "{current}");
    assert!(!current.contains("preexisting"), "{current}");
    let rotated = read_log(&dir.file("dropped.log.1"));
    assert!(rotated.contains("preexisting"), "{rotated}");
}

#[test]
fn dropped_log_rejects_symlink() {
    let dir = TestDir::new("notify");
    let target = dir.file("target.log");
    fs::write(&target, b"").expect("create target");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    let link = dir.file("dropped.log");
    std::os::unix::fs::symlink(&target, &link).expect("symlink dropped log");

    let dropped = DroppedLog::open(&link);
    assert!(dropped.identity().is_none());
    let mode = fs::metadata(&target)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o644);
    assert_eq!(fs::read(&target).expect("target content").len(), 0);
}
