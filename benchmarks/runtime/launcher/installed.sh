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
python3 -B "$bench/../workloads/scratch.py" "$out" proc "$(go env GOARCH)"
cargo test --locked -p tako-oci --test installed --no-run
cargo test --locked --release -p tako-server --bin tako-server --no-run
( set -C; : > "$out/proxy.jsonl" )
config="$XDG_RUNTIME_DIR/systemd/user/tako-runtime.service.d"
mkdir -p "$config"
override="$config/zz-tako-run-test.conf"
( set -C; : > "$override" )
restore() {
  unlink "$override"
  systemctl --user daemon-reload
  systemctl --user restart tako-runtime.service
}
trap restore EXIT
data="$out/service.jsonl"
printf '{"manifest":"%s","config":"%s","workload":"installed-sdk","samples":%d,"warmups":%d,"engines":["crun","tako-run"]}\n' \
  "$(jq -er '.manifests[0].digest' "$out/sdk-oci/index.json")" "$(cat "$out/sdk-config-id")" "$((2 * rounds * TAKO_MEASURE_COUNT))" "$((8 * rounds))" > "$data"
# ABBA blocks balance order, with a fresh supervisor for every block.
# Import and restart the supervisor outside the measured interval.
for ((round = 0; round < rounds; round++)); do
  base=$((2 * round * TAKO_MEASURE_COUNT))
  for block in crun:0 tako-run:0 "tako-run:$TAKO_MEASURE_COUNT" "crun:$TAKO_MEASURE_COUNT"; do
    export TAKO_MEASURE_ENGINE=${block%:*}
    export TAKO_MEASURE_OFFSET=$((base + ${block#*:}))
    printf '[Service]\nEnvironment=TAKO_OCI_RUNTIME=%s\n' "$TAKO_MEASURE_ENGINE" > "$override"
    systemctl --user daemon-reload
    systemctl --user restart tako-runtime.service
    cargo test -p tako-oci --locked --test installed -- --ignored --exact installed_sdk
    cargo test -p tako-server --locked --release --bin tako-server -- --ignored --exact \
      proxy::server::runtime_benchmark::installed_proxy
  done
done
cargo test -p tako-oci --locked --test installed -- --ignored --exact installed_recovery --nocapture
restore
trap - EXIT
echo '{"service_teardown":true}' >> "$data"
python3 -B benchmarks/runtime/report.py "$data"
python3 -B benchmarks/runtime/report.py --proxy "$out/proxy.jsonl"
