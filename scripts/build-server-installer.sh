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

grep -q '^# BEGIN GENERATED RELEASE VERIFIER$' install-tako.sh
grep -q '^# END GENERATED RELEASE VERIFIER$' install-tako.sh
sed -e '/^@TAKO_RSA_PEM@$/ {
  r ../release/rsa.pem
  d
}' -e '/^@TAKO_MLDSA_PEM@$/ {
  r ../release/ml-dsa-65.pem
  d
}' cli-release-verifier.sh > "$tmp/verifier.sh"
awk -v verifier="$tmp/verifier.sh" '
  BEGIN {
    while ((getline line < verifier) > 0) text = text line "\n"
    close(verifier)
  }
  /^# BEGIN GENERATED RELEASE VERIFIER$/ {
    if (replaced) exit 1
    printf "%s", text
    replaced = 1
    skip = 1
    next
  }
  /^# END GENERATED RELEASE VERIFIER$/ {
    skip = 0
    next
  }
  !skip { print }
  END { if (!replaced) exit 1 }
' install-tako.sh > "$tmp/install-tako.sh"

for file in install-tako-server.sh install-tako.sh; do
  if [ "$#" -eq 0 ]; then
    cat "$tmp/$file" > "$file"
  elif ! cmp -s "$file" "$tmp/$file"; then
    echo "$file is stale. Run sh scripts/build-server-installer.sh" >&2
    exit 1
  fi
done
