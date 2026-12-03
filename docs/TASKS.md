# Tasks — log-notify

**Milestone**: v0.2.7 released 2026-12-03
**Updated**: 2026-12-03

Canonical task list: [`tasks/todo.md`](../tasks/todo.md).
Implementation plan: [`tasks/plan.md`](../tasks/plan.md).

## Current Sprint

### Todo

None.

### In Progress

None.

### Done

- [x] T1 — Cargo scaffold, toolchain, module skeleton — 2026-11-26
- [x] T2 — Containerized CI gates — 2026-11-26; GitHub Actions run `45864736126` green
- [x] T3 — Config model, TOML parsing, validation — 2026-11-26; 17 tests
- [x] T4 — Pattern and template engine — 2026-11-26; 12 tests
- [x] T5 — Tail core: EOF start, complete lines, partial buffer, line cap — 2026-11-27; 10 tests
- [x] T6 — inotify watch and event loop — 2026-11-27; 8 watch tests
- [x] T7 — Rotation and inode handling — 2026-11-27; covered by watch tests
- [x] T8 — Per-source cooldown — 2026-11-27; 6 tests
- [x] T9 — Bounded queue, notifier worker, zbus backend, dropped log — 2026-11-27; 6 tests
- [x] T10 — CLI, config path resolution, lifecycle — 2026-11-27; 5 CLI tests
- [x] T11 — Lockfile and signal handling — 2026-11-27; 2 lock tests, SIGTERM and second-instance CLI tests
- [x] T12 — Fixture integration tests — 2026-11-27; 2 integration tests + fixtures
- [x] T13 — Default config and config-only behavior — 2026-11-27; all 5 sources matched
- [x] T14 — Release CI and musl artifact — 2026-11-27; tag `v0.1.0`, binary + flake assets
- [x] Project initialization: docs, ADRs, plan, task list, state — 2026-11-26

## v0.2

See [`tasks/v0.2.md`](../tasks/v0.2.md). SIGHUP reload and per-source
`replaces_id` released in `v0.2.0`.

## Backlog

None.

## Done after v0.2.1

- `v0.2.2` review hardening: bounded drain, transactional reload, worker
  lifecycle, notification sanitization, non-regular sources, path identity,
  symlink watches, and regression tests.
- CI image pinned to Alpine 3.24 stable with a non-root runtime user; the three
  tools missing from stable come from edge/testing only, pinned.
- `v0.2.3` restored the full CI tool gate and added the remaining regression
  tests (126 total); tag CI `46637659467` green; flake pinned by `ad48d86`.
- `v0.2.4` added capability negotiation, a retired-inode queue, shared
  replacement IDs across workers, and in-flight timeout logging; tag CI
  `46645630180` green; flake pinned by `14661ae`.
- `v0.2.5` stores the bounded queue in one atomic JSON file; tag CI
  `46669127214` green; flake pinned by `7555aa7`.
- `v0.2.6` adds durable `pending`/`inflight` state; crash-uncertain events are
  logged as `delivery_unconfirmed` and not retried; tag CI `46678103716` green;
  flake pinned by `347f14d`.
- `v0.2.7` writes dropped-event records before queue removal, adds
  `drop_pending`, follows dropped-log rotation, and resets corrupt queue JSON
  from a fixed backup; 138 blocking tests; tag CI `47081404819` green; flake pinned by
  `c183500`.
- `v0.2.2` released 2026-12-01; tag CI `46626862977` green; flake pinned by
  `98d7c9e`.

## Done after v0.2.0

- User-session service files for systemd, dinit, and OpenRC under `packaging/`.
- Release tarball includes `packaging/`; static gate checks the OpenRC script.
- Dedicated group and per-file ACL guidance for log read access.
- `v0.2.1` released 2026-12-01; tag CI `46533160512` green; flake pinned by `17472b7`.

## Out of scope

- Log rotation, compression, or deletion. `logrotate` or the service manager owns
  this for both monitored logs and the dropped-event log.

## Known Issues

| Issue | Status | Workaround |
|-------|--------|------------|
| Session-memory scripts fail on this host with Nix libc relocation errors | Open | Use context-mode `ctx_*` tools and `state/session-state.json` |
| `/var/log/log-notify.log` may not be writable by a user service | Open | Daemon warns once and falls back to stderr; service unit can grant access or set `general.dropped_log` |
| Queue state directory may be unavailable | Open | Queue defaults to `$XDG_STATE_HOME/log-notify/` or `~/.local/state/log-notify/`; startup fails loudly if it cannot be opened |
| Reload drain can overlap an in-flight delivery | Accepted | ADR-0013; shared delivery state prevents duplicate replacement IDs |
| Crash between a match and the queue write | Accepted | No-replay policy: every start begins at end of file; the line stays only in stderr |
| Dropped-event log growth | Accepted | External `logrotate` owns retention; the queue itself is bounded |

---

*Update at session start and end. Full task detail lives in `tasks/todo.md`.*
