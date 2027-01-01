# log-notify — Architecture

Source contract: [`log-notify-spec.md`](log-notify-spec.md).
Decisions: [`decisions/`](decisions/). Plan: [`../tasks/plan.md`](../tasks/plan.md).

## 1. Purpose and constraints

`log-notify` is a Linux user-session daemon. It watches configured log files,
matches one regex per source, and emits freedesktop notifications through D-Bus.

Constraints that shape the design:

- Linux only; inotify event-driven, no polling.
- Wayland and X11 agnostic; notifications use `org.freedesktop.Notifications`.
- Read-only on monitored logs. No native tool hooks.
- No log-history replay at startup. Pending notifications persist in a JSON queue.
- Main loop never calls D-Bus. A slow, hung, or absent notification service must
  not stop log tailing.
- Small memory footprint. The notification queue is one bounded JSON file; event
  bodies are not held in RAM as a list.
- Config and regex errors are loud startup failures.
- Patterns and notification templates are data. Adding or removing a source must
  not require code changes.

## 2. Context

```text
+-------------------+       +------------------------------+
| log-notify.toml   |       | monitored log files          |
| sources, patterns |       | fail2ban, clamav, tracee,    |
| urgency, queue    |       | aide, auditd, ...            |
+---------+---------+       +---------------+--------------+
          |                                 |
          | load + validate                 | inotify
          v                                 v
+----------------------------------------------------------+
|                     main thread                          |
|                                                          |
|  config.rs   ->  tail.rs  ->  match/template  ->         |
|                 (offset,     (regex, named     cooldown  |
|                  partial,     captures)            |     |
|                  rotation)                         v     |
|                                         bounded event queue
+----------------------------------------------------------+
                                                   |
                                                   | worker pops
                                                   v
+----------------------------------------------------------+
|                  notifier worker thread                  |
|                                                          |
|  retry/backoff  ->  zbus 6.6  ->  D-Bus Notifications    |
|       |                                                  |
|       v                                                  |
|  dropped-event log  (default /var/log/log-notify.log)    |
+----------------------------------------------------------+
          |
          v
   stderr event log
```

The daemon is one process with a synchronous main loop and one notifier worker.
There is no async runtime, no database, and no network listener.

## 3. Components

| Module | Responsibility | Does not |
|--------|----------------|----------|
| `main.rs` | CLI parsing and exit code | Config, watcher, queue, D-Bus |
| `runtime.rs` | Startup order, config state, reload, dispatch, worker lifecycle | Parse TOML, tail files, call D-Bus |
| `config.rs` | TOML deserialization, schema validation, regex compilation, template validation, queue capacity validation, precise errors | Watch files |
| `tail.rs` | Open sources at EOF, read complete lines, partial buffers, line cap, offset/inode/fingerprint tracking | Watch files or notify |
| `watch.rs` | inotify watches, ancestor resolution, symlink targets, rotation drain, delete/recreate, reload reconfigure | Parse config or call D-Bus |
| `notify/` | Bounded queue, notifier worker, retry/backoff, zbus 6.6 backend, dry-run writer, dropped-event log | Read logs or decide cooldown |
| `cooldown.rs` | Per-source monotonic suppression windows | Send notifications |

The notifier is a trait so tests can use a fake without D-Bus. `--dry-run` is a
second implementation that prints events to stdout and never starts the worker.

## 4. Startup sequence

1. Parse CLI. Unknown flags are usage errors.
2. Resolve config path: explicit `--config`, else
   `$XDG_CONFIG_HOME/log-notify/log-notify.toml` (or
   `~/.config/log-notify/log-notify.toml`), else
   `/etc/log-notify/log-notify.toml`.
3. Read and parse TOML.
4. Validate schema, queue capacities (`1..=100`), and compile every regex. On
   failure: print file, line, and reason to stderr; exit non-zero. Do not start
   watchers.
5. Acquire the advisory lock at `$XDG_RUNTIME_DIR/log-notify.lock`. If
   `$XDG_RUNTIME_DIR` is unset, use `/run/user/<uid>` when it exists; otherwise
   exit with a clear error. A held lock makes the second instance exit non-zero.
6. Open the dropped-event log at `general.dropped_log`, default
   `$XDG_STATE_HOME/log-notify/dropped.log` (or
   `~/.local/state/log-notify/dropped.log`). On failure, warn once on stderr and
   use stderr as the dropped-event sink. This is not fatal.
