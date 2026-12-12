#!/bin/sh
# Rebuild the identical executable for native and container runs.
set -eu
out=${1:?usage: build-go.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")"
export CGO_ENABLED=0 GOOS=linux
go build -trimpath -buildvcs=false -ldflags='-s -w -buildid=' -o "$out/go-http" go/main.go
chmod 755 "$out/go-http"
python3 scratch.py "$out" go "$(go env GOARCH)"
