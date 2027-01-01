#!/bin/sh
set -eu

# Tako installer (POSIX sh)
#
# Usage:
#   curl -fsSL https://tako.sh/install-server.sh | sudo sh
#   curl -fsSL https://tako.sh/install | sudo sh -s -- --token 'tako_enroll_...'
#
# What it does:
# - downloads and installs Tako Server
# - installs the rootless OCI runtime and network services
# - creates OS user `tako`
# - installs systemd units for Tako Server
# - installs root-owned activation units and narrow update permissions
#
# Optional env vars:
#   TAKO_ENROLL_TOKEN       single-use Console command (alternative to --token)
#   TAKO_CONSOLE_URL        Console origin (default: https://app.tako.sh)
#   TAKO_SOCKET             socket in /run/tako or /var/run/tako, default: /var/run/tako/tako.sock
#   TAKO_HTTP_PORT          public HTTP port for tako-server (default: 80)
#   TAKO_HTTPS_PORT         public HTTPS port for tako-server (default: 443)
#   TAKO_SSH_PUBKEY         public key line to authorize for TAKO_USER (optional)
#   TAKO_PAIRING_ENDPOINT   reachable pairing host:port (default: local route address and HTTPS port)
#   TAKO_WIREGUARD_ENDPOINT advertised peer IP:UDP port (default: local route address on 51820)
#   TAKO_ADVERTISED_HTTPS_PORT  external HTTPS port when using port forwarding
#   TAKO_PAIRING_TOKEN_FILE new root-only token file in a trusted directory for unattended installs
#
#   TAKO_REGISTRY_PULLS     install Skopeo for registry pulls (default: 1, fresh upload-only host: 0)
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

# Strip the bootstrap credential from the environment before any subprocess.
unset console_token token_hex
console_token=${TAKO_ENROLL_TOKEN-}
console_requested=${TAKO_ENROLL_TOKEN+x}
unset TAKO_ENROLL_TOKEN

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
TAKO_DOWNLOAD_BASE_URL="${TAKO_DOWNLOAD_BASE_URL:-}"
TAKO_ALLOW_INSECURE_DOWNLOAD_BASE="${TAKO_ALLOW_INSECURE_DOWNLOAD_BASE:-}"
TAKO_REPO_OWNER="${TAKO_REPO_OWNER:-tako-sh}"
TAKO_REPO_NAME="${TAKO_REPO_NAME:-tako}"
TAKO_RELEASE_TAG="${TAKO_RELEASE_TAG:-latest}"
TAKO_RESTART_SERVICE="${TAKO_RESTART_SERVICE:-1}"
TAKO_NETWORK_UNIT_ARGS=""
TAKO_PUBLIC_PORT_ARGS=""
TAKO_SERVER_SERVICE_HELPER="/usr/local/bin/tako-server-service"

usage() {
  cat <<EOF
Usage: install-tako-server.sh [--http-port PORT] [--https-port PORT] [--token TOKEN]

Options:
  --token TOKEN       Single-use Tako Console enrollment token
  --http-port PORT    Public HTTP port for tako-server (default: 80)
  --https-port PORT   Public HTTPS port for tako-server (default: 443)
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --token|--token=*)
      if [ -n "${console_requested:-}" ]; then
        echo 'error: supply only one --token or TAKO_ENROLL_TOKEN' >&2
        exit 1
      fi
      console_requested=x
      case "$1" in
        --token)
          [ "$#" -ge 2 ] || { echo 'error: --token requires a value' >&2; exit 1; }
          shift
          console_token="$1"
          ;;
        --token=*) console_token="${1#--token=}" ;;
      esac
      ;;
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
      echo "error: unknown installer argument" >&2
      usage >&2
      exit 1
      ;;
  esac
  shift
done

if [ -n "${console_requested:-}" ]; then
  token_hex="${console_token#tako_enroll_}"
  if [ "$token_hex" = "$console_token" ] || [ "${#token_hex}" -ne 64 ]; then
    echo 'error: invalid Console enrollment token' >&2
    exit 1
  fi
  case "$token_hex" in *[!0123456789abcdef]*) echo 'error: invalid Console enrollment token' >&2; exit 1 ;; esac
  unset token_hex
  if [ -n "${TAKO_PAIRING_TOKEN_FILE:-}" ]; then
    echo 'error: use a separate installer run for native pairing' >&2
    exit 1
  fi
  console_url="${TAKO_CONSOLE_URL:-https://app.tako.sh}"
  case "$console_url" in
    https://?*) authority="${console_url#https://}" ;;
    http://localhost:*|http://127.0.0.1:*)
      authority="${console_url##*:}"
      case "$authority" in ''|*[!0-9]*) echo 'error: invalid local Console port' >&2; exit 1 ;; esac
      case "$console_url" in "http://localhost:$authority"|"http://127.0.0.1:$authority") ;; *) echo 'error: invalid local Console origin' >&2; exit 1 ;; esac
      ;;
    *) echo 'error: TAKO_CONSOLE_URL must be an HTTPS origin' >&2; exit 1 ;;
  esac
  case "$authority" in *[!a-zA-Z0-9.:-]*) echo 'error: invalid Console origin' >&2; exit 1 ;; esac
fi

# Native services require fixed account and data paths. Reject overrides
# before creating an account, installing packages or changing any files.
if [ "$TAKO_USER" != tako ] || [ "$TAKO_HOME" != /opt/tako ]; then
  echo 'error: native networking requires TAKO_USER=tako and TAKO_HOME=/opt/tako' >&2
  exit 1
fi

for legacy_unit in tako-runtime.service tako-runtime-network.service tako-runtime-anchor.service; do
  unit_path="/etc/systemd/user/$legacy_unit"
  if [ -e "$unit_path" ] || [ -L "$unit_path" ]; then
    echo 'error: the previous Tako OCI runtime cannot be upgraded in place. Preserve your data and use a fresh host for Roka.' >&2
    exit 1
  fi
