
install_upgrade_helpers() {
  mkdir -p /etc/tako
  # The privileged helper reads only this root-owned configuration.
  printf '%s\n%s\n' "$TAKO_HOME" "$TAKO_USER" > /etc/tako/isolation.conf
  chown root:root /etc/tako /etc/tako/isolation.conf
  chmod 0755 /etc/tako
  chmod 0644 /etc/tako/isolation.conf
  cat > /usr/local/bin/tako-provision-app <<'EOF'
#!/bin/sh
set -eu
exec /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin /usr/local/bin/tako-server --provision-app "$@"
EOF
  chown root:root /usr/local/bin/tako-provision-app
  chmod 0755 /usr/local/bin/tako-provision-app
  helper_dir=/usr/local/libexec/tako
  mkdir -p "$helper_dir"
  chown root:root "$helper_dir"
  chmod 0755 "$helper_dir"
  printf '%s\n%s\n%s\n' "$TAKO_USER" "$TAKO_HOME" "$TAKO_SOCKET" > "$helper_dir/install-settings"
  chown root:root "$helper_dir/install-settings"
  chmod 0644 "$helper_dir/install-settings"
  printf '%s\n' "$TAKO_REGISTRY_PULLS" > "$helper_dir/registry-pulls"
  printf '%s\n' "$TAKO_VPN" > "$helper_dir/vpn-provider"
  chown root:root "$helper_dir/vpn-provider" "$helper_dir/registry-pulls"
  chmod 0644 "$helper_dir/vpn-provider" "$helper_dir/registry-pulls"
  cat > "$TAKO_SERVER_INSTALL_REFRESH_HELPER.new" <<'EOF'
#!/bin/sh
set -eu
exec /usr/bin/env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin /bin/sh /usr/local/libexec/tako/refresh "$@"
EOF
  # The previous refresh script can still be executing this installer.
  cat > "$helper_dir/refresh.new" <<'EOF'
#!/bin/sh
set -eu
[ "$#" -eq 2 ] || { echo "error: refresh requires an archive name and SHA-256" >&2; exit 1; }
archive_name="$1"
expected_sha="$2"
case "$archive_name" in
  tako-server-linux-x86_64-glibc.tar.zst|tako-server-linux-aarch64-glibc.tar.zst) ;;
  *) echo "error: unsupported release archive" >&2; exit 1 ;;
esac
case "$expected_sha" in
  ''|*[!a-fA-F0-9]*) echo "error: invalid release SHA-256" >&2; exit 1 ;;
esac
[ "${#expected_sha}" -eq 64 ] || { echo "error: invalid release SHA-256" >&2; exit 1; }

{
  IFS= read -r TAKO_USER
  IFS= read -r TAKO_HOME
  IFS= read -r TAKO_SOCKET
} < /usr/local/libexec/tako/install-settings
TAKO_VPN=native
if [ -r /usr/local/libexec/tako/vpn-provider ]; then
  IFS= read -r TAKO_VPN < /usr/local/libexec/tako/vpn-provider
fi
export TAKO_USER TAKO_HOME TAKO_SOCKET TAKO_VPN

temporary_dir="$(mktemp -d)"
installer="$temporary_dir/install-server.sh"
archive="$temporary_dir/$archive_name"
trap 'rm -rf "$temporary_dir"' EXIT

download() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$2" "$1"
  else
    echo "error: missing required downloader (curl or wget)" >&2
    exit 1
  fi
}
download "https://github.com/tako-sh/tako/releases/download/latest/$archive_name" "$archive"
if command -v sha256sum >/dev/null 2>&1; then
  actual_sha="$(sha256sum "$archive" | awk '{print $1}')"
else
  actual_sha="$(shasum -a 256 "$archive" | awk '{print $1}')"
fi
expected_sha="$(printf '%s' "$expected_sha" | tr 'A-F' 'a-f')"
[ "$actual_sha" = "$expected_sha" ] || { echo "error: release SHA-256 mismatch" >&2; exit 1; }
printf '%s\n' "$expected_sha" > "$archive.sha256"
zstd -d "$archive" --stdout | tar -xOf - scripts/install-tako-server.sh > "$installer"


