# ADR-0013: One atomic JSON queue file

## Status

Accepted — 2026-12-01. Supersedes the storage part of ADR-0008.

## Context

The bounded queue lived only in RAM. A power loss or crash discarded every
pending notification. The project owner wants a lightweight, reliable queue
without a database, and accepts slower delivery (4–10 seconds is fine). The
queue should be a single file and should free RAM by not keeping event bodies in
an in-memory list.

## Decision

- The queue is one JSON file:
  `$XDG_STATE_HOME/log-notify/queue.json`, falling back to
  `$HOME/.local/state/log-notify/queue.json`.
- The file is the source of truth. Push, peek, acknowledgement, and length read
  or rewrite it. There is no in-memory event list.
- Writes are atomic: temporary file, `fsync`, rename over the queue, then
  `fsync` on the parent directory. The queue temporary and final files are mode
  `0600`; symlinks and non-regular paths are rejected.
- Delivery is crash-precise: worker claims an event (`inflight`) before sending
  and acknowledges after. An `inflight` event left by a crash is logged as
  `delivery_unconfirmed` on restart and is not retried. A crash therefore does
  not duplicate a notification; the uncertain event can be lost, but not
  silently. A retry after a lost D-Bus reply can still duplicate one event;
  exactly-once is not achievable without receiver-side support.
- Events are remapped to current source order by `source_path`, not by persisted
  numeric index. Events whose source no longer exists are dropped with reason
  `source_removed`.
- A drop record is written and fsynced before the event leaves the queue. If the
  record cannot be written, the event stays in the queue with state
  `drop_pending` and its reason; the next start retries the record. A crash
  between the record and the queue save can duplicate a dropped-log line, never
  lose the record.
- Capacity and overflow rules stay those of ADR-0008: default `10` per source,
  maximum `100`, oldest same-source pending event recorded and removed first.
  In-flight events are never evicted; if only in-flight events remain, the new
  event is recorded as `queue_full`.
- A missing queue file starts empty. Corrupt queue JSON is preserved as one
  fixed `queue.json.corrupt` backup (overwritten on each reset) and startup
  continues with an empty queue. The queued events in the corrupt file are not
  delivered, so the backup is the record. I/O errors, unsupported versions, and
  non-regular paths stay fatal; they are not corruption.
- SIGTERM/SIGINT leave queued events on disk for the next start. Reload drains
  the old worker with a bounded wait.
- The queue write/fsync runs on the enqueue path. It can delay event processing;
  that is accepted.

## Options

- **One JSON file** — Selected. No database, one source of truth, simple
  recovery, small code.
- **In-memory queue** — Rejected. Loses all pending events on power loss.
- **One file per event** — Rejected for this scope. It needs directory
  scanning, ordering metadata, and orphan cleanup.
- **SQLite or another database** — Rejected by the project owner.
- **Write-through RAM cache plus JSON** — Rejected. The JSON file must be the
  single source; a cache reintroduces split state and extra memory.
- **Durable spool with exactly-once delivery** — Rejected. Exactly-once across a
  crash and D-Bus is not achievable without transactional receiver support.
  The selected policy is `pending`/`inflight`: a crash leaves an `inflight`
  event that is logged as `delivery_unconfirmed` and not retried.

## Consequences

- Pending notifications survive restart, crash, and power loss up to the last
  successful fsync.
- A crash cannot duplicate a notification. An event left `inflight` may be lost,
  but it is logged as `delivery_unconfirmed`, never silently discarded.
- A dropped-log write failure keeps the event as `drop_pending`, so a broken log
  cannot turn into a lost event. The cost is a queued item that is not delivered
  and not yet recorded.
- A retry after a lost D-Bus reply can still duplicate one notification;
  exactly-once across a crash and a network reply is not achievable.
- The queue file is bounded by the same per-source capacities and line cap, plus
  JSON overhead. Disk use is predictable.
- fsync latency is visible on the enqueue path. This is a deliberate trade-off.
- The queue file contains raw log text; mode `0600` and the user-owned state
  directory are part of its protection.
- Corrupt queue JSON is preserved and startup continues with an empty queue.
  Other queue failures stop startup with a precise error and leave the file
  untouched. A single fixed backup prevents resets from accumulating.
