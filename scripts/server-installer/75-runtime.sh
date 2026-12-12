install_systemd_runtime_units() {
  tako_uid="$(id -u "$TAKO_USER")"
  user_dropin="/etc/systemd/system/user@$tako_uid.service.d"
  install -d -m 0755 "$user_dropin" /etc/systemd/user
  printf '[Service]\nDelegate=cpu memory pids\n' > "$user_dropin/60-tako-runtime.conf"
  chmod 0644 "$user_dropin/60-tako-runtime.conf"
  systemctl daemon-reload
  # Keep the user manager active across logout. Undo only our own change.
  if [ "$(loginctl show-user --property=Linger --value "$TAKO_USER" 2>/dev/null || true)" != yes ]; then
    loginctl enable-linger "$TAKO_USER"
    printf '%s\n' "$TAKO_USER" > /usr/local/libexec/tako/runtime-linger-owner
    chmod 0644 /usr/local/libexec/tako/runtime-linger-owner
  fi

  cat > /usr/local/libexec/tako/enter-runtime <<'PY'
#!/usr/bin/python3 -I
import grp
import os
from pathlib import Path

# Run as the service account only. The namespace owner announces readiness
# after publishing its PID and bringing up the private network.
root = Path(os.environ['XDG_RUNTIME_DIR']) / 'tako-oci'
if os.geteuid() == 0 or root.is_symlink() or root.stat().st_uid != os.geteuid():
    raise SystemExit('invalid Tako runtime directory')
if (Path('/usr/local/libexec/tako/install-settings').is_file()
        and grp.getgrnam('tako-app').gr_gid not in os.getgroups()):
    raise SystemExit('The service account user manager must include the tako-app group')
pid = int((root / 'owner.pid').read_text())
if pid < 2 or Path(f'/proc/{pid}').stat().st_uid != os.geteuid():
    raise SystemExit('invalid Tako namespace owner')
for ns in ('user', 'net', 'mnt'):
    if os.path.samefile(f'/proc/self/ns/{ns}', f'/proc/{pid}/ns/{ns}'):
        raise SystemExit(f'namespace owner lacks a private {ns} namespace')
os.execv(os.environ['TAKO_RUNTIME_NSENTER'], ['nsenter', '--target', str(pid), '--user', '--net', '--mount', '--preserve-credentials',
                     '--', '/usr/local/bin/tako-server', 'runtime'])
PY
  cat > /usr/local/libexec/tako/check-runtime <<'SH_CHECK'
#!/bin/sh
set -eu
for retry in $(seq 1 300); do
  if /usr/local/bin/tako-server runtime-ctl check >/dev/null 2>&1; then exit 0; fi
  sleep 0.1
done
exec /usr/local/bin/tako-server runtime-ctl check
SH_CHECK
  chmod 0755 /usr/local/libexec/tako/enter-runtime /usr/local/libexec/tako/check-runtime
  cat > /etc/systemd/user/tako-runtime-anchor.service <<EOF
[Unit]
Description=Tako rootless user, mount and network namespaces
ConditionUser=$TAKO_USER

[Service]
Type=exec
# newuidmap and newgidmap require their packaged set-ID privileges.
NoNewPrivileges=no
Environment=PATH=/usr/local/libexec/tako/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/bin/env unshare --map-auto --map-root-user --mount --propagation private --net /usr/bin/sleep infinity
EOF
  cat > /etc/systemd/user/tako-runtime-network.service <<EOF
[Unit]
Description=Tako rootless network broker
Requires=tako-runtime-anchor.service
After=tako-runtime-anchor.service
ConditionUser=$TAKO_USER

[Service]
Type=notify
NotifyAccess=main
Environment=TAKO_NETWORK_ANCHOR=tako-runtime-anchor.service
Environment=TAKO_DATA_DIR=$TAKO_HOME
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Environment=PATH=/usr/local/libexec/tako/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/bin/tako-server runtime-network
Restart=on-failure
RestartSec=1
TimeoutStartSec=60s
LimitNOFILE=1048576
EOF
  runtime_nsenter=/usr/bin/nsenter
  if [ -x /usr/local/libexec/tako/userns/nsenter ]; then
    runtime_nsenter=/usr/local/libexec/tako/userns/nsenter
  fi
  cat > /etc/systemd/user/tako-runtime.service <<EOF
[Unit]
Description=Tako OCI runtime
ConditionUser=$TAKO_USER
Requires=tako-runtime-network.service
After=tako-runtime-network.service

[Service]
Type=exec
# Keep future task launches and completion recorders on the stable installed
# path, even when an upgrade replaces the running daemon's executable.
Environment=TAKO_RUNTIME_BINARY=/usr/local/bin/tako-server
Environment=TAKO_RUNTIME_NSENTER=$runtime_nsenter
Environment=TAKO_DATA_DIR=$TAKO_HOME
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Environment=PATH=/usr/local/libexec/tako/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/libexec/tako/enter-runtime
ExecStartPost=/usr/local/libexec/tako/check-runtime
Restart=always
RestartSec=1
TimeoutStartSec=60s
LimitNOFILE=1048576
EOF
  # Start the user services before either proxy, without tying the lifetime
  # of the namespace or workload scopes to any proxy process or reload.
  cat > /etc/systemd/system/tako-runtime-ready.service <<EOF
[Unit]
Description=Start the Tako runtime in the service account's user manager
Requires=user@$tako_uid.service
After=user@$tako_uid.service network.target

[Service]
Type=oneshot
User=$TAKO_USER
Group=$TAKO_USER
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
ExecStart=systemctl --user daemon-reload
ExecStart=systemd-run --user --quiet --wait --collect --service-type=exec -- /usr/bin/true
ExecStart=systemctl --user start tako-runtime.service
ExecStart=/usr/local/bin/tako-server runtime-ctl check
TimeoutStartSec=150s
EOF
  chmod 0644 /etc/systemd/user/tako-runtime-anchor.service /etc/systemd/user/tako-runtime.service /etc/systemd/user/tako-runtime-network.service /etc/systemd/system/tako-runtime-ready.service
}