rm -f /usr/local/libexec/tako/upgrade.prev.tar /usr/local/libexec/tako/upgrade.prev.tar.active
install -m 0755 /usr/local/bin/tako-server /usr/local/bin/tako-server.prev
if ! TAKO_SERVER_URL="file://$archive" TAKO_ALLOW_INSECURE_DOWNLOAD_BASE=1 TAKO_RESTART_SERVICE=0 sh "$installer" </dev/null; then
  /usr/local/bin/tako-server-service rollback
  exit 1
fi
EOF

  cat > "$TAKO_SERVER_SERVICE_HELPER.new" <<'EOF'
#!/bin/sh
set -eu
exec /usr/bin/env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin /bin/sh /usr/local/libexec/tako/service "$@"
EOF
  cat > "$helper_dir/service.new" <<'EOF'
#!/bin/sh
set -eu

action="${1:-}"
case "$action" in
  reload|restart|sync-runtime|upgrade-companions|rollback|cleanup-upgrade|reset|implode)
    [ "$#" -eq 1 ] || { echo "error: expected one maintenance action" >&2; exit 1; }
    ;;
  configure)
    [ "$#" -eq 4 ] || [ "$#" -eq 5 ] || { echo "error: configure requires HTTP and HTTPS ports, a VPN provider, and an optional VPN IP" >&2; exit 1; }
    case "$4" in
      native) ;;
      *) echo "error: only native Tako networking is supported" >&2; exit 1 ;;
    esac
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

saved_vpn=native
if [ -r /usr/local/libexec/tako/vpn-provider ]; then
  IFS= read -r saved_vpn < /usr/local/libexec/tako/vpn-provider
fi

backup=/usr/local/libexec/tako/upgrade.prev.tar
was_active() {
  [ -f "$backup.active" ] && grep -Fxq "$1" "$backup.active"
}

# Workload scopes, the namespace anchor and networking stay alive. Only
# replace a running controller if it cannot serve this binary's requests.
sync_runtime() {
  uid="$(id -u tako)" || return 1
  runtime_dir="/run/user/$uid"
  if ! [ -S "$runtime_dir/bus" ]; then
    if was_active tako-runtime; then echo 'error: runtime user bus unavailable during rollback' >&2; return 1; fi
    return 0
  fi
  as_tako() {
    runuser -u tako -- env XDG_RUNTIME_DIR="$runtime_dir" \
      DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime_dir/bus" "$@" </dev/null
  }
  as_tako systemctl --user daemon-reload || return 1
  if as_tako systemctl --user is-active --quiet tako-runtime.service; then
    if as_tako /usr/local/bin/tako-server runtime-ctl check >/dev/null 2>&1; then return 0; fi
    # A failed restart can leave the unit inactive or start-limited. Remember
    # that it was running so rollback can recover it without starting idle units.
    if [ -f "$backup" ]; then echo tako-runtime >> "$backup.active" || return 1; fi
  elif [ "$action" = rollback ] && was_active tako-runtime; then
    as_tako systemctl --user reset-failed tako-runtime.service || return 1
  else
    return 0
  fi
  as_tako systemctl --user restart tako-runtime.service || return 1
  as_tako /usr/local/bin/tako-server runtime-ctl check
}

