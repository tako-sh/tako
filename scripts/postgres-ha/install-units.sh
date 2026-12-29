#!/bin/sh
# Install from the trusted checkout after bringing up all three members.
set -eu
test "$(id -u)" = 0
dir=/etc/tako/postgres-ha
test -f "$dir/node.json"
test -f "$dir/server.env"
uid=$(id -u tako)
cd /etc/systemd/system
mkdir -p tako-agent.service.d
cat > tako-agent.service.d/postgres.conf <<EOF
[Unit]
Wants=tako-postgres-ha.service
After=tako-postgres-ha.service

[Service]
EnvironmentFile=$dir/server.env
EOF

write_service() {
  cat <<EOF
[Unit]
Description=Tako PostgreSQL $1
Requires=tako-runtime-ready.service
Wants=tako-network-agent.service
After=tako-runtime-ready.service tako-network-agent.service

[Service]
Type=oneshot
User=tako
Group=tako
WorkingDirectory=$dir
Environment=XDG_RUNTIME_DIR=/run/user/$uid
ExecStart=/usr/local/bin/tako-runtime runtime-ctl postgres $1
NoNewPrivileges=yes
CapabilityBoundingSet=
ProtectSystem=strict
PrivateTmp=yes
EOF
}
{
  write_service start
  cat <<EOF
TimeoutStartSec=10min
RemainAfterExit=yes
Restart=on-failure
RestartSec=15s
EOF
} > tako-postgres-ha.service
{
  write_service %i
  cat <<EOF
TimeoutStartSec=6h
EOF
} > tako-postgres-backup@.service
for kind in full incr; do
  case "$kind" in
    full) days=Sun ;;
    incr) days=Mon..Sat ;;
  esac
  cat > "tako-postgres-$kind.timer" <<EOF
[Timer]
OnCalendar=$days *-*-* 02:05:00 UTC
Unit=tako-postgres-backup@$kind.service

[Install]
WantedBy=timers.target
EOF
done
systemctl daemon-reload
systemctl start tako-postgres-ha.service
systemctl enable --now tako-postgres-full.timer tako-postgres-incr.timer