done

# Never repurpose a host with a provider-managed network. Do not open a
# stale marker, which may be a symlink, FIFO or other special file.
provider=/usr/local/libexec/tako/vpn-provider
if [ -e "$provider" ] || [ -L "$provider" ] || [ -n "${TAKO_VPN:-}${TAKO_VPN_PROVIDER:-}" ]; then
  echo "error: only native Tako networking is supported. Remove VPN overrides and use a fresh host without $provider for tako network server add." >&2
  exit 1
fi

# Installation changes the parent to tako:tako 0700. Only the directory
# provisioned by the units' RuntimeDirectory=tako is dedicated to this socket.
socket_dir="${TAKO_SOCKET%/*}"
case "$socket_dir" in
  /run/tako|/var/run/tako) ;;
  *) echo "error: TAKO_SOCKET must be directly under /run/tako or /var/run/tako" >&2; exit 1 ;;
esac
if [ -L "$socket_dir" ]; then
  echo "error: socket directory must not be a symlink" >&2
  exit 1
fi
case "${TAKO_SOCKET##*/}" in
  ''|.|*..*|*[!a-zA-Z0-9_.:-]*) echo "error: unsupported socket filename" >&2; exit 1 ;;
esac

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
  if ! command -v systemctl >/dev/null 2>&1; then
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
  for _file in /etc/systemd/system/tako-proxy.service; do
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
  existing_service_arg_value "--http-port" || true
}

existing_https_port() {
  existing_service_arg_value "--https-port" || true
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
  cat > /etc/systemd/system/tako-pairing.socket <<EOF
[Unit]
Description=Tako enrollment listener
ConditionPathExists=!/opt/tako/native-network.json
[Socket]
ListenStream=[::]:$TAKO_HTTPS_PORT
BindIPv6Only=both
EOF
  cat > /etc/systemd/system/tako-pairing.service <<EOF
[Unit]
Description=Tako server pairing
Requires=tako-pairing.socket
After=tako-pairing.socket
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
CapabilityBoundingSet=
ExecStart=/usr/local/libexec/tako/tako-agent pairing serve --data-dir /opt/tako --listen-port $TAKO_HTTPS_PORT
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
/usr/local/libexec/tako/activate-network "$1" "$2"
# Give the listener time to finish its response and the agent time to apply
# the signed network membership. The helper verifies the assigned address.
count=0
while systemctl is-active --quiet tako-pairing.service || ! /usr/local/libexec/tako/tako-network --native-address "" >/dev/null; do
  count=$((count + 1))
  if [ "$count" -ge 30 ]; then
    echo 'error: enrollment is saved. Check tako-pairing and tako-network-agent service status.' >&2
    exit 1
  fi
  sleep 1
done
systemctl stop tako-pairing.socket
systemctl enable --now tako-agent.service tako-proxy.socket tako-proxy.service tako-updater.timer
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
  set -- --data-dir "$TAKO_HOME" --endpoint "$endpoint" --wireguard-endpoint "$wg_endpoint" \
    --https-port "${TAKO_ADVERTISED_HTTPS_PORT:-$TAKO_HTTPS_PORT}" --listen-port "$TAKO_HTTPS_PORT" --ssh-port "${TAKO_SSH_PORT:-22}"
  if [ -n "${TAKO_PAIRING_TOKEN_FILE:-}" ]; then
    # Drop privileges for the issuer. Only this root process opens the
    # destination, with exclusive creation relative to a verified directory.
    /usr/local/libexec/tako/tako-network --pairing-file "$TAKO_PAIRING_TOKEN_FILE" "$@"
    echo 'OK wrote the one-time pairing token to the protected handoff file'
  else
    runuser -u "$TAKO_USER" -- /usr/local/libexec/tako/tako-agent pairing issue "$@" > /dev/tty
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
    [ -z "${TAKO_SERVER_URL:-}$TAKO_DOWNLOAD_BASE_URL$TAKO_HTTP_PORT$TAKO_HTTPS_PORT${TAKO_SSH_PUBKEY:-}${TAKO_SERVER_NAME:-}" ] &&
    [ "$TAKO_RELEASE_TAG:$TAKO_REPO_OWNER/$TAKO_REPO_NAME" = latest:tako-sh/tako ] &&
    [ -f "$TAKO_HOME/pairing-state.json" ] &&
    systemctl is-active --quiet tako-pairing.service &&
    systemctl is-active --quiet tako-pairing-complete.path &&
    systemctl is-enabled --quiet tako-pairing-complete.path &&
    grep -q "  /usr/local/libexec/tako/tako-network$" /usr/local/libexec/tako/installed-pairing.sha256 2>/dev/null &&
    sha256sum --check --status /usr/local/libexec/tako/installed-pairing.sha256 2>/dev/null
}

if [ -e "$TAKO_HOME/native-network.json" ] || [ -L "$TAKO_HOME/native-network.json" ]; then
  echo 'This server already has a network enrollment. Reinstall preserves it.'
elif [ -z "${console_requested:-}" ] && can_rotate_installed_token; then
  ensure_pairing_host_key /etc/ssh/ssh_host_ed25519_key
  configure_public_ports
  echo 'OK verified installed Tako components'
  issue_pairing_token
  exit 0
fi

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

if is_enabled "$TAKO_RESTART_SERVICE" && [ "$SERVICE_MANAGER" = "none" ]; then
  echo "error: systemd must be running to start tako-server" >&2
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

