# Changelog

All notable changes to this project are documented in this file (Keep a Changelog format, newest first). Policy: `.opencode/rules/workflow.md`.

## [0.3.0] — 2027-01-01

### Added

- `--validate` parses and validates the selected config (TOML, regex, templates,
  bounds, duplicate paths, dropped-log checks), prints `log-notify: config
  valid`, and exits without opening log files, creating state, or starting the
  daemon. Invalid configs exit nonzero with the path/line/reason error.

## [0.2.15] — 2027-01-01

### Added

- **Per-user config override (`$XDG_CONFIG_HOME` wins)**: default lookup now
  tries `$XDG_CONFIG_HOME/log-notify/log-notify.toml` (absolute; fallback
  `$HOME/.config/log-notify/log-notify.toml`) FIRST, then
  `/etc/log-notify/log-notify.toml`. A user file overrides the packaged system
  default; remove it to return to `/etc`. `--config` still overrides both.
- **Self-rotation for the dropped-event log**: the user-owned
  `dropped.log` under `$XDG_STATE_HOME` (not reachable by system `logrotate`)
  is now size-rotated by the daemon. New `[general]` keys
  `dropped_log_max_bytes` (default `1048576` = 1 MiB; `0` disables) and
  `dropped_log_backups` (default `3`; `0` truncates without backups): before an
  append would exceed the cap the file shifts to `.1`..`.N` (oldest dropped,
  mode `0600`) and reopens fresh; external rotation is still detected; a failed
  rotation logs a warning and appends anyway so dropped events are not lost.
  Config validation bounds the new keys; shipped `config/log-notify.toml`
  carries the defaults explicitly.

### Security

- **zbus 6.9.0 → 6.12.0** (`cargo update -p zbus`): fixes RUSTSEC-2026-0740
  (oversized/invalid D-Bus messages can exhaust memory or drop the bus
  connection) and RUSTSEC-2026-0752 (object-tree deadlock on property lookup).

## [0.2.13] — 2026-12-21

### Fixed

- **The daemon works even when a watched log (and its directory) does not exist yet.** Two stacked fixes, both measured in the FeralOS harness (run `2026-12-21T01-09-52Z`, Alpine 3.25: auditd segfaulted at boot, `/var/log/audit` was never created, the nearest ancestor `/var/log` is hardened 0750 root and unreadable by the user-session daemon):
  1. `Watcher::new` turned the "no inotify watch on any source directory" state into a fatal `CannotWatch` ("cannot watch any ancestor of /var/log/audit/audit.log", exit 1 ×3). It now warns and leaves the source deferred.
  2. A deferred source without a watch can never be woken by an event, so it would have stayed deferred until a reload/restart. `wait` now polls with a timeout (`DEFERRED_RETRY_SECS` = 5 s, only while such sources exist — zero cost otherwise) and on every timeout re-arms the watch and retries the open, so the source attaches BY ITSELF the moment the file appears. Unit test: `unwatched_deferred_source_attaches_on_the_retry` (simulates the unwatchable ancestor by dropping the watches, asserts the attach without any inotify event).

## [0.2.12] — 2026-12-20

### Fixed

- **The actual startup path now defers unreadable sources too** — 0.2.11 fixed `reconfigure()` (the reload path), but startup goes through `Watcher::new` → `add_source` → `open_tailer`, which still had the strict catch-all (`Err(error) => Err(error)`): a source that EXISTS but is unreadable at session start still killed the daemon. Measured live in the FeralOS harness (run `2026-12-20T17-42-06Z`, daemon 0.2.11 on the target): the same audit.log EACCES, the same exit 1 ×3. `open_tailer` now defers every open error the way the runtime re-open path already does; non-open errors (invalid line cap, not a regular file) stay fatal.

## [0.2.11] — 2026-12-20

### Fixed

