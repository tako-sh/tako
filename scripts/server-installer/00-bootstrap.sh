#!/bin/sh
set -eu

# Tako installer (POSIX sh)
#
# Usage:
#   curl -fsSL https://tako.sh/install-server.sh | sudo sh
#   curl -fsSL https://tako.sh/install | sudo sh -s -- --token 'tako_enroll_...'
#
# What it does:
# - downloads and installs `tako-server`
# - installs the rootless OCI runtime and network services
# - creates OS user `tako`
# - installs systemd units for `tako-server`
# - installs maintenance helpers and sudoers for the tako service user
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
TAKO_SERVER_INSTALL_REFRESH_HELPER="/usr/local/bin/tako-server-install-refresh"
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

# Refuse to migrate a legacy installation, even if the environment says native.
legacy_provider=/usr/local/libexec/tako/vpn-provider
if [ -e "$legacy_provider" ] && { [ ! -f "$legacy_provider" ] || [ "$(cat "$legacy_provider")" != native ]; }; then
  echo "error: only native Tako networking is supported. Found a legacy setting in $legacy_provider." >&2
  echo 'Re-enroll with tako network server add --network <network>. See https://tako.sh/docs/servers/#re-enroll-after-using-an-external-vpn' >&2
  exit 1
fi
# Older refresh helpers export TAKO_VPN=native.
if [ "${TAKO_VPN:-native}" != native ] || [ "${TAKO_VPN_PROVIDER:-native}" != native ]; then
  echo 'error: only native Tako networking is supported. Unset TAKO_VPN and TAKO_VPN_PROVIDER and re-enroll with tako network server add --network <network>.' >&2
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