install_native_network() {
  # The verified server archive supplies both binaries. Use rename so an
  # active socket service can finish with its current executable.
  helper=/usr/local/libexec/tako/tako-network
  install -o root -g root -m 0755 "$tmp_extract/tako-network" "$helper.new"
  mv -f "$helper.new" "$helper"
  mkdir -p /etc/ssh/sshd_config.d /etc/systemd/system /run/sshd
  if is_enabled "$TAKO_RESTART_SERVICE"; then
    ensure_pairing_host_key /etc/ssh/ssh_host_ed25519_key
  fi
  validation_key=""
  if [ "$SERVICE_MANAGER" = none ] && [ ! -f /etc/ssh/ssh_host_ed25519_key ]; then
    validation_key="$tmp_extract/sshd-validation"
    ssh-keygen -q -t ed25519 -N '' -f "$validation_key"
  fi
  "$helper" --setup "$validation_key"
  if [ "$SERVICE_MANAGER" = systemd ]; then
    if systemctl is-active --quiet ssh; then systemctl reload ssh; fi
    if systemctl is-active --quiet sshd; then systemctl reload sshd; fi
  fi

  cat > /etc/systemd/system/tako-network.socket <<'EOF'
[Unit]
Description=Tako privileged network request socket
[Socket]
ListenStream=/run/tako-network.sock
SocketUser=root
SocketGroup=tako
SocketMode=0660
RemoveOnStop=yes
[Install]
WantedBy=sockets.target
EOF
  cat > /etc/systemd/system/tako-network.service <<'EOF'
[Unit]
Description=Tako privileged network reconciler
Requires=tako-network.socket
After=tako-network.socket
[Service]
ExecStart=/usr/local/libexec/tako/tako-network --serve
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
Before=tako-agent.service tako-proxy.service
[Install]
WantedBy=multi-user.target
EOF
  cat > /etc/systemd/system/tako-network@.service <<'EOF'
[Unit]
Description=Tako native network %i
Requires=tako-network.socket
After=network-online.target tako-network.socket
Wants=network-online.target
Before=tako-network.target
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/libexec/tako/tako-network %i isolate
[Install]
RequiredBy=tako-network.target
EOF

  cat > /etc/systemd/system/tako-network-agent.service <<'EOF'
[Unit]
Description=Tako peer grant enforcement and private DNS
Requires=tako-dns.socket
After=tako-dns.socket
Requires=tako-network.socket
After=network-online.target tako-network.target tako-network.socket
Wants=network-online.target tako-network.target
Before=tako-agent.service tako-proxy.service
ConditionPathExists=/opt/tako/native-network.json
[Service]
Type=exec
User=tako
Group=tako
WorkingDirectory=/opt/tako
ExecStart=/usr/local/libexec/tako/tako-agent --network-agent --data-dir /opt/tako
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
CapabilityBoundingSet=
WatchdogSec=30s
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
    systemctl enable --now tako-network.socket
    if systemctl is-active --quiet tako-network.service; then
      systemctl restart tako-network.service
    fi
  fi
  # The running agent owns peer grants. With the agent stopped, restore only the link.
  if [ "$SERVICE_MANAGER" = systemd ] && ! systemctl is-active --quiet tako-network-agent.service; then
    for desired_file in /opt/tako/networks/*/desired.json; do
      [ -e "$desired_file" ] || continue
      native_id="${desired_file%/desired.json}"
      native_id="${native_id##*/}"
      /usr/local/libexec/tako/tako-network "$native_id" isolate
    done
  fi
  echo 'OK native WireGuard installed. Allow its UDP listen port in your cloud security group if required.'
  echo 'OK native network agent installed; activation requires native-network.json and service-start mode.'
}

