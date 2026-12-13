#!/bin/sh
set -eu

# Tako installer (POSIX sh)
#
# Usage:
#   curl -fsSL https://tako.sh/install-server.sh | sudo sh
#
# What it does:
# - downloads and installs `tako-server`
# - installs the rootless OCI runtime and network services
# - creates OS user `tako`
# - installs systemd units for `tako-server`
# - installs maintenance helpers and sudoers for the tako service user
#
# Optional env vars:
#   TAKO_USER               default: tako
#   TAKO_HOME               default: /opt/tako
#   TAKO_SOCKET             default: /var/run/tako/tako.sock
#   TAKO_HTTP_PORT          public HTTP port for tako-server (default: 80)
#   TAKO_HTTPS_PORT         public HTTPS port for tako-server (default: 443)
#   TAKO_VPN_PROVIDER       native only (alias: TAKO_VPN; default: native)
#   TAKO_NETWORK_HELPER_SOURCE / TAKO_NETWORK_HELPER_SHA256
#                           optional local native helper and required digest
#   TAKO_MANAGEMENT_HOST    assigned native network IP to bind remote management on (optional)
#                           if unset, installer reads applied native network state
#   TAKO_SSH_PUBKEY         public key line to authorize for TAKO_USER (optional)
#   TAKO_PAIRING_ENDPOINT   reachable pairing host:port (default: local route address and HTTPS port)
#   TAKO_WIREGUARD_ENDPOINT advertised peer IP:UDP port (default: local route address on 51820)
#   TAKO_ADVERTISED_HTTPS_PORT  external HTTPS port when using port forwarding
#   TAKO_PAIRING_TOKEN_FILE new root-only token file in a trusted directory for unattended installs
#
#   TAKO_SERVER_URL         override archive URL (.tar.zst or .tar.gz; optional)
#   TAKO_DOWNLOAD_BASE_URL  override release download base URL (optional)
#   TAKO_ALLOW_INSECURE_DOWNLOAD_BASE
#                           default: unset
#                           set 1/true/yes/on to allow non-HTTPS download overrides for local testing
#   TAKO_REPO_OWNER         default: tako-sh
#   TAKO_REPO_NAME          default: tako
#   TAKO_RELEASE_TAG        default: latest
#   GH_TOKEN/GITHUB_TOKEN   optional GitHub token for release downloads
#   TAKO_SERVER_NAME        server identity for metrics labels (optional)
#                           defaults to the machine hostname
#   TAKO_RESTART_SERVICE    default: 1 (set 0/false to install or refresh without starting the service)

if [ "$(id -u)" -ne 0 ]; then
  echo "error: run as root (use sudo)" >&2
  exit 1
fi

if [ "$(uname -s)" != "Linux" ]; then
  echo "error: this installer supports Linux only" >&2
  exit 1
fi

TAKO_USER="${TAKO_USER:-tako}"
TAKO_HOME="${TAKO_HOME:-/opt/tako}"
TAKO_SOCKET="${TAKO_SOCKET:-/var/run/tako/tako.sock}"
TAKO_HTTP_PORT="${TAKO_HTTP_PORT:-}"
TAKO_HTTPS_PORT="${TAKO_HTTPS_PORT:-}"
TAKO_MANAGEMENT_HOST="${TAKO_MANAGEMENT_HOST:-}"
TAKO_VPN="${TAKO_VPN_PROVIDER:-${TAKO_VPN:-}}"
TAKO_DOWNLOAD_BASE_URL="${TAKO_DOWNLOAD_BASE_URL:-}"
TAKO_ALLOW_INSECURE_DOWNLOAD_BASE="${TAKO_ALLOW_INSECURE_DOWNLOAD_BASE:-}"
TAKO_REPO_OWNER="${TAKO_REPO_OWNER:-tako-sh}"
TAKO_REPO_NAME="${TAKO_REPO_NAME:-tako}"
TAKO_RELEASE_TAG="${TAKO_RELEASE_TAG:-latest}"
TAKO_RESTART_SERVICE="${TAKO_RESTART_SERVICE:-1}"
TAKO_MANAGEMENT_ARGS=""
TAKO_NETWORK_UNIT_ARGS=""
TAKO_PUBLIC_PORT_ARGS=""
TAKO_SERVER_CAPABILITIES="cap_net_bind_service,cap_setuid,cap_setgid,cap_kill"
TAKO_SERVER_INSTALL_REFRESH_HELPER="/usr/local/bin/tako-server-install-refresh"
TAKO_SERVER_SERVICE_HELPER="/usr/local/bin/tako-server-service"
TAKO_MANAGEMENT_AUTH_KEYS="$TAKO_HOME/management-authorized-keys"

need_cmd() { command -v "$1" >/dev/null 2>&1; }

usage() {
  cat <<EOF
Usage: install-tako-server.sh [--http-port PORT] [--https-port PORT]

Options:
  --http-port PORT    Public HTTP port for tako-server (default: 80)
  --https-port PORT   Public HTTPS port for tako-server (default: 443)
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --http-port)
      shift
      if [ "$#" -eq 0 ]; then
        echo "error: --http-port requires a value" >&2
        exit 1
      fi
      TAKO_HTTP_PORT="$1"
      ;;
    --http-port=*)
      TAKO_HTTP_PORT="${1#--http-port=}"
      ;;
    --https-port)
      shift
      if [ "$#" -eq 0 ]; then
        echo "error: --https-port requires a value" >&2
        exit 1
      fi
      TAKO_HTTPS_PORT="$1"
      ;;
    --https-port=*)
      TAKO_HTTPS_PORT="${1#--https-port=}"
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
  shift
done

github_auth_header() {
  url="$1"
  case "$url" in
    https://github.com/*|https://api.github.com/*|https://raw.githubusercontent.com/*)
      github_token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
      if [ -n "$github_token" ]; then
        printf 'Authorization: Bearer %s\n' "$github_token"
      fi
      ;;
  esac
}

download_file() {
  src="$1"
  dest="$2"
  case "$src" in
    file://*)
      cp "${src#file://}" "$dest"
      ;;
    *)
      auth_header="$(github_auth_header "$src")"
      if need_cmd curl; then
        set -- --retry 3 --retry-max-time 90
        # curl before 7.71 supports ordinary retries but not --retry-all-errors.
        if curl --retry-all-errors --version >/dev/null 2>&1; then
          set -- "$@" --retry-all-errors
        fi
        if [ -n "$auth_header" ]; then
          set -- "$@" -H "$auth_header"
        fi
        curl -fsSL "$@" "$src" -o "$dest"
      else
        if [ -n "$auth_header" ]; then
          wget --header="$auth_header" -qO "$dest" "$src"
        else
          wget -qO "$dest" "$src"
        fi
      fi
      ;;
  esac
}

download_stdout() {
  url="$1"
  case "$url" in
    file://*)
      cat "${url#file://}"
      ;;
    *)
      auth_header="$(github_auth_header "$url")"
      if need_cmd curl; then
        if [ -n "$auth_header" ]; then
          curl -fsSL -H "$auth_header" "$url"
        else
          curl -fsSL "$url"
        fi
      else
        if [ -n "$auth_header" ]; then
          wget --header="$auth_header" -qO- "$url"
        else
          wget -qO- "$url"
        fi
      fi
      ;;
  esac
}

is_enabled() {
  case "${1:-}" in
    1|true|TRUE|yes|YES|on|ON)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

# Shared by installation and the root-owned recovery helper. Accept only an
# address reported by the selected local agent, never an arbitrary private IP.
vpn_functions() {
  cat <<'VPN_EOF'
valid_management_ip() {
  case "$1" in
    *:*)
      printf '%s\n' "$1" | awk -F: '
        {
          first = tolower($1)
          if (length(first) != 4 || (substr(first, 1, 2) != "fc" && substr(first, 1, 2) != "fd")) exit 1
          value = $0
          compressed = sub(/::/, ":", value)
          if (value ~ /::/ || (!compressed && NF != 8)) exit 1
          groups = 0
          for (i = 1; i <= NF; i++) {
            if ($i == "") continue
            if ($i !~ /^[a-fA-F0-9]+$/ || length($i) > 4) exit 1
            groups++
          }
          if (compressed && groups >= 8) exit 1
          if (!compressed && groups != 8) exit 1
        }
      '
      ;;
    *)
      printf '%s\n' "$1" | awk -F. '
        NF == 4 {
          for (i = 1; i <= 4; i++) {
            if ($i !~ /^[0-9]+$/ || $i < 0 || $i > 255) exit 1
          }
          if ($1 == 10 || ($1 == 172 && $2 >= 16 && $2 <= 31) ||
              ($1 == 192 && $2 == 168) || ($1 == 100 && $2 >= 64 && $2 <= 127)) exit 0
        }
        { exit 1 }
      '
      ;;
  esac
}

detect_management_ip() {
  provider="$1"
  preferred="${2:-}"
  case "$provider" in
    native)
      addresses="$(/usr/local/libexec/tako/native-address "$preferred" 2>/dev/null)" || return 1
      ;;
    *) echo "error: only native Tako networking is supported; enroll with tako network server add --network <network>" >&2; return 1 ;;
  esac
  for address in $addresses; do
    if valid_management_ip "$address" && { [ -z "$preferred" ] || [ "$address" = "$preferred" ]; }; then
      printf '%s\n' "$address"
      return 0
    fi
  done
  return 1
}
VPN_EOF
}
eval "$(vpn_functions)"

configure_management_http() {
  saved_vpn=native
  if [ -r /usr/local/libexec/tako/vpn-provider ]; then
    IFS= read -r saved_vpn < /usr/local/libexec/tako/vpn-provider
  fi
  TAKO_VPN="${TAKO_VPN:-$saved_vpn}"
  case "$TAKO_VPN" in
    native) ;;
    *) echo "error: only native Tako networking is supported; re-enroll with tako network server add --network <network>" >&2; exit 1 ;;
  esac

  requested_management_host="$TAKO_MANAGEMENT_HOST"
  preferred_management_host="$requested_management_host"
  if [ -z "$preferred_management_host" ] && [ "$TAKO_VPN" = "$saved_vpn" ]; then
    preferred_management_host="$(existing_service_arg_value --management-host || true)"
  fi
  TAKO_MANAGEMENT_HOST="$(detect_management_ip "$TAKO_VPN" "$preferred_management_host" || true)"
  if [ -z "$TAKO_MANAGEMENT_HOST" ] && [ -z "$requested_management_host" ]; then
    TAKO_MANAGEMENT_HOST="$(detect_management_ip "$TAKO_VPN" || true)"
  fi
  if [ -n "$requested_management_host" ] && [ -z "$TAKO_MANAGEMENT_HOST" ]; then
    echo "error: TAKO_MANAGEMENT_HOST must be an address assigned to this server by $TAKO_VPN." >&2
    exit 1
  fi
  if [ -n "$TAKO_MANAGEMENT_HOST" ]; then
    TAKO_MANAGEMENT_ARGS="--management-host $TAKO_MANAGEMENT_HOST"
    echo "OK remote management bound to $TAKO_VPN address $TAKO_MANAGEMENT_HOST"
    return
  fi
  if [ -e "$TAKO_HOME/native-network.json" ] && is_enabled "$TAKO_RESTART_SERVICE"; then
    echo "error: this server is enrolled but its network address is unavailable. Check systemctl status tako-network-agent." >&2
    exit 1
  fi
}