case "$action" in
  sync-runtime)
    sync_runtime
    exit 0
    ;;
  upgrade-companions)
    # These processes execute the same binary as the primary. Refresh them
    # after its successful handoff (and after rollback), while upgrades still
    # block restores. Keep an intentionally stopped standby stopped.
    for service in tako-network-agent tako-server-standby; do
      if [ -f "/etc/systemd/system/$service.service" ]; then
        systemctl try-restart "$service"
      fi
    done
    exit 0
    ;;
  rollback)
    [ -f /usr/local/bin/tako-server.prev ] || { echo "error: previous tako-server binary not found" >&2; exit 1; }
    install -m 0755 /usr/local/bin/tako-server.prev /usr/local/bin/tako-server.new
    mv -f /usr/local/bin/tako-server.new /usr/local/bin/tako-server
    if [ -f "$backup" ]; then
      tar -C / --unlink-first -xf "$backup"
      systemctl daemon-reload
      # In a conditional the shell disables errexit inside sync_runtime.
      # Its individual failures must propagate while other services recover.
      failed=0
      sync_runtime || failed=1
      for unit in tako-network-helper tako-network-agent tako-server-standby; do
        if was_active "$unit" && ! systemctl is-active --quiet "$unit.service"; then
          systemctl reset-failed "$unit.service" || failed=1
          systemctl start "$unit.service" || failed=1
        elif [ "$unit" = tako-network-helper ] || [ "$failed" = 1 ]; then
          # The CLI refreshes active companions only after a successful rollback.
          systemctl try-restart "$unit.service" || failed=1
        fi
      done
      if [ -f "${backup%.tar}.crun" ]; then
        # Only retire the first helper after the legacy controller has
        # returned. Preserve the rollback files if recovery needs a retry.
        [ "$failed" = 0 ] || exit "$failed"
        rm -f /usr/local/bin/tako-run "${backup%.tar}.crun"
      fi
      rm -f "$backup" "$backup.active"
      exit "$failed"
    fi
    exit 0
    ;;
  cleanup-upgrade)
    rm -f /usr/local/bin/tako-server.prev "$backup" "$backup.active" "${backup%.tar}.crun"
    exit 0
    ;;
  configure)
    [ "$saved_vpn" = native ] && [ "$saved_vpn" = "$4" ] || { echo "error: server uses $saved_vpn; reinstall as administrator to change its VPN provider" >&2; exit 1; }
    management_host="$(/usr/local/libexec/tako/tako-network-helper --native-address "${5:-}")" || {
      echo "error: connect this server to $saved_vpn before starting tako-server" >&2; exit 1;
    }
    # The helper validates the assigned ULA. Keep its output safe for sed
    # even if the installed helper is stale or prints an extra diagnostic.
    case "$management_host" in
      *[!0-9a-f:]*) exit 1 ;;
      fc??:*|fd??:*) ;;
      *) exit 1 ;;
    esac
    for service_file in /etc/systemd/system/tako-server.service /etc/systemd/system/tako-server-standby.service; do
      [ -f "$service_file" ] || continue
      if [ "$service_file" != /etc/systemd/system/tako-server-standby.service ]; then
        if grep -q -- '--management-host ' "$service_file"; then
          sed -i "s/--management-host [^ ]*/--management-host $management_host/" "$service_file"
        else
          sed -i "s/--https-port [0-9][0-9]*/& --management-host $management_host/" "$service_file"
        fi
      fi
      sed -i "s/--http-port [0-9][0-9]*/--http-port $2/g; s/--https-port [0-9][0-9]*/--https-port $3/g" "$service_file"
    done
    if command -v systemctl >/dev/null 2>&1; then systemctl daemon-reload; fi
    action=restart
    ;;
  reset|implode)
    # reset leaves the network and deletes every app, its data and the server's
    # network identity, keeping the installed packages so the machine can be
    # added to a network again; implode also removes Tako.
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
    # Stopping the agent withdraws every peer and network SSH key first.
    if command -v systemctl >/dev/null 2>&1; then
      if [ -f /etc/systemd/system/tako-pairing.service ]; then
        systemctl disable --now tako-pairing-complete.path tako-pairing.service
        systemctl stop tako-pairing-complete.service
      fi
      systemctl stop tako-server tako-server-standby
      systemctl disable tako-server tako-server-standby 2>/dev/null || true
      if [ -f /etc/systemd/user/tako-runtime.service ]; then
        tako_uid="$(id -u "$tako_user")"
        runtime_dir="/run/user/$tako_uid"
        systemctl start "user@$tako_uid.service"
        runtime_as_user() {
          runuser -u "$tako_user" -- env XDG_RUNTIME_DIR="$runtime_dir" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime_dir/bus" "$@"
        }
        # The proxy does not own workload lifetimes. Fail closed on partial
        # cleanup before stopping the namespace owner or deleting any data.
        runtime_as_user systemctl --user start tako-runtime.service
        runtime_as_user /usr/local/bin/tako-server runtime-ctl reset
        runtime_as_user systemctl --user stop tako-runtime.service tako-runtime-network.service tako-runtime-anchor.service
        if [ "$action" = implode ]; then
          rm -f "/etc/systemd/system/user@$tako_uid.service.d/60-tako-runtime.conf" \
            /etc/systemd/user/tako-runtime.service /etc/systemd/user/tako-runtime-network.service \
            /etc/systemd/user/tako-runtime-anchor.service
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
      fi
      if [ -f /etc/systemd/system/tako-network-agent.service ]; then
        systemctl disable --now tako-network-agent.service
      fi
    fi
    # An isolated link still owns its UDP port after the agent stops. Remove
    # only networks recorded by the root helper, even if node data is missing.
    if [ -e /var/lib/tako-network-helper/state.json ]; then
      /usr/local/libexec/tako/tako-network-helper --reset || {
        echo 'error: unable to remove Tako-owned host networking. Correct the host state and retry reset.' >&2
        exit 1
      }
    fi
    if [ "$action" = implode ]; then
      rm -f /etc/systemd/system/tako-server.service \
        /etc/systemd/system/tako-server-standby.service \
        /etc/systemd/system/tako-network-agent.service \
        /etc/systemd/system/tako-runtime-ready.service \
        /etc/systemd/system/tako-pairing.service \
        /etc/systemd/system/tako-pairing-complete.path \
        /etc/systemd/system/tako-pairing-complete.service
      rm -rf /etc/systemd/system/tako-server.service.d
      if command -v systemctl >/dev/null 2>&1; then systemctl daemon-reload; fi
    fi
    rm -rf -- "$tako_home"
    rm -f -- "$tako_socket"
    rmdir -- "$(dirname "$tako_socket")" 2>/dev/null || true
    [ "$action" = implode ] || exit 0
    rm -f /usr/local/bin/tako-server /usr/local/bin/tako-server.prev /usr/local/bin/tako-run /usr/local/bin/tako-provision-app /usr/local/bin/tako-server-service /usr/local/bin/tako-server-install-refresh
    rm -f /etc/sudoers.d/tako /etc/tako/isolation.conf
    rm -rf /usr/local/libexec/tako
    exit 0
    ;;
