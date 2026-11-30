# Service files

`log-notify` is a **user-session** service. It sends notifications through the
session D-Bus bus, so it must run as the logged-in user that owns the session.
Do not install these files as a root system service: root cannot notify the
user session.

All service files run `/usr/bin/log-notify` with the default config lookup:
`/etc/log-notify/log-notify.toml`, then
`~/.config/log-notify/log-notify.toml`.

## Requirements

- A running session bus (`org.freedesktop.DBus`) and a notification daemon that
  owns `org.freedesktop.Notifications`.
- Read permission on every configured log file.
- A writable path for `general.dropped_log`, or accept the stderr fallback.
  The shipped default `/var/log/log-notify.log` is usually not writable by a
  user service.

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

Prefer group read access. Add the user to the group that owns the log, then log
out and back in so the user manager and session get the new group:

```bash
sudo usermod -aG audit alice
```

Group names vary by distribution and service. Use the group shown by `stat`,
for example `adm`, `audit`, or `clamav`. Do not chmod logs to world-readable and
do not run `log-notify` as root.

A one-user ACL also works, but logrotate must preserve it on new files:

```bash
sudo setfacl -m u:alice:r /var/log/fail2ban.log
```

If access cannot be granted, disable that source in the config with
`enabled = false` and keep the rest. Do not start the service as root to work
around the permission.

When `logrotate` replaces a monitored log, its `create` mode and group must keep
the service user's read access. For example, a log owned by `root:audit` needs
`create 0640 root audit`. A rotation that produces mode `0600 root:root` makes
the next open fail.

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
`SIGHUP` through `systemctl --user reload log-notify.service`.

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
depends on the user `dbus` service and logs stderr to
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

Create the parent directory first. If the file cannot be opened, the daemon
warns once and writes dropped events to stderr; tailing continues.

Log rotation belongs to `logrotate` or the service manager. `log-notify` only
appends to the dropped-event log and reacts to external rotation of monitored
logs.