process_has_management_host() {
  pid="$1"
  host="$2"
  case "$pid" in
    ''|0|*[!0-9]*)
      return 1
      ;;
  esac
  if [ ! -r "/proc/$pid/cmdline" ]; then
    return 1
  fi

  cmdline="$(tr '\000' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)"
  case "$cmdline" in
    *"--management-host $host"*|*"--management-host=$host"*)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

cmdline_arg_value() {
  _cmdline="$1"
  _arg="$2"
  printf '%s\n' "$_cmdline" | awk -v arg="$_arg" '
    {
      for (i = 1; i <= NF; i++) {
        if ($i == arg && (i + 1) <= NF) {
          print $(i + 1)
          exit
        }
        prefix = arg "="
        if (index($i, prefix) == 1) {
          print substr($i, length(prefix) + 1)
          exit
        }
      }
    }
  '
}

process_has_public_ports() {
  pid="$1"
  http_port="$2"
  https_port="$3"
  case "$pid" in
    ''|0|*[!0-9]*)
      return 1
      ;;
  esac
  if [ ! -r "/proc/$pid/cmdline" ]; then
    return 1
  fi

  cmdline="$(tr '\000' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)"
  running_http="$(cmdline_arg_value "$cmdline" "--http-port")"
  if [ -z "$running_http" ]; then
    running_http="$(cmdline_arg_value "$cmdline" "--port")"
  fi
  running_https="$(cmdline_arg_value "$cmdline" "--https-port")"
  if [ -z "$running_https" ]; then
    running_https="$(cmdline_arg_value "$cmdline" "--tls-port")"
  fi

  [ "${running_http:-80}" = "$http_port" ] && [ "${running_https:-443}" = "$https_port" ]
}

systemd_main_pid() {
  systemctl show -p MainPID --value tako-server 2>/dev/null || true
}

require_secure_download_override() {
  value="$1"
  case "$value" in
    https://*|file://*)
      return 0
      ;;
  esac
  if is_enabled "$TAKO_ALLOW_INSECURE_DOWNLOAD_BASE"; then
    echo "warning: using insecure download override '$value' for local testing" >&2
    return 0
  fi
  echo "error: insecure download override '$value' is not allowed; use https:// or set TAKO_ALLOW_INSECURE_DOWNLOAD_BASE=1 for local testing" >&2
  exit 1
}

systemd_is_usable() {
  if ! need_cmd systemctl; then
    return 1
  fi

  # Containers can have systemctl installed without systemd as PID 1.
  if [ ! -d /run/systemd/system ]; then
    return 1
  fi

  if ! systemctl show-environment >/dev/null 2>&1; then
    return 1
  fi

  return 0
}

detect_service_manager() {
  if systemd_is_usable; then
    echo "systemd"
    return
  fi

  echo "none"
}

SERVICE_MANAGER="$(detect_service_manager)"

existing_service_arg_value() {
  _arg="$1"
  for _file in /etc/systemd/system/tako-server.service; do
    if [ -r "$_file" ]; then
      _value="$(cmdline_arg_value "$(sed -n 's/.*ExecStart=//p' "$_file" 2>/dev/null)" "$_arg")"
      if [ -n "$_value" ]; then
        printf '%s\n' "$_value"
        return 0
      fi
    fi
  done
  return 1
}

existing_http_port() {
  existing_service_arg_value "--http-port" || existing_service_arg_value "--port" || true
}

existing_https_port() {
  existing_service_arg_value "--https-port" || existing_service_arg_value "--tls-port" || true
}

validate_port_value() {
  label="$1"
  value="$2"
  case "$value" in
    ''|*[!0-9]*)
      echo "error: $label must be between 1 and 65535" >&2
      exit 1
      ;;
  esac
  if [ "$value" -lt 1 ] || [ "$value" -gt 65535 ]; then
    echo "error: $label must be between 1 and 65535" >&2
    exit 1
  fi
}

configure_public_ports() {
  default_http="$(existing_http_port)"
  default_https="$(existing_https_port)"
  default_http="${default_http:-80}"
  default_https="${default_https:-443}"

  TAKO_HTTP_PORT="${TAKO_HTTP_PORT:-$default_http}"
  TAKO_HTTPS_PORT="${TAKO_HTTPS_PORT:-$default_https}"

  validate_port_value "HTTP port" "$TAKO_HTTP_PORT"
  validate_port_value "HTTPS port" "$TAKO_HTTPS_PORT"
  if [ "$TAKO_HTTP_PORT" = "$TAKO_HTTPS_PORT" ]; then
    echo "error: HTTP and HTTPS ports must differ" >&2
    exit 1
  fi

  if [ "$TAKO_HTTP_PORT" != "80" ]; then
    echo "warning: ACME HTTP-01 needs public port 80. Forward port 80 to Tako, or use DNS-01/manual certificates." >&2
  fi

  TAKO_PUBLIC_PORT_ARGS="--http-port $TAKO_HTTP_PORT --https-port $TAKO_HTTPS_PORT"
  echo "OK public ports: HTTP $TAKO_HTTP_PORT, HTTPS $TAKO_HTTPS_PORT"
}

# The membership proof needs a public host key readable by the service user,
# including on machines where sshd has never started.
ensure_pairing_host_key() (
  host_key="$1"
  key_owner="$(command id -u)"
  for key_file in "$host_key" "$host_key.pub"; do
    if [ -e "$key_file" ] || [ -L "$key_file" ]; then
      if [ -z "$(find "$key_file" -prune -type f -uid "$key_owner" ! -perm -020 ! -perm -002 -print)" ]; then
        echo "error: unsafe SSH host key file: $key_file" >&2
        exit 1
      fi
    fi
  done
  if [ ! -f "$host_key" ] && [ -e "$host_key.pub" ]; then
    echo 'error: Ed25519 SSH host private key is missing; restore the host key before pairing' >&2
    exit 1
  fi
  # Stage next to the destination. Neither a failed derivation nor an
  # interrupted write can publish an incomplete key.
  stage="$(mktemp -d "${host_key}.XXXXXX")"
  trap 'rm -rf "$stage"' EXIT
  trap 'exit 1' HUP INT TERM
  if [ ! -e "$host_key" ]; then
    ssh-keygen -q -t ed25519 -N '' -f "$stage/key"
    # Install the private key exclusively. Never replace an existing host identity.
    ln "$stage/key" "$host_key"
  else
    ssh-keygen -y -P '' -f "$host_key" > "$stage/key.pub"
  fi
  read -r key_type key_blob comment < "$stage/key.pub"
  if [ "$key_type" != ssh-ed25519 ]; then
    echo 'error: the SSH host private key for pairing must be Ed25519' >&2
    exit 1
  fi
  # Keep an existing public key and its optional comment only when it is safe
  # for the service to read and actually matches the host's private key.
  if [ -s "$host_key.pub" ] && [ -n "$(find "$host_key.pub" -prune -links 1 -perm -004 -print)" ] &&
      awk -v kind="$key_type" -v blob="$key_blob" '
        NR == 1 { matches = ($1 == kind && $2 == blob) }
        END { exit !(NR == 1 && matches) }
      ' "$host_key.pub"; then
    exit 0
  fi
  chmod 0644 "$stage/key.pub"
  mv -f "$stage/key.pub" "$host_key.pub"
)

install_systemd_pairing_units() {
  cat > /etc/systemd/system/tako-pairing.service <<EOF
[Unit]
Description=Tako server pairing
After=network.target
ConditionPathExists=!/opt/tako/native-network.json
[Service]
Type=exec
User=tako
Group=tako
UMask=0077
NoNewPrivileges=true
ProtectHome=true
ProtectSystem=strict
ReadWritePaths=/opt/tako
PrivateDevices=true
PrivateTmp=true
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
ExecStart=/usr/local/bin/tako-server pairing serve --data-dir /opt/tako --listen-port $TAKO_HTTPS_PORT
Restart=on-failure
RestartSec=1
[Install]
WantedBy=multi-user.target
EOF
  # The atomic membership file survives an interrupted pairing response and a
  # reboot. Falling off the end of the pairing process alone is insufficient.
  cat > /etc/systemd/system/tako-pairing-complete.path <<'EOF'
[Unit]
Description=Watch for completed Tako server enrollment
[Path]
PathExists=/opt/tako/native-network.json
[Install]
WantedBy=multi-user.target
EOF
  cat > /etc/systemd/system/tako-pairing-complete.service <<EOF
[Unit]
Description=Start enrolled Tako services
[Service]
Type=oneshot
ExecStart=/usr/local/libexec/tako/complete-pairing $TAKO_HTTP_PORT $TAKO_HTTPS_PORT
RemainAfterExit=yes
Restart=on-failure
RestartSec=10
EOF
  cat > /usr/local/libexec/tako/complete-pairing <<'EOF'
#!/bin/sh
set -eu
systemctl enable --now tako-network-agent.service
# Give the listener time to finish its response and the agent time to apply
# the signed network membership. The helper verifies the assigned address.
count=0
while systemctl is-active --quiet tako-pairing.service || ! /usr/local/libexec/tako/native-address >/dev/null; do
  count=$((count + 1))
  if [ "$count" -ge 30 ]; then
    echo 'error: enrollment is saved. Check tako-pairing and tako-network-agent service status.' >&2
    exit 1
  fi
  sleep 1
done
/usr/local/bin/tako-server-service configure "$1" "$2" native
systemctl disable tako-pairing.service tako-pairing-complete.path
EOF
  chmod 0755 /usr/local/libexec/tako/complete-pairing
}

issue_pairing_token() {
  # Route lookups consult the kernel without sending traffic. A NAT gateway
  # cannot be inferred this way; the administrator can supply public endpoints.
  address=""
  for dest in 1.1.1.1 2606:4700:4700::1111; do
    address="$(ip -o route get "$dest" 2>/dev/null | awk '{for (i=1; i<NF; i++) if ($i=="src") {print $(i+1); exit}}')"
    [ -z "$address" ] || break
  done
  if [ -z "$address" ] && { [ -z "${TAKO_PAIRING_ENDPOINT:-}" ] || [ -z "${TAKO_WIREGUARD_ENDPOINT:-}" ]; }; then
    echo 'error: no route address found. Set TAKO_PAIRING_ENDPOINT and TAKO_WIREGUARD_ENDPOINT to reachable endpoints and rerun the installer.' >&2
    return 1
  fi
  case "$address" in *:*) address="[$address]";; esac
  endpoint="${TAKO_PAIRING_ENDPOINT:-$address:$TAKO_HTTPS_PORT}"
  wg_endpoint="${TAKO_WIREGUARD_ENDPOINT:-$address:51820}"
  set -- runuser -u "$TAKO_USER" -- /usr/local/bin/tako-server pairing issue \
    --data-dir "$TAKO_HOME" --endpoint "$endpoint" --wireguard-endpoint "$wg_endpoint" \
    --https-port "${TAKO_ADVERTISED_HTTPS_PORT:-$TAKO_HTTPS_PORT}" --listen-port "$TAKO_HTTPS_PORT" --ssh-port "${TAKO_SSH_PORT:-22}"
  if [ -n "${TAKO_PAIRING_TOKEN_FILE:-}" ]; then
    # Drop privileges for the issuer. Only this root process opens the
    # destination, with exclusive creation relative to a verified directory.
    python3 -I - "$TAKO_PAIRING_TOKEN_FILE" "$@" --token-only <<'PAIR_FILE'
