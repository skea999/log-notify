# ADR-0011: Treat notification text as untrusted

## Status

Accepted — 2026-12-01.

## Context

Log lines are attacker-influenced input. The freedesktop notification body is
markup-capable (`b`, `i`, `u`, `a href`, `img src`). A log line can therefore
inject a link, a remote image, terminal escape sequences, or bidi overrides into
a security alert. The daemon is a notifier, not a renderer or a security control.

## Decision

- Query `GetCapabilities` after connecting and cache `body-markup`.
- When `body-markup` is advertised, escape `&`, `<`, and `>` in the body.
- When the daemon explicitly does not advertise it, send sanitized plain text.
- When the capability query fails or is unknown, escape as the safe default.
- The summary is plain text; replace controls/bidi but do not XML-escape it.
- Replace C0/C1 controls and bidi/format characters `U+061C`,
  `U+200B..U+200F`, `U+202A..U+202E`, `U+2028`, `U+2029`,
  `U+2066..U+2069`, and `U+FEFF` with a space.
- Apply display sanitization to stderr, journal, dry-run output, and the
  dropped-event log.

## Consequences

- Log content cannot inject markup, clickable links, images, or terminal
  control sequences.
- A daemon without `body-markup` receives literal `&`, `<`, and `>`.
- If the capability query fails, the safe escaping path is used.
- Escaping does not reduce the sensitivity of the log text itself. The body can
  still contain usernames, addresses, and paths.

## Alternatives

- **Query `GetCapabilities`, escape only when `body-markup` is advertised.**
  Better display for plain-text daemons, but adds a D-Bus round-trip and a
  default-to-escape rule for failures. Deferred.
- **Strip all markup characters.** Loses information and still needs control
  handling. Rejected.
- **Render trusted HTML templates.** Not needed; templates are plain text.
