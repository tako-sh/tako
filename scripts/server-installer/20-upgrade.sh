
install_host_helpers() {
  mkdir -p /etc/tako
  # The privileged helper reads only this root-owned configuration.
  printf '%s\n%s\n' "$TAKO_HOME" "$TAKO_USER" > /etc/tako/isolation.conf
  chown root:root /etc/tako /etc/tako/isolation.conf
  chmod 0755 /etc/tako
  chmod 0644 /etc/tako/isolation.conf
  helper_dir=/usr/local/libexec/tako
  mkdir -p "$helper_dir"
  chown root:root "$helper_dir"
  chmod 0755 "$helper_dir"
  printf '%s\n%s\n%s\n' "$TAKO_USER" "$TAKO_HOME" "$TAKO_SOCKET" > "$helper_dir/install-settings"
  chown root:root "$helper_dir/install-settings"
  chmod 0644 "$helper_dir/install-settings"
  printf '%s\n' "$TAKO_REGISTRY_PULLS" > "$helper_dir/registry-pulls"
  chown root:root "$helper_dir/registry-pulls"
  chmod 0644 "$helper_dir/registry-pulls"
  cat > "$TAKO_SERVER_SERVICE_HELPER.new" <<'EOF'
#!/bin/sh
set -eu
exec /usr/bin/env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin /bin/sh /usr/local/libexec/tako/service "$@"
EOF
  cat > "$helper_dir/service.new" <<'EOF'
#!/bin/sh
set -eu

action="${1:-}"
device="${2:-}"
case "$action" in
  restart|reload)
    [ "$#" -eq 1 ] || { echo "error: expected one maintenance action" >&2; exit 1; }
    ;;
  implode|check-identity)
    if [ "$action" = check-identity ] || [ "$#" -ne 1 ]; then
      [ "$#" -eq 2 ] && [ "${#device}" -eq 64 ] || {
        echo "error: expected a full device ID" >&2; exit 1;
      }
      case "$device" in
        *[!0-9a-f]*) echo "error: invalid device ID" >&2; exit 1 ;;
      esac
    fi
    ;;
  configure)
    [ "$#" -eq 3 ] || { echo "error: configure requires HTTP and HTTPS ports" >&2; exit 1; }
    for port in "$2" "$3"; do
      case "$port" in
        ''|*[!0-9]*) echo "error: ports must be between 1 and 65535" >&2; exit 1 ;;
      esac
      [ "${#port}" -le 5 ] && [ "$port" -ge 1 ] && [ "$port" -le 65535 ] || {
        echo "error: ports must be between 1 and 65535" >&2; exit 1;
      }
    done
    [ "$2" -ne "$3" ] || { echo "error: HTTP and HTTPS ports must differ" >&2; exit 1; }
    ;;
  *)
    echo "error: unsupported maintenance action" >&2
    exit 1
    ;;
esac

