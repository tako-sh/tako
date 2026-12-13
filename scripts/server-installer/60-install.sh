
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

# Verify both signatures with the host's OpenSSL before extracting any code.
verify_release_checksum() (
  manifest="$1" rsa_signature="$2" pq_signature="$3" artifact="$4"
  export LC_ALL=C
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
    if ! need_cmd openssl; then install_pkgs openssl; fi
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
for binary in tako-server tako-network-helper; do
  [ -f "$tmp_extract/$binary" ] && [ ! -L "$tmp_extract/$binary" ] && [ -s "$tmp_extract/$binary" ] || {
    echo "error: archive must contain a regular, nonempty $binary binary" >&2
    exit 1
  }
done
tmp_bin="$tmp_extract/tako-server"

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
  printf '%s' "$TAKO_SSH_PUBKEY" | /usr/local/libexec/tako/tako-network-helper --enroll
  echo 'OK enrolled SSH and management key; existing keys retained'
else
  echo 'No new SSH key supplied; existing SSH and management keys retained'
fi