7. Open each enabled source and stat it. Record dev/inode and set offset to the
   current size.
   - Missing path: warn, watch the nearest existing ancestor directory for
     creation, and continue. When an intermediate directory appears, re-resolve
     the path and watch the next existing ancestor until the source file exists.
     An ancestor that cannot be watched is a warning, not a crash.
   - Permission denied or another read error: exit non-zero with the path.
8. Open the queue file under `$XDG_STATE_HOME/log-notify/queue.json`
   (`$HOME/.local/state/log-notify/queue.json` fallback). Remap persisted events
   by source path; drop vanished sources with reason `source_removed`. A missing
   file starts empty. Corrupt JSON is preserved as `queue.json.corrupt` and
   replaced with an empty queue; I/O errors, unsupported versions, and
   non-regular paths are fatal.
9. Start the notifier worker and add inotify watches.
10. Enter the event loop. Install SIGTERM/SIGINT handlers before or during
    startup so a fast service stop does not hang.

Config validation is a pure function of file content. This keeps SIGHUP reload
possible in v0.2 without redesigning the loader.

## 5. Main event loop

Blocking `read` on the inotify descriptor; no timer tick.

For each inotify event:

1. Map the watch descriptor to a source.
2. On `MODIFY`, `CLOSE_WRITE`, or `CREATE`: read from the current offset. For a
   missing source, `CREATE` re-resolves the path and attaches the next existing
   ancestor watch; when the source exists, open it at its current end.
3. Ignore events that do not advance the offset.
4. On shrink (`size < offset`): reset offset to 0 and read from the start of the
   new content. This covers copytruncate.
5. On inode change (`stat` dev/ino differs): open the new path immediately at its
   current end, keep the old descriptor as `draining`, and read it in bounded
   batches while the new file is watched. Do not replay the new file's history.
6. On delete or move: keep the source configured and its descriptor open; log at
   verbose level. Drain unread bytes on recreation, then open the new path at
   the current end.

Reading:

- Read into a bounded buffer, at most 1 MiB per cycle. Remaining data is marked
  pending and drained on the next loop without waiting for another event.
- Append to the source's partial-line buffer.
- Split on `\n`; keep the trailing partial bytes.
- If the partial buffer exceeds the line cap without a newline, keep the first
  `line_cap_bytes`, enter a discard-until-newline state, and match the capped
  prefix once when the newline arrives. This prevents unbounded memory growth
  and prevents multiple events from one long line.
- Convert bytes to text lossily (`String::from_utf8_lossy`) before regex
  matching. Invalid UTF-8 must not panic; replacement characters are matched as
  ordinary text.

Matching and enqueue:

1. Apply the compiled regex to the line.
2. If no match, continue.
3. Build summary and body by substituting `{line}` and named captures.
4. Ask the source cooldown whether this event is allowed.
5. If allowed, enqueue the event. The main loop never waits for D-Bus.
6. If suppressed by cooldown, do not enqueue. This is intentional, not a drop.
7. If the queue is full, the queue implementation drops the oldest event for that
   source, logs it, and accepts the new event.

## 6. Tail state

Per source:

```text
path            configured path
resolved        canonical target when it exists (for symlink watches)
fd              open file descriptor (optional while missing)
draining        retired old-inode fd (bounded drain)
dev, ino        identity of the open file
offset          next unread byte
partial         bytes after the last newline, capped
discarding      true while skipping the tail of an over-cap line
last_notified   monotonic instant of last emission, for cooldown
```

Invariants:

- `offset` never moves backwards except on detected shrink, where it resets to 0.
- `partial` is always shorter than or equal to the line cap.
- A line is matched only after its newline arrives. If the cap is hit first, the
  capped prefix is matched once when the newline arrives.
- No byte is matched twice because of a normal append.
- A replaced file does not cause a replay of its old content.
- The old inode is drained in `READ_BUDGET_BYTES` slices across `wait` cycles.
  The new file is opened immediately; new lines wait behind the bounded drain.
  A source that disappears keeps its fd and drains it when the path returns.

## 7. Cooldown

Per-source, monotonic clock, no persistence.

- Default schema value: `0` (disabled).
- Shipped config: `60` for fail2ban, `30` for tracee and auditd, `0` for clamav
  and aide.
- Window starts at the successful enqueue, not at the D-Bus call. This keeps the
  main loop fast and makes bursts deterministic.
- Suppressed matches are discarded, not queued.
- `--once` exits after the first regex match has been processed. `--dry-run`
  prints it and exits; normal mode waits for the worker's delivery outcome
  (sent or dropped) before exiting.