import os
from pathlib import Path
import subprocess
import sys

path = Path(sys.argv[1])
if not path.is_absolute() or '..' in path.parts or not path.name:
    raise SystemExit('error: use an absolute path for the new token file')
directory = os.open('/', os.O_DIRECTORY)
try:
    for part in path.parts[1:-1]:
        child = os.open(part, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory)
        os.close(directory)
        directory = child
        st = os.fstat(directory)
        if st.st_uid != 0 or st.st_mode & 0o022:
            raise SystemExit('error: token file requires a root-owned directory without group or other write access')
    fd = os.open(path.name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=directory)
    try:
        with os.fdopen(fd, 'wb') as stream:
            subprocess.run(sys.argv[2:], stdout=stream, check=True)
            os.fsync(stream.fileno())
            if not stream.tell():
                raise ValueError('no token issued')
        os.fsync(directory)
    except BaseException:
        os.unlink(path.name, dir_fd=directory)
        raise SystemExit('error: failed to write the pairing token')
except OSError:
    raise SystemExit('error: provide a new file in an existing root-owned directory') from None
finally:
    os.close(directory)
PAIR_FILE
    echo 'OK wrote the one-time pairing token to the protected handoff file'
  else
    "$@" > /dev/tty
  fi
}


can_handoff_pairing_token() {
  [ -n "${TAKO_PAIRING_TOKEN_FILE:-}" ] || { [ -t 1 ] && ( : > /dev/tty ) 2>/dev/null; }
}

# Rotation on a live, unpaired installation uses the previously verified
# binaries. Explicit install or maintenance options request a full refresh.
can_rotate_installed_token() {
  [ "$SERVICE_MANAGER" = systemd ] && is_enabled "$TAKO_RESTART_SERVICE" &&
    [ "$TAKO_USER:$TAKO_HOME" = tako:/opt/tako ] && can_handoff_pairing_token &&
    [ -z "${TAKO_SERVER_URL:-}$TAKO_DOWNLOAD_BASE_URL$TAKO_HTTP_PORT$TAKO_HTTPS_PORT${TAKO_SSH_PUBKEY:-}$TAKO_VPN$TAKO_MANAGEMENT_HOST${TAKO_SERVER_NAME:-}${TAKO_NETWORK_HELPER_SOURCE:-}" ] &&
    [ "$TAKO_RELEASE_TAG:$TAKO_REPO_OWNER/$TAKO_REPO_NAME" = latest:tako-sh/tako ] &&
    [ -f "$TAKO_HOME/pairing-state.json" ] &&
    systemctl is-active --quiet tako-pairing.service &&
    systemctl is-active --quiet tako-pairing-complete.path &&
    systemctl is-enabled --quiet tako-pairing-complete.path &&
    sha256sum --check --status /usr/local/libexec/tako/installed-pairing.sha256 2>/dev/null
}

if [ -e "$TAKO_HOME/native-network.json" ] || [ -L "$TAKO_HOME/native-network.json" ]; then
  echo 'This server already has a network enrollment. Reinstall preserves it.'
elif can_rotate_installed_token; then
  ensure_pairing_host_key /etc/ssh/ssh_host_ed25519_key
  configure_public_ports
  echo 'OK verified installed Tako components'
  issue_pairing_token
  exit 0
fi

install_upgrade_helpers() {
  mkdir -p /etc/tako
  # The privileged helper reads only this root-owned configuration.
  case "$TAKO_HOME:$TAKO_USER" in
    *[!a-zA-Z0-9_./:-]*) echo "error: unsupported isolation path or user" >&2; exit 1 ;;
  esac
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
  case "$TAKO_SOCKET" in
    *[!a-zA-Z0-9_./:-]*) echo "error: unsupported socket path" >&2; exit 1 ;;
  esac
  printf '%s\n%s\n%s\n' "$TAKO_USER" "$TAKO_HOME" "$TAKO_SOCKET" > "$helper_dir/install-settings"
  chown root:root "$helper_dir/install-settings"
  chmod 0644 "$helper_dir/install-settings"
  printf '%s\n' "$TAKO_VPN" > "$helper_dir/vpn-provider"
  chown root:root "$helper_dir/vpn-provider"
  chmod 0644 "$helper_dir/vpn-provider"
  {
    printf '#!/bin/sh\nset -eu\n'
    vpn_functions
    printf 'detect_management_ip "$@"\n'
  } > "$helper_dir/vpn-address"
  chown root:root "$helper_dir/vpn-address"
  chmod 0755 "$helper_dir/vpn-address"
  cat > "$TAKO_SERVER_INSTALL_REFRESH_HELPER" <<'EOF'
#!/bin/sh
set -eu
exec /usr/bin/env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin /bin/sh /usr/local/libexec/tako/refresh "$@"
EOF
  cat > "$helper_dir/refresh" <<'EOF'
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


install -m 0755 /usr/local/bin/tako-server /usr/local/bin/tako-server.prev
if ! TAKO_SERVER_URL="file://$archive" TAKO_ALLOW_INSECURE_DOWNLOAD_BASE=1 TAKO_RESTART_SERVICE=0 sh "$installer" </dev/null; then
  /usr/local/bin/tako-server-service rollback
  exit 1
fi
EOF
  chmod 0755 "$TAKO_SERVER_INSTALL_REFRESH_HELPER"

  cat > "$TAKO_SERVER_SERVICE_HELPER" <<'EOF'
#!/bin/sh
set -eu
exec /usr/bin/env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin /bin/sh /usr/local/libexec/tako/service "$@"
EOF
  cat > "$helper_dir/service" <<'EOF'
#!/bin/sh
set -eu

action="${1:-}"
case "$action" in
  reload|restart|upgrade-companions|rollback|cleanup-upgrade|reset|implode)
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

case "$action" in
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
    install -m 0755 /usr/local/bin/tako-server.prev /usr/local/bin/tako-server
    exit 0
    ;;
  cleanup-upgrade)
    rm -f /usr/local/bin/tako-server.prev
    exit 0
    ;;
  configure)
    [ "$saved_vpn" = "$4" ] || { echo "error: server uses $saved_vpn; reinstall as administrator to change its VPN provider" >&2; exit 1; }
    management_host="$(/usr/local/libexec/tako/vpn-address "$saved_vpn" "${5:-}")" || {
      echo "error: connect this server to $saved_vpn before starting tako-server" >&2; exit 1;
    }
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
      /usr/bin/python3 -I - <<'RESET_NETWORKS'
import importlib.util
import json
import sys

spec = importlib.util.spec_from_file_location('network', '/usr/local/libexec/tako/tako-network-helper.py')
network = importlib.util.module_from_spec(spec)
spec.loader.exec_module(network)
try:
    with network.directory(network.STATE) as fd:
        owned = json.loads(network.read_file(fd, 'state.json'))['networks']
    for ident in owned:
        network.operation([ident, 'remove'])
except Exception:
    sys.exit('error: unable to remove Tako-owned host networking; correct the host state and retry reset')
RESET_NETWORKS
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
    rm -f /usr/local/bin/tako-server /usr/local/bin/tako-server.prev /usr/local/bin/tako-provision-app /usr/local/bin/tako-server-service /usr/local/bin/tako-server-install-refresh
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
  chmod 0755 "$TAKO_SERVER_SERVICE_HELPER"
  chown root:root "$TAKO_SERVER_SERVICE_HELPER" "$TAKO_SERVER_INSTALL_REFRESH_HELPER" "$helper_dir/refresh" "$helper_dir/service"
  chmod 0644 "$helper_dir/refresh" "$helper_dir/service"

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

ensure_privileged_bind_capability() {
  : # Native units grant capabilities to the proxy; the agent binary has none.
}

if is_enabled "$TAKO_RESTART_SERVICE" && [ "$SERVICE_MANAGER" = "none" ]; then
  echo "error: systemd must be running to start tako-server" >&2
  exit 1
fi

# An old installation can own live containers and volumes outside the data
# directory. Never replace its executable, units, or rollback state in place.
if [ -e /etc/systemd/system/tako-podman-runtime.service ] ||
   [ -L /etc/systemd/system/tako-podman-runtime.service ]; then
  echo "error: this server uses Podman. Migrate its applications, named volumes and rollback history before installing the OCI runtime." >&2
  exit 1
fi

if [ -z "$TAKO_VPN" ] && [ -r /usr/local/libexec/tako/vpn-provider ]; then
  IFS= read -r TAKO_VPN < /usr/local/libexec/tako/vpn-provider
fi
TAKO_VPN="${TAKO_VPN:-native}"
if [ "$TAKO_VPN" != native ]; then
  echo "error: only native Tako networking is supported; re-enroll with tako network server add --network <network>" >&2
  exit 1
fi

# A package postinstall can create OS host keys while building a stopped
# image. Remember only missing default key pairs, so deployment keeps every
# pre-existing administrator key and each cloned host generates its own.
image_generated_keys=""
if [ "$SERVICE_MANAGER" = none ] && ! is_enabled "$TAKO_RESTART_SERVICE"; then
  for type in ed25519 ecdsa rsa; do
    key=/etc/ssh/ssh_host_${type}_key
    if [ ! -e "$key" ] && [ ! -L "$key" ] && [ ! -e "$key.pub" ] && [ ! -L "$key.pub" ]; then
      image_generated_keys="$image_generated_keys $key"
    fi
  done
fi

# Register cleanup before any package manager can generate keys. A failed
# offline install must leave the same key inventory for its next attempt.
tmp_payload=''
tmp_extract=''
cleanup_install() {
  for key in $image_generated_keys; do
    rm -f "$key" "$key.pub"
  done
  if [ -n "$tmp_payload" ]; then rm -f "$tmp_payload"; fi
  if [ -n "$tmp_extract" ]; then rm -rf "$tmp_extract"; fi
}
trap cleanup_install EXIT
trap 'exit 1' HUP INT TERM

validate_ssh_pubkey() {
  is_valid_ssh_public_key() {
    key_line="$1"
    key_type="$(printf '%s\n' "$key_line" | awk '{print $1}')"
    key_blob="$(printf '%s\n' "$key_line" | awk '{print $2}')"

    if [ -z "$key_type" ] || [ -z "$key_blob" ]; then
      return 1
    fi

    case "$key_type" in
      ssh-ed25519|ssh-rsa|ssh-dss|ecdsa-sha2-nistp256|ecdsa-sha2-nistp384|ecdsa-sha2-nistp521|sk-ssh-ed25519@openssh.com|sk-ecdsa-sha2-nistp256@openssh.com)
        ;;
      *)
        return 1
        ;;
    esac

    printf '%s\n' "$key_blob" | grep -Eq '^[A-Za-z0-9+/=]+$'
  }

  if [ -n "${TAKO_SSH_PUBKEY:-}" ]; then
    if ! is_valid_ssh_public_key "$TAKO_SSH_PUBKEY"; then
      echo "error: TAKO_SSH_PUBKEY must be a single SSH public key line (for example: ssh-ed25519 AAAA...)." >&2
      exit 1
    fi
    return
  fi

}