# Some shells report any existing absolute path as a command.
need_cmd() {
  case "$1" in
    /*) [ -f "$1" ] && [ -x "$1" ] ;;
    *) command -v "$1" >/dev/null 2>&1 ;;
  esac
}

install_oci_runtime() {
  # Do not opt existing deployments or retained releases out of pull support.
  # A fresh upload-only host keeps its choice across unattended refreshes.
  registry_setting=/usr/local/libexec/tako/registry-pulls
  if [ -z "${TAKO_REGISTRY_PULLS:-}" ] && [ -f "$registry_setting" ]; then
    IFS= read -r TAKO_REGISTRY_PULLS < "$registry_setting"
  fi
  case "${TAKO_REGISTRY_PULLS:=1}" in
    1) ;;
    0)
      if [ "$(cat "$registry_setting" 2>/dev/null || true)" != 0 ] &&
         { [ -e /usr/local/libexec/tako/install-settings ] || [ -e "$TAKO_HOME/apps" ]; }; then
        echo "error: TAKO_REGISTRY_PULLS=0 requires a fresh upload-only server" >&2
        exit 1
      fi
      ;;
    *) echo "error: TAKO_REGISTRY_PULLS must be 0 or 1" >&2; exit 1 ;;
  esac
  if [ "$TAKO_REGISTRY_PULLS" = 1 ] && ! need_cmd /usr/bin/skopeo; then
    set -- "$@" skopeo
  fi
  if ! need_cmd slirp4netns; then set -- "$@" slirp4netns; fi
  if ! need_cmd /usr/bin/bwrap; then set -- "$@" bubblewrap; fi
  if ! need_cmd /usr/bin/unshare || ! need_cmd runuser; then
    set -- "$@" util-linux
  fi
  for helper in netavark aardvark-dns; do
    if ! oci_network_program "$helper" >/dev/null; then
      set -- "$@" "$helper"
    fi
  done
  if need_cmd apt-get; then
    if ! need_cmd newuidmap || ! need_cmd newgidmap; then set -- "$@" uidmap; fi
    if ! need_cmd useradd || ! need_cmd groupadd || ! need_cmd usermod; then set -- "$@" passwd; fi
  elif ! need_cmd newuidmap || ! need_cmd newgidmap || ! need_cmd useradd || ! need_cmd groupadd || ! need_cmd usermod; then
    if need_cmd dnf || need_cmd yum; then set -- "$@" shadow-utils
    else set -- "$@" shadow
    fi
  fi
  if need_cmd apt-get && [ ! -e /usr/lib/systemd/user/dbus.socket ]; then
    set -- "$@" dbus-user-session
  fi
  if [ "$#" -gt 0 ]; then install_pkgs "$@"; fi
  if [ "$TAKO_REGISTRY_PULLS" = 1 ] && ! need_cmd /usr/bin/skopeo; then
    echo "error: registry pulls require /usr/bin/skopeo" >&2
    exit 1
  fi
  for dependency in slirp4netns /usr/bin/bwrap newuidmap newgidmap /usr/bin/unshare runuser; do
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
  if ! /usr/bin/unshare --help | grep -q -- '--map-auto'; then
    echo "error: install util-linux with unshare --map-auto support" >&2
    exit 1
  fi
  if [ "$SERVICE_MANAGER" = systemd ]; then
    for dependency in /usr/bin/systemd-run loginctl; do
      need_cmd "$dependency" || { echo "error: missing $dependency" >&2; exit 1; }
    done
    if [ ! -c /dev/net/tun ] || [ ! -f /sys/fs/cgroup/cgroup.controllers ]; then
      echo "error: Tako requires /dev/net/tun and cgroup v2" >&2
      exit 1
    fi
  fi
}

# The standalone CI runtime uses only the OCI dependencies above. A server
# install adds host tools to the same package transaction, before replacing files.
install_server_dependencies() {
  set --
  if ! need_cmd curl && { [ -n "${console_requested:-}" ] || ! need_cmd wget; }; then set -- curl; fi
  if ! need_cmd sha256sum; then set -- "$@" coreutils; fi
  for tool in tar unzip zstd; do
    if ! need_cmd "$tool"; then set -- "$@" "$tool"; fi
  done
  # Hosted archives and signed Console reporting both require OpenSSL.
  case "${console_requested:-}:${TAKO_SERVER_URL:-}" in
    :file://*) ;;
    *) if ! need_cmd openssl; then set -- "$@" openssl; fi ;;
  esac
  if ! need_cmd pkcheck; then
    if need_cmd apt-get; then set -- "$@" polkitd
    else set -- "$@" polkit
    fi
  fi
  if ! need_cmd wg; then set -- "$@" wireguard-tools; fi
  if ! need_cmd nft; then set -- "$@" nftables; fi
  if ! need_cmd ip; then
    if need_cmd dnf || need_cmd yum; then set -- "$@" iproute
    else set -- "$@" iproute2
    fi
  fi
  if ! need_cmd /usr/sbin/sshd || ! need_cmd ssh-keygen; then
    if need_cmd pacman; then set -- "$@" openssh
    else set -- "$@" openssh-server
    fi
  fi
  install_oci_runtime "$@"
  for tool in tar unzip zstd sha256sum useradd groupadd usermod wg ip nft /usr/sbin/sshd ssh-keygen; do
    need_cmd "$tool" || { echo "error: missing server dependency: $tool" >&2; exit 1; }
  done
}

install_pkgs() {
  if need_cmd apt-get; then
    apt-get update -y
    apt-get install -y --no-install-recommends "$@"
  elif need_cmd dnf; then
    dnf install -y --setopt=install_weak_deps=False "$@"
  elif need_cmd yum; then
    yum install -y "$@"
  elif need_cmd pacman; then
    pacman -Sy --noconfirm "$@"
  elif need_cmd zypper; then
    zypper --non-interactive install "$@"
  else
    echo "error: unsupported package manager; install these packages manually: $*" >&2
    exit 1
  fi
}

# Search in the same order as the runtime. Some distributions keep both
# standalone networking programs under a shared package directory.
oci_network_program() {
  for dir in /usr/lib/podman /usr/libexec/podman /usr/bin /usr/local/bin; do
    if need_cmd "$dir/$1"; then printf '%s\n' "$dir/$1"; return 0; fi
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
  cat <<'APPARMOR'
abi <abi/4.0>,
profile tako-runtime-unshare /usr/local/libexec/roka/userns/unshare flags=(unconfined) { userns, }
profile tako-runtime-bwrap /usr/local/libexec/roka/userns/bwrap flags=(unconfined) { userns, }
APPARMOR
}

install_runtime_userns_helpers() (
  restriction=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
  [ -r "$restriction" ] && [ "$(cat "$restriction")" = 1 ] || exit 0
  root=/usr/local/libexec/roka/userns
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

verify_runtime_libraries() {
  need_cmd ldd || return 0
  missing="$(ldd "$1" 2>&1 | awk '
    /not found/ { print $1 }
    /Error loading shared library/ { sub(/:$/, "", $5); print $5 }
  ')"
  if [ -n "$missing" ]; then
    echo "error: ${1##*/} is missing runtime libraries:" >&2
    printf '%s\n' "$missing" >&2
    echo "Install the missing packages, then rerun the installer." >&2
    exit 1
  fi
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
# Only the snapshot client is a host tool. The server is a pinned OCI task.
install_broker_tools() (
  set -eu
  case "$1" in
    x86_64|amd64)
      platform=amd64
      cli_archive=9dddf92072bba154c11a08165718fb6ee42af1f25ce4f1bb284d2fc141abcff2
      cli_hash=857671d469f38130c956bcff98edccb9392bb226cfc77bade241d328291958a3 ;;
    aarch64|arm64)
      platform=arm64
      cli_archive=7ecb342d66e67eb236d634cd8e9741ab69c53063dc0020e7e4cde05669533404
      cli_hash=acfeefc17b49c26879e6a557262071f6283463b6e8dd25b46980f82797d39121 ;;
    *) echo "error: unsupported broker architecture $1" >&2; exit 1 ;;
  esac
  verify_tool() {
    [ -f "$2" ] && [ ! -L "$2" ] &&
      printf '%s  %s\n' "$1" "$2" | sha256sum -c --status
  }
  target="$3/nats"
  binary="$2/nats"
  release="nats-0.5.2-linux-$platform"
  url="https://github.com/nats-io/natscli/releases/download/v0.5.2/$release.zip"
  if [ -x "$target" ] && verify_tool "$cli_hash" "$target"; then exit 0; fi
  if [ ! -e "$binary" ]; then
    payload="$(mktemp "$2/broker.XXXXXXXX")"
    if command -v curl >/dev/null 2>&1; then
      curl --proto '=https' --proto-redir '=https' --retry 3 -fsSL "$url" -o "$payload"
    else
      wget --https-only -qO "$payload" "$url"
    fi
    verify_tool "$cli_archive" "$payload" || { echo "error: invalid nats archive" >&2; exit 1; }
    unzip -p "$payload" "$release/nats" > "$binary"
  fi
  verify_tool "$cli_hash" "$binary" || { echo "error: invalid nats executable" >&2; exit 1; }
  install -D -m 0755 "$binary" "$target.new"
  mv -f "$target.new" "$target"
)

