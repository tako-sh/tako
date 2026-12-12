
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
