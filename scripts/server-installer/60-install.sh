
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
@TAKO_RSA_PEM@
RSA_PEM
  cat > "$tmp_extract/ml-dsa-65.pem" <<'MLDSA_PEM'
@TAKO_MLDSA_PEM@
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
for binary in tako-server tako-runtime tako-network tako-run; do
  [ -f "$tmp_extract/$binary" ] && [ ! -L "$tmp_extract/$binary" ] && [ -s "$tmp_extract/$binary" ] || {
    echo "error: archive must contain a regular, nonempty $binary binary" >&2
    exit 1
  }
  verify_runtime_libraries "$tmp_extract/$binary"
done
tmp_bin="$tmp_extract/tako-server"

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
if ! id -u tako-images >/dev/null 2>&1; then
  useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin tako-images
fi

# An older refresh wrapper calls the installed service on any error.
# Publish rollback support before replacing even the first companion.
install_upgrade_helpers

# The previous refresh helper already saved the server executable. Save the
# matching root-owned companions before changing any of them, including when
# upgrading from a release that did not know about this archive.
if [ "$SERVICE_MANAGER" = systemd ] && [ -f /usr/local/bin/tako-server.prev ]; then
  (
    umask 077
    cd /
    set --
    for path in usr/local/bin/tako-run usr/local/libexec/tako/tako-network \
        usr/local/libexec/tako/nats \
        usr/local/libexec/tako/umoci \
        usr/local/libexec/tako/enter-runtime \
        usr/local/libexec/tako/check-runtime \
        usr/local/libexec/tako/complete-pairing \
        usr/local/libexec/tako/installed-pairing.sha256 \
        usr/local/libexec/tako/userns/unshare \
        usr/local/libexec/tako/userns/nsenter \
        usr/local/libexec/tako/userns/bwrap \
        etc/systemd/user/tako-runtime.service \
        etc/systemd/user/tako-runtime-anchor.service \
        etc/systemd/user/tako-runtime-network.service \
        etc/systemd/system/tako-server.service \
        etc/systemd/system/tako-server-standby.service \
        etc/systemd/system/tako-runtime-ready.service \
        etc/systemd/system/tako-network-agent.service \
        etc/systemd/system/tako-network.service \
        etc/systemd/system/tako-network@.service \
        etc/systemd/system/tako-pairing.service \
        etc/systemd/system/tako-pairing-complete.service etc/systemd/system/tako-pairing-complete.path \
        etc/systemd/system/tako-network.socket etc/systemd/system/tako-network.target; do
      if [ -f "$path" ]; then set -- "$@" "$path"; fi
    done
    backup=usr/local/libexec/tako/upgrade.prev.tar
    tar -cf "$backup.new" "$@"
    # try-restart alone cannot recover a unit left inactive by a failed restart.
    : > "$backup.active"
    for unit in tako-network tako-network-agent tako-server-standby; do
      if systemctl is-active --quiet "$unit.service"; then printf '%s\n' "$unit" >> "$backup.active"; fi
    done
    mv -f "$backup.new" "$backup"
  )
fi

install_umoci "$arch" "$tmp_extract/umoci" /usr/local/libexec/tako/umoci
install_broker_tools "$arch" "$tmp_extract" /usr/local/libexec/tako

install -m 0755 "$tmp_extract/tako-runtime" /usr/local/bin/tako-runtime.new
mv -f /usr/local/bin/tako-runtime.new /usr/local/bin/tako-runtime
# Publish a complete helper before the supervisor can select it.
if ! need_cmd cmp || ! cmp -s "$tmp_extract/tako-run" /usr/local/bin/tako-run; then
  install -m 0755 "$tmp_extract/tako-run" /usr/local/bin/tako-run.new
  mv -f /usr/local/bin/tako-run.new /usr/local/bin/tako-run
fi
if ! need_cmd cmp || ! cmp -s "$tmp_bin" /usr/local/bin/tako-server; then
  install -m 0755 "$tmp_bin" /usr/local/bin/tako-server.new
  mv -f /usr/local/bin/tako-server.new /usr/local/bin/tako-server
fi
echo "OK installed tako-server binary"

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