# Console registration is independent of native pairing. The key is used
# exclusively by the unprivileged, outbound-only metrics reporter.
connect_console() (
  set -eu
  # An existing host may have been installed from a local archive with wget.
  # Install only the missing reporter tools, keeping the native services intact.
  set --
  for tool in curl openssl; do
    if ! need_cmd "$tool"; then set -- "$@" "$tool"; fi
  done
  if [ "$#" -gt 0 ]; then install_pkgs "$@" </dev/null; fi
  umask 077
  directory=/etc/tako-console
  if [ -L "$directory" ]; then echo 'error: unsafe Console directory' >&2; exit 1; fi
  install -d -o root -g root -m 0700 "$directory"
  staging="$(mktemp -d "$directory/.install.XXXXXX")"
  trap 'rm -rf "$staging"' EXIT
  trap 'exit 1' HUP INT TERM
  openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out "$staging/key"
  openssl pkey -in "$staging/key" -pubout -outform DER -out "$staging/public"
  public="$(openssl base64 -A -in "$staging/public")"
  printf 'tako-enroll-0\n%s' "$console_token" |
    openssl dgst -sha256 -sign "$staging/key" -out "$staging/proof"
  proof="$(openssl base64 -A -in "$staging/proof")"

  # Pass headers via stdin. Never follow a redirect with the credential.
  status="$(printf 'Authorization: Bearer %s\nX-Tako-Key: %s\nX-Tako-Signature: %s\n' "$console_token" "$public" "$proof" |
    curl -q -sS --connect-timeout 8 --max-time 25 --header @- -X POST \
      --output /dev/null --write-out '%{http_code}' "$console_url/api/servers/enroll")" || {
    echo 'error: could not reach Console. Check Servers before generating a new command.' >&2
    exit 1
  }
  unset console_token
  if [ "$status" != 204 ]; then
    echo "error: Console enrollment failed (HTTP $status). Check the server and regenerate the command in Console." >&2
    exit 1
  fi
  # Replace the origin and key together. The first line is a validated
  # HTTPS origin (or a local test origin), followed by an unencrypted PEM.
  { printf '%s\n' "$console_url"; cat "$staging/key"; } > "$staging/identity"
  mv -f "$staging/identity" "$directory/identity"

  cat > "$staging/report" <<'REPORT'
#!/bin/sh
# No remote commands, SSH access, network membership or access to app secrets.
set -eu
# systemd opens the root-only identity before dropping privileges. The key
# lives in a private /run directory for the lifetime of this oneshot only.
umask 077
IFS= read -r origin
key="$RUNTIME_DIRECTORY/key"
cat > "$key"
cpu() {
  awk '/^cpu / { total=0; for(i=2;i<=9;i++) total+=$i; idle=$5+$6 }
       /^cpu[0-9]+ / { cores++ }
       END {printf "%.0f %.0f %d\n", total, idle, cores}' /proc/stat
}
before="$(cpu)"
sleep 1
after="$(cpu)"
sample="$(awk -v first="$before" -v last="$after" '
  /^MemTotal:/ {mem=$2}
  /^MemAvailable:/ {avail=$2}
  END {
    split(first,a); split(last,b); delta=b[1]-a[1]
    if (delta<=0 || !mem || avail=="" || !b[3]) exit 1
    busy=100*(1-(b[2]-a[2])/delta)
    printf "{\"cpuPercent\":%.2f,\"cpuCores\":%d,\"memoryUsedBytes\":%.0f,\"memoryTotalBytes\":%.0f", \
      (busy<0 ? 0 : busy>100 ? 100 : busy), b[3], (mem-avail)*1024, mem*1024
  }' /proc/meminfo)"
disk="$(df -Pk / | awk 'NR==2 && $2>0 {printf ",\"diskUsedBytes\":%.0f,\"diskTotalBytes\":%.0f", $3*1024, $2*1024}')"
body="$sample$disk}"
timestamp="$(date +%s)"
public="$(openssl pkey -in "$key" -pubout -outform DER | openssl base64 -A)"
proof="$(printf 'tako-metrics-0\n%s\n%s' "$timestamp" "$body" |
  openssl dgst -sha256 -sign "$key" | openssl base64 -A)"
[ -n "$public" ] && [ -n "$proof" ] || exit 1
status="$(curl -q -sS --connect-timeout 8 --max-time 20 --output /dev/null --write-out '%{http_code}' \
  --header 'Content-Type: application/json' --header "X-Tako-Key: $public" \
  --header "X-Tako-Time: $timestamp" --header "X-Tako-Signature: $proof" \
  --data-binary "$body" "$origin/api/metrics")"
case "$status" in
  204|429) ;;
  *) echo "Console report rejected (HTTP $status)" >&2; exit 1 ;;
esac
REPORT
  install -m 0755 "$staging/report" /usr/local/libexec/tako/console-report
  cat > /etc/systemd/system/tako-console-report.service <<'UNIT'
