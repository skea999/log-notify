# ADR-0009: SIGHUP config reload in v0.2

## Status

Accepted — 2026-11-30. Deciders: project owner, implementation agent.

## Context

v0.1 requires a restart after a config change. The source spec allows SIGHUP
reload to be deferred to v0.2, provided the loader is side-effect free. The
daemon already has a blocking `poll` loop for inotify and shutdown. Reload must
not lose log offsets, must keep the old config on validation failure, and must
not add dependencies.

## Decision

We will add a reload self-pipe to the existing `poll` set. SIGHUP writes one byte
from the `signal-hook` iterator thread. The main loop:

1. Re-reads and validates the config from the same path.
2. On error: logs it and keeps the old config and watcher.
3. On success: reconfigures the watcher, preserving offsets for unchanged
   source paths; adds/removes watches for changed paths; applies the new line
   cap.
4. Rebuilds the notifier queue/worker when capacities or the dropped-log path
   change. The old worker drains pending events before it exits.
5. Updates cooldown windows in place when the source order is unchanged;
   otherwise rebuilds cooldowns.

No new dependency. `poll` remains the only wait primitive.

## Options

- **Reload pipe in the existing poll set** — Selected. Event-driven, no timer,
  no new dependency, reload work stays in the main thread.
- **`signalfd` + `epoll`** — Rejected for v0.2. More Linux-native, but requires
  blocking signals in every thread and more setup for no benefit at this size.
- **Dedicated signal thread + channel** — Rejected. More threads and state
  passing; reload still has to reconfigure the watcher.
- **Restart-only** — Rejected. Causes a tailing gap and is the v0.1 limitation.

## Consequences

- Config changes apply without downtime.
- Invalid reloads are non-destructive.
- Offset preservation avoids replay or skipped lines for unchanged sources.
- New sources start at end of file, consistent with startup behavior.
- Pending notifications drain through the old worker before the new one starts.
- Reload logic is testable with the reload handle and `Watcher::reconfigure`.
