install_systemd_runtime_units() {
  tako_uid="$(id -u "$TAKO_USER")"
  user_dropin="/etc/systemd/system/user@$tako_uid.service.d"
  install -d -m 0755 "$user_dropin" /etc/systemd/user
  printf '[Service]\nDelegate=cpu memory pids cpuset\n' > "$user_dropin/60-tako-runtime.conf"
  chmod 0644 "$user_dropin/60-tako-runtime.conf"
  systemctl daemon-reload
  # Keep the user manager active across logout. Undo only our own change.
  if [ "$(loginctl show-user --property=Linger --value "$TAKO_USER" 2>/dev/null || true)" != yes ]; then
    loginctl enable-linger "$TAKO_USER"
    printf '%s\n' "$TAKO_USER" > /usr/local/libexec/tako/runtime-linger-owner
    chmod 0644 /usr/local/libexec/tako/runtime-linger-owner
  fi

  cat > /usr/local/libexec/tako/check-runtime <<'SH_CHECK'
#!/bin/sh
set -eu
for retry in $(seq 1 300); do
  if /usr/local/bin/tako-runtime runtime-ctl check >/dev/null 2>&1; then exit 0; fi
  sleep 0.1
done
exec /usr/local/bin/tako-runtime runtime-ctl check
SH_CHECK
  chmod 0755 /usr/local/libexec/tako/check-runtime
  cat > /etc/systemd/user/tako-runtime-anchor.service <<EOF
[Unit]
Description=Tako rootless user, mount and network namespaces
ConditionUser=$TAKO_USER

[Service]
Type=exec
# Task leaves survive runtime and network restarts. The supervisor also
# moves a pre-upgrade anchor into driver during its first preflight.
Delegate=cpu memory pids cpuset
DelegateSubgroup=driver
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
ExecStart=/usr/local/bin/tako-runtime runtime-network
WatchdogSec=30s
Restart=on-failure
RestartSec=1
TimeoutStartSec=60s
LimitNOFILE=1048576
EOF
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
Environment=TAKO_RUNTIME_BINARY=/usr/local/bin/tako-runtime
Environment=TAKO_DATA_DIR=$TAKO_HOME
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Environment=PATH=/usr/local/libexec/tako/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/bin/tako-runtime runtime-enter
WatchdogSec=30s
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
ExecStart=/usr/local/bin/tako-runtime runtime-ctl check
TimeoutStartSec=150s
EOF
  chmod 0644 /etc/systemd/user/tako-runtime-anchor.service /etc/systemd/user/tako-runtime.service /etc/systemd/user/tako-runtime-network.service /etc/systemd/system/tako-runtime-ready.service
}