install_pkgs() {
  # Avoid arrays for POSIX sh compatibility.
  if need_cmd apt-get; then
    apt-get update -y
    apt-get install -y "$@"
  elif need_cmd dnf; then
    dnf install -y "$@"
  elif need_cmd yum; then
    yum install -y "$@"
  elif need_cmd pacman; then
    pacman -Sy --noconfirm "$@"
  elif need_cmd zypper; then
    zypper --non-interactive install "$@"
  else
    echo "error: unsupported package manager; install curl + ca-certificates + tar manually" >&2
    exit 1
  fi
}

install_native_network() {
  [ "$TAKO_VPN" = native ] || { echo "error: only native Tako networking is supported" >&2; return 1; }
  [ "$TAKO_USER:$TAKO_HOME" = tako:/opt/tako ] || {
    echo 'error: native networking requires TAKO_USER=tako and TAKO_HOME=/opt/tako' >&2
    exit 1
  }
  if need_cmd pacman; then
    install_pkgs wireguard-tools iproute2 nftables python openssh
  elif need_cmd apt-get || need_cmd zypper; then
    install_pkgs wireguard-tools iproute2 nftables python3 openssh-server
  else
    install_pkgs wireguard-tools iproute nftables python3 openssh-server
  fi
  for native_command in wg ip nft python3; do
    need_cmd "$native_command" || { echo "error: missing $native_command" >&2; exit 1; }
  done

  native_source="${TAKO_NETWORK_HELPER_SOURCE:-}"
  if [ -n "$native_source" ]; then
    [ -f "$native_source" ] && [ ! -L "$native_source" ] || {
      echo 'error: native helper source must be a regular local file' >&2; exit 1;
    }
    native_expected="${TAKO_NETWORK_HELPER_SHA256:-}"
    case "$native_expected" in
      ''|*[!0-9a-f]*) echo 'error: native helper requires an explicit SHA256' >&2; exit 1 ;;
    esac
    [ "${#native_expected}" -eq 64 ] || { echo 'error: invalid helper SHA256' >&2; exit 1; }
    cp "$native_source" "$tmp_extract/native-helper.py"
    native_source="$tmp_extract/native-helper.py"
  else
    native_expected="dca5957bb69812d72be65be2c6f9a9adc74e4c8b392479f37fbd065698d657f1"
    native_source="$tmp_extract/scripts/tako-network-helper.py"
    if [ ! -f "$native_source" ] || [ -L "$native_source" ]; then
      native_source="$tmp_extract/native-helper.py"
      download_file "https://raw.githubusercontent.com/$TAKO_REPO_OWNER/$TAKO_REPO_NAME/$TAKO_RELEASE_TAG/scripts/tako-network-helper.py" "$native_source"
    fi
  fi
  native_actual="$(sha256sum "$native_source" | awk '{print $1}')"
  [ "$native_actual" = "$native_expected" ] || { echo 'error: native helper checksum mismatch' >&2; exit 1; }

  # Validate the desired-state, root-state, and network SSH directories without following links.
  python3 -I - <<'PY'
import os
import pwd
uid = pwd.getpwnam('tako').pw_uid
gid = pwd.getpwnam('tako').pw_gid
for path in ('/opt/tako/networks', '/var/lib/tako-network-helper',
             '/etc/ssh/tako-network', '/etc/wireguard/tako'):
    fd = os.open('/', os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in path.split('/')[1:]:
            try:
                os.mkdir(part, 0o755, dir_fd=fd)
            except FileExistsError:
                pass
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = child
            info = os.fstat(fd)
            allowed = (0, uid) if path == '/opt/tako/networks' else (0,)
            if info.st_uid not in allowed or info.st_mode & 0o022:
                raise SystemExit('error: unsafe network directory')
        os.fchown(fd, uid if path == '/opt/tako/networks' else 0,
                  gid if path == '/opt/tako/networks' else 0)
        os.fchmod(fd, 0o755 if path == '/etc/ssh/tako-network' else 0o700)
    finally:
        os.close(fd)
PY
  install -m 0644 "$native_source" /usr/local/libexec/tako/tako-network-helper.py
  cat > /usr/local/libexec/tako/tako-network-helper <<'EOF'
#!/bin/sh
exec /usr/bin/python3 -I /usr/local/libexec/tako/tako-network-helper.py "$@"
EOF
  chmod 0755 /usr/local/libexec/tako/tako-network-helper
  chown root:root /usr/local/libexec/tako/tako-network-helper /usr/local/libexec/tako/tako-network-helper.py
  cat > /usr/local/libexec/tako/native-address <<'EOF'
#!/usr/bin/python3 -I
import importlib.util
import json
import sys
spec = importlib.util.spec_from_file_location('network', '/usr/local/libexec/tako/tako-network-helper.py')
network = importlib.util.module_from_spec(spec)
spec.loader.exec_module(network)
try:
    with network.directory(network.STATE) as fd:
        state = json.loads(network.read_file(fd, 'state.json'))
    host = network.Host(network.Runner(), state, None, None)
    candidates = []
    for ident, config in state['networks'].items():
        desired = network.read_desired(ident)
        link = host.owned_link(ident)
        if not link or 'UP' not in link.get('flags', []):
            continue
        value = desired['address'].split('/')[0]
        if config['address'] != desired['address']:
            continue
        addresses = json.loads(host.runner.run('ip', '-j', '-6', 'address', 'show', 'dev', network.interface(ident)))
        if any(a.get('local') == value and a.get('prefixlen') == 128
               for entry in addresses for a in entry.get('addr_info', [])):
            candidates.append(value)
    preferred = sys.argv[1] if len(sys.argv) == 2 else ''
    if preferred:
        candidates = [value for value in candidates if value == preferred]
    if len(candidates) != 1:
        raise ValueError('ambiguous or unavailable native management address')
    print(candidates[0])
except (OSError, ValueError, KeyError, network.Rejected):
    sys.exit(1)
EOF
  chown root:root /usr/local/libexec/tako/native-address
  chmod 0755 /usr/local/libexec/tako/native-address

  mkdir -p /etc/ssh/sshd_config.d /etc/systemd/system
  cat > /usr/local/libexec/tako/network-authorized-keys <<'EOF'
#!/usr/bin/python3 -I
import importlib.util
import sys
if sys.argv[1:] != ['tako']:
    sys.exit(1)
spec = importlib.util.spec_from_file_location('network', '/usr/local/libexec/tako/tako-network-helper.py')
network = importlib.util.module_from_spec(spec)
spec.loader.exec_module(network)
try:
    with network.directory(network.SSH) as fd:
        sys.stdout.write(network.read_file(fd, 'authorized_keys', private=False))
except (OSError, ValueError, network.Rejected):
    sys.exit(1)
EOF
  chown root:root /usr/local/libexec/tako/network-authorized-keys
  chmod 0755 /usr/local/libexec/tako/network-authorized-keys
  if is_enabled "$TAKO_RESTART_SERVICE"; then
    ensure_pairing_host_key /etc/ssh/ssh_host_ed25519_key
  fi
  validation_key=""
  if [ "$SERVICE_MANAGER" = none ] && [ ! -f /etc/ssh/ssh_host_ed25519_key ]; then
    validation_key="$tmp_extract/sshd-validation"
    ssh-keygen -q -t ed25519 -N '' -f "$validation_key"
  fi
  TAKO_SSH_VALIDATION_KEY="$validation_key" python3 -I - <<'SSH_POLICY_PY'
import glob
import os
from pathlib import Path
import re
import secrets
import shlex
import stat
import subprocess

ssh_dir = Path('/etc/ssh')
config_path = ssh_dir / 'sshd_config'
policy_path = ssh_dir / 'sshd_config.d/00-tako-network.conf'
policy = '''Match User tako
    AuthorizedKeysCommand /usr/local/libexec/tako/network-authorized-keys %u
    AuthorizedKeysCommandUser tako
Match all
'''


def read_config(path, *, included=False):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    if included:
        # Distributions such as AlmaLinux symlink their SSH crypto policy.
        # Only follow administrator-owned links while inspecting includes;
        # files we rewrite must remain regular files, checked without following.
        link = path.lstat()
        if stat.S_ISLNK(link.st_mode):
            if link.st_uid != os.geteuid():
                raise SystemExit('error: unsafe SSH configuration symlink')
            flags &= ~os.O_NOFOLLOW
    fd = os.open(path, flags)
    with os.fdopen(fd, 'rb') as stream:
        info = os.fstat(stream.fileno())
        if (not stat.S_ISREG(info.st_mode) or (not included and info.st_nlink != 1)
                or info.st_uid != os.geteuid() or info.st_mode & 0o022):
            raise SystemExit(f'error: unsafe SSH configuration file: {path}')
        content = stream.read(1024 * 1024 + 1)
        if len(content) > 1024 * 1024:
            raise SystemExit('error: SSH configuration too large')
        return content.decode(), stat.S_IMODE(info.st_mode)


try:
    old_policy, policy_mode = read_config(policy_path)
except FileNotFoundError:
    old_policy, policy_mode = None, 0o644
if old_policy is not None and old_policy != policy and not re.fullmatch(
        r'Match User tako\n    AuthorizedKeysFile [^\n]* /etc/ssh/tako-network/authorized_keys\nMatch all\n', old_policy):
    raise SystemExit('error: refusing to replace an administrator-owned network SSH policy')

seen = set()

def inspect(path):
    if path == policy_path or path in seen:
        return
    if len(seen) >= 256:
        raise SystemExit('error: too many SSH configuration includes')
    seen.add(path)
    text, _ = read_config(path, included=path != config_path)
    for line in text.splitlines():
        if not line.strip() or line.lstrip().startswith('#'):
            continue
        match = re.fullmatch(r'\s*([A-Za-z][A-Za-z0-9]*)\s*(?:=\s*)?(.*)', line)
        if not match:
            raise SystemExit('error: unsupported SSH configuration syntax')
        keyword, raw = match.groups()
        arguments = shlex.split(raw, comments=True)
        if keyword.lower() == 'authorizedkeyscommand' and arguments != ['none']:
            raise SystemExit('error: existing AuthorizedKeysCommand requires administrator integration')
        if keyword.lower() == 'include':
            for pattern in arguments:
                if not os.path.isabs(pattern):
                    pattern = str(ssh_dir / pattern)
                for included in sorted(glob.glob(pattern)):
                    inspect(Path(included))


inspect(config_path)
original, config_mode = read_config(config_path)
include = f'Include {policy_path}\n'
updated = original if original.startswith(include) else include + original


def replace(path, text, mode):
    parent = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    temporary = '.tako-ssh-' + secrets.token_hex(16)
    try:
        info = os.fstat(parent)
        if info.st_uid != os.geteuid() or info.st_mode & 0o022:
            raise SystemExit('error: unsafe SSH configuration directory')
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, mode, dir_fd=parent)
        with os.fdopen(fd, 'w') as stream:
            os.fchmod(stream.fileno(), mode)
            stream.write(text)
            stream.flush()
            os.fsync(stream.fileno())
        os.rename(temporary, path.name, src_dir_fd=parent, dst_dir_fd=parent)
        os.fsync(parent)
    finally:
        try:
            os.unlink(temporary, dir_fd=parent)
        except FileNotFoundError:
            pass
        os.close(parent)


