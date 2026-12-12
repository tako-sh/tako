#!/bin/sh
set -eu
out=${1:?usage: build-job.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")"
export CGO_ENABLED=0 GOOS=linux
go build -trimpath -buildvcs=false -ldflags='-s -w -buildid=' -o "$out/release-job" job/main.go
chmod 755 "$out/release-job"
python3 scratch.py "$out" job "$(go env GOARCH)"
