#!/usr/bin/env bash
# Run only on a disposable Actions VM. This restarts the user's runtime
# service and deliberately checks live process adoption between measurements.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "$(id -u)" != 0
out="$RUNNER_TEMP/installed-sdk"
mkdir -m 700 "$out"
export TAKO_MEASURE_DIR=$out
export TAKO_MEASURE_COUNT=100
rounds=5
bench=benchmarks/runtime/launcher
"$bench/build-sdk.sh" "$out"
rustc --edition 2024 -O -C target-feature=+crt-static -C panic=abort "$bench/probe.rs" -o "$out/proc-http"
bun "$bench/../workloads/scratch.ts" "$out" proc "$(go env GOARCH)"
cargo test --locked -p tako-oci --test installed --no-run
cargo test --locked --release -p tako-server --bin tako-server --no-run
( set -C; : > "$out/proxy.jsonl" )
data="$out/service.jsonl"
printf '{"manifest":"%s","config":"%s","workload":"installed-sdk","samples":%d,"warmups":%d,"engines":["tako-run"]}\n' \
  "$(jq -er '.manifests[0].digest' "$out/sdk-oci/index.json")" "$(cat "$out/sdk-config-id")" "$((2 * rounds * TAKO_MEASURE_COUNT))" "$((4 * 2 * rounds))" > "$data"
# Two tako-run blocks per round with a fresh supervisor cover the full sample range.
export TAKO_MEASURE_ENGINE=tako-run
for ((round = 0; round < rounds; round++)); do
  base=$((2 * round * TAKO_MEASURE_COUNT))
  for offset in 0 "$TAKO_MEASURE_COUNT"; do
    export TAKO_MEASURE_OFFSET=$((base + offset))
    systemctl --user restart tako-runtime.service
    cargo test -p tako-oci --locked --test installed -- --ignored --exact installed_sdk
    cargo test -p tako-server --locked --release --bin tako-server -- --ignored --exact \
      proxy::server::runtime_benchmark::installed_proxy
  done
done
cargo test -p tako-oci --locked --test installed -- --ignored --exact installed_recovery --nocapture
echo '{"service_teardown":true}' >> "$data"
bun benchmarks/runtime/report.ts "$data"
bun benchmarks/runtime/report.ts --proxy "$out/proxy.jsonl"
