install_systemd_podman_runtime_unit() {
  tako_uid="$(id -u "$TAKO_USER")"
  # Rootless containers run in the service account's user manager. Many
  # distributions delegate only memory and pids to that manager by default.
  user_dropin="/etc/systemd/system/user@$tako_uid.service.d"
  mkdir -p "$user_dropin"
  printf '[Service]\nDelegate=cpu memory pids\n' > "$user_dropin/60-tako-podman.conf"
  chmod 0644 "$user_dropin/60-tako-podman.conf"
  systemctl daemon-reload
  # Keep the service account's runtime directory across its last SSH logout.
  # The reset helper must only undo linger enabled by this installer.
  if need_cmd loginctl && [ "$(loginctl show-user --property=Linger --value "$TAKO_USER" 2>/dev/null || true)" != yes ]; then
    if loginctl enable-linger "$TAKO_USER"; then
      printf '%s\n' "$TAKO_USER" > /usr/local/libexec/tako/podman-linger-owner
      chmod 0644 /usr/local/libexec/tako/podman-linger-owner
    else
      echo "warning: could not enable lingering for rootless Podman user $TAKO_USER" >&2
    fi
  fi
  cat > /usr/local/libexec/tako/check-podman <<'PY'
#!/usr/bin/python3 -I
import grp
import json
import os
import subprocess

host = json.loads(subprocess.check_output(
    ['podman', '--runtime=crun', 'info', '--format=json']))['host']
checks = {
    'rootless Podman': host.get('security', {}).get('rootless'),
    'crun': host.get('ociRuntime', {}).get('name') == 'crun',
    'Netavark': host.get('networkBackend') == 'netavark',
    'Aardvark DNS': host.get('networkBackendInfo', {}).get('dns', {}).get('path'),
    'cgroup v2': host.get('cgroupVersion') == 'v2',
    'systemd cgroup manager': host.get('cgroupManager') == 'systemd',
    'tako-app group': grp.getgrnam('tako-app').gr_gid in os.getgroups(),
}
missing = [name for name, available in checks.items() if not available]
if missing:
    raise SystemExit('Missing application runtime prerequisites: ' + ', '.join(missing))
PY
  chmod 0755 /usr/local/libexec/tako/check-podman
  cat > /etc/systemd/system/tako-podman-runtime.service <<EOF
[Unit]
Description=Tako Rootless Podman Namespace
Requires=user@$tako_uid.service
After=user@$tako_uid.service

[Service]
Type=oneshot
RemainAfterExit=yes
User=$TAKO_USER
Group=$TAKO_USER
SupplementaryGroups=tako-app
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Delegate=yes
TimeoutStartSec=60s
ExecStartPre=/usr/local/libexec/tako/check-podman
# Verify the user manager accepts scopes from a system service before deploy.
ExecStartPre=systemd-run --user --scope --quiet --collect -- /usr/bin/true
# Keep Podman's pause process alive for CLI calls from the capability-bounded server.
ExecStart=podman unshare --rootless-netns nft list tables
EOF
  chmod 0644 /etc/systemd/system/tako-podman-runtime.service
}


install_systemd_service_unit() {
  mkdir -p /etc/systemd/system
  cat > /etc/systemd/system/tako-server.service <<EOF
[Unit]
Description=Tako Server
After=network.target tako-podman-runtime.service
Requires=tako-podman-runtime.service
$TAKO_NETWORK_UNIT_ARGS

[Service]
Type=notify
NotifyAccess=all
User=$TAKO_USER
Group=$TAKO_USER
# sudo is restricted to the root-owned provisioning and maintenance helpers.
# DAC_READ_SEARCH stays bounding-only for PAM shadow reads by those helpers.
NoNewPrivileges=false
SupplementaryGroups=tako-app
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Environment=TAKO_PODMAN_USER_SCOPE=1
Delegate=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_SETUID CAP_SETGID CAP_KILL
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_SETUID CAP_SETGID CAP_KILL CAP_CHOWN CAP_FOWNER CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/bin/tako-server --socket $TAKO_SOCKET --data-dir $TAKO_HOME $TAKO_PUBLIC_PORT_ARGS $TAKO_MANAGEMENT_ARGS
ExecReload=/bin/kill -HUP \$MAINPID
Restart=always
RestartSec=1
LimitNOFILE=1048576
KillMode=mixed
TimeoutStopSec=30min
RuntimeDirectory=tako
RuntimeDirectoryMode=0700

[Install]
WantedBy=multi-user.target
EOF
}