- **Startup no longer dies on one unreadable source** — `reconfigure()` treated every non-`NotFound` open failure as fatal (`Err(error) => return Err(error)`), so a watched log that exists but is not readable at session start aborted the whole daemon (exit 1, dinit `restarting too quickly`). Measured live in the FeralOS harness (run `2026-12-20T16-42-08Z`): auditd created `/var/log/audit/audit.log` before the first user session, the boot-time group grant (`log_group` + SIGHUP) had not landed yet, and the daemon hit `Permission denied (os error 13)` on its very first open — three restarts, then it stayed down (`log-notify.user` crash = the `niri_user_dinit_runtime` + `user_dinit_no_crash` FAILs). The runtime re-open path was ALREADY lenient (warn + defer); startup now matches it: open errors other than missing files defer the source with a warning and the existing reattach machinery retries whenever the file becomes statable or is written again. Non-open errors (invalid line cap, not a regular file) stay fatal.

## [0.2.10] — 2026-12-20

### Fixed

- Collapsed the doubled `pub(crate) pub(crate) mod queue;` the 0.2.9 tag shipped (repeated-substring edit; still a parse error). Content identical to `c6197de`.

## [0.2.9] — 2026-12-20

### Fixed

- `mod queue` made `pub(crate)`: E0603 — the dropped-log default resolver references `DEFAULT_QUEUE_DIR` from config.rs (follows 0.2.8).

## [0.2.8] — 2026-12-20

### Fixed

- **Dropped-log default moved to the user state dir** — `DEFAULT_DROPPED_LOG` was the system path `/var/log/log-notify.log`, but the daemon is a USER-session service (never root): every deployment logged `cannot open dropped log: Permission denied; using stderr` and the dropped-event record was lost. Now resolves like the queue dir: `$XDG_STATE_HOME/log-notify/dropped.log`, then `$HOME/.local/state/log-notify/dropped.log`, system path as last resort; `DroppedLog::open` creates the state directories. (028917e)

## [0.2.7] — 2026-12-03

### Release

- Tag `v0.2.7` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `47081404819` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `c183500`.

### Fixed

- Dropped-event records are written and fsynced before the event leaves the queue. Previously the queue was saved first: a crash between the save and the log write could remove an `inflight` event without recording it.
- If a dropped-event append fails, the line also goes to stderr and the event stays queued as `drop_pending`. The next start retries the record with the same reason.
- Queue push failures (unreadable or unwritable queue) record the new event as `storage_failed` instead of only printing to stderr.
- Queue overflow no longer evicts an in-flight event. When only in-flight events remain, the new event is recorded as `queue_full`.
- The worker acknowledges a terminally dropped event only after its record is durable. Otherwise it stops with an error and the event is retried on the next start.
- The dropped-event log follows rename rotation: the next record reopens the new file and reapplies mode `0600`. If the new file is not present yet, the line goes to stderr and the event is retained.
- Corrupt queue JSON at startup is preserved as one fixed `queue.json.corrupt` backup (overwritten on each reset) and the daemon starts with an empty queue. Other queue errors stay fatal.
- A newly created dropped-event log fsyncs its directory entry.
- Updated the transitive `pin-project-lite` dependency to `0.2.19`; `0.2.18` was yanked.

### Tests

- Added overflow-in-flight, corrupt-queue `storage_failed`, dropped-log rotation, corrupt-queue reset, backup overwrite, and no-reset-on-I/O/version coverage; 138 tests total.

## [0.2.6] — 2026-12-01

### Release

- Tag `v0.2.6` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `46678103716` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `347f14d`.

### Changed

- Queue items now carry `pending` or `inflight` state. Before delivery the worker durably marks the item `inflight`; after delivery it acknowledges and removes it.
- A crash can leave an `inflight` item, but it is never retried. The next start logs it as `delivery_unconfirmed` and removes it. A crash therefore cannot duplicate a notification; the uncertain event can be lost, but never silently.
- Queue JSON remains backward compatible: items without a state default to `pending`.
- A retry after a lost D-Bus reply can still duplicate one notification; exactly-once across a crash and a network reply is not achievable without receiver-side transaction support.

### Tests

- Added `delivery_unconfirmed` restart coverage; 130 tests total.

## [0.2.5] — 2026-12-01

### Release

- Tag `v0.2.5` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `46669127214` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `7555aa7`.

### Added

