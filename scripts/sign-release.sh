#!/bin/sh
# Sign every published release checksum with both independent release keys.
set -eu
export LC_ALL=C

fail() {
  echo "error: $*" >&2
  exit 1
}

[ "$#" -eq 1 ] || fail "usage: $0 <release-directory>"
directory="$1"
[ -d "$directory" ] || fail "release directory not found: $directory"
[ -n "${TAKO_SERVER_RELEASE_SIGNING_KEY_PEM:-}" ] || fail "TAKO_SERVER_RELEASE_SIGNING_KEY_PEM is not set"
[ -n "${TAKO_RELEASE_MLDSA65_SIGNING_KEY_PEM:-}" ] || fail "TAKO_RELEASE_MLDSA65_SIGNING_KEY_PEM is not set"
command -v openssl >/dev/null 2>&1 || fail "OpenSSL 3.5+ is required to sign releases"

root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"; rm -f "$directory"/.signature-rsa.$$ "$directory"/.signature-pq.$$' EXIT
umask 077

printf '%s\n' "$TAKO_SERVER_RELEASE_SIGNING_KEY_PEM" > "$tmp/rsa.key"
printf '%s\n' "$TAKO_RELEASE_MLDSA65_SIGNING_KEY_PEM" > "$tmp/ml-dsa-65.key"

openssl pkey -pubin -in "$root/release/rsa.pem" -outform DER -out "$tmp/expected-rsa.der" 2>/dev/null || fail "invalid embedded RSA release root"
openssl pkey -pubin -in "$root/release/ml-dsa-65.pem" -outform DER -out "$tmp/expected-pq.der" 2>/dev/null || fail "invalid embedded ML-DSA release root"
openssl pkey -in "$tmp/rsa.key" -pubout -outform DER -out "$tmp/actual-rsa.der" 2>/dev/null || fail "invalid RSA signing key"
openssl pkey -in "$tmp/ml-dsa-65.key" -pubout -outform DER -out "$tmp/actual-pq.der" 2>/dev/null || fail "invalid ML-DSA signing key"
cmp -s "$tmp/expected-rsa.der" "$tmp/actual-rsa.der" || fail "RSA signing key does not match the embedded release root"
cmp -s "$tmp/expected-pq.der" "$tmp/actual-pq.der" || fail "ML-DSA signing key does not match the embedded release root"

signed=0
for manifest in "$directory"/*.sha256 "$directory/tako-server-sha256s.txt"; do
  [ -f "$manifest" ] || continue
  signed=$((signed + 1))
  size="$(wc -c < "$manifest" | tr -d '[:space:]')"
  [ "$size" -gt 0 ] && [ "$size" -le 65536 ] || fail "invalid release checksum size: $manifest"

  artifact="$(awk '
    NR == 1 {
      if (length($0) < 67 || substr($0, 1, 64) !~ /^[0-9a-f]{64}$/ ||
          substr($0, 65, 2) != "  " || substr($0, 67) !~ /^[a-zA-Z0-9._-]+$/) exit 1
      print substr($0, 67)
      exit
    }
  ' "$manifest")" || fail "invalid release checksum manifest: $manifest"
  [ -n "$artifact" ] || fail "missing release artifact name in $manifest"

  ARTIFACT="$artifact" awk '
    {
      line = $0
      digest = substr(line, 1, 64)
      name = substr(line, 67)
      key = "\n" name "\n"
      if (length(line) < 67 || digest !~ /^[0-9a-f]{64}$/ || substr(line, 65, 2) != "  " ||
          name !~ /^[a-zA-Z0-9._-]+$/ || index(seen, key)) { invalid=1; exit }
      seen = seen key
      if (name == ENVIRON["ARTIFACT"]) count++
    }
    END { if (invalid || count != 1) exit 1 }
  ' "$manifest" || fail "invalid or duplicate release checksum entry in $manifest"

  openssl dgst -sha256 -sign "$tmp/rsa.key" "$manifest" > "$tmp/rsa.sig"
  openssl pkeyutl -sign -inkey "$tmp/ml-dsa-65.key" -rawin -in "$manifest" -out "$tmp/pq.sig"
  [ "$(wc -c < "$tmp/rsa.sig" | tr -d '[:space:]')" -eq 384 ] || fail "unexpected RSA signature size"
  [ "$(wc -c < "$tmp/pq.sig" | tr -d '[:space:]')" -eq 3309 ] || fail "unexpected ML-DSA signature size"

  # Verify exactly what will be published before writing either sidecar.
  openssl dgst -sha256 -verify "$root/release/rsa.pem" -signature "$tmp/rsa.sig" "$manifest" >/dev/null ||
    fail "RSA signature self-check failed for $manifest"
  openssl pkeyutl -verify -pubin -inkey "$root/release/ml-dsa-65.pem" -rawin -in "$manifest" -sigfile "$tmp/pq.sig" >/dev/null ||
    fail "ML-DSA signature self-check failed for $manifest"

  target_rsa="$manifest.sig"
  target_pq="$manifest.ml-dsa-65.sig"
  [ ! -e "$target_rsa" ] || [ -f "$target_rsa" ] || fail "unsafe signature path: $target_rsa"
  [ ! -e "$target_pq" ] || [ -f "$target_pq" ] || fail "unsafe signature path: $target_pq"
  cp "$tmp/rsa.sig" "$directory/.signature-rsa.$$"
  cp "$tmp/pq.sig" "$directory/.signature-pq.$$"
  mv -f "$directory/.signature-rsa.$$" "$target_rsa"
  mv -f "$directory/.signature-pq.$$" "$target_pq"
done
[ "$signed" -gt 0 ] || fail "no release checksums to sign"
