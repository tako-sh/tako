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

  cat > /etc/systemd/user/roka-runtime-anchor.service <<EOF
[Unit]
Description=Roka rootless user, mount and network namespaces
ConditionUser=$TAKO_USER

[Service]
Type=exec
# Task leaves survive runtime and network restarts. The supervisor also
# moves a pre-upgrade anchor into driver during its first preflight.
Delegate=cpu memory pids cpuset
DelegateSubgroup=driver
# newuidmap and newgidmap require their packaged set-ID privileges.
NoNewPrivileges=no
Environment=PATH=/usr/local/libexec/roka/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/bin/env unshare --map-auto --map-root-user --mount --propagation private --net /usr/local/bin/roka-runtime runtime-anchor
EOF
  # The broker and supervisor enforce the same host-side private service ports.
  peer_ports=9852,9853,9854,9855,9856,9857
  cat > /etc/systemd/user/roka-runtime-network.service <<EOF
[Unit]
Description=Roka rootless network broker
Requires=roka-runtime-anchor.service
After=roka-runtime-anchor.service
ConditionUser=$TAKO_USER

[Service]
Type=notify
NotifyAccess=main
Environment=ROKA_NETWORK_ANCHOR=roka-runtime-anchor.service
Environment=ROKA_PEER_PORTS=$peer_ports
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Environment=PATH=/usr/local/libexec/roka/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/bin/roka-runtime runtime-network
WatchdogSec=30s
Restart=on-failure
RestartSec=1
TimeoutStartSec=60s
LimitNOFILE=1048576
EOF
  cat > /etc/systemd/user/roka-runtime.service <<EOF
[Unit]
Description=Roka OCI runtime for Tako
ConditionUser=$TAKO_USER
Requires=roka-runtime-network.service
After=roka-runtime-network.service

[Service]
Type=notify
NotifyAccess=main
# Keep future task launches and completion recorders on the stable installed
# path, even when an upgrade replaces the running daemon's executable.
Environment=ROKA_RUNTIME_BINARY=/usr/local/bin/roka-runtime
Environment=ROKA_PEER_PORTS=$peer_ports
Environment='ROKA_BIND_RULES=[{"source":"$TAKO_HOME/apps/*/*/data/app","target":"*","writable":true},{"source":"$TAKO_HOME/shared/data/app","target":"/tako/shared-data","writable":true},{"source":"$TAKO_HOME/runtime/compose/*","target":"/run/tako"},{"source":"$TAKO_HOME/runtime/images/*","target":"/run/tako-images"}]'
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Environment=PATH=/usr/local/libexec/roka/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/bin/roka-runtime runtime-enter
WatchdogSec=30s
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
ExecStart=systemctl --user start roka-runtime.service
ExecStart=/usr/local/bin/roka-runtime runtime-ctl check
TimeoutStartSec=150s
EOF
  chmod 0644 /etc/systemd/user/roka-runtime-anchor.service /etc/systemd/user/roka-runtime.service /etc/systemd/user/roka-runtime-network.service /etc/systemd/system/tako-runtime-ready.service
}