install_systemd_standby_unit() {
  cat > /etc/systemd/system/tako-server-standby.service <<EOF
[Unit]
Description=Tako Server Standby
After=network.target tako-podman-runtime.service
Requires=tako-podman-runtime.service
$TAKO_NETWORK_UNIT_ARGS

[Service]
Type=notify
NotifyAccess=all
User=$TAKO_USER
Group=$TAKO_USER
NoNewPrivileges=false
SupplementaryGroups=tako-app
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Environment=TAKO_PODMAN_USER_SCOPE=1
Delegate=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_SETUID CAP_SETGID CAP_KILL
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_SETUID CAP_SETGID CAP_KILL CAP_CHOWN CAP_FOWNER CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/bin/tako-server --standby --socket $TAKO_SOCKET --data-dir $TAKO_HOME $TAKO_PUBLIC_PORT_ARGS --instance-port-offset 1000
Restart=always
RestartSec=1
LimitNOFILE=1048576
KillMode=mixed
TimeoutStopSec=30min
RuntimeDirectory=tako
RuntimeDirectoryMode=0700

[Install]
WantedBy=multi-user.target
EOF
}

if [ "$SERVICE_MANAGER" = "systemd" ]; then
  install_systemd_podman_runtime_unit
  install_systemd_service_unit
  install_systemd_standby_unit
  install_systemd_pairing_units
  sha256sum /usr/local/bin/tako-server \
    /usr/local/libexec/tako/tako-network-helper.py /usr/local/libexec/tako/complete-pairing \
    /etc/systemd/system/tako-pairing.service /etc/systemd/system/tako-pairing-complete.service \
    /etc/systemd/system/tako-pairing-complete.path > /usr/local/libexec/tako/installed-pairing.sha256
fi

if [ "$SERVICE_MANAGER" = "systemd" ]; then
  systemctl daemon-reload
  if is_enabled "$TAKO_RESTART_SERVICE" && [ ! -e "$TAKO_HOME/native-network.json" ] && [ ! -L "$TAKO_HOME/native-network.json" ]; then
    if can_handoff_pairing_token; then
      systemctl enable --now tako-pairing-complete.path
      systemctl enable tako-pairing.service
      systemctl restart tako-pairing.service
      echo "OK installed tako-server on this machine"
      issue_pairing_token
      exit 0
    fi
    echo 'OK installed tako-server. Run this installer in a terminal to pair, or set TAKO_PAIRING_TOKEN_FILE for a protected handoff.'
  elif is_enabled "$TAKO_RESTART_SERVICE"; then
    echo 'This server is already enrolled. Using its existing network membership.'
    systemctl enable tako-server
    if systemctl is-active --quiet tako-server; then
      # Leave the independent Podman runtime and existing user scopes running.
      echo "Restarting tako-server service"
      systemctl restart tako-server
      echo "OK tako-server restarted with updated service settings"
    else
      echo "Starting tako-server service"
      systemctl start tako-server
    fi
    systemctl --no-pager status tako-server || true
    if ! systemctl is-active --quiet tako-server; then
      echo "error: tako-server failed to start; see service status above" >&2
      exit 1
    fi
  else
    if systemctl is-active --quiet tako-server; then
      # Upgrades refresh a running service without restarting it. Repair boot startup too.
      systemctl enable tako-server
      echo "OK refreshed tako-server service without restarting"
    else
      echo "OK installed tako-server service (not started)"
      echo 'Run this installer on each deployed machine to pair it.'
    fi
  fi
else
  # Install-refresh mode can run before init is active (for example in image builds).
  # In this mode we install binaries/users only and skip service definition install.
  echo "OK install refreshed without active service manager (TAKO_RESTART_SERVICE=0); skipped service definition install"
fi

echo "OK installed tako-server"
echo "OK configured user: $TAKO_USER"
