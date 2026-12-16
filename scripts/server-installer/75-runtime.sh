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

  cat > /usr/local/libexec/tako/enter-runtime.new <<'SH_ENTER'
#!/bin/sh
set -eu
server=/usr/local/bin/tako-server
if [ "$#" -gt 0 ]; then
  [ "$1" = runtime-exec ] && [ "$#" -ge 3 ] || exit 2
fi

# A runtime started during an upgrade can outlive rollback. Its transient
# jobs must select the entry mode when systemd actually starts them.
if "$server" runtime-enter --probe >/dev/null 2>&1; then
  if [ "$#" -gt 0 ]; then exec "$server" "$@"; fi
  if [ -f "$server.prev" ]; then export TAKO_RUNTIME_LAUNCHER="$0"; fi
  exec "$server" runtime-enter
else
  status=$?
  # Only an old server's unknown-command exit permits the rollback path.
  [ "$status" -eq 2 ] || exit "$status"
fi

# Older releases need the same directory, group and namespace checks.
root="${XDG_RUNTIME_DIR:?}/tako-oci"
uid="$(id -u)"
[ "$uid" != 0 ] && [ -d "$root" ] && [ ! -L "$root" ] && [ "$(stat -c %u "$root")" = "$uid" ] ||
  { echo 'invalid Tako runtime directory' >&2; exit 1; }
if [ -f /usr/local/libexec/tako/install-settings ]; then
  case " $(id -Gn) " in
    *" tako-app "*) ;;
    *) echo 'The service account user manager must include the tako-app group' >&2; exit 1 ;;
  esac
fi
pid="$(cat "$root/owner.pid")"
case "$pid" in ''|*[!0-9]*) exit 1 ;; esac
[ "$pid" -ge 2 ] && [ "$(stat -c %u "/proc/$pid")" = "$uid" ] ||
  { echo 'invalid Tako namespace owner' >&2; exit 1; }
for ns in user net mnt; do
  local_ns="$(readlink "/proc/self/ns/$ns")"
  owner_ns="$(readlink "/proc/$pid/ns/$ns")"
  [ "$local_ns" != "$owner_ns" ] ||
    { echo "namespace owner lacks a private $ns namespace" >&2; exit 1; }
done
TAKO_RUNTIME_NSENTER=/usr/bin/nsenter
if [ -x /usr/local/libexec/tako/userns/nsenter ]; then
  TAKO_RUNTIME_NSENTER=/usr/local/libexec/tako/userns/nsenter
fi
export TAKO_RUNTIME_NSENTER
if [ "$#" -eq 0 ]; then
  set -- "$server" runtime
else
  [ "$2" = "$pid" ] || { echo 'runtime namespace owner changed' >&2; exit 1; }
  shift 2
fi
exec "$TAKO_RUNTIME_NSENTER" --target "$pid" --user --net --mount --preserve-credentials -- "$@"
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
ExecStart=/usr/local/bin/tako-server runtime-network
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
Environment=TAKO_RUNTIME_BINARY=/usr/local/bin/tako-server
Environment=TAKO_OCI_RUNTIME=tako-run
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
