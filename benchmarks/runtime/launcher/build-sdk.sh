#!/bin/sh
set -eu
out=${1:?usage: build-sdk.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")"
export CGO_ENABLED=0 GOOS=linux
go -C ../../../e2e/fixtures/go/basic build -mod=readonly -trimpath -buildvcs=false \
    -ldflags='-s -w -buildid=' -o "$out/sdk-http" .
chmod 755 "$out/sdk-http"
python3 ../workloads/scratch.py "$out" sdk "$(go env GOARCH)"
