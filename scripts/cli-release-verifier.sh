# BEGIN GENERATED RELEASE VERIFIER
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
      line = $0
      digest = substr(line, 1, 64)
      name = substr(line, 67)
      key = "\n" name "\n"
      if (length(line) < 67 || digest !~ /^[0-9a-f]{64}$/ || substr(line, 65, 2) != "  " ||
          name !~ /^[a-zA-Z0-9._-]+$/ || index(seen, key)) { invalid=1; exit }
      seen = seen key
      if (name == ENVIRON["ARTIFACT"]) { count++; found=digest }
    }
    END { if (invalid || count != 1 || length(found) != 64) exit 1; print found }
  ' "$manifest" || {
    echo 'error: invalid manifest or missing release artifact' >&2
    exit 1
  }
)
# END GENERATED RELEASE VERIFIER