- One atomic JSON queue file at `$XDG_STATE_HOME/log-notify/queue.json` (fallback `~/.local/state/log-notify/queue.json`). The file is the only queue source; event bodies are not kept in an RAM list.
- Queue writes use temp file + fsync + rename + directory fsync, mode `0600`, with symlink rejection.
- At-least-once delivery: worker peeks, delivers, then acknowledges. Crash after delivery can duplicate one event, never silently lose it.
- Persisted events are remapped by source path; removed sources are dropped with reason `source_removed`.
- SIGTERM/SIGINT leave pending events on disk for the next start.

### Tests

- Queue persistence and reopen, source remapping, atomic file mode, and updated worker/queue tests; 129 total.

## [0.2.4] — 2026-12-01

### Release

- Tag `v0.2.4` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `46645630180` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `14661ae`.

### Added

- Notification capability negotiation: `GetCapabilities` caches `body-markup`; escaped body when supported, literal sanitized body when explicitly unsupported, safe escaping when unknown.
- Retired-inode queue: up to four old inodes per source, so rapid successive rotations are drained instead of skipping an intermediate.
- Shared delivery state across reloaded workers: one replacement-ID map and one delivery gate prevent duplicate notifications from split worker state.
- In-flight event logging when a worker join times out; panic paths already log the event.

### Tests

- Shared replacement IDs across two workers, plus the 128-test suite.

## [0.2.3] — 2026-12-01

### Release

- Tag `v0.2.3` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `46637659467` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `ad48d86`.

### Added

- Missing regression coverage: new-file lines during retired-inode drain, multi-batch drain across reload, missing-source reload, line-cap reload, `[truncated]` output, retry cancellation, hardlink source aliases, symlink source aliases, and lock runtime-directory safety.

### Fixed

- Reject source hardlink aliases at startup and reload by file identity.
- Log the in-flight event when a notifier panics, then stop the worker with a non-zero exit path.
- Restore the full CI gate: `cargo-geiger`, `cargo-machete`, and `gitleaks` from edge/testing only, pinned to exact versions; Alpine 3.24 base remains digest-pinned and non-root.
- `cargo-geiger` parser failures on a dependency are reported but do not replace the blocking compile-time `forbid(unsafe_code)` gate.

## [0.2.2] — 2026-12-01

### Release

- Tag `v0.2.2` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `46626862977` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `98d7c9e`.

### Fixed

- Bound retired-inode rotation drain to `READ_BUDGET_BYTES` and a line cap per wake; open the new file immediately and keep the old tailer in a draining state. A missing/recreated source no longer drops unread old-inode lines.
- Reject non-regular sources (FIFO, directory, device) with a typed error; open with `O_NONBLOCK` and `fstat` so startup and rotation cannot block. Apply the same rule to the dropped-event log.
- Make reload transactional: pre-open new sources, return a typed error, and keep the old watcher/config on failure. Reload now drains the old worker instead of discarding queued notifications.
- Bound worker joins on shutdown/reload and make retry sleeps cancellation-aware. Catch worker panics, wake the main loop, and exit non-zero so the service manager restarts.
- Escape notification summary/body for D-Bus markup and replace control/bidi characters; sanitize stderr and dry-run output. Dry-run reload no longer creates the dropped log.
- Keep a runtime-wide worker-panic flag so a worker retired by reload or a join timeout still exits non-zero. `wait()` polls shutdown/reload before returning a line batch, so a firehose source cannot starve control signals.
- Require absolute source and dropped-log paths; normalize/canonicalize duplicate and collision checks. Compare the dropped log's dev/ino against source paths and recheck open source identities.
- Open the dropped log with `O_NOFOLLOW`; secure it only after the alias check, so a rejected hardlink does not chmod a monitored log. Symlinked dropped logs and chmod failures fall back to stderr.
- Reload preserves the pending drain schedule and matches sources by canonical path, so a spelling change does not reopen at EOF.
- Retry reads on `EINTR`; return an error instead of spinning on poll `ERR`/`HUP`/`NVAL`; fix the zero-length fingerprint baseline.
- OpenRC refuses a root start; the systemd user unit sets `ConditionUser=!root`; the lock refuses symlinks and unsafe runtime directories.
- CI image is Alpine 3.24 pinned by digest, with stable package versions, a non-root user, and exact pinned `cargo-geiger`/`cargo-machete`/`gitleaks` from edge/testing only (no global edge repo).