## 8. Notification queue and worker

### Queue

- One bounded FIFO persisted in a single JSON file:
  `$XDG_STATE_HOME/log-notify/queue.json`; fallback
  `$HOME/.local/state/log-notify/queue.json`.
- The file is the source of truth. Push, peek, acknowledgement, and length read
  or rewrite it; event bodies are not kept in an in-memory list.
- Per-source event counts enforce `queue_capacity`.
- Default capacity: `10` per source. Allowed range: `1..=100`.
- Disk bound: `sum(queue_capacity) * line_cap_bytes`, plus JSON overhead.
- Overflow: record the oldest pending event of the same source in the
  dropped-event log with reason `queue_full`, then remove it and push the new
  event. In-flight events are never evicted; when only in-flight events remain,
  the new event is recorded as `queue_full` instead.
- Durability: write a temporary file, fsync, rename over the queue, fsync the
  directory. Mode `0600`; symlinks and non-regular queue paths are rejected.
- Delivery uses `pending`, `inflight`, and `drop_pending` states. The worker
  claims an event before sending and acknowledges after. An `inflight` event left
  by a crash is logged as `delivery_unconfirmed` on restart and is not retried, so
  a crash cannot duplicate it. The uncertain event may be lost, but never
  silently.
- A drop record is durable before the event leaves the queue. If the dropped-log
  write fails, the line also goes to stderr and the event stays as
  `drop_pending`; the next start retries the record with the same reason.
- A retry after a lost D-Bus reply can still duplicate one notification;
  exactly-once delivery across a crash and a network reply is not achievable
  without receiver-side transaction support.
- Persisted events are remapped to current source order by `source_path`.
  Events whose source is gone are dropped with reason `source_removed`.
- Enqueue includes the durable write, so it blocks the main loop for the file
  fsync. Event latency is less important than crash safety.
- Shutdown wakes the worker and leaves queued events on disk for the next start.
  Reload drains the old worker and waits a bounded time for in-flight delivery;
  no D-Bus call may block shutdown or reload indefinitely.
- Worker panic is recorded in a runtime-wide flag, logged, and wakes the main
  loop. Even a worker retired by reload or a join timeout exits non-zero, so the
  service manager can restart it.
- `wait()` checks the shutdown/reload pipes before returning lines, so a
  saturated source cannot starve control signals.

### Worker

- Dedicated thread, one zbus 6.6 connection, `zbus::block_on` around each async
  call. No async runtime in the daemon.
- `ConnectionBuilder::method_timeout` is 5 seconds.
- Call `org.freedesktop.Notifications.GetCapabilities` after connecting and
  cache whether `body-markup` is supported. Escape the body only when it is
  advertised or the query is unknown; send sanitized literal text when the
  daemon explicitly does not support markup. Summary is plain text.
- All workers share one delivery gate and replacement-ID map. A reloaded worker
  cannot split IDs or deliver two replacements concurrently.
- Call `org.freedesktop.Notifications.Notify` with:
  - `app_name = "log-notify"`
  - `replaces_id` is the source's previous notification ID; it updates the
    existing window instead of stacking a new one. Critical events use `0` and
    open a new window. The ID resets to `0` after a transient failure or when the
    source is removed.
- `app_icon = ""`
  - `summary` and `body` from the source templates; display controls are
    replaced, and body markup is escaped only when the daemon advertises
    `body-markup`
  - no actions
  - `urgency` hint: `low = 0`, `normal = 1`, `critical = 2`
  - `expire_timeout`: `-1` for low/normal, `0` for critical (never expire)
- Transient failure: retry up to 3 times with 1 s, 2 s, and 4 s backoff.
  Reconnect the zbus connection before a retry when the error indicates a lost
  connection.
- Missing service (`ServiceUnknown`, no session bus): no retry; drop the event
  and log it with reason `no_service`.
- Timeout or exhausted retries: drop the event and log it with reason
  `notify_failed`.
- A retry can produce a duplicate if the first call succeeded but the reply was
  lost. A crash leaves an `inflight` item; it is logged as
  `delivery_unconfirmed` and not retried, so a crash does not duplicate. The
  retry duplicate is accepted: a retry is a deliberate second attempt after an
  uncertain reply.
- `--dry-run`: no worker, no queue; print the event to stdout immediately.

### Dropped-event log

- Path: `general.dropped_log`, default `$XDG_STATE_HOME/log-notify/dropped.log`
  (fallback `~/.local/state/log-notify/dropped.log`).
