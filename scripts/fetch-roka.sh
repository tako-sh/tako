#!/bin/sh
# Extract the pinned upstream source into an empty directory.
set -eu
cd "${1:?missing destination directory}"
roka_revision=981d86a9af943b8dbbe43c7f14bedd82e7378519 # v0.1.1
archive=$(mktemp)
trap 'rm -f "$archive"' EXIT
curl -fsSL --retry 3 -o "$archive" "https://codeload.github.com/tako-sh/roka/tar.gz/$roka_revision"
printf '%s  %s\n' '35969c4ec991214f55425ed026154d83a829cfbdc4940f105c17320364978f12' "$archive" | sha256sum -c -
tar -xzf "$archive" --strip-components=1
