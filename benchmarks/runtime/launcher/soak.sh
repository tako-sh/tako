#!/usr/bin/env bash
# Run from the repository root on a disposable Linux host as the test user.
set -euo pipefail
bench=$PWD/benchmarks/runtime/launcher
runtime=${1:?missing Roka binary directory}
cycles=${2:-10000}
[[ "$cycles" =~ ^[1-9][0-9]*$ ]] && [[ $(id -u) != 0 ]] || exit 2
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
mkdir -m 700 "$scratch/home" "$scratch/run" "$scratch/src"
sh scripts/fetch-roka.sh "$scratch/src"
rustc --edition 2024 -O -C target-feature=+crt-static -C panic=abort \
  "$scratch/src/crates/roka-oci/tests/fixtures/probe.rs" -o "$scratch/probe"
test_bin=$(cargo test --manifest-path "$scratch/src/Cargo.toml" --target-dir "${CARGO_TARGET_DIR:-$PWD/target}" \
  --locked -p roka-oci --lib --no-run --message-format=json |
  jq -ers '[.[] | select(.target.name == "roka_oci" and .executable) | .executable] | if length == 1 then .[0] else error("missing test binary") end')
sha256sum "$runtime/roka-run" "$scratch/probe" "$test_bin"
systemd-run --user --scope --collect --quiet -p Delegate=yes \
  --unit="tako-launch-test-$$-$RANDOM.scope" -- "$bench/run.sh" \
  env HOME="$scratch/home" XDG_RUNTIME_DIR="$scratch/run" \
  ROKA_RUNTIME_BINARY="$runtime/roka-runtime" \
  ROKA_TEST_PROBE="$scratch/probe" ROKA_TEST_CYCLES="$cycles" \
  "$test_bin" --ignored --exact images::tests::roka_run_lifecycle --nocapture