- One line per drop: timestamp, source path, reason, summary, body.
- Each record is flushed and fsynced before the queue removes the event.
- Newlines and control characters in the body are replaced with spaces so one
  event stays on one line.
- If the file cannot be opened or secured, warn once on stderr and use stderr
  for all records. If an append fails, write the line to stderr and return
  `false`; the caller keeps the event as `drop_pending` for the next start.
  A failed diagnostic write never stops tailing.
- On each record the daemon checks the file identity. If the log was renamed and
  a new file created, it reopens the new file and reapplies mode `0600`. If the
  new file is not there yet, the record goes to stderr and the caller retries.
- A newly created log file's directory entry is fsynced at open.
- Rotation is external, not the application's job. Use `logrotate` with
  copytruncate, or a tool-owned rotation policy. The daemon only appends.

## 9. Failure modes and decisions

| Situation | Behavior | Status |
|-----------|----------|--------|
| Invalid TOML, schema, regex, or queue capacity | Exit non-zero with file, line, reason | Decided |
| Config file missing | Exit non-zero with the attempted paths | Decided |
| No enabled sources | Config error | Decided |
| Log file missing at startup | Warn, watch nearest existing ancestor, continue | Decided |
| Log file unreadable (permissions) | Exit non-zero, precise path | Decided |
| Source is not a regular file | Reject with a precise error; never block on a FIFO | Decided |
| Source path or dropped log is relative | Config error | Decided |
| Source path or dropped log is an alias | Config error; dev/ino check at startup/reload | Decided |
| Non-UTF-8 bytes | Lossy conversion per line | Decided |
| `$XDG_RUNTIME_DIR` unset | `/run/user/<uid>` if present, else exit | Decided |
| Line longer than cap | Keep cap, discard rest, match once at newline | Decided |
| File shrinks or is truncated/refilled | Size or first-byte fingerprint reset to 0 | Decided |
| Inode changes | Open the new file, drain the old inode in bounded batches | Decided |
| Queue full | Record oldest pending of same source, log `queue_full`, then remove it | Decided |
| Queue file missing | Start with an empty queue | Decided |
| Queue JSON corrupt at startup | Preserve as `queue.json.corrupt`, start with an empty queue | Decided |
| Queue unreadable, wrong version, or non-regular at startup | Exit non-zero with the queue path | Decided |
| Queue file unreadable at runtime | Record the new event as `storage_failed`, keep running | Decided |
| Persisted source removed | Drop event, log `source_removed` | Decided |
| Notification service absent | Drop, log `no_service`, keep tailing | Decided |
| Transient D-Bus failure | Retry 1/2/4 s, then drop and log | Decided |
| Dropped log unwritable | Warn once, fall back to stderr; keep the event as `drop_pending` | Decided |
| Dropped log renamed or recreated | Reopen the new file on the next record and reapply mode `0600` | Decided |
| Crash after a match, before the queue write | Event not recorded; startup starts at end of file by policy | Decided |
| Second instance | Exit non-zero | Decided |
| SIGTERM / SIGINT | Close watchers, stop worker, leave queue on disk, exit 0 | Decided |
| Worker panic | Log, wake shutdown, exit non-zero, service manager restarts | Decided |
| SIGHUP | Reload config; invalid config keeps the old one | Decided |

There are no open behavior questions for v0.1.

## 10. Security and privacy

- The config is trusted input; it is not accepted from the network.
- Monitored logs are read-only. The daemon never writes to them.
- Notification bodies contain log lines. They may contain usernames, IP
  addresses, paths, or other sensitive data. Templates can change the body, but
  the default `body = "{line}"` displays the line after markup escaping and
  control/bidi stripping. Escaping prevents link/image injection and terminal
  control injection; it does not make the content safe to share.
- The dropped-event log also contains raw log lines. It is created or forced to
  mode `0600`; protect it with file permissions. `/var/log/log-notify.log` is
  often not writable by a user-session service, so the service unit must grant
  access or configure a user-writable path.
- Config paths must be absolute. Existing paths are canonicalized for duplicate
  and dropped-log collision checks; open file identities are also compared.
- The lock uses `O_NOFOLLOW` and `$XDG_RUNTIME_DIR` must be absolute, owned by
  the effective user, and mode `0700`.
- The queue JSON contains raw notification bodies, including log text. It is
  written with mode `0600` under the user state directory; protect that
  directory like the dropped-event log.
