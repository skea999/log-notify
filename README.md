# log-notify

[![CI](https://github.com/skea999/log-notify/actions/workflows/ci.yml/badge.svg)](https://github.com/skea999/log-notify/actions/workflows/ci.yml)

Tail configured log files, match regular expressions, and emit freedesktop
desktop notifications.

`log-notify` is a small Linux daemon for a user session. It is a notifier, not a
security control: it reads logs, reports matches, and keeps running when the
desktop notification service is absent.

**Status:** v0.3.0 released on 2027-01-01. Release assets:
[`v0.3.0`](https://github.com/skea999/log-notify/releases/tag/v0.3.0).

## Overview

Security tools already write useful events to their own logs. Wiring a native
hook into every tool is fragile and non-uniform. `log-notify` uses one uniform
input path instead: read log files, apply per-source regex patterns, and raise a
desktop notification for each match.

- Linux only. The daemon uses inotify and does not poll.
- Wayland and X11 agnostic. Notifications go through the D-Bus
  `org.freedesktop.Notifications` service.
- Generic tool. The shipped default config targets FeralOS security-stack log
  paths; other deployments replace it with their own sources.
- Read-only. It never writes to the monitored logs and never changes the tools
  that produce them.

## How it works

```text
configured log files
        |
        v
  inotify tailer  ->  complete-line buffer  ->  per-source regex
                                                   |
                                                   v
                                            per-source cooldown
                                                   |
                                                   v
                                   bounded per-source notification queue
                                                   |
                                                   v
                                         notifier worker thread
                                                   |
                                                   v
                                     D-Bus Notifications.Notify
```

At startup each source is opened and its offset is placed at the current end of
file. History is not replayed. New bytes are read as complete lines; a trailing
partial line is buffered until its newline arrives. Lines longer than the
configured cap are truncated before matching. The main loop never calls D-Bus.

## Requirements

- Linux with inotify.
- A running D-Bus session and a freedesktop notification daemon for visible
  notifications. Without one, events are retried, then dropped and logged;
  tailing continues.
- Read permission on every configured log file. An unreadable source is a
  startup error; a missing source is warned and watched. See
  [`packaging/README.md`](packaging/README.md#log-access) for group and ACL
  options when running as a user service.
- A writable state directory for the queue:
  `$XDG_STATE_HOME/log-notify/` or `~/.local/state/log-notify/`.
- Rust stable (build from source). The release plan also targets
  `x86_64-unknown-linux-musl` for a static binary.

## Build

```bash
cargo build --release
./target/release/log-notify --version
```

Static musl build (planned release target):

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
```

## Install

From a checkout:

```bash
cargo install --path .
```

Or install the release binary and the shipped config manually:

```bash
install -Dm755 target/release/log-notify ~/.local/bin/log-notify
install -Dm644 config/log-notify.toml ~/.config/log-notify/log-notify.toml
```

The default config is installed to `/etc/log-notify/log-notify.toml` on
FeralOS. A per-user override at `$XDG_CONFIG_HOME/log-notify/log-notify.toml`
(or `~/.config/log-notify/log-notify.toml`) takes precedence; copy the system
default there to customize, and remove it to return to the system default.
Use `--config` to point at another file explicitly.

## Nix

The flake packages the pinned static musl release tarball:

```bash
nix build
nix profile install .
```

`nix/binary.nix` is pinned to the latest published release tarball. CI updates
the pin on every `v*` tag and attaches the flake source to the release.

## Services

Ready-to-install user-session service files live under `packaging/`:

| Init | File | Install |
|------|------|---------|
| systemd user | `packaging/systemd/user/log-notify.service` | `~/.config/systemd/user/` |
| dinit user | `packaging/dinit/log-notify.user` | `/etc/dinit.d/user/` |
| OpenRC user | `packaging/openrc/log-notify` | `/etc/user/init.d/` |

All three run as the logged-in user and need the session D-Bus bus. Do not
install them as root system services. See [`packaging/README.md`](packaging/README.md)
for enable commands, config overrides, and the dropped-log path.

## Usage

```text
log-notify [--config PATH] [--validate] [--dry-run] [--once] [--verbose] [--version]
```

| Flag | Behavior |
|------|----------|
| `--config PATH` | Use this config file. Without it, try `$XDG_CONFIG_HOME/log-notify/log-notify.toml` (or `~/.config/log-notify/log-notify.toml`), then `/etc/log-notify/log-notify.toml`. |
| `--validate` | Parse and validate the config, print `log-notify: config valid`, and exit without opening logs, creating state, or starting the daemon. |
| `--dry-run` | Run normally, but print matched events to stdout instead of sending notifications. Useful for pattern testing. |
| `--once` | Exit after the first match. In normal mode, wait for its delivery outcome before exiting. Useful for scripts and tests. |
| `--verbose` | Add tail-debug lines to stderr. |
| `--version` | Print the version and exit. |

Examples:

```bash
# Test patterns against a fixture log without notifying
log-notify --config ./config/log-notify.toml --dry-run --verbose

# One-shot check
log-notify --config ./config/log-notify.toml --dry-run --once

# Normal session service
log-notify --config ~/.config/log-notify/log-notify.toml
```

## Configuration

The config is TOML. Regexes are compiled and validated at startup. A bad config
is a loud startup failure: the process exits non-zero with the file, line, and
reason. Silent misconfiguration is the worst failure mode for a notifier.

### Default config

The repository ships `config/log-notify.toml` with the FeralOS security-stack
sources. The config is data: add, remove, or edit sources in TOML without
changing code. The supplied patterns were validated against the target logs; if
a log format changes later, fix only the config file.

```toml
# /etc/log-notify/log-notify.toml

[general]
line_cap_bytes = 8192
dropped_log_max_bytes = 1048576
dropped_log_backups = 3

[[source]]
path = "/var/log/auth.log"
pattern = 'sshd.*(Accepted|Failed password)|session opened for user'
summary = "accesso al sistema"
body    = "{line}"
urgency = "normal"
cooldown_secs = 30

[[source]]
path = "/var/log/sudo.log"
pattern = 'COMMAND='
summary = "sudo command"
body    = "{line}"
urgency = "normal"
cooldown_secs = 0

[[source]]
path = "/var/log/firewall.log"
pattern = 'fw-(drop|invalid) '
summary = "firewall blocked packet"
body    = "{line}"
urgency = "normal"
cooldown_secs = 300
queue_capacity = 5

[[source]]
path = "/var/log/fail2ban.log"
pattern = ' Ban [0-9]+\.[0-9]+\.[0-9]+\.[0-9]+ '
summary = "fail2ban ban"
body    = "{line}"
urgency = "normal"
cooldown_secs = 60
queue_capacity = 10

[[source]]
path = "/var/log/clamav/clamd.log"
pattern = ' FOUND$'
summary = "clamav detection"
body    = "{line}"
urgency = "critical"
cooldown_secs = 0

[[source]]
path = "/var/log/dinit/tracee.log"
# FeralOS default source; edit or remove without code changes
pattern = '"signature"'
summary = "tracee detection"
body    = "{line}"
urgency = "critical"
cooldown_secs = 30

[[source]]
path = "/var/log/aide/aide.log"
pattern = '^(added|removed|changed): '
summary = "aide file change"
body    = "{line}"
urgency = "normal"
cooldown_secs = 0

[[source]]
path = "/var/log/audit/audit.log"
pattern = ' type=\S+ msg=.*key="(identity|sudoers|time-change|modules|system_init|sshd_config)"'
summary = "auditd watch hit"
body    = "{line}"
urgency = "critical"
cooldown_secs = 30
```

### Source fields

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `path` | yes | — | Absolute path to a regular log file. Non-regular files are rejected at startup. |
| `pattern` | yes | — | Rust `regex` syntax. Compiled at startup; an invalid regex is a config error. |
| `summary` | yes | — | Notification title. Supports `{line}` and named capture groups such as `{name}`. |
| `body` | no | empty | Notification body. Supports the same placeholders as `summary`. |
| `urgency` | no | `normal` | `low`, `normal`, or `critical`. |
| `cooldown_secs` | no | `0` | After a notification, suppress further matches from the same source for this many seconds. `0` disables suppression. |
| `queue_capacity` | no | `10` | Maximum pending notifications for this source, `1..=100`. Overflow drops the oldest event for that source and logs it. |
| `enabled` | no | `true` | Set to false to keep the source in the file but stop tailing it. |

General fields:

| Field | Default | Description |
|-------|---------|-------------|
| `general.line_cap_bytes` | `8192` | Maximum bytes per line, `1..=1048576`. Longer lines are capped before matching. |
| `general.dropped_log` | `$XDG_STATE_HOME/log-notify/dropped.log`, falling back to `~/.local/state/log-notify/dropped.log` | Optional absolute file for dropped events. If unwritable, the daemon logs one warning to stderr and falls back to stderr. |
| `general.dropped_log_max_bytes` | `1048576` (1 MiB) | Rotate the dropped-event log before an append would exceed this size; `0` disables rotation. |
| `general.dropped_log_backups` | `3` | Rotated dropped-event log backups to keep (`.1` newest .. `.N` oldest); `0` truncates in place without backups. |

### Notification urgency

| Config value | D-Bus urgency hint | Expiry |
|--------------|--------------------|--------|
| `low` | `0` | daemon default (`expire_timeout = -1`) |
| `normal` | `1` | daemon default (`expire_timeout = -1`) |
| `critical` | `2` | never expire (`expire_timeout = 0`) |

The notification `app_name` is `log-notify`. The worker remembers the
notification ID for each source and reuses it, so a later event from the same
source updates the existing window instead of stacking a new one. Critical
events always open a new window and do not overwrite a previous critical alert.
The ID resets after a delivery failure or when the source is removed.

## Runtime behavior

- **Start at end of file.** No history replay at startup.
- **Complete lines only.** A partial trailing line stays buffered until `\n`
  arrives. When a line exceeds the cap, the first `line_cap_bytes` are kept, the
  rest is discarded until the newline, and the capped prefix is matched once.
- **Bounded catch-up.** A source reads at most 1 MiB per cycle. Remaining data is
  drained on the next loop without waiting for another inotify event.
- **Truncation marker.** A capped line appends `[truncated]` to the notification
  body, so a clipped excerpt is not mistaken for the full line.
- **Rotation.** Log rotation is external. Use `logrotate` or the service manager;
  `log-notify` never rotates, truncates, or deletes monitored logs. It detects
  copytruncate (shrink) and inode replacement, opens the new file immediately,
  and drains the old inode in bounded batches. Bytes still unread after the old
  inode is closed are not replayed.
- **Notification text.** Log-controlled text is sanitised at every boundary.
  The D-Bus body is escaped only when the daemon advertises `body-markup`;
  otherwise literal text is sent. The summary is plain text. If the capability
  query fails, escaping is used as the safe default.
- **Cooldown per source.** After a notification, suppress further matches from
  that source for its configured window. Default is `60` seconds in the shipped
  config; the schema default is `0`.
- **Bounded queue.** The main loop enqueues events; a dedicated worker sends them.
  Each source holds `10` events by default, maximum `100`. The queue is a single
  JSON file, not an in-memory list: `$XDG_STATE_HOME/log-notify/queue.json`,
  falling back to `~/.local/state/log-notify/queue.json`. When full, the oldest
  pending event for that source is recorded in the dropped-event log before it
  is removed.
- **Queue durability.** The JSON file is the source of truth. Every push and
  acknowledgement writes a temporary file, fsyncs it, renames it over the queue,
  and fsyncs the directory. A power loss leaves the old or the new queue, never a
  partial JSON document. Events are `pending`, `inflight`, or `drop_pending`: an
  event left `inflight` by a crash is logged as `delivery_unconfirmed` on restart
  and is not retried, so a crash does not duplicate it. Queued `pending` events
  survive restart and reload. Events whose source path is gone are dropped with
  reason `source_removed`. A drop record is written and fsynced before the event
  leaves the queue; if that write fails, the event stays queued as
  `drop_pending`. A retry after a lost D-Bus reply can still duplicate one
  notification; exactly-once across a network reply is not possible. Corrupt
  queue JSON is preserved as `queue.json.corrupt` and the daemon starts with an
  empty queue; I/O errors, unsupported versions, and non-regular queue paths
  stay fatal.
- **Notification failures.** The worker retries transient D-Bus errors up to 3
  times with 1 s, 2 s, and 4 s backoff. Each call has a 5 s timeout. A missing
  service or exhausted retries drops the event and logs it. Tailing never waits
  for D-Bus.
- **Dropped events.** Written to `general.dropped_log`, default
  `$XDG_STATE_HOME/log-notify/dropped.log` (falling back to
  `~/.local/state/log-notify/dropped.log`), one line each. Each record is
  flushed and fsynced before the event leaves the queue. The daemon self-rotates
  this file by size (`general.dropped_log_max_bytes`, `general.dropped_log_backups`).
  The file is mode `0600`; symlinks and non-regular files are rejected. If it is
  not writable or cannot be secured, the daemon warns once and uses stderr. If
  an append fails, the line also goes to stderr and the event stays queued as
  `drop_pending` for the next start. If the log is renamed or recreated
  externally, the next record reopens the new file and reapplies mode `0600`.
- **No log replay.** Startup starts each source at the current end of file;
  pre-start log content is not replayed. A matching line read but not yet
  enqueued when the process dies is therefore not recorded. Closing that window
  would require resuming from a durable read offset and replaying log lines; the
  project deliberately rejects that. Pending notifications are different: they
  are persisted in the queue JSON and delivered after restart.
- **Single instance.** An advisory lock at
  `$XDG_RUNTIME_DIR/log-notify.lock`; `XDG_RUNTIME_DIR` must be an absolute
  directory owned by the user with no group/other access. A second instance
  exits with an error.
- **Shutdown.** SIGTERM or SIGINT closes watchers and exits 0.
- **Config reload.** SIGHUP re-reads and validates the config. An invalid config
  keeps the old one and logs the error. Valid changes apply without a restart;
  offsets are preserved for unchanged sources.
- **Logging.** One line when an event is matched, and one line per delivery
  failure or drop. `--verbose` adds tail-debug lines. Dropped events also go to
  the dropped-event log. Do not rely on process exit codes for outcome
  signaling; service managers may swallow them.

## Log rotation

- Monitored logs: rotation is external. `log-notify` handles copytruncate and
  inode replacement after the external rotation. It does not rename, truncate,
  compress, or delete monitored logs.
- Dropped-event log: self-rotated by size. Before an append that would exceed
  `general.dropped_log_max_bytes` (default `1048576`), the daemon shifts
  `dropped.log` to `dropped.log.1`, shifts older backups up to
  `general.dropped_log_backups` (default `3`; oldest dropped), and reopens a
  fresh mode `0600` file. `dropped_log_backups = 0` truncates in place with no
  backups; `dropped_log_max_bytes = 0` disables rotation. Rotation is per-user
  and needs no root or external `logrotate`. If rotation fails, a warning is
  logged and the event is still appended so dropped events are not lost.
  External rename/replace is still detected on the next write.

## Compatibility

`log-notify` works with any freedesktop notification daemon. It does not depend
on a specific desktop environment, notification theme, or compositor.

## Non-goals

- No notification replay from the logs. Pending notifications persist in a JSON
  queue, but pre-start log history is never replayed.
- No database. The queue is one atomic JSON file.
- No compression or deletion of rotated backups; kept backups are bounded by
  `general.dropped_log_backups`. Monitored logs stay externally rotated.
- No GUI.
- No log storage or indexing.
- No filtering beyond per-line regex.
- No multi-user routing; notifications go to the session that is up.
- No remote or syslog input. Files only.

## Development

Layout:

```text
Cargo.toml
rust-toolchain.toml
ci/                CI container image
scripts/           test, static, docs, duplicate, release gates
src/main.rs        CLI parsing and exit code
src/runtime.rs     startup, config state, reload, dispatch, worker lifecycle
src/config.rs      TOML parse and validation, regex compilation
src/tail.rs        inotify tailer: offsets, partial lines, shrink reset
src/notify/        queue, notifier worker, dropped log, zbus backend
src/cooldown.rs    per-source rate limiting
tests/             smoke, pattern, tail, cooldown, config tests
config/            shipped default config
```

Quality gates run inside the CI container; the host toolchain is not used:

```bash
scripts/dev.sh image      # build log-notify-ci:ci
scripts/dev.sh check      # fmt + clippy-driven test gate
scripts/dev.sh static     # typos, shellcheck, shfmt, taplo, actionlint,
                         # zizmor, gitleaks, cargo-geiger, cargo-deny,
                         # cargo-audit, cargo-machete, jscpd, SBOM
scripts/dev.sh docs       # markdownlint-cli2
scripts/dev.sh verify     # static + docs + static-musl release package
```

CI runs the same sequence in a container. The release package is built with
`x86_64-unknown-linux-musl` and must have zero dynamic dependencies.

The notification backend is zbus 6.6 with a dedicated worker. The file-event
backend is the direct `inotify` crate, Linux only.

CI runs the same gates on `ubuntu-latest` with a pinned Rust toolchain. Release
builds are tag-driven and upload the release binary, including the musl target.

See [`tasks/todo.md`](tasks/todo.md) for the ordered implementation tasks and
[`docs/architecture.md`](docs/architecture.md) for the component design.

## Support

- Product contract: [`docs/log-notify-spec.md`](docs/log-notify-spec.md)
- Architecture: [`docs/architecture.md`](docs/architecture.md)
- Decisions: [`docs/decisions/`](docs/decisions/)
- Implementation plan: [`tasks/plan.md`](tasks/plan.md)
- Issue tracker: the repository issue tracker, once the GitHub remote exists.

## Contributing

- Conventional commits: `feat:`, `fix:`, `docs:`, `test:`, `refactor:`,
  `chore:`.
- Run `cargo fmt --check`, `cargo clippy -- -D warnings`, and `cargo test` before
  committing.
- Update `CHANGELOG.md` for notable changes.
- Do not change shipped patterns without real log output as evidence.

## License

ISC. See [`LICENSE`](LICENSE).
