# Service files

`log-notify` is a **user-session** service. It sends notifications through the
session D-Bus bus, so it must run as the logged-in user that owns the session.
Do not install these files as a root system service: root cannot notify the
user session.

All service files run `/usr/bin/log-notify` with the default config lookup:
`$XDG_CONFIG_HOME/log-notify/log-notify.toml` (or
`~/.config/log-notify/log-notify.toml`) first, then
`/etc/log-notify/log-notify.toml`. A user file overrides the system default.

## Requirements

- A running session bus (`org.freedesktop.DBus`) and a notification daemon that
  owns `org.freedesktop.Notifications`.
- Read permission on every configured log file.
- A writable path for `general.dropped_log`, or accept the stderr fallback.
  The resolved default `$XDG_STATE_HOME/log-notify/dropped.log` (or
  `~/.local/state/log-notify/dropped.log`) is user-writable; a custom absolute
  path must be writable by the user service.
- A writable state directory for the JSON queue:
  `$XDG_STATE_HOME/log-notify/queue.json`, falling back to
  `~/.local/state/log-notify/queue.json`. The service files inherit the user
  session environment.

## Log access

The service runs as the logged-in user. It does not gain root read access, and
the sandbox does not bypass file permissions. An unreadable configured source
is a startup error, not a warning. A missing file is different: it is warned
and watched until it appears.

Check access as the user that runs the service:

```bash
for file in /var/log/fail2ban.log /var/log/clamav/clamd.log \
  /var/log/dinit/tracee.log /var/log/aide/aide.log /var/log/audit/audit.log; do
  test -r "$file" || printf 'not readable: %s\n' "$file"
done
```

Inspect the owner, group, and mode first:

```bash
stat -c '%A %U:%G %n' /var/log/audit/audit.log
```

Prefer a dedicated group assigned only to the selected files. Do not add the
user to `adm`, `audit`, or another broad log group: that exposes every file in
the group.

Create one group for the service:

```bash
sudo groupadd -r log-notify
sudo usermod -aG log-notify alice
```

Then assign only the required files:

```bash
sudo chgrp log-notify /var/log/audit/audit.log
sudo chmod 0640 /var/log/audit/audit.log
```

The directory also needs group read and execute, for path traversal and for the
inotify watch:

```bash
sudo chgrp log-notify /var/log/audit
sudo chmod 0750 /var/log/audit
```

Check the whole path:

```bash
namei -l /var/log/audit/audit.log
```

This grants read only. It does not grant write or execute on the log file, and
it does not expose other logs.

A per-file ACL is narrower because it names one user, not a group. The directory
still needs traversal and watch permission:

```bash
sudo setfacl -m u:alice:rx /var/log/audit
sudo setfacl -m u:alice:r /var/log/audit/audit.log
```

An ACL applies to one user and one file. A dedicated group applies to every file
assigned to that group. Use the group when several logs are involved and the
same user may read all of them.

If access cannot be granted, disable that source in the config with
`enabled = false` and keep the rest. Do not start the service as root to work
around the permission.

When `logrotate` replaces a monitored log, its `create` mode and group must keep
the service user's read access. For a dedicated group:

```text
create 0640 root log-notify
```

A rotation that produces mode `0600 root:root` makes the next open fail. For
producers that create their own logs, use their group setting, for example
auditd's `log_group`.

If the desktop user must not read the raw logs at all, a user-session service
cannot satisfy that requirement. That case needs a privileged reader and an
unprivileged notifier, which is a separate design, not a packaging option.

## systemd user unit

Install for the current user:

```bash
install -Dm644 packaging/systemd/user/log-notify.service \
  ~/.config/systemd/user/log-notify.service
systemctl --user daemon-reload
systemctl --user enable --now log-notify.service
journalctl --user -u log-notify.service
```

The unit starts with `default.target`, restarts on failure, and reloads on
`SIGHUP` through `systemctl --user reload log-notify.service`. It also sets
`ConditionUser=!root`, so starting it as root skips the unit.

To use a user-only config, add a drop-in:

```ini
# ~/.config/systemd/user/log-notify.service.d/config.conf
[Service]
ExecStart=
ExecStart=/usr/bin/log-notify --config %h/.config/log-notify/log-notify.toml
```

Do not enable lingering for this service. Linger starts a user manager without
a graphical session or session bus, which is not enough for notifications.

## dinit user service

FeralOS convention:

```bash
install -Dm644 packaging/dinit/log-notify.user \
  /etc/dinit.d/user/log-notify.user
```

Enable it through the desktop `userServices` list, or link it into the user
boot stack:

```bash
ln -s /etc/dinit.d/user/log-notify.user \
  /usr/lib/dinit.d/user/boot.d/log-notify.user
```

Start it manually with `dinitctl --user start log-notify.user`. The unit
depends on `dbus.user`; rename that dependency if your user dinit uses another
session-bus unit name.

## OpenRC user service

OpenRC user services need a recent OpenRC with PAM user-service support and a
valid `XDG_RUNTIME_DIR`:

```bash
install -Dm755 packaging/openrc/log-notify /etc/user/init.d/log-notify
rc-update --user add log-notify default
rc-service --user log-notify start
```

A per-user copy can live in
`${XDG_CONFIG_HOME:-$HOME/.config}/rc/init.d/log-notify` instead. The script
depends on the user `dbus` service, refuses a root start, and logs stderr to
`${XDG_STATE_HOME:-$HOME/.local/state}/log-notify/service.log`.

This is not `/etc/init.d/log-notify`. A root OpenRC service has no access to the
user session bus and cannot deliver notifications.

## Config and dropped events

The service files do not pass `--config`, so the default lookup applies. For a
user service, point the dropped-event log at a writable absolute path:

```toml
[general]
dropped_log = "/home/alice/.local/state/log-notify/dropped.log"
```

Create the parent directory first. The dropped log is created or changed to
mode `0600`; if the mode cannot be changed, the daemon warns and falls back to
stderr. Non-regular files and symlinks are rejected. If the file cannot be
opened, the daemon warns once and writes dropped events to stderr; tailing
continues.

The dropped-event log self-rotates by size (`general.dropped_log_max_bytes`,
default 1 MiB; `general.dropped_log_backups`, default 3); no external
`logrotate` rule is needed. Monitored logs stay externally rotated and
`log-notify` reacts to their rotation.