try:
    replace(policy_path, policy, policy_mode)
    replace(config_path, updated, config_mode)
    command = ['/usr/sbin/sshd', '-t']
    if validation_key := os.environ.get('TAKO_SSH_VALIDATION_KEY'):
        command.extend(['-h', validation_key])
    result = subprocess.run(command, capture_output=True)
    if result.returncode:
        raise RuntimeError('sshd validation failed')
except Exception:
    replace(config_path, original, config_mode)
    if old_policy is None:
        policy_path.unlink(missing_ok=True)
    else:
        replace(policy_path, old_policy, policy_mode)
    raise SystemExit('error: SSH configuration validation failed; original policy restored') from None
SSH_POLICY_PY
  if [ "$SERVICE_MANAGER" = systemd ]; then
    if systemctl is-active --quiet ssh; then systemctl reload ssh; fi
    if systemctl is-active --quiet sshd; then systemctl reload sshd; fi
  fi

  cat > /etc/systemd/system/tako-network-helper.socket <<'EOF'
[Unit]
Description=Tako privileged network request socket
[Socket]
ListenStream=/run/tako-network-helper.sock
SocketUser=root
SocketGroup=tako
SocketMode=0660
RemoveOnStop=yes
[Install]
WantedBy=sockets.target
EOF
  cat > /etc/systemd/system/tako-network-helper.service <<'EOF'
[Unit]
Description=Tako privileged network reconciler
Requires=tako-network-helper.socket
After=tako-network-helper.socket
[Service]
ExecStart=/usr/bin/python3 -I /usr/local/libexec/tako/tako-network-helper.py --serve
User=root
Group=root
NoNewPrivileges=true
CapabilityBoundingSet=CAP_NET_ADMIN CAP_DAC_OVERRIDE CAP_CHOWN CAP_FOWNER
RestrictAddressFamilies=AF_UNIX AF_NETLINK AF_INET AF_INET6
Restart=on-failure
EOF
  cat > /etc/systemd/system/tako-network.target <<'EOF'
[Unit]
Description=Tako native networks
Before=tako-server.service tako-server-standby.service
[Install]
WantedBy=multi-user.target
EOF
  cat > /etc/systemd/system/tako-network@.service <<'EOF'
[Unit]
Description=Tako native network %i
Requires=tako-network-helper.socket
After=network-online.target tako-network-helper.socket
Wants=network-online.target
Before=tako-network.target
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/libexec/tako/tako-network-helper %i isolate
[Install]
RequiredBy=tako-network.target
EOF

  cat > /etc/systemd/system/tako-network-agent.service <<'EOF'
[Unit]
Description=Tako native network agent
Requires=tako-network-helper.socket
After=network-online.target tako-network.target tako-network-helper.socket
Wants=network-online.target tako-network.target
Before=tako-server.service tako-server-standby.service
ConditionPathExists=/opt/tako/native-network.json
[Service]
Type=exec
User=tako
Group=tako
WorkingDirectory=/opt/tako
ExecStart=/usr/local/bin/tako-server --network-agent --data-dir /opt/tako
Restart=on-failure
RestartSec=1
KillMode=control-group
TimeoutStopSec=120
UMask=0077
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/opt/tako
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
AmbientCapabilities=CAP_NET_BIND_SERVICE
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
[Install]
WantedBy=multi-user.target
EOF
  chown root:root /etc/systemd/system/tako-network-agent.service
  chmod 0644 /etc/systemd/system/tako-network-agent.service
  TAKO_NETWORK_UNIT_ARGS='Requires=tako-network.target
After=tako-network.target'
  if [ "$SERVICE_MANAGER" = systemd ]; then
    systemctl daemon-reload
    systemctl enable --now tako-network-helper.socket
    if systemctl is-active --quiet tako-network-helper.service; then
      systemctl restart tako-network-helper.service
    fi
    systemctl enable tako-network-agent.service
  fi
  # The running agent owns peer grants. With the agent stopped, restore only the link.
  if [ "$SERVICE_MANAGER" = systemd ] && ! systemctl is-active --quiet tako-network-agent.service; then
    for desired_file in /opt/tako/networks/*/desired.json; do
      [ -e "$desired_file" ] || continue
      native_id="${desired_file%/desired.json}"
      native_id="${native_id##*/}"
      /usr/local/libexec/tako/tako-network-helper "$native_id" isolate
    done
  fi
  if [ "$SERVICE_MANAGER" = systemd ] && is_enabled "$TAKO_RESTART_SERVICE" &&
     [ -f /opt/tako/native-network.json ]; then
    systemctl restart tako-network-agent.service
  fi
  echo 'OK native WireGuard installed. Allow its UDP listen port in your cloud security group if required.'
  echo 'OK native network agent installed; activation requires native-network.json and service-start mode.'
}

install_oci_runtime() {
  set --
  for helper in crun slirp4netns skopeo; do
    if ! need_cmd "$helper"; then set -- "$@" "$helper"; fi
  done
  if ! need_cmd bwrap; then set -- "$@" bubblewrap; fi
  if ! need_cmd unshare || ! need_cmd runuser; then
    set -- "$@" util-linux
  fi
  for helper in netavark aardvark-dns; do
    if ! oci_network_program "$helper" >/dev/null; then
      set -- "$@" "$helper"
    fi
  done
  if ! need_cmd newuidmap || ! need_cmd newgidmap; then
    if need_cmd apt-get; then set -- "$@" uidmap
    elif need_cmd dnf || need_cmd yum; then set -- "$@" shadow-utils
    else set -- "$@" shadow
    fi
  fi
  if need_cmd apt-get && [ ! -e /usr/lib/systemd/user/dbus.socket ]; then
    set -- "$@" dbus-user-session
  fi
  if [ "$#" -gt 0 ]; then
    if need_cmd apt-get; then
      apt-get update -y
      apt-get install -y --no-install-recommends "$@"
    elif need_cmd dnf; then
      dnf install -y --setopt=install_weak_deps=False "$@"
    else
      install_pkgs "$@"
    fi
  fi
  for dependency in crun slirp4netns skopeo bwrap newuidmap newgidmap unshare runuser; do
    need_cmd "$dependency" || { echo "error: missing rootless runtime dependency: $dependency" >&2; exit 1; }
  done
  # Older helpers lack nftables isolation. Check before replacing the proxy.
  if ! oci_network_program aardvark-dns >/dev/null; then
    echo "error: missing aardvark-dns" >&2
    exit 1
  fi
  if ! netavark_path=$(oci_network_program netavark) ||
     ! "$netavark_path" --version | awk '
       $2 ~ /^[0-9]+[.][0-9]+[.]/ {
         split($2, version, "[.]")
         ok = version[1] > 1 || (version[1] == 1 && version[2] >= 10)
       }
       END { exit !ok }'; then
    echo "error: install Netavark 1.10 or newer for nftables network isolation" >&2
    exit 1
  fi
  if ! unshare --help | grep -q -- '--map-auto'; then
    echo "error: install util-linux with unshare --map-auto support" >&2
    exit 1
  fi
  if [ "$SERVICE_MANAGER" = systemd ]; then
    for dependency in systemd-run loginctl; do
      need_cmd "$dependency" || { echo "error: missing $dependency" >&2; exit 1; }
    done
    if [ ! -c /dev/net/tun ] || [ ! -f /sys/fs/cgroup/cgroup.controllers ]; then
      echo "error: Tako requires /dev/net/tun and cgroup v2" >&2
      exit 1
    fi
  fi
}

# Search in the same order as the runtime. Some distributions keep both
# standalone networking programs under a shared package directory.
oci_network_program() {
  for dir in /usr/lib/podman /usr/libexec/podman /usr/bin /usr/local/bin; do
    if [ -x "$dir/$1" ]; then printf '%s\n' "$dir/$1"; return 0; fi
  done
  return 1
}

# Pin the upstream release by architecture. Signed Tako release archives
# include this executable. Source builds and isolated fixtures use the same
# digest and can pre-stage it for a subsequent offline refresh.
install_umoci() (
  case "$1" in
    x86_64|amd64)
      platform=amd64
      hash=b51c267ec394499e42c6fde47f240b7b7dba57ea49df0b5acd304378b82a3b71 ;;
    aarch64|arm64)
      platform=arm64
      hash=5cfd17f2e7a4bcf9ed67ea1b955ca893d200349b9ce6a3d3707dba415f458a1f ;;
    *) echo "error: unsupported umoci architecture $1" >&2; exit 1 ;;
  esac
  source_file=$2
  target=$3
  if [ -f "$target" ] && [ ! -L "$target" ] && [ -x "$target" ] &&
     printf '%s  %s\n' "$hash" "$target" | sha256sum -c --status; then
    exit 0
  fi
  if [ ! -f "$source_file" ]; then
    source_file="$(mktemp)"
    trap 'rm -f "$source_file"' EXIT
    url="https://github.com/opencontainers/umoci/releases/download/v0.6.0/umoci.linux.$platform"
    if command -v curl >/dev/null 2>&1; then
      curl --proto '=https' --proto-redir '=https' --retry 3 -fsSL "$url" -o "$source_file"
    else
      wget --https-only -qO "$source_file" "$url"
    fi
  fi
  if ! printf '%s  %s\n' "$hash" "$source_file" | sha256sum -c --status; then
    echo "error: umoci checksum mismatch for $platform" >&2
    exit 1
  fi
  install -D -m 0755 "$source_file" "$target.new"
  mv -f "$target.new" "$target"
)

# Ubuntu restricts namespace creation and strips capabilities from bubblewrap
# children. Limit the exception to root-owned, service-group-only copies.
# Do not relax host-wide policy or replace the distribution's helper profiles.
runtime_apparmor_profile() {
  # The nsenter line stays so the generated profile remains byte-identical
  # during upgrades. New installs no longer copy that helper; existing hosts
  # keep it for a binary restored by rollback.
  cat <<'APPARMOR'
abi <abi/4.0>,
profile tako-runtime-unshare /usr/local/libexec/tako/userns/unshare flags=(unconfined) { userns, }
profile tako-runtime-nsenter /usr/local/libexec/tako/userns/nsenter flags=(unconfined) { userns, }
profile tako-runtime-bwrap /usr/local/libexec/tako/userns/bwrap flags=(unconfined) { userns, }
APPARMOR
}