case "$action" in
  restart) exec systemctl restart tako-agent.service ;;
  reload) exec systemctl reload tako-proxy.service ;;
  configure)
    # A live listener cannot change port. Release it only for an explicit
    # change, before regenerating the socket definitions.
    if ! grep -q -- "--http-port $2 --https-port $3$" /etc/systemd/system/tako-proxy.service; then
      systemctl stop tako-proxy.service tako-proxy.socket tako-agent.service
    fi
    for service_file in /etc/systemd/system/tako-agent.service /etc/systemd/system/tako-proxy.service; do
      sed -i "s/--http-port [0-9][0-9]*/--http-port $2/g; s/--https-port [0-9][0-9]*/--https-port $3/g" "$service_file"
    done
    /usr/local/libexec/tako/activate-network "$2" "$3"
    systemctl enable --now tako-agent.service tako-proxy.socket tako-proxy.service tako-updater.timer
    exit 0
    ;;
  implode|check-identity)
    # Network membership is revoked by the CLI before local teardown.
    {
      IFS= read -r tako_user
      IFS= read -r tako_home
      IFS= read -r tako_socket
    } < /usr/local/libexec/tako/install-settings
    # Refuse broad directories, including an administrator's invalid install setting.
    case "$tako_home" in
      /opt/?*|/srv/?*|/var/lib/?*) ;;
      *) echo "error: remove this custom data directory as administrator" >&2; exit 1 ;;
    esac
    case "$tako_socket" in
      /run/?*/?*|/var/run/?*/?*) ;;
      *) echo "error: remove this custom socket directory as administrator" >&2; exit 1 ;;
    esac
    case "$tako_home:$tako_socket" in
      *..*) echo "error: invalid install paths" >&2; exit 1 ;;
    esac
    if [ -n "$device" ]; then
      runuser -u "$tako_user" -- /usr/local/bin/tako-agent --data-dir "$tako_home" check-identity "$device" || {
        echo "error: could not confirm the installed Tako device ID" >&2; exit 1;
      }
    fi
    [ "$action" != check-identity ] || exit 0
    # Stopping the agent withdraws every peer and network SSH key first.
    if command -v systemctl >/dev/null 2>&1; then
      if [ -f /etc/systemd/system/tako-pairing.service ]; then
        systemctl disable --now tako-pairing-complete.path tako-pairing.service
        systemctl stop tako-pairing-complete.service tako-pairing.socket
      fi
      systemctl stop tako-updater.timer
      for mode in tako-updater tako-updater-approved tako-updater-automatic; do
        case "$(systemctl show --property=ActiveState --value "$mode.service")" in
          activating|active) echo 'error: wait for the in-progress update to finish' >&2; exit 1 ;;
        esac
      done
      if [ -f /etc/systemd/system/tako-console-report.timer ]; then
        systemctl disable --now tako-console-report.timer
        systemctl stop tako-console-report.service
      fi
      if [ -f /etc/systemd/system/tako-postgres-ha.service ]; then
        systemctl disable --now tako-postgres-full.timer tako-postgres-incr.timer
        systemctl stop tako-postgres-backup@full.service tako-postgres-backup@incr.service tako-postgres-ha.service
        rm -f /etc/systemd/system/tako-postgres-full.timer /etc/systemd/system/tako-postgres-incr.timer \
          /etc/systemd/system/tako-postgres-ha.service /etc/systemd/system/tako-postgres-backup@.service \
          /etc/systemd/system/tako-agent.service.d/postgres.conf
      fi
      systemctl stop tako-proxy.socket tako-proxy.service tako-agent.service
      systemctl stop tako-provision.socket 'tako-provision@*.service'
      systemctl disable tako-updater.timer tako-proxy.socket tako-proxy.service tako-agent.service 2>/dev/null || true
      if [ -f /etc/systemd/user/roka-runtime.service ]; then
        systemctl stop tako-runtime-ready.service
        tako_uid="$(id -u "$tako_user")"
        runtime_dir="/run/user/$tako_uid"
        systemctl start "user@$tako_uid.service"
        runtime_as_user() {
          runuser -u "$tako_user" -- env XDG_RUNTIME_DIR="$runtime_dir" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime_dir/bus" "$@"
        }
        # The proxy does not own workload lifetimes. Fail closed on partial
        # cleanup before stopping the namespace owner or deleting any data.
        runtime_as_user systemctl --user start roka-runtime.service
        runtime_as_user /usr/local/bin/roka-runtime runtime-ctl reset
        runtime_as_user systemctl --user stop roka-runtime.service roka-runtime-network.service roka-runtime-anchor.service
        rm -f "/etc/systemd/system/user@$tako_uid.service.d/60-tako-runtime.conf" \
          /etc/systemd/user/roka-runtime.service /etc/systemd/user/roka-runtime-network.service \
          /etc/systemd/user/roka-runtime-anchor.service
        runtime_as_user systemctl --user daemon-reload
        if [ -f /usr/local/libexec/tako/runtime-apparmor-owner ]; then
          apparmor_parser -R /etc/apparmor.d/tako-runtime
          rm -f /etc/apparmor.d/tako-runtime
        fi
        linger_owner=/usr/local/libexec/tako/runtime-linger-owner
        if [ -f "$linger_owner" ] && [ "$(cat "$linger_owner")" = "$tako_user" ]; then
          loginctl disable-linger "$tako_user"
          rm -f "$linger_owner"
        fi
      fi
      if [ -f /etc/systemd/system/tako-network-agent.service ]; then
        systemctl disable --now tako-network-agent.service
        systemctl stop tako-dns.socket
      fi
      if [ -f /etc/systemd/system/tako-network.socket ]; then
        systemctl disable --now tako-network.socket
        systemctl stop tako-network.service tako-network.target 'tako-network@*.service'
      fi
    fi
    # An isolated link still owns its UDP port after the agent stops. Remove
    # only networks recorded by the root helper, even if node data is missing.
    if [ -e /var/lib/tako-network/state.json ] || [ -f /etc/ssh/sshd_config.d/00-tako-network.conf ]; then
      /usr/local/libexec/tako/tako-network --reset || {
        echo 'error: unable to remove Tako-owned host networking. Correct the host state and retry removal.' >&2
        exit 1
      }
    fi
    if command -v systemctl >/dev/null 2>&1; then
      if systemctl is-active --quiet ssh; then systemctl reload ssh; fi
      if systemctl is-active --quiet sshd; then systemctl reload sshd; fi
    fi
    rm -f /etc/systemd/system/tako-console-report.timer /etc/systemd/system/tako-console-report.service \
      /etc/systemd/system/tako-network.socket /etc/systemd/system/tako-network.service \
      /etc/systemd/system/tako-network.target /etc/systemd/system/tako-network@.service \
      /etc/systemd/system/tako-agent.service \
      /etc/systemd/system/tako-proxy.service /etc/systemd/system/tako-proxy.socket \
      /etc/systemd/system/tako-dns.socket /etc/systemd/system/tako-pairing.socket \
      /etc/systemd/system/tako-provision.socket /etc/systemd/system/tako-provision@.service \
      /etc/systemd/system/tako-updater*.service /etc/systemd/system/tako-updater.timer \
      /etc/systemd/system/tako-runtime-restart.service /etc/polkit-1/rules.d/50-tako.rules \
      /etc/systemd/system/tako-network-agent.service \
      /etc/systemd/system/tako-runtime-ready.service \
      /etc/systemd/system/tako-pairing.service \
      /etc/systemd/system/tako-pairing-complete.path \
      /etc/systemd/system/tako-pairing-complete.service
    rm -f /etc/systemd/system/tako-runtime-ready.service.d/recovery.conf
    if command -v systemctl >/dev/null 2>&1; then systemctl daemon-reload; fi
    rm -rf -- "$tako_home"
    rm -f -- "$tako_socket"
    rmdir -- "$(dirname "$tako_socket")" 2>/dev/null || true
    rm -f /usr/local/bin/tako-agent /usr/local/bin/tako-proxy /usr/local/bin/tako-image-worker \
      /usr/local/bin/tako-runtime /usr/local/bin/tako-server-service \
      /usr/local/bin/roka /usr/local/bin/roka-runtime /usr/local/bin/roka-run
    rm -f /usr/local/libexec/roka/umoci /usr/local/libexec/roka/userns/unshare /usr/local/libexec/roka/userns/bwrap
    rmdir /usr/local/libexec/roka/userns /usr/local/libexec/roka 2>/dev/null || true
    rm -rf /etc/tako/postgres-ha
    rm -f /etc/tako/updates.json /etc/tako/isolation.conf /etc/tako-console/identity \
      /var/lib/tako-network/state.json /var/lib/tako-network/lock /etc/ssh/tako-network/authorized_keys
    rmdir /etc/tako /etc/tako-console /var/lib/tako-network /etc/ssh/tako-network /etc/wireguard/tako 2>/dev/null || true
    rm -rf /usr/local/libexec/tako /var/lib/tako-updater /var/lib/tako-rollout
    exit 0
    ;;
esac
EOF
  chown root:root "$TAKO_SERVER_SERVICE_HELPER.new" "$helper_dir/service.new"
  chmod 0755 "$TAKO_SERVER_SERVICE_HELPER.new"
  chmod 0644 "$helper_dir/service.new"
  mv -f "$helper_dir/service.new" "$helper_dir/service"
  mv -f "$TAKO_SERVER_SERVICE_HELPER.new" "$TAKO_SERVER_SERVICE_HELPER"
}