[Unit]
Description=Send signed server metrics to Tako Console
After=network-online.target

[Service]
Type=oneshot
DynamicUser=yes
RuntimeDirectory=tako-console-report
RuntimeDirectoryMode=0700
StandardInput=file:/etc/tako-console/identity
ExecStart=/usr/local/libexec/tako/console-report
Environment=LC_ALL=C
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
NoNewPrivileges=true
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
CapabilityBoundingSet=
UNIT
  cat > /etc/systemd/system/tako-console-report.timer <<'UNIT'
[Unit]
Description=Report metrics to Tako Console every minute

[Timer]
OnActiveSec=1s
OnUnitActiveSec=60s
AccuracySec=1s

[Install]
WantedBy=timers.target
UNIT
  chmod 0644 /etc/systemd/system/tako-console-report.service /etc/systemd/system/tako-console-report.timer
  systemctl daemon-reload
  systemctl enable tako-console-report.timer
  systemctl restart tako-console-report.timer
  echo 'OK registered this server with Tako Console. Signed metrics will appear shortly.'
)

if [ -n "${console_requested:-}" ]; then
  if ! is_enabled "$TAKO_RESTART_SERVICE" || [ "$SERVICE_MANAGER" != systemd ]; then
    echo 'error: Console enrollment requires a live systemd host' >&2
    exit 1
  fi
  # Reissuing a command must not upgrade or restart a running server.
  if [ -f /usr/local/libexec/tako/installed-pairing.sha256 ] &&
     sha256sum --check --status /usr/local/libexec/tako/installed-pairing.sha256; then
    connect_console
    exit 0
  fi
fi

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

install_server_dependencies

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

