# ADR-0012: Bounded retired-inode drain and transactional reload

## Status

Accepted — 2026-12-01.

## Context

Two review findings exposed unbounded work in the rotation/reload paths:

- On inode replacement, the old inode was read with `usize::MAX` in one call,
  allocating every unread line before the new file was opened.
- Reload called `Worker::stop()`, discarding queued notifications, and joined the
  worker without a deadline. A hung D-Bus connect could block shutdown/reload
  past the service stop timeout.

## Decision

### Rotation

- Each source has an active `tailer` and an optional `draining` retired tailer.
- On replacement, open the new path immediately at end, move the old tailer to
  `draining`, and schedule the source for another reconcile.
- `wait()` checks the shutdown/reload pipes before returning a line batch, so a
  firehose source cannot starve control signals.
- Drain at most `READ_BUDGET_BYTES` per cycle, with a line-count target of 4096
  per read batch. Re-queue the source while more bytes remain. Reload rebuilds
  the pending set for every source, so a SIGHUP cannot strand an in-progress
  drain.
- If the path disappears, keep the open tailer and watch for recreation. On
  recreation, drain the old inode before the new one is read.
- There is no wall-clock drain deadline. The drain ends at the first EOF on the
  retired inode; bytes written to that inode after EOF are not read. Memory and
  per-cycle work stay bounded. This is preferred over silently abandoning
  bytes before EOF.

### Reload

- Pre-open new sources. A non-`NotFound` error aborts the reload before any
  state changes; the old watcher and config stay active.
- On success, drain the old worker with a 3 s bound, then start the new one.
- Shutdown uses `stop()` with a 2 s bound. A worker that misses the bound is
  detached with a log line; the process exits and the service manager restarts.
- Retry sleeps are cancellation-aware in 50 ms slices.

## Consequences

- Rotation memory is bounded by one budget plus one read batch.
- New-file lines wait behind the old-inode drain; they are not skipped.
- A failed reload is non-destructive.
- Reload can delay event processing for up to the drain bound when a D-Bus call
  is hung.
- A detached worker can still deliver its current event after a reload. The new
  worker may deliver newer events first; this is accepted and logged.

## Alternatives

- **Abandon the old inode at a deadline.** Bounds latency harder but loses
  lines. Rejected for normal rotation; a future configurable budget can add it.
- **Drain synchronously before opening the new file.** Skips new-file lines
  during the drain. Rejected.
- **Join the worker without a timeout.** Rejected: a hung socket connect can
  block shutdown past the service manager's limit.