### Tests

- Added drain-budget, delete/recreate unread, FIFO/directory rejection, dropped-log mode/FIFO, symlink-target watch, config alias, zero fingerprint, worker panic/cancellation/replaces-ID, `--once` no-bus, dry-run dropped-log, and sanitized-summary tests.

## [0.2.1] — 2026-12-01

### Release

- Tag `v0.2.1` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `46533160512` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `17472b7`.

### Added

- User-session service files for systemd, dinit, and OpenRC under `packaging/`, with install and enable instructions.
- Log access guidance for user services: dedicated group or per-file ACL, directory traversal, and `logrotate` create permissions.
- Release tarball includes `packaging/`; the static gate checks the OpenRC script.

### Changed

- Review hardening: extracted daemon orchestration into `Runtime`, trimmed Cargo features, bounded per-cycle reads, added truncate/refill fingerprinting, drained old inodes on replacement, rejected duplicate source paths and dropped-log collisions, capped line size, kept queue I/O outside its mutex, added cancellation-aware shutdown, preserved workers across compatible reloads, and made `--once` report delivery failure.
- Critical notifications bypass `replaces_id` so they do not overwrite earlier critical alerts.
- Notify split into `types`, `dropped`, `queue`, `worker`, `backend`, and `util` modules.
- Log rotation is explicitly external: `logrotate` or the service manager owns retention for monitored logs and the dropped-event log.

### Tests

- Added duplicate path, dropped-log collision, line-cap maximum, read-budget, truncate/refill, old-inode drain, queue-stop, and replacement-ID tests.

## [0.2.0] — 2026-11-30

### Release

- Tag `v0.2.0` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `46476421470` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `92f9b83`.

### Added

- SIGHUP config reload: reload pipe in the existing `poll` set, revalidation, old config kept on error, offset-preserving watcher reconfigure, worker/queue rebuild, cooldown window updates.
- Per-source `replaces_id` reuse: worker remembers the notification ID per source, updates the existing window, resets on transient failure or source removal.

### Changed

- Watcher gains `Wake::Reload`, `ReloadHandle`, and `reconfigure`; `Tailer` can update the line cap without losing the offset.
- `Notifier::notify` now takes `replaces_id` and returns the assigned notification ID.

### Tests

- 6 CLI tests (including SIGHUP reload), 11 watcher tests, 7 cooldown tests, 7 notify tests.

## [0.1.0] — 2026-11-27

### Release

- Tag `v0.1.0` published: static musl tarball + sha256 and Nix flake source + sha256.
- Tag CI `46040580232` green: verify, release, and Nix jobs.
- `nix/binary.nix` pinned on main by commit `18acb9d`.

### Added

