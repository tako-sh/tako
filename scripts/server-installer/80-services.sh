install_systemd_service_unit() {
  mkdir -p /etc/systemd/system
  cat > /usr/local/libexec/tako/activate-network <<'SH'
#!/bin/sh
set -eu
# The private DNS and HTTP sockets must match this machine's WireGuard ID.
address="$(runuser -u tako -- /usr/local/libexec/tako/tako-agent --dns-address --data-dir /opt/tako)"
case "$address" in ''|*[!0-9a-f:]*) echo "invalid native address" >&2; exit 1 ;; esac
for port in "$1" "$2"; do
  case "$port" in ''|*[!0-9]*) exit 1 ;; esac
done
cat > /etc/systemd/system/tako-dns.socket <<EOF
[Unit]
Description=Tako private DNS
[Socket]
Service=tako-network-agent.service
FreeBind=yes
BindIPv6Only=ipv6-only
ListenStream=[$address]:53
ListenDatagram=[$address]:53
EOF
private=""
if [ "$1" != 80 ]; then private="ListenStream=[$address]:80"; fi
cat > /etc/systemd/system/tako-proxy.socket <<EOF
[Unit]
Description=Tako public listeners
[Socket]
FreeBind=yes
BindIPv6Only=ipv6-only
ListenStream=0.0.0.0:$1
ListenStream=[::]:$1
ListenStream=0.0.0.0:$2
ListenStream=[::]:$2
ListenStream=127.0.0.1:9898
$private
[Install]
WantedBy=sockets.target
EOF
systemctl daemon-reload
systemctl enable --now tako-network-agent.service
SH
  chmod 0755 /usr/local/libexec/tako/activate-network

  cat > /etc/systemd/system/tako-provision.socket <<EOF
[Socket]
ListenStream=/run/tako-provision.sock
Accept=yes
MaxConnections=16
SocketGroup=$TAKO_USER
SocketMode=0660
RemoveOnStop=yes
EOF
  cat > /etc/systemd/system/tako-provision@.service <<'EOF'