- No secrets belong in the config. There is no credential handling.
- Run as the session user with the minimum read permissions needed. Do not run
  the daemon as root just to read logs; grant group read access instead.
- Rust `regex` has linear-time matching; no backtracking blow-up from log input.
- The daemon does not open a network port.

## 11. Testing strategy

| Level | What | Tooling |
|-------|------|---------|
| Unit | Config parse and validation, regex compile, template substitution, cooldown clock, line cap | `cargo test` |
| Unit | Tail state transitions with temp files and injected events | `cargo test` |
| Unit | Queue capacity, overflow drop, retry/backoff policy, dropped-log formatting | `cargo test` with fake clock/notifier |
| Integration | Append fixture lines, run `--dry-run`, assert stdout events | `cargo test` + fixtures |
| Integration | Rotation: copytruncate and inode replacement | temp files |
| Integration | Failing notifier: drops logged, tailing continues | fake notifier |
| Manual | Real log sources and a real notification daemon | `--dry-run` first, then live |

CI does not need a notification daemon. The notifier trait and `--dry-run` keep
tests deterministic. CI runs `cargo fmt --check`, `cargo clippy -- -D warnings`,
`cargo test`, and `cargo build --release` in a container.

## 12. Observability

- One stderr line when an event matches: source path, summary, urgency. It is
  written before delivery.
- Delivery failures and drops go to the dropped-event log with a reason.
  Worker panic and detach-on-timeout are logged to stderr.
- `--verbose` adds tail warnings: missing source, reopen, offset reset, inode
  change, watch failures, and read errors. It does not currently add queue-depth
  or retry traces.
- Exit codes: 0 for clean shutdown and `--once` success; non-zero for config,
  lock, startup, worker panic, and `--once` delivery failure.
- Service managers may swallow exit codes, so stderr and the dropped-event log
  must be truthful and sufficient on their own.

## 13. Service integration

`packaging/` ships user-session units for systemd, dinit, and OpenRC. All three
run the same binary as the logged-in user and depend on the session bus; none is
a root system service.

| Init | Unit | Session-bus dependency |
|------|------|------------------------|
| systemd user | `packaging/systemd/user/log-notify.service` | `After=dbus.socket dbus.service` |
| dinit user | `packaging/dinit/log-notify.user` | `depends-on = dbus.user` |
| OpenRC user | `packaging/openrc/log-notify` | `need dbus` |

Service lifecycle:

- Startup is the normal daemon startup: validate config, acquire the lock, load
  offsets at EOF, start the worker.
- `SIGTERM` stops the worker with a bounded join; the systemd unit allows 5
  seconds before a forced stop. A worker that cannot finish is detached with a
  log line.
- `SIGHUP` reloads transactionally. New sources are opened before the old
  watcher is replaced; a failed reload keeps the old config and watcher. The old
  worker drains queued events with a bounded wait.
- systemd sets `ConditionUser=!root`; OpenRC's `start_pre` refuses UID 0. Both
  are guards, not a substitute for installing the unit as a user service.
- A worker panic wakes the main loop, exits non-zero, and lets the service
  manager restart it. Config errors still hit the unit start limit.
- The daemon self-rotates the dropped-event log by size
  (`dropped_log_max_bytes`, `dropped_log_backups`; backups `.1`..`.N`, mode
  `0600`). Monitored logs are never rotated by the daemon; external rotation is
  detected via copytruncate/inode replacement.

The shipped default dropped-event path, `/var/log/log-notify.log`, is usually
not writable by a user service. Installers should set `general.dropped_log` to
a user-writable absolute path. Without it, the daemon warns once and uses
stderr, which the service manager captures.

## 14. Future work

- v0.2 (done): SIGHUP reload with validation; per-source `replaces_id` reuse.
- v0.2.1 (done): review hardening and user-session service files.
- v0.2.2 (done): bounded retired-inode drain, transactional reload, worker
  lifecycle, notification escaping, non-regular source rejection, and
  identity-based dropped-log checks.
- v0.2.3 (done): restored full CI gate and regression coverage.
- v0.2.4 (done): capability negotiation, retired-inode queue, shared delivery
  state, and in-flight timeout logging.
- v0.2.5 (done): one atomic JSON queue file.
- v0.2.6 (done): durable `pending`/`inflight` queue state; crash-uncertain
  events are logged as `delivery_unconfirmed` and not retried.
- Downstream: FeralOS aports package and user dinit unit.
- Not planned: database, log-history replay, or rotation of monitored logs.
  (The dropped-event log self-rotates by size.)