- Project initialization for `log-notify`: README with CLI and config reference, project context, domain vocabulary, architecture, roadmap, project brief, implementation plan, and ordered task list.
- ADRs 0001–0008: ADR process, Rust daemon, read-only log relay, zbus 6.5 backend, TOML fail-loud config, ISC license, SIGHUP reload deferred to v0.2, and bounded notification queue.
- `state/session-state.json` now tracks log-notify goals, decisions, risks, and next actions.
- Containerized CI adapted from Ursine: one verify job, Alpine CI image, test gate, static analysis, docs lint, duplicate gate, SBOM, and tag-driven static-musl release package.
- Rust scaffold: `Cargo.toml`, `rust-toolchain.toml`, module skeletons, `--version` smoke test, and the shipped default config.
- T3 config layer: serde/toml schema with `Spanned` errors, documented defaults, queue capacity range, source validation, default path resolution, and 14 tests.
- T4 pattern engine: compile regexes once at load, `{line}` and named captures, `{{`/`}}` literals, and config-load errors with precise spans; 12 tests.
- T5 tail core: EOF start, partial-line buffering, capped long lines with truncation flag, lossy UTF-8, file identity/offset tracking, and 10 tests.
- T6/T7 watcher: inotify ancestor-directory watches, poll plus shutdown pipe, missing/intermediate sources, copytruncate reset, inode reopen, delete/recreate, multi-source indices, and 8 tests.
- T8 cooldown: per-source monotonic windows with injected `Instant`, inclusive boundary, zero disables, and 6 tests.
- T9 delivery: bounded per-source queue, worker thread, dropped-event log, zbus 6.5 `block_on`, 5 s method timeout, 3 retries at 1/2/4 s, dry-run notifier, and 6 tests.
- T10 CLI: clap flags (`--config`, `--dry-run`, `--once`, `--verbose`, `--version`), active-source mapping, dry-run/once lifecycle, watcher warnings, worker startup/shutdown, and 3 CLI tests.
- T11 lifecycle: `flock` single-instance lock with XDG fallback, SIGTERM/SIGINT shutdown through the watcher pipe, SIGHUP ignored, second-instance and SIGTERM CLI tests.
- T12/T13 fixtures: representative fail2ban, clamav, tracee, aide, and auditd lines; shipped config loads and every source pattern matches. No tool-specific logic in Rust.
- T14 release workflow: containerized tag build, static musl tarball with sha256, GitHub release upload, and quality gates before packaging. Local package verification passes; tag publish pending approval.
- T14 Nix flake: pinned static-musl package, PR/main lint + eval job, tag-time `nix/binary.nix` pin, and flake source attachment to the release.
- Local container entry point `scripts/dev.sh` with the same gates as CI.

### Changed

- Replaced skea-store template content in `AGENTS.md`, `CONTEXT.md`, `ROADMAP.md`, `docs/PROJECT.md`, and `docs/TASKS.md`.
- Resolved v0.1 behavior decisions: missing-source warning and ancestor watch, lossy UTF-8, XDG fallback, direct inotify 0.11.x, edition 2024, first-match `--once`, config paths, `replaces_id` deferral, and generic config-only sources.
- Switched notification delivery to zbus 6.5 with a dedicated worker, bounded per-source queue (default 10, max 100), 3 retries with 1/2/4 s backoff, 5 s method timeout, and dropped-event log at `/var/log/log-notify.log` with stderr fallback.
- Recorded the initial documentation-only scope; the Rust scaffold and CI are now in place.

### Notes

- License decision: ISC, copyright skea999 (user choice 2026-11-26).
- Default config is validated data; changing sources or patterns needs only a TOML edit.
- Public remote created: `https://github.com/skea999/log-notify`; first documentation commit pushed.
- GitHub Actions `verify` run `45864736126` is green on `main`; the release job is tag-gated.
- Template harness files (`package.json`, `.opencode/`, `.agents/`, `scripts/`, `references/`) are intentionally kept; project code goes under `src/`.

## [Unreleased] — 2026-11-25

### Added

- `start-project` primary agent: new-project documentation bootstrap chain (`interview-me` → `spec-driven-development` → `planning-and-task-breakdown` → `project-bootstrap` → `adr` → `api-documentation` → `grill-with-docs`); registered in `docs/agents-guide.md` and `.opencode/rules/start-project.md`.

### Changed

- Trimmed always-loaded `AGENTS.md` to artifacts, docs pointers, and deferred decisions; moved workflow/direct/changelog into `.opencode/rules/workflow.md`, agent/skill provenance into `docs/agents-guide.md` and `docs/update.md`, and git-hook setup into `docs/repo-setup.md`.
- Moved session-memory commands out of always-loaded `AGENTS.md` into conditionally injected `.opencode/rules/session.md` (keywords include `commit`, `push`, `tag`).
- Moved the new-project start workflow out of always-loaded `AGENTS.md` into conditionally injected `.opencode/rules/start-project.md`.
- Moved container execution policy and docker/compose/helm hardening out of always-loaded `AGENTS.md` and `coding-standards` into `.opencode/rules/containers.md`, injected only on container/CI/test context.
- Removed the per-agent `steps` cap from every `.opencode/agents/*.md` frontmatter; agents now run without an explicit model-step limit.

