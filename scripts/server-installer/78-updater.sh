# A service identity can only request a fixed installed update. The updater and
# service user have separate allowlists for component activation.
install_updater_units() {
  mkdir -p /etc/polkit-1/rules.d
  cat > /etc/polkit-1/rules.d/50-tako.rules <<EOF
polkit.addRule(function(action, subject) {
  if (action.id !== "org.freedesktop.systemd1.manage-units") return;
  var unit = action.lookup("unit");
  var verb = action.lookup("verb");
  if (subject.user === "$TAKO_USER" &&
      ((verb === "start" && (unit === "tako-updater.service" || unit === "tako-updater-approved.service")) ||
       (verb === "restart" && unit === "tako-agent.service") ||
       (verb === "reload" && unit === "tako-proxy.service"))) {
    return polkit.Result.YES;
  }
  if (subject.user !== "tako-updater") return;
  if ((unit === "tako-agent.service" && verb === "restart") ||
      (unit === "tako-proxy.service" && (verb === "reload" || verb === "restart")) ||
      (unit === "tako-runtime-restart.service" && verb === "start")) {
    return polkit.Result.YES;
  }
});
EOF
  chmod 0644 /etc/polkit-1/rules.d/50-tako.rules

  cat > /etc/systemd/system/tako-runtime-restart.service <<EOF
[Unit]
Description=Restart only the Tako OCI controller and verify its API
Requires=user@$tako_uid.service
After=user@$tako_uid.service
[Service]
Type=oneshot
User=$TAKO_USER
Group=$TAKO_USER
NoNewPrivileges=yes
CapabilityBoundingSet=
Environment=XDG_RUNTIME_DIR=/run/user/$tako_uid
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus
ExecStart=systemctl --user restart tako-runtime.service
ExecStart=/usr/local/bin/tako-runtime runtime-ctl check
TimeoutStartSec=90
EOF
  cat > /etc/systemd/system/tako-updater-recover.service <<'EOF'
[Unit]
Description=Restore the previous Tako Server release after an interrupted upgrade
Before=tako-runtime-ready.service tako-agent.service tako-proxy.service
[Service]
Type=oneshot
User=tako-updater
Group=tako-updater
ExecStart=/usr/local/libexec/tako/tako-updater recover
RemainAfterExit=yes
NoNewPrivileges=yes
CapabilityBoundingSet=
ProtectSystem=strict
ReadWritePaths=/var/lib/tako-updater
PrivateNetwork=yes
EOF
  for mode in manual automatic approved; do
    name=tako-updater
    if [ "$mode" != manual ]; then name=$name-$mode; fi
    cat > "/etc/systemd/system/$name.service" <<EOF
[Unit]
Description=Tako Server signed update ($mode)
Wants=network-online.target
After=network-online.target tako-updater-recover.service
Requires=tako-updater-recover.service
StartLimitIntervalSec=15min
StartLimitBurst=3
[Service]
Type=oneshot
User=tako-updater
Group=tako-updater
ExecStart=/usr/local/libexec/tako/tako-updater $mode
Restart=on-abnormal
RestartSec=5
TimeoutStartSec=20min
NoNewPrivileges=yes
CapabilityBoundingSet=
PrivateDevices=yes
PrivateTmp=yes
ProtectHome=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/tako-updater
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK
UMask=0022
EOF
  done
  cat > /etc/systemd/system/tako-updater.timer <<'EOF'
[Unit]
Description=Check the local Tako Server patch policy
[Timer]
Unit=tako-updater-automatic.service
OnCalendar=hourly
RandomizedDelaySec=15min
Persistent=true
[Install]
WantedBy=timers.target
EOF
}