# Verify both signatures with the host's OpenSSL before extracting any code.
verify_release_checksum() (
  manifest="$1" rsa_signature="$2" pq_signature="$3" artifact="$4"
  export LC_ALL=C
  command -v openssl >/dev/null 2>&1 || {
    echo 'error: OpenSSL 3.5+ with ML-DSA-65 support is required to verify release signatures. Install it and put it first on PATH.' >&2
    exit 1
  }
  if ! openssl list -signature-algorithms 2>/dev/null | grep -qi 'ml-dsa-65'; then
    found="$(openssl version 2>/dev/null || echo unknown)"
    echo "error: OpenSSL 3.5+ with ML-DSA-65 support is required to verify release signatures (found: $found). Install OpenSSL 3.5+ and put it first on PATH." >&2
    exit 1
  fi
  [ "$(wc -c < "$manifest")" -le 65536 ] &&
    [ "$(wc -c < "$rsa_signature")" -eq 384 ] &&
    [ "$(wc -c < "$pq_signature")" -eq 3309 ] || {
      echo 'error: invalid release signature or manifest size' >&2
      exit 1
    }
  cat > "$tmp_extract/rsa.pem" <<'RSA_PEM'
-----BEGIN PUBLIC KEY-----
MIIBojANBgkqhkiG9w0BAQEFAAOCAY8AMIIBigKCAYEAuSti08sNCTG7S1oGDSB3
vThbzAfQQzGq+wQjVkjN1VEPFk21eWqYMEAN2jU3FhTZDrsfl5iEMv1NsE6bimjd
LN3UtdvqnxdF08wlCmbu4tO7thJE4CNY1uY4qHjI1aqBSozJ92x8vkel1DZKUxG0
aK1YdrP0bqbuikK8f5wFgMGPO0sfSH5FKH7N0SseEoMZt1bGh7bL8G2EEDo91uEb
w0OcbZGhZ/G3Kbv9dBQAS16eEgH/d0ssruPjdsQbFD+hnywgiqC8lOro1cmr1bBN
d+Q7l60r6e3Y4kmH3OCqRzmIcKnv+6Piot9YHqMxptd6BuiE6x72w9j2loOLnB5j
ytknLq3YykchWrbwLYqVspjN6FcqPZgI6bIEhsaFLRD6tjTqYBmEHcpLk//26p7a
1/r22DyKdHO3/GS0L2sYVKkD/7R9N5QfnRd3erbx7je0pzDDe/x31h4X7vGgjCTy
xm4tDiIHBg92bd3+ag9qnvulBH1uEb2i+grxFYefUkKpAgMBAAE=
-----END PUBLIC KEY-----
RSA_PEM
  cat > "$tmp_extract/ml-dsa-65.pem" <<'MLDSA_PEM'
-----BEGIN PUBLIC KEY-----
MIIHsjALBglghkgBZQMEAxIDggehAKCtnV63V3tew/vywifXv77bgRA1CkVJOC0R
0ioKkkcHa61J8i141YRuJyp4SeINS2qNU7b/9grag8rM3H0+tjQxmT11Ux7p4Hek
HNhIc2fvkBw95oxKcdav+5Q9IO4fPrpTrff3nkdt3DGxV0Tx1DnxSvyLqaGeP1T4
JNWv16NJ49hroSg47iR89EqqylPAKyxS18rTqUbq28v6/yvzXlJqe4H0IOfIPe4S
Yw54Pf6XNSh6WtjHD7Qe1KEL10xNbsnot+aMYFre5smS4Q5ucZFtRQCSxcQSoIXE
k4VQH6lRayCNPqBANssP9ld+pdx4ickHhDHEvo9sJ3RxPseGVql+xupd6ad9FFpQ
TimRNzpopowSzVxCP57iQGAEXAY5NuBpnClO7nGr+kpqqqSpM8kknLOWNvYU2Va4
btKAODCd1aLDtFzmtYCyQqx/xRDnVesQMw7nOCQ30mupeS4p7ePeRpKgzPZAV4vJ
MShaZ3aDIXHFtS/cx+/uVoWuPuiIAbyfsiXdgkops8LkrakM6yy7TvccYmbM5KL+
3gWaZcQOdyVIVqiE6clriIuCRKY+F4AVNLhdLfPeMRY+8NQYVBKGGLSb6g48bpid
wAquzACpKhZeHE85u1PVOJEn3aedKwsMPue/qv9xANh202cY9XeBf2g8I3Ezz4+w
QFk6pWd1iS/b3Fh8J0vkOThlIj2c9QobPHa/RLIlvH3SiDtWFOp+m/ProQ2z/moj
2hSrvcf0KLYq7IpZErp7jKf2e1PD2Kitx8zzdn6k7+bay4HTHs5CDZ8oOvIyQifn
1t3xCTVEsgPH1Fb2qhRjJHkQ4X6o0PwiVzu6dKe6dmodf1mtPmYGmLP1/04wicjd
PlnQW2tQyfDPTj+v+cb2ZgWdvBC89elDsyDhIOYhazZ+5fqtUJRfW/wG26S6kZ0T
PbJJG9kk8VHk+gjEKF6XFb1VAVVXrRVx4MoVMnz2oA2VYIpriKNmpHg/ZgUe4rJJ
m6Y+Jlg6EKu13HA1Pl3snjCwPYHVazMQA06AR73GBfYJlgNnUQaCG7UtPLSHW+GP
a4HZwlwdyBwkEvLh6V5+8hMdkLEIy4vrvic+TwMyirAmTgvz640IKkqL0yOUqLPH
nb7IhM1Vkm7wA52Cw2H8TQYZdBDGaf0KrspJUdiRJXffpqWGttRXLgGGFMS3jZR3
Gl43TR691xjDWmJFHVkt6/tkc9XrFCDfNuMh5ya/8peraq+ahNIT7qlT0t3B6nil
7TEKWtDtasfT4oxA8nM0EotIHlnaWpUV7Ztv4p4KV+tN8heoPf5E5o0VaM/y5PDf
cAignq1DT/eIy8fVC4IwC0B/h4i/xBeFqKYIKrcnnDgnJ9zuNNtpbCXy7SOFOFLH
3ag4t3HCj015FDHukpkqf7lD9Kd/0rFxfdRADASgtdEP1l1r2a7RzoRYvbPi5Jtx
+TGQb9/AUcRWLYmhYFtOuCOfeflDsJ/+usAXsW+7SyFD5QlYrSNsJb/lMaC4Hbje
hjcBzb74yp4ejnQfKbKhvnrAZWeiIkzdvGtUv3ZxmmZ3CmdD1Zu8gfmC2E5XsDYI
iCC8rhFKcSl0uKMl93+AU/Xp2neLh6rQ2Ubbp0fIC+xaNT2wr8LWl9kDt5Jru1y0
1bge+dTHnBMUun8rMtKQzqfUVbPF/xCzMXWcdkxWe7+keUnk1N+d2C2OLcsnhBPf
vMq5Tz2Tjqsnam9HPubkc3ML85uVVbZRFxC6IfCmbikQSaXwt2C8dY+UDwNU2Ftw
uDzXky91kHBuJq0jnkpq3Vm47HVJQ+tm3XzO56QsBSwSpksSZYyp1CI3vD/wa8B8
QgbIJ/vN/LhZvJR0D8lzJXNm61eufcu+J1rOhEhphAF9LGLRqx9ClWI7s2fS6SiH
Mbxd1PB0ykDTKxJNa0Tclt1RxtuY/RW9zdhxJGpBzK8duTJR1zwTZ3NuBWR5vGKG
PYlY2kLHZz/EdDQ6AGfft/4lbvKFlVazRcC59nvLl/W0whny17KX5aNBq9wcCrSY
+mg+/lRXwiV1tkyK+OMzpVYLIVt4QVdOljQ+IutwPY+gpE//Qf+YOy8u07roAsGe
Rqa/cnAyRIOHBZbWb6ekKHz+ldJbjFPQJHv07fA2kUU0MpMkVMt/Rucl4sgRG0HV
+rEZwJplJnVUt28g1TxUV3sm4RXqzYJol0bncAo/GsEd4zssZ0g9v0iJe4PxJcod
n3ZqthvhzVtijYyTS7t17KbQjVcxON8Magh43YthwZgaMhgwMtDfV1Iy+xO7M/+M
nncd834go28KyO96IV9heh2VXfpIUgQd28g0muemWzyk9vEYWsexy4MYEg4o1r3G
tby7hU0AUge3wUuVu62pzdN5KBbd/r6qXim1mL3zzwkELbL7xNUwI/LwQLIUP7lc
XvNmI0oAJ45+i4xLdBFFDpaNQ6mSu0L0ExE8XZnR9k0iXe7CVUNVZ45jGrrRVAGM
kgOkkz1sohijXqWau69eIKDeI7vfeROnrpYmyLABl+xgiL71g61OXTb+2LSbICzG
uVdRqVLjO2k4SlIP+l8H7N+h4XmX6jReBWISLgS8GInLZUYkXX30a5EMgv+DJmkY
CA0zE5yl
-----END PUBLIC KEY-----
MLDSA_PEM
  openssl dgst -sha256 -verify "$tmp_extract/rsa.pem" -signature "$rsa_signature" "$manifest" >/dev/null &&
    openssl pkeyutl -verify -pubin -inkey "$tmp_extract/ml-dsa-65.pem" -rawin -in "$manifest" -sigfile "$pq_signature" >/dev/null || {
      echo 'error: release signature verification failed. Both RSA and ML-DSA-65 are required (OpenSSL 3.5+).' >&2
      exit 1
    }
  ARTIFACT="$artifact" awk '
    {
      digest = substr($0, 1, 64)
      name = substr($0, 67)
      if (digest !~ /^[0-9a-f]+$/ || substr($0, 65, 2) != "  " ||
          name !~ /^[a-zA-Z0-9._-]+$/ || seen[name]++) { invalid=1; exit }
      if ("x" name == "x" ENVIRON["ARTIFACT"]) found=digest
    }
    END { if (invalid || length(found) != 64) exit 1; print found }
  ' "$manifest" || { echo 'error: invalid manifest or missing release artifact' >&2; exit 1; }
)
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
  actual="$(sha256sum "$tmp_payload" | awk '{print $1}')"
  if [ "$actual" != "$expected_sha" ]; then
    echo "error: sha256 mismatch (expected=$expected_sha actual=$actual)" >&2
    exit 1
  fi
