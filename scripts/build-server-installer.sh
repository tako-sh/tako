#!/bin/sh
# Assemble the standalone server installer and update the embedded CLI verifier.
set -eu
cd "$(dirname "$0")"
export LC_ALL=C
case "$*" in ''|--check) ;; *) echo "Usage: $0 [--check]" >&2; exit 2 ;; esac
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
sed -e '/^@TAKO_RSA_PEM@$/ {
  r ../release/rsa.pem
  d
}' -e '/^@TAKO_MLDSA_PEM@$/ {
  r ../release/ml-dsa-65.pem
  d
}' server-installer/[0-9][0-9]-*.sh > "$tmp/install-tako-server.sh"
awk '
  /^TAKO_RELEASE_VERIFIER_PY$/ { skip=0 }
  !skip {print}
  /<<.TAKO_RELEASE_VERIFIER_PY.$/ {
    while ((getline line < "release-verifier.py") > 0) print line
    skip=1
  }
  END { if (skip) exit 1 }
' install-tako.sh > "$tmp/install-tako.sh"
for file in install-tako-server.sh install-tako.sh; do
  if [ "$#" -eq 0 ]; then
    cat "$tmp/$file" > "$file"
  elif ! cmp -s "$file" "$tmp/$file"; then
    echo "$file is stale. Run sh scripts/build-server-installer.sh" >&2
    exit 1
  fi
done