esac

if command -v systemctl >/dev/null 2>&1; then
  # Enrollment and maintenance repair installs that were started without enabling boot startup.
  systemctl enable tako-server
  systemctl "$action" tako-server
else
  echo "error: systemd is required to manage tako-server" >&2
  exit 1
fi
EOF
  chmod 0755 "$TAKO_SERVER_SERVICE_HELPER.new" "$TAKO_SERVER_INSTALL_REFRESH_HELPER.new"
  chown root:root "$TAKO_SERVER_SERVICE_HELPER.new" "$TAKO_SERVER_INSTALL_REFRESH_HELPER.new" "$helper_dir/refresh.new" "$helper_dir/service.new"
  chmod 0644 "$helper_dir/refresh.new" "$helper_dir/service.new"
  mv -f "$helper_dir/service.new" "$helper_dir/service"
  mv -f "$TAKO_SERVER_SERVICE_HELPER.new" "$TAKO_SERVER_SERVICE_HELPER"
  mv -f "$helper_dir/refresh.new" "$helper_dir/refresh"
  mv -f "$TAKO_SERVER_INSTALL_REFRESH_HELPER.new" "$TAKO_SERVER_INSTALL_REFRESH_HELPER"

  cat > /etc/sudoers.d/tako <<EOF
# Managed by Tako install-server.
# Fixed root-owned helpers validate their arguments; no arbitrary root shell.
$TAKO_USER ALL=(root) NOPASSWD: /usr/local/bin/tako-provision-app *, $TAKO_SERVER_INSTALL_REFRESH_HELPER *, $TAKO_SERVER_SERVICE_HELPER reload, $TAKO_SERVER_SERVICE_HELPER restart, $TAKO_SERVER_SERVICE_HELPER upgrade-companions, $TAKO_SERVER_SERVICE_HELPER configure *, $TAKO_SERVER_SERVICE_HELPER rollback, $TAKO_SERVER_SERVICE_HELPER cleanup-upgrade, $TAKO_SERVER_SERVICE_HELPER reset, $TAKO_SERVER_SERVICE_HELPER implode
EOF
  chmod 0440 /etc/sudoers.d/tako

  if need_cmd visudo; then
    if ! visudo -cf /etc/sudoers.d/tako >/dev/null 2>&1; then
      echo "error: generated sudoers policy is invalid (/etc/sudoers.d/tako)" >&2
      exit 1
    fi
  fi
}