else
  echo "error: could not fetch SHA256 ($sha_url); aborting install" >&2
  exit 1
fi
release_id="$actual"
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
for binary in tako-agent tako-proxy tako-image-worker tako-runtime tako-network tako-provision tako-updater roka roka-runtime roka-run; do
  [ -f "$tmp_extract/$binary" ] && [ ! -L "$tmp_extract/$binary" ] && [ -s "$tmp_extract/$binary" ] || {
    echo "error: archive must contain a regular, nonempty $binary binary" >&2
    exit 1
  }
  verify_runtime_libraries "$tmp_extract/$binary"
done
test -s "$tmp_extract/version.json" && test ! -L "$tmp_extract/version.json" || { echo "error: missing release metadata" >&2; exit 1; }

# Create `tako` user.
if ! id -u "$TAKO_USER" >/dev/null 2>&1; then
  groupadd --system "$TAKO_USER" 2>/dev/null || true
  # Rootless containers need subordinate IDs to unpack image ownership.
  system_subids=
  if useradd --help 2>&1 | grep -q -- '--add-subids-for-system'; then
    system_subids=--add-subids-for-system
  fi
  useradd --system ${system_subids:+"$system_subids"} --create-home --home-dir "/home/$TAKO_USER" --shell /bin/bash --gid "$TAKO_USER" "$TAKO_USER" 2>/dev/null || \
    useradd --system ${system_subids:+"$system_subids"} --create-home --home-dir "/home/$TAKO_USER" --shell /bin/sh --gid "$TAKO_USER" "$TAKO_USER"
fi

getent group tako-app >/dev/null 2>&1 || groupadd --system tako-app
usermod -a -G tako-app "$TAKO_USER"
verify_oci_subids
if ! id -u tako-updater >/dev/null 2>&1; then
  useradd --system --user-group --no-create-home --home-dir /var/lib/tako-updater --shell /usr/sbin/nologin tako-updater
fi
[ "$(id -u tako-updater)" != 0 ] && [ "$(id -u tako-updater)" != "$(id -u "$TAKO_USER")" ] || exit 1
install_host_helpers
install_umoci "$arch" "$tmp_extract/umoci" /usr/local/libexec/roka/umoci
install_broker_tools "$arch" "$tmp_extract" /usr/local/libexec/tako

# Only this explicit administrator installation can change the trust roots,
# provisioning, host networking and network enforcement executables.
for binary in tako-provision tako-updater tako-agent; do
  install -o root -g root -m 0755 "$tmp_extract/$binary" "/usr/local/libexec/tako/$binary.new"
  mv -f "/usr/local/libexec/tako/$binary.new" "/usr/local/libexec/tako/$binary"
done

# Drop privileges before touching anything in the updater's state directory.
install -d -o tako-updater -g tako-updater -m 0755 /var/lib/tako-updater
chmod 0711 "$tmp_extract"
for binary in tako-agent tako-proxy tako-image-worker tako-runtime roka roka-runtime roka-run version.json; do
  chmod 0644 "$tmp_extract/$binary"
done
runuser -u tako-updater -- /usr/local/libexec/tako/tako-updater seed "$tmp_extract" "$release_id"
for binary in tako-agent tako-proxy tako-image-worker tako-runtime roka roka-runtime roka-run; do
  ln -sfnT "/var/lib/tako-updater/current/$binary" "/usr/local/bin/$binary"
done
echo "OK installed Tako Server"

mkdir -p "$TAKO_HOME" "$socket_dir"
chown "$TAKO_USER":tako-app "$TAKO_HOME"
chown "$TAKO_USER":"$TAKO_USER" "$socket_dir"
# App identities share traverse permission, but each app subtree has its own group.
chmod 0710 "$TAKO_HOME"
chmod 0700 "$socket_dir"
echo "OK prepared data and socket directories"

install_native_network

validate_ssh_pubkey

# Install authorized_keys for SSH and remote management (optional).
if [ -n "${TAKO_SSH_PUBKEY:-}" ]; then
  printf '%s' "$TAKO_SSH_PUBKEY" | /usr/local/libexec/tako/tako-network --enroll
  echo 'OK enrolled SSH key; existing keys retained'
else
  echo 'No new SSH key supplied; existing SSH and management keys retained'
fi

run_tako_server() {
  runuser -u "$TAKO_USER" -- /usr/local/bin/tako-agent --data-dir "$TAKO_HOME" "$@"
}

configure_server_name() {
  if [ -z "${TAKO_SERVER_NAME:-}" ]; then
    existing="$(run_tako_server --server-name)"
    if [ -n "$existing" ]; then
      echo "OK server name already configured: $existing"
      return
    fi
    if ! is_enabled "$TAKO_RESTART_SERVICE"; then
      return
    fi
    TAKO_SERVER_NAME="$(hostname -s 2>/dev/null || hostname 2>/dev/null || true)"
  fi

  if [ -n "$TAKO_SERVER_NAME" ]; then
    run_tako_server --server-name="$TAKO_SERVER_NAME" >/dev/null
    echo "OK server name set to '$TAKO_SERVER_NAME'"
  fi
}

configure_server_name
configure_public_ports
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
ExecStart=systemctl --user restart roka-runtime.service
ExecStart=/usr/local/bin/roka-runtime runtime-ctl check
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
