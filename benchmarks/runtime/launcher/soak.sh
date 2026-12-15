#!/usr/bin/env bash
# Run from the repository root on a disposable Linux host as the test user.
set -euo pipefail
cycles=${1:-10000}
[[ "$cycles" =~ ^[1-9][0-9]*$ ]] && [[ $(id -u) != 0 ]] || exit 2
bench=$PWD/benchmarks/runtime/launcher
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
mkdir -m 700 "$scratch/home" "$scratch/run"
cargo build --release --locked --manifest-path tako-run/Cargo.toml
rustc --edition 2024 -O -C target-feature=+crt-static -C panic=abort "$bench/probe.rs" -o "$scratch/probe"
test_bin=$(cargo test --locked -p tako-oci --lib --no-run --message-format=json |
  jq -ers '[.[] | select(.target.name == "tako_oci" and .executable) | .executable] | if length == 1 then .[0] else error("missing test binary") end')
runtime=$(cargo metadata --manifest-path tako-run/Cargo.toml --format-version=1 --no-deps | jq -er .target_directory)/release
sha256sum "$runtime/tako-run" "$scratch/probe" "$test_bin"
systemd-run --user --scope --collect --quiet -p Delegate=yes \
  --unit="tako-launch-test-$$-$RANDOM.scope" -- "$bench/run.sh" \
  env HOME="$scratch/home" XDG_RUNTIME_DIR="$scratch/run" \
  TAKO_OCI_RUNTIME=tako-run TAKO_RUNTIME_BINARY="$runtime/tako-server" \
  TAKO_TEST_PROBE="$scratch/probe" TAKO_TEST_CYCLES="$cycles" \
  "$test_bin" --ignored --exact images::tests::tako_run_lifecycle --nocapture
