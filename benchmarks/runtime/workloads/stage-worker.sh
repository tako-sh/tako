#!/bin/sh
# Use this checkout's SDK in an independent build context.
set -eu
out=${1:?usage: stage-worker.sh NEW_OUTPUT_DIRECTORY}
mkdir "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")"
cp -R worker/. "$out/"
(cd ../../../sdk/javascript && test -f dist/index.mjs &&
    tar czf "$out/tako-sdk.tgz" --transform='s,^,package/,' package.json dist/)
cd "$out"
bun install --ignore-scripts --lockfile-only