### Fixed

- Pre-commit hook passed patterns starting with `-` as grep options; added `--` so the private-key regex actually runs instead of silently erroring.
- agents-opencode plugin failed to load on OpenCode v2.3.0 (`PluginModule.LoadError: Plugin must export a default definition`): `.opencode/` pack regenerated 2.6.0 → 4.3.5 with `--target v2`. Plugin now uses `export default`; installer removed the retired `agents-opencode` entry from the `opencode.json` plugin array.
- Agent split: pack `researcher` is installer-managed again (manifest entry restored) and the custom Context7 agent is preserved as `.opencode/agents/custom-researcher.md` (V2 frontmatter, agent map + orchestrator allowlist, kept out of the manifest).
- Manifest `rootDir` corrected from the stale `skea-store` path to this repository.
- `ctx_doctor` now passes every check: context-mode `2.0.0-next.40` → `2.2.3`, plugin hooks + `mcp.context-mode` tools configured by official `context-mode setup`, global config renamed `opencode.jsonc` → `opencode.json` (doctor reads only that filename).

### Changed

- Harness refreshed per `docs/update.md`: caveman + cavecrew reinstalled globally; generated duplicate V1 `plugin` key merged into the V2 `plugins` array; cavecrew agents re-downloaded.
- Universal skills updated with `npx skills update` (24 refreshed). Upstream-deleted `improve-codebase-architecture` kept locally.
- Template agent packs `quality` + `security` reinstalled (10 agents). Nested `devtools/`/`security/` outputs promoted to flat `.opencode/agents/` and nested dirs removed, keeping one copy per agent and matching the orchestrator allowlist.
- OpenCode CLI stays 2.3.0: `nix profile upgrade opencode` reports no newer nixpkgs build (npm has 2.4.1, but the host installs via nix).
- `AGENTS.md` / `docs/agents-guide.md`: Tab-selectable agent and user-created list now name `custom-researcher`; pack `researcher` documented as managed subagent.
- `docs/global-setup.md`: context-mode section rewritten for 2.2.3 (plugin hooks + MCP tools, `opencode.json` filename, official setup CLI); version snapshot updated.

## [Unreleased] — 2026-10-16

### Changed