install_runtime_userns_helpers() (
  restriction=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
  [ -r "$restriction" ] && [ "$(cat "$restriction")" = 1 ] || exit 0
  root=/usr/local/libexec/tako/userns
  install -d -o root -g "$TAKO_USER" -m 0750 "$root"
  for program in unshare bwrap; do
    install -o root -g "$TAKO_USER" -m 0750 "/usr/bin/$program" "$root/$program.new"
    mv -f "$root/$program.new" "$root/$program"
  done
  # A container's host owns the AppArmor policy. Never change that policy
  # from inside a fixture. The E2E runner loads this profile on its own host.
  if [ ! -f /.dockerenv ]; then
    profile=/etc/apparmor.d/tako-runtime
    if [ -L "$profile" ] || { [ -e "$profile" ] && ! runtime_apparmor_profile | cmp -s - "$profile"; }; then
      echo "error: refusing to replace another AppArmor profile at $profile" >&2
      exit 1
    fi
    runtime_apparmor_profile | install -m 0644 /dev/stdin "$profile"
    apparmor_parser -r "$profile"
    touch /usr/local/libexec/tako/runtime-apparmor-owner
  fi
)

verify_oci_subids() {
  # useradd --add-subids-for-system handles fresh accounts. Never rewrite
  # existing mappings, which can change the ownership of persistent volumes.
  for file in /etc/subuid /etc/subgid; do
    if ! awk -F: -v user="$TAKO_USER" -v uid="$(id -u "$TAKO_USER")" '
      ($1 == user || $1 == uid) && $2 > 0 { total += $3 }
      END { exit (total < 65536) }' "$file"; then
      echo "error: allocate at least 65536 subordinate IDs for $TAKO_USER in $file and rerun the installer" >&2
      exit 1
    fi
  done
}

missing_runtime_libraries() {
  _bin="$1"
  if ! need_cmd ldd; then
    return
  fi

  ldd "$_bin" 2>&1 | awk '
    /not found/ { print $1 }
    /Error loading shared library/ {
      lib = $5
      sub(/:$/, "", lib)
      print lib
    }
  ' || true
}

verify_tako_server_runtime_deps() {
  if ! need_cmd ldd; then
    return
  fi

  missing="$(missing_runtime_libraries /usr/local/bin/tako-server)"
  if [ -n "$missing" ]; then
    echo "error: tako-server is missing runtime libraries:" >&2
    printf '%s\n' "$missing" >&2
    echo "Install the missing packages, then rerun the installer." >&2
    exit 1
  fi
}

tako_home_dir() {
  _home=""
  if need_cmd getent; then
    _home="$(getent passwd "$TAKO_USER" 2>/dev/null | awk -F: '{print $6}' || true)"
  fi
  if [ -z "$_home" ]; then
    _home="$(awk -F: -v u="$TAKO_USER" '$1==u {print $6}' /etc/passwd 2>/dev/null || true)"
  fi
  if [ -z "$_home" ]; then
    _home="/home/$TAKO_USER"
  fi
  printf '%s' "$_home"
}

