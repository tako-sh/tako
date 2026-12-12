#!/bin/sh
# Native Linux GNU target with the static C runtime available.
set -eu
out=${1:?usage: build-rust.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")"
case "$(uname -m)" in
    x86_64) arch=amd64 ;;
    aarch64) arch=arm64 ;;
    *) echo "Unsupported architecture" >&2; exit 1 ;;
esac
rustc --edition 2024 -O -C target-feature=+crt-static -C strip=symbols -C panic=abort \
    rust/main.rs -o "$out/rust-http"
chmod 755 "$out/rust-http"
python3 scratch.py "$out" rust "$arch"