- opencode: removed static `model` overrides from `code-reviewer`, `information-scan`, `vulnerability-scan` in `opencode.json` — all agents and subagents now use the model selected in opencode (no agent md file carried a model override). Verified in merged config: zero agents with model override.
- opencode permissions (global + project): everything allowed except privilege escalation — `sudo`/`sudo *`/`doas`/`doas *` bash patterns denied (doas included: it is Alpine's sudo-equivalent). Verified in merged config.
- ast-grep installed globally on the host (`apk`, Alpine pkg v0.28.1 — npm/GitHub ship gnu-only builds, no musl; project-local npm install impossible on this host). Agent skill installed globally (`~/.agents/skills/`: `ast-grep` + `ast-grep-outline` — opencode loads that dir natively). Preference rules in global `AGENTS.md` (`ast-grep-begin` block). Documented in `docs/global-setup.md` §4.
- `context-mode` v1.0.169 installed as a GLOBAL plugin (`~/.config/opencode/opencode.jsonc` plugin array; never `mcp.context-mode` — both together register zero `ctx_*` tools). Routing note added to global `AGENTS.md` (`context-mode-begin` block). Verified in merged config; live check = `ctx stats` in a session.
- `compaction: {auto: true}` restored in global config (accidentally dropped during the context-mode config rewrite).
- `docs/global-setup.md` rewritten: version snapshot (opencode 1.15.10, agents-opencode 2.6.0, skills split project/global, context-mode 1.0.169, ast-grep 0.28.1), context-mode + ast-grep sections, stale caveman patching caveats removed (upstream fixed), memory-plugin evaluation notes (agentmemory rejected — V2/Windows-only; mathew-cf rejected — global store; opencode-memory-pro parked as per-project candidate).
- Rules/workflows synced with v2.6.0 agents and updated skills: `rules/workflow.md` skill-chain now includes `decision-grounding` (planning), `code-change-impact` (pre-implementation blast radius), `security-audit` (security lens), `adr` (architecture docs); agent-chain notes `@review` lens dispatch (Pattern 8) and full review parallel set. `AGENTS.md` Direct path lists exactly the Tab-selectable agents and points to `decision-grounding`/`adr` skills.
- `opencode.json`: orchestrator can now delegate to `legacy-modernizer`, `compliance-auditor`, `smart-contract-auditor`.
- `docs/agents-guide.md`: restructured — "drive directly" (Tab: `plan`, `build`, `codebase`, `planner`, `legal-advisor`, `researcher`, `blogger`, `em-advisor`, `orchestrator`) vs "subagents" (dispatched via `task`, not user-callable). Old doc wrongly said all agents were `@name`-invocable.
- Harness updates (per `docs/update.md`): universal skills updated (41 checked via `npx skills update`), agents-opencode package updated to v2.6.0 (47 files), caveman + cavecrew global components reinstalled (22 skills, new `ultracave`/`megacave` commands), template agents reinstalled (quality + security packs).
- Upstream cavecrew agent files no longer need the `tools`-object or `hidden: true` fixes from `docs/global-setup.md` — frontmatter now uses `mode: subagent` and no `tools` array.
- `.opencode/.agents-opencode-manifest.json`: removed `researcher.md` entry — user-created agent, must not be overwritten by `npx agents-opencode --update`.
- Harness policy: container-only execution — CI pipelines, code tests, deduplication, security checks (secrets/PII/SAST/vuln), and dependency checks run inside containers only. The host is never touched.
- Harness policy: all artifacts and temp files (build output, test results, scan reports, logs) go under `artifacts/<tool-or-task>/`, which is fully gitignored. Host `/tmp` is never used.
- Harness policy: container/compose volumes must map into `artifacts/` only; never mount host `/tmp` or paths outside the workspace.
- Harness policy: keep only the last 3 artifact versions per subfolder; prune older runs to avoid filling the host disk.
- `AGENTS.md` no longer receives change logs — `CHANGELOG.md` is the single source for notable changes.

### Fixed

- `researcher` agent restored from git after v2.6.0 update overwrote the custom version (manifest had it listed as managed).
- Template agents pack installed into `.opencode/agents/devtools/` and `.opencode/agents/security/` subdirs, which opencode does not load — the 3 new agents (`legacy-modernizer`, `compliance-auditor`, `smart-contract-auditor`) were invisible. Promoted them to flat `.opencode/agents/`, removed the pack dirs (7 remaining files were byte-identical duplicates of manifest-managed agents).
- `.gitignore`: `!artifacts/.gitkeep` negation did not work (`artifacts/` excluded the whole dir); now `artifacts/*` + `!artifacts/.gitkeep` — verified with `git check-ignore`.
- `.gitignore`: env pattern now `.env*` + `!.env.example` (previously `.env.development`/`.env.production` were not ignored).
- `.githooks/pre-commit`: removed host-side `npx lint-staged` (violated container-only policy); hook keeps only the pure-bash secrets/PII scan.

### Removed

- Stale skill reference files replaced upstream (old checklists/`.gitkeep` files under `.agents/skills/`).

### Docs

- `docs/agents-guide.md`: added the 3 new agents, updated `@review` (lens briefs) and `@em-advisor` (meetings instructions) descriptions.
- `AGENTS.md`: added Changelog Policy, Container-Only Execution, Artifacts and Temp Files, Artifact Retention sections; caveman-style pass on the new policy sections (wording only, rules unchanged).
- `handoff/latest.md`: milestone log now points to `CHANGELOG.md` instead of `AGENTS.md`.

### Notes

- Upstream deleted skill `improve-codebase-architecture` (from `anomalyco/opencode`); local copy kept, deletion skipped in non-interactive mode.
- New untracked marker `.opencode-agents-version` at repo root (written by agents-opencode v2.6.0) — decide: track or gitignore.
- Local git identity for this repo: `skea999 <sket999@disroot.org>` (repo-only config).
