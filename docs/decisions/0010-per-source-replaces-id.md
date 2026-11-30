# ADR-0010: Per-source `replaces_id` reuse

## Status

Accepted — 2026-11-30. Deciders: project owner, implementation agent.

## Context

The freedesktop `Notify` method returns a notification ID and accepts a
`replaces_id`. v0.1 always passes `0`, so every event creates a new window.
Cooldown limits bursts, but repeated events from one source still stack windows.
zbus already returns the ID; no new dependency is needed.

## Decision

The notifier worker keeps `source -> last notification ID`. Before sending an
event, it passes the remembered ID as `replaces_id`; after success it stores the
returned ID. The ID resets to `0` after a transient delivery failure, after a
terminal drop, and when the source list is rebuilt by reload.

`DryRunNotifier` returns `0`. `--once` direct delivery uses `0` because it sends
one event and exits.

## Options

- **Per-source reuse** — Selected. Updates the existing window for that source,
  keeps other sources independent, no new dependency.
- **Always `replaces_id = 0`** — Rejected. Windows stack; v0.1 behavior.
- **One global ID for all sources** — Rejected. A fail2ban event would replace a
  clamav notification.
- **Aggregate counts in the notification body** — Rejected for v0.2. It needs
  notification-state semantics and is not required for de-cluttering.

## Consequences

- At most one visible notification window per source for low/normal events.
- Critical events bypass replacement, so a second critical alert does not
  overwrite the first.
- The newest event replaces the previous content for that source; the log remains
  the full record.
- A service restart or connection loss can invalidate IDs; the worker resets to
  `0` on transient failure.
- Reload keeps the worker and its replacement map when source paths, capacities,
  and dropped-log path are unchanged.
- The `Notifier` trait returns the ID, so fake notifiers can test reuse without
  D-Bus.
