# Project Context

`log-notify` — single-binary Linux daemon that tails configured log files,
matches per-source regexes, and emits freedesktop desktop notifications through
D-Bus. It is a notifier, not a security control.

**Stack:** Rust stable (edition 2024), Linux only. inotify-driven, no polling.
D-Bus `org.freedesktop.Notifications` via zbus 6.6. TOML config, Rust `regex`
patterns. Main loop never calls D-Bus; a bounded queue and a dedicated notifier
worker isolate delivery.

**State:** v0.2.2 released (2026-12-01); review hardening is on `main`.
Canonical work list: `tasks/todo.md`.

## Project Structure

```text
src/                 Rust implementation
src/main.rs          CLI parsing and exit code
src/runtime.rs       startup, config state, reload, dispatch, worker lifecycle
src/config.rs        TOML parse and validation, regex compilation
src/tail.rs          file offsets, partial lines, shrink reset, fingerprints
src/watch.rs         inotify watches, ancestor/symlink resolution, rotation drain
src/notify/          notification queue, worker, dropped log, zbus backend
src/cooldown.rs      per-source rate limiting
tests/               smoke, pattern, tail, cooldown, config tests
config/              shipped default config
packaging/           user-session service files for systemd, dinit, OpenRC
ci/                  CI container image
scripts/             test, static, docs, duplicate, release gates
flake.nix            Nix package from the pinned release tarball
nix/binary.nix       version/url/sha256 pinned on tag
docs/                spec, architecture, ADRs, project and task docs
docs/decisions/      Architecture Decision Records
tasks/               implementation plan and ordered task list
state/               session state
```

The repository was created from an OpenCode template. Files used by the agent
harness (`package.json`, `.opencode/`, `.agents/`, `.githooks/`, `scripts/`,
`references/`) stay. Project code goes only under `src/`.

## Commands

Containerized gates (host toolchain is not used):

```bash
scripts/dev.sh image      # build log-notify-ci:ci
scripts/dev.sh check      # fmt + clippy-driven test gate
scripts/dev.sh static     # full static analysis
scripts/dev.sh docs       # markdownlint-cli2
scripts/dev.sh verify     # static + docs + static-musl release package
nix build                 # flake package from the pinned musl tarball
```

Direct commands for a host with Rust:

```bash
cargo build --release
cargo fmt --check
cargo clippy -- -D warnings
cargo test
```

Runtime:

```bash
log-notify [--config PATH] [--dry-run] [--once] [--verbose] [--version]
```

## Quality Requirements

- Config and regex validation fail loud: file, line, reason, non-zero exit.
- Every notification failure is logged truthfully; never retry-spam.
- Main loop never blocks on D-Bus. Per-source queues are bounded (`10` default,
  `100` max); overflow and terminal delivery failures go to the dropped-event
  log. A drop record is written and fsynced before the event leaves the queue.
- The queue is a single atomic JSON file under
  `$XDG_STATE_HOME/log-notify/queue.json` (fallback
  `~/.local/state/log-notify/queue.json`), not an in-memory event list. Events
  are `pending`, `inflight`, or `drop_pending`; a crash leaves at most an
  `inflight` event, logged as `delivery_unconfirmed` and not retried. A crash
  does not duplicate a notification. If a drop record cannot be written, the
  event stays as `drop_pending` and is retried on the next start.
- Queue files are mode `0600`, written via temp file + fsync + rename + directory
  fsync. Corrupt queue JSON is preserved as `queue.json.corrupt` and startup
  continues with an empty queue. I/O errors, unsupported versions, and
  non-regular queue paths stay fatal.
- Rotation drains the old inode in bounded batches; the new file opens
  immediately. A missing source keeps its fd and drains on recreation.
- Notification text is untrusted: escape markup and strip control/bidi
  characters at the D-Bus and terminal boundaries.
- Reload is transactional: new sources are opened first; failure keeps the old
  watcher, config, and worker. Worker joins are bounded; panic wakes shutdown.
- Config paths must be absolute; sources must be regular files; duplicate and
  dropped-log aliases are rejected by normalized path and open identity.
- Unit tests cover config, pattern substitution, tail/rotation, cooldown, queue
  overflow, retry, and dropped-event logging.
- No notification daemon in tests: use a notifier trait or `--dry-run`.
- Run fmt, clippy, and tests before committing.
- Update `CHANGELOG.md` for notable changes; never use this file as a changelog.

## Artifacts and Temp Files

All artifacts and temp files — build output, test results, scan reports, logs —
go under `artifacts/<tool-or-task>/` (for example
`artifacts/tests/2026-11-26T1200/`). One subfolder per tool, agent, or run. Never
write host `/tmp` or outside the workspace. `artifacts/` is gitignored; only
`.gitkeep` is tracked. Keep the last 3 versions per artifact subfolder.

## Docs

- `docs/log-notify-spec.md` — source spec and product contract
- `docs/architecture.md` — components, data flow, failure modes
- `docs/decisions/` — ADRs and rationale
- `docs/PROJECT.md` — vision, users, metrics, risks
- `docs/TASKS.md` — milestone summary; canonical list is `tasks/todo.md`
- `tasks/plan.md` — implementation plan and resolved decisions
- `docs/global-setup.md`, `docs/update.md`, `docs/repo-setup.md` — harness docs

## Boundaries

- **Always:** read logs only; start at end of file; compile and validate all
  regexes at startup; keep the daemon useful without a notification service;
  keep the main loop free of D-Bus calls; update plan/state when a decision
  changes.
- **Ask first:** add or replace dependencies; change the notification backend;
  change queue capacity or dropped-log defaults; change shipped default
  patterns; change config schema; change CI or release configuration.
- **Never:** add native tool hooks; add notification replay from log history;
  rotate, truncate, compress, or delete logs (logrotate owns that); write to
  monitored logs; install service files as root system services; guess log
  patterns without real output; commit secrets; make config errors silent; let a
  D-Bus call block tailing.