detect_libc() {
  if need_cmd ldd; then
    ldd_out="$(ldd --version 2>&1 || true)"
    ldd_lower="$(printf "%s" "$ldd_out" | tr '[:upper:]' '[:lower:]')"
    if printf "%s" "$ldd_lower" | grep -q "musl"; then
      echo "musl"
      return
    fi
    if printf "%s" "$ldd_lower" | grep -Eq "glibc|gnu libc|gnu c library"; then
      echo "glibc"
      return
    fi
  fi

  if need_cmd getconf && getconf GNU_LIBC_VERSION >/dev/null 2>&1; then
    echo "glibc"
    return
  fi

  if ls /lib/ld-musl-*.so.1 /usr/lib/ld-musl-*.so.1 >/dev/null 2>&1; then
    echo "musl"
    return
  fi

  if ls /lib/*-linux-gnu/libc.so.6 /usr/lib/*-linux-gnu/libc.so.6 >/dev/null 2>&1; then
    echo "glibc"
    return
  fi

  echo "unknown"
}

ensure_nc() {
  nc_supports_unix_socket() {
    if ! need_cmd nc; then
      return 1
    fi

    # Preferred check: implementation advertises -U in help output.
    if nc -h 2>&1 | grep -Eq '(^|[[:space:][:punct:]])-U([[:space:][:punct:]]|$)'; then
      return 0
    fi

    # Fallback probe: detect option-parser errors for -U.
    nc_err="$(nc -U /var/run/tako/nonexistent.sock 2>&1 >/dev/null || true)"
    if printf "%s" "$nc_err" | grep -Eqi 'unrecognized option|illegal option|invalid option'; then
      return 1
    fi

    # If parser accepted -U, treat as supported even if connect failed.
    return 0
  }

  if nc_supports_unix_socket; then
    return
  fi

  if need_cmd nc; then
    echo "warning: installed netcat ('nc') does not support Unix sockets (-U); installing a compatible netcat implementation." >&2
  fi

  if need_cmd apt-get; then
    apt-get update -y
    apt-get install -y netcat-openbsd || apt-get install -y netcat-traditional
  elif need_cmd dnf; then
    dnf install -y nmap-ncat || dnf install -y nc
  elif need_cmd yum; then
    yum install -y nmap-ncat || yum install -y nc
  elif need_cmd pacman; then
    pacman -Sy --noconfirm openbsd-netcat || pacman -Sy --noconfirm gnu-netcat
  elif need_cmd zypper; then
    zypper --non-interactive install netcat-openbsd || zypper --non-interactive install netcat
  else
    echo "error: unsupported package manager; install netcat ('nc') manually" >&2
    exit 1
  fi

  if ! need_cmd nc; then
    echo "error: netcat ('nc') not found after install. Install it manually and retry." >&2
    exit 1
  fi

  if ! nc_supports_unix_socket; then
    echo "error: netcat ('nc') does not support Unix sockets (-U)." >&2
    echo "Install a compatible implementation (for example: netcat-openbsd or nmap-ncat), then retry." >&2
    exit 1
  fi
}

libc="$(detect_libc)"
case "$libc" in
  glibc) ;;
  *)
    echo "error: unsupported libc: $libc; tako-server requires glibc" >&2
    exit 1
    ;;
esac

arch="$(uname -m)"
case "$arch" in
  x86_64|amd64) arch="x86_64" ;;
  aarch64|arm64) arch="aarch64" ;;
  *)
    echo "error: unsupported architecture: $arch (supported: x86_64, aarch64)" >&2
    exit 1
    ;;
esac

if ! need_cmd curl && ! need_cmd wget; then
  install_pkgs curl
fi
if ! need_cmd tar; then
  install_pkgs tar
fi
if ! need_cmd sha256sum; then
  install_pkgs coreutils
fi
if ! need_cmd sudo; then
  install_pkgs sudo
fi
if ! need_cmd zstd; then
  install_pkgs zstd
fi
if ! need_cmd git; then
  install_pkgs git
fi
if ! need_cmd which; then
  install_pkgs which
fi
if ! need_cmd python3; then
  if need_cmd pacman; then install_pkgs python; else install_pkgs python3; fi
fi
ensure_nc
install_oci_runtime

download_url="${TAKO_SERVER_URL:-}"
if [ -z "$download_url" ]; then
  download_base="$TAKO_DOWNLOAD_BASE_URL"
  if [ -z "$download_base" ]; then
    download_base="https://github.com/$TAKO_REPO_OWNER/$TAKO_REPO_NAME/releases/download/$TAKO_RELEASE_TAG"
  else
    require_secure_download_override "$download_base"
  fi
  download_url="$download_base/tako-server-linux-$arch-$libc.tar.zst"
else
  require_secure_download_override "$download_url"
fi
case "$download_url" in
  *.tar.zst|file://*.tar.zst) ;;
  *.tar.gz|file://*.tar.gz) ;;
  *)
    echo "error: TAKO_SERVER_URL must point to a .tar.zst or .tar.gz archive" >&2
    exit 1
    ;;
esac

# BEGIN GENERATED RELEASE VERIFIER
verify_release_checksum() {
  manifest="$1" rsa_signature="$2" pq_signature="$3" artifact="$4"
  python3 -I - "$manifest" "$rsa_signature" "$pq_signature" "$artifact" <<'TAKO_RELEASE_VERIFIER_PY'
#!/usr/bin/env python3
"""Verify release checksums with both independent RSA and ML-DSA-65 roots.

Embedded in the standalone installers by build-server-installer.py. PyCryptodome
4.2.0 uses mldsa-native; its wheel is SHA-256 pinned before any code is loaded.
Nothing is installed into the user's Python environment. Initial trust is the
installer itself, just as the installed CLI embeds these same public roots.
"""
import hashlib
import io
import platform
import re
import sys
import tempfile
import urllib.request
import zipfile
from pathlib import Path

RSA_PEM = '-----BEGIN PUBLIC KEY-----\nMIIBojANBgkqhkiG9w0BAQEFAAOCAY8AMIIBigKCAYEAuSti08sNCTG7S1oGDSB3\nvThbzAfQQzGq+wQjVkjN1VEPFk21eWqYMEAN2jU3FhTZDrsfl5iEMv1NsE6bimjd\nLN3UtdvqnxdF08wlCmbu4tO7thJE4CNY1uY4qHjI1aqBSozJ92x8vkel1DZKUxG0\naK1YdrP0bqbuikK8f5wFgMGPO0sfSH5FKH7N0SseEoMZt1bGh7bL8G2EEDo91uEb\nw0OcbZGhZ/G3Kbv9dBQAS16eEgH/d0ssruPjdsQbFD+hnywgiqC8lOro1cmr1bBN\nd+Q7l60r6e3Y4kmH3OCqRzmIcKnv+6Piot9YHqMxptd6BuiE6x72w9j2loOLnB5j\nytknLq3YykchWrbwLYqVspjN6FcqPZgI6bIEhsaFLRD6tjTqYBmEHcpLk//26p7a\n1/r22DyKdHO3/GS0L2sYVKkD/7R9N5QfnRd3erbx7je0pzDDe/x31h4X7vGgjCTy\nxm4tDiIHBg92bd3+ag9qnvulBH1uEb2i+grxFYefUkKpAgMBAAE=\n-----END PUBLIC KEY-----\n'
MLDSA_PEM = '-----BEGIN PUBLIC KEY-----\nMIIHsjALBglghkgBZQMEAxIDggehAKCtnV63V3tew/vywifXv77bgRA1CkVJOC0R\n0ioKkkcHa61J8i141YRuJyp4SeINS2qNU7b/9grag8rM3H0+tjQxmT11Ux7p4Hek\nHNhIc2fvkBw95oxKcdav+5Q9IO4fPrpTrff3nkdt3DGxV0Tx1DnxSvyLqaGeP1T4\nJNWv16NJ49hroSg47iR89EqqylPAKyxS18rTqUbq28v6/yvzXlJqe4H0IOfIPe4S\nYw54Pf6XNSh6WtjHD7Qe1KEL10xNbsnot+aMYFre5smS4Q5ucZFtRQCSxcQSoIXE\nk4VQH6lRayCNPqBANssP9ld+pdx4ickHhDHEvo9sJ3RxPseGVql+xupd6ad9FFpQ\nTimRNzpopowSzVxCP57iQGAEXAY5NuBpnClO7nGr+kpqqqSpM8kknLOWNvYU2Va4\nbtKAODCd1aLDtFzmtYCyQqx/xRDnVesQMw7nOCQ30mupeS4p7ePeRpKgzPZAV4vJ\nMShaZ3aDIXHFtS/cx+/uVoWuPuiIAbyfsiXdgkops8LkrakM6yy7TvccYmbM5KL+\n3gWaZcQOdyVIVqiE6clriIuCRKY+F4AVNLhdLfPeMRY+8NQYVBKGGLSb6g48bpid\nwAquzACpKhZeHE85u1PVOJEn3aedKwsMPue/qv9xANh202cY9XeBf2g8I3Ezz4+w\nQFk6pWd1iS/b3Fh8J0vkOThlIj2c9QobPHa/RLIlvH3SiDtWFOp+m/ProQ2z/moj\n2hSrvcf0KLYq7IpZErp7jKf2e1PD2Kitx8zzdn6k7+bay4HTHs5CDZ8oOvIyQifn\n1t3xCTVEsgPH1Fb2qhRjJHkQ4X6o0PwiVzu6dKe6dmodf1mtPmYGmLP1/04wicjd\nPlnQW2tQyfDPTj+v+cb2ZgWdvBC89elDsyDhIOYhazZ+5fqtUJRfW/wG26S6kZ0T\nPbJJG9kk8VHk+gjEKF6XFb1VAVVXrRVx4MoVMnz2oA2VYIpriKNmpHg/ZgUe4rJJ\nm6Y+Jlg6EKu13HA1Pl3snjCwPYHVazMQA06AR73GBfYJlgNnUQaCG7UtPLSHW+GP\na4HZwlwdyBwkEvLh6V5+8hMdkLEIy4vrvic+TwMyirAmTgvz640IKkqL0yOUqLPH\nnb7IhM1Vkm7wA52Cw2H8TQYZdBDGaf0KrspJUdiRJXffpqWGttRXLgGGFMS3jZR3\nGl43TR691xjDWmJFHVkt6/tkc9XrFCDfNuMh5ya/8peraq+ahNIT7qlT0t3B6nil\n7TEKWtDtasfT4oxA8nM0EotIHlnaWpUV7Ztv4p4KV+tN8heoPf5E5o0VaM/y5PDf\ncAignq1DT/eIy8fVC4IwC0B/h4i/xBeFqKYIKrcnnDgnJ9zuNNtpbCXy7SOFOFLH\n3ag4t3HCj015FDHukpkqf7lD9Kd/0rFxfdRADASgtdEP1l1r2a7RzoRYvbPi5Jtx\n+TGQb9/AUcRWLYmhYFtOuCOfeflDsJ/+usAXsW+7SyFD5QlYrSNsJb/lMaC4Hbje\nhjcBzb74yp4ejnQfKbKhvnrAZWeiIkzdvGtUv3ZxmmZ3CmdD1Zu8gfmC2E5XsDYI\niCC8rhFKcSl0uKMl93+AU/Xp2neLh6rQ2Ubbp0fIC+xaNT2wr8LWl9kDt5Jru1y0\n1bge+dTHnBMUun8rMtKQzqfUVbPF/xCzMXWcdkxWe7+keUnk1N+d2C2OLcsnhBPf\nvMq5Tz2Tjqsnam9HPubkc3ML85uVVbZRFxC6IfCmbikQSaXwt2C8dY+UDwNU2Ftw\nuDzXky91kHBuJq0jnkpq3Vm47HVJQ+tm3XzO56QsBSwSpksSZYyp1CI3vD/wa8B8\nQgbIJ/vN/LhZvJR0D8lzJXNm61eufcu+J1rOhEhphAF9LGLRqx9ClWI7s2fS6SiH\nMbxd1PB0ykDTKxJNa0Tclt1RxtuY/RW9zdhxJGpBzK8duTJR1zwTZ3NuBWR5vGKG\nPYlY2kLHZz/EdDQ6AGfft/4lbvKFlVazRcC59nvLl/W0whny17KX5aNBq9wcCrSY\n+mg+/lRXwiV1tkyK+OMzpVYLIVt4QVdOljQ+IutwPY+gpE//Qf+YOy8u07roAsGe\nRqa/cnAyRIOHBZbWb6ekKHz+ldJbjFPQJHv07fA2kUU0MpMkVMt/Rucl4sgRG0HV\n+rEZwJplJnVUt28g1TxUV3sm4RXqzYJol0bncAo/GsEd4zssZ0g9v0iJe4PxJcod\nn3ZqthvhzVtijYyTS7t17KbQjVcxON8Magh43YthwZgaMhgwMtDfV1Iy+xO7M/+M\nnncd834go28KyO96IV9heh2VXfpIUgQd28g0muemWzyk9vEYWsexy4MYEg4o1r3G\ntby7hU0AUge3wUuVu62pzdN5KBbd/r6qXim1mL3zzwkELbL7xNUwI/LwQLIUP7lc\nXvNmI0oAJ45+i4xLdBFFDpaNQ6mSu0L0ExE8XZnR9k0iXe7CVUNVZ45jGrrRVAGM\nkgOkkz1sohijXqWau69eIKDeI7vfeROnrpYmyLABl+xgiL71g61OXTb+2LSbICzG\nuVdRqVLjO2k4SlIP+l8H7N+h4XmX6jReBWISLgS8GInLZUYkXX30a5EMgv+DJmkY\nCA0zE5yl\n-----END PUBLIC KEY-----\n'
WHEELS = {'linux-x86_64': ('https://files.pythonhosted.org/packages/18/88/33df6b1176b63aed427745696d88ed38f7877104cf0f6004ee9ad600f897/pycryptodome-4.2.0-cp39-abi3-manylinux2014_x86_64.manylinux_2_17_x86_64.whl', '76777686de3a354c41710727988c2284448d5db9bd82e5ddb9a9b6710d17d9df'), 'linux-aarch64': ('https://files.pythonhosted.org/packages/1a/82/693940a8e4a20c3db91050480429daf39c818be3c7ec59f992ded4567ce6/pycryptodome-4.2.0-cp39-abi3-manylinux2014_aarch64.manylinux_2_17_aarch64.whl', 'f6f30a457bd83a3074747d11bcb95375397a2e9b9a6b9179ab001e0cdd8ed0c5'), 'darwin': ('https://files.pythonhosted.org/packages/41/4c/954a9a1451f7bcc89d66db39bf6499ef5701e8ff35b6c898c659a7ec8546/pycryptodome-4.2.0-cp39-abi3-macosx_10_9_universal2.whl', '3e430168f767ecec60c1f850df4abbd0b9f94786b9cc8041a00e976f6d5190c6')}


def read_bounded(path, limit):
    with open(path, 'rb') as stream:
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError('release verification input too large')
    return data


def load_crypto(directory):
    if sys.version_info < (3, 9) or sys.implementation.name != 'cpython':
        raise ValueError('release verification requires CPython 3.9 or newer')
    machine = {'arm64': 'aarch64', 'AMD64': 'x86_64'}.get(platform.machine(), platform.machine())
    target = 'darwin' if sys.platform == 'darwin' else f'{sys.platform}-{machine}'
    if target not in WHEELS:
        raise ValueError('release verification is unavailable for this platform')
    url, expected = WHEELS[target]
    with urllib.request.urlopen(url, timeout=30) as response:
        wheel = response.read(4 * 1024 * 1024 + 1)
    if hashlib.sha256(wheel).hexdigest() != expected:
        raise ValueError('release verifier dependency checksum mismatch')
    with zipfile.ZipFile(io.BytesIO(wheel)) as archive:
        archive.extractall(directory)
    # The callers run with -I. Never import an ambient Crypto installation.
    sys.path.insert(0, str(directory))


def verify(manifest, rsa_signature, pq_signature, name, rsa_pem=RSA_PEM, pq_pem=MLDSA_PEM):
    from Crypto.Hash import SHA256
    from Crypto.PublicKey import RSA, MLDSA
    from Crypto.Signature import pkcs1_15, mldsa
    if len(manifest) > 65536 or len(rsa_signature) != 384 or len(pq_signature) != 3309:
        raise ValueError('invalid release signature or manifest size')
    pkcs1_15.new(RSA.import_key(rsa_pem)).verify(SHA256.new(manifest), rsa_signature)
    key = MLDSA.import_key(pq_pem)
    if key.param_set != MLDSA.ML_DSA_65:
        raise ValueError('wrong release signature algorithm')
    mldsa.new(key).verify(manifest, pq_signature)
    entries = {}
    for line in manifest.decode('ascii').splitlines():
        match = re.fullmatch(r'([0-9a-f]{64})  ([a-zA-Z0-9._-]+)', line)
        if not match or match[2] in entries:
            raise ValueError('invalid or duplicate release checksum entry')
        entries[match[2]] = match[1]
    if name not in entries:
        raise ValueError('release checksum does not name the requested artifact')
    return entries[name]


def main():
    if len(sys.argv) != 5:
        raise ValueError('expected checksum, RSA signature, ML-DSA signature and artifact name')
    manifest, rsa, pq, name = sys.argv[1:]
    with tempfile.TemporaryDirectory(prefix='tako-verify-') as directory:
        load_crypto(Path(directory))
        print(verify(read_bounded(manifest, 65536), read_bounded(rsa, 384),
                     read_bounded(pq, 3309), name))


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print(f'error: release signature verification failed: {error}', file=sys.stderr)
        sys.exit(1)
TAKO_RELEASE_VERIFIER_PY
}
# END GENERATED RELEASE VERIFIER
sha_url="${download_url}.sha256"

tmp_payload="$(mktemp)"
tmp_extract="$(mktemp -d)"

echo "Downloading tako-server: $download_url"
download_file "$download_url" "$tmp_payload"
echo "OK downloaded tako-server"

echo "Verifying tako-server checksum"
download_file "$sha_url" "$tmp_extract/checksum"
case "$download_url" in
  file://*) expected_sha="$(awk 'NR == 1 {print $1}' "$tmp_extract/checksum")" ;;
  *)
    download_file "$sha_url.sig" "$tmp_extract/checksum.sig"
    download_file "$sha_url.ml-dsa-65.sig" "$tmp_extract/checksum.ml-dsa-65.sig"
    expected_sha="$(verify_release_checksum "$tmp_extract/checksum" "$tmp_extract/checksum.sig" "$tmp_extract/checksum.ml-dsa-65.sig" "${download_url##*/}")"
    ;;
esac

if [ -n "$expected_sha" ]; then
  if need_cmd sha256sum; then
    actual="$(sha256sum "$tmp_payload" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$tmp_payload" | awk '{print $1}')"
  fi
  if [ "$actual" != "$expected_sha" ]; then
    echo "error: sha256 mismatch (expected=$expected_sha actual=$actual)" >&2
    exit 1
  fi
else
  echo "error: could not fetch SHA256 ($sha_url); aborting install" >&2
  exit 1
fi
echo "OK verified tako-server checksum"

echo "Extracting tako-server"
case "$download_url" in
  *.tar.zst|file://*.tar.zst)
    zstd -d "$tmp_payload" --stdout | tar -x -C "$tmp_extract"
    ;;
  *)
    tar -xzf "$tmp_payload" -C "$tmp_extract"
    ;;
esac
tmp_bin="$(find "$tmp_extract" -type f -name tako-server | head -n 1 || true)"
if [ -z "$tmp_bin" ]; then
  echo "error: archive did not contain a tako-server binary" >&2
  exit 1
