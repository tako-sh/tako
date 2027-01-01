#!/bin/sh
# Only installed helpers and the updater account may modify their own files.
set -eu
test -f /.dockerenv
test "$(stat -c %U /var/lib/tako-updater)" = tako-updater
test "$(stat -c %U /usr/local/libexec/tako/tako-updater)" = root
test ! -e /etc/sudoers.d/tako
exec setpriv --reuid=tako --regid=tako --init-groups --reset-env \
  --bounding-set=-all --inh-caps=-all --ambient-caps=-all --no-new-privs sh -eu -c '
  test "$(id -un)" = tako
  for binary in tako-agent tako-proxy tako-image-worker tako-runtime roka roka-runtime roka-run; do
    test -x "/usr/local/bin/$binary"
    test ! -w "/usr/local/bin/$binary"
  done
  test ! -w /var/lib/tako-updater
  test ! -w /usr/local/libexec/tako
  test ! -w /etc/tako
  ! command -v docker
  ! command -v podman
  /usr/local/libexec/roka/umoci --version'
