#!/bin/sh
# Invoke this from the service account. The bundle never crosses a shell
# argument boundary and no administrator privileges are needed.
set -eu
cd "$(dirname "$0")"
exec /usr/local/bin/tako-runtime runtime-ctl postgres "$@"