[Service]
ExecStart=/usr/local/libexec/tako/tako-provision
User=root
StandardInput=socket
StandardOutput=socket
StandardError=journal
NoNewPrivileges=yes
PrivateTmp=yes
ProtectHome=yes
ProtectKernelModules=yes
RestrictAddressFamilies=AF_UNIX
CapabilityBoundingSet=CAP_CHOWN CAP_DAC_OVERRIDE CAP_FOWNER CAP_FSETID CAP_SETGID CAP_SETUID CAP_AUDIT_WRITE
RuntimeMaxSec=60
EOF
  # Roka creates its socket and volume root before runtime-ready completes.
  # The agent stages tasks beside the socket and database transfers in volumes.
  runtime_home="$(getent passwd "$TAKO_USER" | cut -d: -f6)"
  case "$runtime_home" in
    /*) ;;
    *) echo "error: missing home directory for $TAKO_USER" >&2; exit 1 ;;
  esac
  case "$runtime_home" in
    *[!a-zA-Z0-9_./-]*|*..*) echo "error: unsupported home directory for $TAKO_USER" >&2; exit 1 ;;
  esac
  cat > /etc/systemd/system/tako-agent.service <<EOF
[Unit]
Description=Tako Server management agent
Requires=tako-runtime-ready.service tako-provision.socket
After=network.target tako-runtime-ready.service tako-provision.socket tako-network-agent.service tako-updater-recover.service
Requires=tako-updater-recover.service
$TAKO_NETWORK_UNIT_ARGS

[Service]
Type=notify
FileDescriptorStoreMax=4096
FileDescriptorStorePreserve=restart
RuntimeDirectoryPreserve=restart
User=$TAKO_USER
Group=$TAKO_USER
SupplementaryGroups=tako-app
NoNewPrivileges=yes
CapabilityBoundingSet=
ProtectSystem=full
ProtectHome=tmpfs
BindPaths=/run/user/$tako_uid
BindPaths=$runtime_home/.local/share/roka-runtime/volumes
ProtectKernelTunables=yes
ProtectKernelModules=yes
RestrictSUIDSGID=yes
Environment=TAKO_SYSTEM_SERVICES=1
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
Environment=PATH=/usr/local/libexec/roka/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/bin/tako-agent --socket $TAKO_SOCKET --data-dir $TAKO_HOME $TAKO_PUBLIC_PORT_ARGS
Restart=always
RestartSec=1
LimitNOFILE=1048576
WatchdogSec=30s
TimeoutStartSec=180
TimeoutStopSec=120
RuntimeDirectory=tako
RuntimeDirectoryMode=0700
StateDirectory=tako-rollout
StateDirectoryMode=0711
[Install]
WantedBy=multi-user.target
EOF
  cat > /etc/systemd/system/tako-proxy.service <<EOF
[Unit]
Description=Tako Server HTTP and TLS proxy
Requires=tako-proxy.socket
Wants=tako-agent.service
After=tako-proxy.socket tako-network-agent.service tako-updater-recover.service

[Service]
Type=notify
User=$TAKO_USER
Group=$TAKO_USER
SupplementaryGroups=tako-app
NoNewPrivileges=yes
CapabilityBoundingSet=
ProtectSystem=full
ProtectHome=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
RestrictSUIDSGID=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
Environment=TAKO_DATA_DIR=$TAKO_HOME
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
ExecStart=/usr/local/bin/tako-proxy --data-dir $TAKO_HOME $TAKO_PUBLIC_PORT_ARGS
ExecReload=/bin/kill -HUP \$MAINPID
Restart=always
RestartSec=1
WatchdogSec=30s
LimitNOFILE=1048576
KillMode=mixed
TimeoutStartSec=180
TimeoutStopSec=30min
[Install]
WantedBy=multi-user.target
EOF
}

if [ "$SERVICE_MANAGER" = "systemd" ]; then
  install_runtime_userns_helpers
  install_systemd_runtime_units
  mkdir -p /etc/systemd/system/tako-runtime-ready.service.d
  printf '[Unit]\nRequires=tako-updater-recover.service\nAfter=tako-updater-recover.service\n' > /etc/systemd/system/tako-runtime-ready.service.d/recovery.conf
  install_systemd_service_unit
  install_updater_units
  install_systemd_pairing_units
  sha256sum /usr/local/libexec/tako/tako-agent \
    /usr/local/libexec/tako/tako-network /usr/local/libexec/tako/complete-pairing \
    /etc/systemd/system/tako-pairing.service /etc/systemd/system/tako-pairing-complete.service \
    /etc/systemd/system/tako-pairing-complete.path > /usr/local/libexec/tako/installed-pairing.sha256
fi

if [ "$SERVICE_MANAGER" = "systemd" ]; then
  systemctl daemon-reload
  if is_enabled "$TAKO_RESTART_SERVICE" && [ ! -e "$TAKO_HOME/native-network.json" ] && [ ! -L "$TAKO_HOME/native-network.json" ]; then
    if [ -n "${console_requested:-}" ]; then
      connect_console
      echo 'Native network access is separate. Run the installer without a Console token to pair.'
      exit 0
    fi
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
    /usr/local/libexec/tako/activate-network "$TAKO_HTTP_PORT" "$TAKO_HTTPS_PORT"
    systemctl enable --now tako-agent.service tako-proxy.socket tako-proxy.service tako-updater.timer
    if [ -n "${console_requested:-}" ]; then connect_console; fi
  else
    echo "OK installed Tako Server units without starting services"
  fi
else
  # Install-refresh mode can run before init is active (for example in image builds).
  # In this mode we install binaries/users only and skip service definition install.
  echo "OK install refreshed without active service manager (TAKO_RESTART_SERVICE=0); skipped service definition install"
fi

echo "OK installed tako-server"
echo "OK configured user: $TAKO_USER"
