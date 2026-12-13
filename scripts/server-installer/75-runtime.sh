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

  # Keep the previous Python entry for a binary restored by rollback. It is
  # only used when the installed server predates `runtime-enter`.
  if [ -f /usr/local/libexec/tako/enter-runtime ] &&
     head -n 1 /usr/local/libexec/tako/enter-runtime 2>/dev/null | grep -q '^#!/usr/bin/python3' &&
     [ ! -e /usr/local/libexec/tako/enter-runtime-legacy ]; then
    cp /usr/local/libexec/tako/enter-runtime /usr/local/libexec/tako/enter-runtime-legacy
    chmod 0755 /usr/local/libexec/tako/enter-runtime-legacy
  fi
  cat > /usr/local/libexec/tako/enter-runtime.new <<'SH_ENTER'
#!/bin/sh
set -eu
server=/usr/local/bin/tako-server
legacy=/usr/local/libexec/tako/enter-runtime-legacy

# The daemon survives a binary rollback. Select the launcher in the transient
# unit, where the installed binary may already differ from the running daemon.
# Only an older server's unknown-command exit (clap usage error) permits the
# legacy path. Never retry a failed entry or a job that may have executed.
if [ "$#" -gt 0 ]; then
  [ "$1" = runtime-exec ] && [ "$#" -ge 3 ] || exit 2
fi
if [ -x "$legacy" ]; then
  status=0
  "$server" runtime-enter --probe >/dev/null 2>&1 || status=$?
  case "$status" in
    0) export TAKO_RUNTIME_LAUNCHER="$0" ;;
    2)
      if [ "$#" -eq 0 ]; then exec "$legacy"; fi
      pid="$2"
      shift 2
      nsenter=/usr/bin/nsenter
      if [ -x /usr/local/libexec/tako/userns/nsenter ]; then
        nsenter=/usr/local/libexec/tako/userns/nsenter
      fi
      exec "$nsenter" --target="$pid" --user --net --mount --preserve-credentials -- "$@"
      ;;
    *) exit "$status" ;;
  esac
fi
if [ "$#" -eq 0 ]; then exec "$server" runtime-enter; fi
exec "$server" "$@"
SH_ENTER
  chmod 0755 /usr/local/libexec/tako/enter-runtime.new
  mv -f /usr/local/libexec/tako/enter-runtime.new /usr/local/libexec/tako/enter-runtime
  cat > /usr/local/libexec/tako/check-runtime <<'SH_CHECK'
#!/bin/sh
set -eu
for retry in $(seq 1 300); do
  if /usr/local/bin/tako-server runtime-ctl check >/dev/null 2>&1; then exit 0; fi
  sleep 0.1
done
exec /usr/local/bin/tako-server runtime-ctl check
SH_CHECK
  chmod 0755 /usr/local/libexec/tako/check-runtime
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
