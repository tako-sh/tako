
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
