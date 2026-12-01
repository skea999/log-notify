# ADR-0011: Treat notification text as untrusted

## Status

Accepted — 2026-12-01.

## Context

Log lines are attacker-influenced input. The freedesktop notification body is
markup-capable (`b`, `i`, `u`, `a href`, `img src`). A log line can therefore
inject a link, a remote image, terminal escape sequences, or bidi overrides into
a security alert. The daemon is a notifier, not a renderer or a security control.

## Decision

- Escape `&`, `<`, and `>` at the D-Bus boundary, for both summary and body.
- Replace C0/C1 controls and bidi/format controls `U+061C`,
  `U+200B..U+200F`, `U+202A..U+202E`, `U+2028`, `U+2029`,
  `U+2066..U+2069`, and `U+FEFF` with a space.
- Apply the same control stripping to stderr, the journal, dry-run output, and
  the dropped-event log.
- Keep templates trusted. A template that wants literal markup is not supported
  in this release; the rendered substitutions are escaped.
- Do not query `GetCapabilities` in v0.2.2. Escaping is the safe default.

## Consequences

- Log content cannot inject markup, clickable links, images, or terminal
  control sequences.
- A notification daemon that does not parse markup may display `&lt;` instead
  of `<`. The secure default is accepted; a capability-aware plain-text path is
  future work.
- Escaping does not reduce the sensitivity of the log text itself. The body can
  still contain usernames, addresses, and paths.

## Alternatives

- **Query `GetCapabilities`, escape only when `body-markup` is advertised.**
  Better display for plain-text daemons, but adds a D-Bus round-trip and a
  default-to-escape rule for failures. Deferred.
- **Strip all markup characters.** Loses information and still needs control
  handling. Rejected.
- **Render trusted HTML templates.** Not needed; templates are plain text.