fi

install_umoci "$arch" "$tmp_extract/umoci" /usr/local/libexec/tako/umoci

if ! need_cmd cmp || ! cmp -s "$tmp_bin" /usr/local/bin/tako-server; then
  install -m 0755 "$tmp_bin" /usr/local/bin/tako-server.new
  mv -f /usr/local/bin/tako-server.new /usr/local/bin/tako-server
fi
echo "OK installed tako-server binary"
verify_tako_server_runtime_deps
ensure_privileged_bind_capability

# Create `tako` user.
if ! id -u "$TAKO_USER" >/dev/null 2>&1; then
  if need_cmd useradd; then
    groupadd --system "$TAKO_USER" 2>/dev/null || true
    # Rootless containers need subordinate IDs to unpack image ownership.
    system_subids=
    if useradd --help 2>&1 | grep -q -- '--add-subids-for-system'; then
      system_subids=--add-subids-for-system
    fi
    useradd --system ${system_subids:+"$system_subids"} --create-home --home-dir "/home/$TAKO_USER" --shell /bin/bash --gid "$TAKO_USER" "$TAKO_USER" 2>/dev/null || \
      useradd --system ${system_subids:+"$system_subids"} --create-home --home-dir "/home/$TAKO_USER" --shell /bin/sh --gid "$TAKO_USER" "$TAKO_USER"
  elif need_cmd adduser; then
    addgroup -S "$TAKO_USER" 2>/dev/null || true
    adduser -S -D -h "/home/$TAKO_USER" -s /bin/sh -G "$TAKO_USER" "$TAKO_USER"
  else
    echo "error: missing useradd/adduser" >&2
    exit 1
  fi
fi

# Shadow's account tools are also used by the narrow provisioning helper.
if ! need_cmd useradd || ! need_cmd groupadd; then
  install_pkgs shadow
fi
getent group tako-app >/dev/null 2>&1 || groupadd --system tako-app
usermod -a -G tako-app "$TAKO_USER"
verify_oci_subids
if ! id -u tako-images >/dev/null 2>&1; then
  useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin tako-images
fi

install_upgrade_helpers

socket_dir="$(dirname "$TAKO_SOCKET")"
mkdir -p "$TAKO_HOME" "$socket_dir"
chown "$TAKO_USER":tako-app "$TAKO_HOME"
chown "$TAKO_USER":"$TAKO_USER" "$socket_dir"
# App identities share traverse permission, but each app subtree has its own group.
chmod 0710 "$TAKO_HOME"
chmod 0700 "$socket_dir"
echo "OK prepared data and socket directories"

install_native_network
configure_management_http

validate_ssh_pubkey

# Install authorized_keys for SSH and remote management (optional).
if [ -n "${TAKO_SSH_PUBKEY:-}" ]; then
  if ! need_cmd python3; then
    if need_cmd pacman; then install_pkgs python; else install_pkgs python3; fi
  fi
  home_dir="$(tako_home_dir)"
  TAKO_ENROLL_KEY="$TAKO_SSH_PUBKEY" python3 -I - "$TAKO_USER" "$TAKO_HOME" "$home_dir" <<'ENROLL_PY'
import contextlib
import fcntl
import os
from pathlib import Path
import pwd
import stat
import sys

user = pwd.getpwnam(sys.argv[1])
key = os.environ['TAKO_ENROLL_KEY']
if not key or '\n' in key or '\r' in key or len(key) > 16384:
    raise SystemExit('error: enrollment requires one public key line')


def check_directory(fd):
    info = os.fstat(fd)
    if info.st_uid not in (0, user.pw_uid) or info.st_mode & 0o022:
        raise ValueError('unsafe directory')


@contextlib.contextmanager
def anchor(path):
    if not Path(path).is_absolute() or '..' in Path(path).parts:
        raise ValueError('invalid enrollment directory')
    fd = os.open('/', os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in Path(path).parts[1:]:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = child
            check_directory(fd)
        yield fd
    finally:
        os.close(fd)


@contextlib.contextmanager
def service_identity():
    uid, gid = os.geteuid(), os.getegid()
    try:
        os.setegid(user.pw_gid)
        os.seteuid(user.pw_uid)
        yield
    finally:
        os.seteuid(uid)
        os.setegid(gid)


@contextlib.contextmanager
def enrollment_file(parent, name):
    flags = os.O_RDWR | os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK
    with service_identity():
        try:
            fd = os.open(name, flags | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=parent)
        except FileExistsError:
            fd = os.open(name, flags, dir_fd=parent)
    with os.fdopen(fd, 'r+b') as stream:
        info = os.fstat(stream.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != user.pw_uid or
                info.st_mode & 0o022 or info.st_size > 1024 * 1024):
            raise ValueError('unsafe enrollment file')
        fcntl.flock(stream, fcntl.LOCK_EX)
        content = stream.read(1024 * 1024 + 1)
        if len(content) > 1024 * 1024:
            raise ValueError('enrollment file too large')
        yield stream, content


try:
    with anchor(sys.argv[2]) as data, anchor(sys.argv[3]) as home:
        with service_identity():
            try:
                os.mkdir('.ssh', 0o700, dir_fd=home)
            except FileExistsError:
                pass
            ssh_fd = os.open('.ssh', os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=home)
        try:
            check_directory(ssh_fd)
            if os.fstat(ssh_fd).st_uid != user.pw_uid:
                raise ValueError('unexpected SSH directory owner')
            with enrollment_file(data, 'management-authorized-keys') as management, enrollment_file(ssh_fd, 'authorized_keys') as ssh:
                for stream, content in (management, ssh):
                    os.fchmod(stream.fileno(), 0o600)
                    os.fchown(stream.fileno(), user.pw_uid, user.pw_gid)
                    encoded = key.encode()
                    if encoded not in content.splitlines():
                        if content and not content.endswith(b'\n'):
                            stream.write(b'\n')
                        stream.write(encoded + b'\n')
                    stream.flush()
                    os.fsync(stream.fileno())
                os.fchmod(ssh_fd, 0o700)
                os.fchown(ssh_fd, user.pw_uid, user.pw_gid)
        finally:
            os.close(ssh_fd)
except (OSError, ValueError):
    raise SystemExit('error: unsafe or unavailable SSH enrollment files; existing files must belong to the service user') from None
ENROLL_PY
  echo 'OK enrolled SSH and management key; existing keys retained'
else
  echo 'No new SSH key supplied; existing SSH and management keys retained'
fi

# ── Server config (config.json) ──────────────────────────────────────
# Stores server_name (metrics label).

TAKO_CONFIG="$TAKO_HOME/config.json"

# Read a field from config.json. Uses jq > python3 > sed fallback.
config_get() {
  local key="$1"
  if [ ! -f "$TAKO_CONFIG" ]; then return; fi
  if command -v jq >/dev/null 2>&1; then
    jq -r ".$key // empty" "$TAKO_CONFIG" 2>/dev/null
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c "
import json, sys, functools, operator
d = json.load(open(sys.argv[1]))
keys = sys.argv[2].split('.')
try: v = functools.reduce(operator.getitem, keys, d)
except (KeyError, TypeError): v = ''
print(v if isinstance(v, str) and v else '')
" "$TAKO_CONFIG" "$key" 2>/dev/null
  else
    # Flat keys only (e.g. server_name), not nested
    sed -n 's/.*"'"$key"'"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$TAKO_CONFIG" 2>/dev/null | head -1
  fi
}

# Write config.json from CONFIG_SERVER_NAME.
# Preserve non-installer keys such as trusted_proxy when updating installer-owned fields.
write_config() {
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$TAKO_CONFIG" "$CONFIG_SERVER_NAME" <<'PY'
import json
import os
import sys

path, server_name = sys.argv[1:3]
try:
    with open(path) as fh:
        data = json.load(fh)
    if not isinstance(data, dict):
        data = {}
except (FileNotFoundError, json.JSONDecodeError):
    data = {}

if server_name:
    data["server_name"] = server_name

tmp = f"{path}.tmp"
with open(tmp, "w") as fh:
    json.dump(data, fh)
    fh.write("\n")
os.replace(tmp, path)
PY
  elif command -v jq >/dev/null 2>&1; then
    local existing
    existing="$(cat "$TAKO_CONFIG" 2>/dev/null || echo '{}')"
    printf '%s\n' "$existing" | jq \
      --arg server_name "$CONFIG_SERVER_NAME" \
      'if $server_name != "" then .server_name = $server_name else . end' \
      > "$TAKO_CONFIG.tmp"
    mv "$TAKO_CONFIG.tmp" "$TAKO_CONFIG"
  else
    local json="{"
    if [ -n "$CONFIG_SERVER_NAME" ]; then
      json="${json}\"server_name\":\"$CONFIG_SERVER_NAME\""
    fi
    json="${json}}"
    printf '%s\n' "$json" > "$TAKO_CONFIG"
  fi
  chown "$TAKO_USER":"$TAKO_USER" "$TAKO_CONFIG" 2>/dev/null || true
  chmod 0644 "$TAKO_CONFIG"
}

CONFIG_SERVER_NAME=""
if [ -f "$TAKO_CONFIG" ]; then
  CONFIG_SERVER_NAME="$(config_get server_name)"
fi

configure_server_name() {
  default_name="$(hostname -s 2>/dev/null || hostname 2>/dev/null || echo "")"

  # Env var takes precedence
  if [ -n "${TAKO_SERVER_NAME:-}" ]; then
    CONFIG_SERVER_NAME="$TAKO_SERVER_NAME"
    write_config
    echo "OK server name set to '$CONFIG_SERVER_NAME'"
    return
  fi

  # Preserve existing name on re-installs
  if [ -n "$CONFIG_SERVER_NAME" ]; then
    echo "OK server name already configured: $CONFIG_SERVER_NAME"
    return
  fi

  if ! is_enabled "$TAKO_RESTART_SERVICE"; then
    return
  fi

  TAKO_SERVER_NAME="$default_name"

  if [ -n "$TAKO_SERVER_NAME" ]; then
    CONFIG_SERVER_NAME="$TAKO_SERVER_NAME"
    write_config
    echo "OK server name set to '$CONFIG_SERVER_NAME'"
  fi
}

configure_server_name

configure_public_ports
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
install_systemd_service_unit() {
  mkdir -p /etc/systemd/system
  cat > /etc/systemd/system/tako-server.service <<EOF
[Unit]
Description=Tako Server
After=network.target tako-runtime-ready.service
Requires=tako-runtime-ready.service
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
Delegate=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_SETUID CAP_SETGID CAP_KILL
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_SETUID CAP_SETGID CAP_KILL CAP_CHOWN CAP_FOWNER CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH
Environment=PATH=/usr/local/libexec/tako/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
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
After=network.target tako-runtime-ready.service
Requires=tako-runtime-ready.service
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
Delegate=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_SETUID CAP_SETGID CAP_KILL
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_SETUID CAP_SETGID CAP_KILL CAP_CHOWN CAP_FOWNER CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH
Environment=PATH=/usr/local/libexec/tako/userns:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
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
  install_runtime_userns_helpers
  install_systemd_runtime_units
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
      # Leave the independent OCI runtime and existing user scopes running.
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
