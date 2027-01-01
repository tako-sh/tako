#!/usr/bin/env bash
set -euo pipefail

WORKSPACE=${WORKSPACE:-/workspace}
FIXTURE_REL=${1:-${E2E_FIXTURE:-e2e/fixtures/javascript/tanstack-start}}
FIXTURE_DIR="$WORKSPACE/$FIXTURE_REL"
export BUN_CONFIG_MAX_HTTP_REQUESTS="${BUN_CONFIG_MAX_HTTP_REQUESTS:-1}"

bun_install() {
  for attempt in 1 2 3; do
    if bun install --prefer-offline --network-concurrency "$BUN_CONFIG_MAX_HTTP_REQUESTS"; then
      return 0
    fi
    if (( attempt == 3 )); then return 1; fi
    echo "Retrying fixture dependency download ($attempt/3)" >&2
    sleep "$((attempt * 2))"
  done
}

if [[ ! -d "$FIXTURE_DIR" ]]; then
  echo "Fixture directory not found: $FIXTURE_DIR" >&2
  exit 1
fi

# Pre-built binaries (mounted from host or CI artifacts)
BIN_DIR="${E2E_BIN_DIR:-/opt/e2e/bin}"
TAKO_BIN="$BIN_DIR/glibc/tako"
TAKO_SERVER_GLIBC="$BIN_DIR/glibc/tako-agent"

if [[ ! -x "$TAKO_BIN" ]]; then
  echo "tako CLI not found at $TAKO_BIN" >&2
  exit 1
fi
if [[ ! -x "$TAKO_SERVER_GLIBC" ]]; then
  echo "tako-server (glibc) not found at $TAKO_SERVER_GLIBC" >&2
  exit 1
fi

TMP_ROOT=$(mktemp -d)
cleanup() {
  local exit_code=$?
  if [[ -n "${HANDOVER_PROBE_PID:-}" ]]; then
    kill "$HANDOVER_PROBE_PID" >/dev/null 2>&1 || true
    wait "$HANDOVER_PROBE_PID" >/dev/null 2>&1 || true
  fi
  if [[ -n "${COMPOSE_PROBE_PID:-}" ]]; then
    kill "$COMPOSE_PROBE_PID" >/dev/null 2>&1 || true
    wait "$COMPOSE_PROBE_PID" >/dev/null 2>&1 || true
  fi
  if (( exit_code != 0 )); then
    for log in "$TMP_ROOT"/*.log; do
      [[ -f "$log" ]] || continue
      echo "--- $(basename "$log") ---" >&2
      tail -n 80 "$log" >&2
    done
    if [[ -n "${server:-}" ]]; then
      ssh_exec "$server" 'tail -n 100 /tmp/tako-server.log' >&2 || true
    fi
  fi
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

source "$WORKSPACE/e2e/docker/runner/lifecycle.sh"

HOME_DIR="$TMP_ROOT/home"
TAKO_HOME="$TMP_ROOT/tako-home"
JS_WORKSPACE_DIR="$TMP_ROOT/js-workspace"
PROJECT_DIR="$JS_WORKSPACE_DIR/$FIXTURE_REL"
mkdir -p "$HOME_DIR" "$TAKO_HOME" "$JS_WORKSPACE_DIR"
# Harness diagnostics and host recovery have a fixture key outside the
# workstation home. Pairing runs without SSH files, known hosts, or an agent.
SSH_KEY=/opt/e2e/keys/id_ed25519
SSH_OPTS=(
  -o StrictHostKeyChecking=no
  -o UserKnownHostsFile=/dev/null
  -o BatchMode=yes
  -i "$SSH_KEY"
)

ssh_exec() {
  local host=$1
  shift
  HOME="$HOME_DIR" ssh "${SSH_OPTS[@]}" "tako@$host" "$@"
}

ssh_admin() {
  local host=$1
  shift
  HOME="$HOME_DIR" ssh "${SSH_OPTS[@]}" "e2e-admin@$host" "$@"
}

block_native_fixture_egress() {
  ssh_admin "$1" 'sudo sh -s' <<'SH'
set -eu
interface=$(ip -o -4 route show default | awk 'NR == 1 { for (i = 1; i < NF; i++) if ($i == "dev") print $(i + 1) }')
subnet=$(ip -o -4 route show dev "$interface" proto kernel scope link | awk 'NR == 1 {print $1}')
test -n "$subnet"
# Keep the disposable Docker bridge and the Tako WireGuard interface reachable.
iptables -I OUTPUT -o "$interface" ! -d "$subnet" -j REJECT
if ip -6 route show default dev "$interface" | grep -q .; then
  ip6tables -I OUTPUT -o "$interface" -j REJECT
fi
SH
}

scp_to() {
  local source=$1
  local host=$2
  local destination=$3
  HOME="$HOME_DIR" scp "${SSH_OPTS[@]}" "$source" "tako@$host:$destination"
}

ssh_wait() {
  local host=$1
  # Server startup runs the real installer, including distro dependency setup.
  for _ in $(seq 1 300); do
    if ssh_exec "$host" "echo ok" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "SSH not ready: $host" >&2
  return 1
}

wait_tako_socket() {
  local host=$1
  for _ in $(seq 1 120); do
    if ssh_exec "$host" \
      "printf '%s\n' '{\"command\":\"server_info\"}' | /usr/local/bin/tako-agent --socket-request" \
      >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.25
  done
  echo "tako-server socket not ready: $host" >&2
  ssh_exec "$host" "tail -n 120 /tmp/tako-server.log || true" >&2 || true
  return 1
}

wait_tako_management_http() {
  local host=$1
  local status_file="$TMP_ROOT/management-readiness.json"
  local error_file="$TMP_ROOT/management-readiness.log"
  local deadline=$((SECONDS + 60))
  while (( SECONDS < deadline )); do
    # Native management requires the enrolled SNI and certificate pin. The
    # container hostname addresses the public app listener, which has no app
    # certificate yet. Probe real authenticated management through the CLI.
    if timeout 10 env HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" \
        "$TAKO_BIN" --ci --json status >"$status_file" 2>"$error_file" &&
      jq -e --arg host "$host" \
        'any(.servers[]?; (.name == $host or (.name | endswith("/" + $host))) and .service_status == "active" and .error == null)' \
        "$status_file" >/dev/null; then
      return 0
    fi
    sleep 0.25
  done
  echo "Authenticated native management not ready: $host" >&2
  cat "$status_file" "$error_file" >&2
  return 1
}

resolve_current_release_link() {
  local host=$1
  for _ in $(seq 1 20); do
    local result
    result=$(ssh_exec "$host" '
for link in /opt/tako/apps/*/*/current; do
  [ -L "$link" ] || continue
  readlink -f "$link"
  exit 0
done
exit 1
' 2>/dev/null) && [ -n "$result" ] && echo "$result" && return 0
    sleep 0.5
  done
  return 1
}

detect_route_host() {
  bun - "$1" "${2:-production}" <<'JS'
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
const path = process.argv[2], env = process.argv[3];
const config = Bun.TOML.parse(readFileSync(path, "utf8"));
const settings = config.compose
  ? Object.values(Bun.YAML.parse(readFileSync(resolve(dirname(path), config.compose.file), "utf8")).services).map(service => service["x-tako"]?.envs?.[env])
  : [config.envs?.[env]];
const route = settings.flatMap(value => value?.route ? [value.route] : value?.routes ?? [])[0];
if (route) console.log(route.split("/")[0]);
JS
}

detect_app_name() {
  local toml_path=$1
  awk '
    $1 == "name" {
      line = $0
      sub(/^[^=]*=[[:space:]]*"/, "", line)
      sub(/".*$/, "", line)
      print line
      exit
    }
  ' "$toml_path"
}

bind_fixture_target() {
  local config=$1
  shift
  # Change only the disposable fixture copy. The checked-in app config still
  # owns placement; enrolled membership supplies the selected server.
  bun -e '
    const fs = require("node:fs");
    const file = process.argv[1];
    let source = fs.readFileSync(file, "utf8");
    source = source.replace(/^(network|servers)\s*=.*$/gm, "");
    source = source.replace(/^\[envs\.production\]$/m, `[envs.production]\nnetwork = "${process.argv[2]}"\nservers = ${JSON.stringify(process.argv.slice(3))}`);
    fs.writeFileSync(file, source);
  ' "$config" "$NETWORK_ID" "$@"
}

require_file_contains() {
  local file=$1
  local needle=$2
  local description=$3

  if ! grep -Fq "$needle" "$file"; then
    echo "$description did not include expected text: $needle" >&2
    cat "$file" >&2 || true
    exit 1
  fi
}

fetch_route_path() {
  local server_host=$1
  local route_host=$2
  local route_path=$3
  local headers_file=$4
  local body_file=$5

  curl -sS \
    --http1.1 \
    --connect-timeout 3 \
    --max-time 10 \
    -H "Host: ${route_host}" \
    -H "X-Forwarded-Proto: https" \
    -H "Forwarded: proto=https" \
    -H "Connection: close" \
    -D "$headers_file" \
    -o "$body_file" \
    -w "%{http_code}" \
    "http://${server_host}:8080${route_path}"
}

run_object_storage_checks() {
  local server_host=$1 route_host=$2 status upload download
  local body_file="$TMP_ROOT/storage-urls.json"
  status=$(fetch_route_path "$server_host" "$route_host" /storage/urls "$TMP_ROOT/storage-headers" "$body_file")
  if [[ "$status" != 200 ]]; then echo "Storage URL creation failed ($status)" >&2; exit 1; fi
  upload=$(jq -er '.upload' "$body_file")
  download=$(jq -er '.download' "$body_file")
  curl -fsS --max-time 10 -X PUT --data-binary 'object-storage-roundtrip' "$upload"
  [[ "$(curl -fsS --max-time 10 "$download")" == object-storage-roundtrip ]]
  status=$(curl -sS --max-time 10 -o /dev/null -w '%{http_code}' "${download%%\?*}")
  [[ "$status" == 403 ]]
}

require_http_ok() {
  local server_host=$1
  local route_host=$2
  local route_path=$3
  local description=$4
  local require_non_empty=${5:-1}
  local headers_file="$TMP_ROOT/http_headers.tmp"
  local body_file="$TMP_ROOT/http_body.tmp"
  local status

  status=$(fetch_route_path "$server_host" "$route_host" "$route_path" "$headers_file" "$body_file" || true)

  if [[ ! "$status" =~ ^[0-9]+$ ]] || (( status < 200 || status >= 400 )); then
    echo "$description check failed for path '$route_path' (status=$status)" >&2
    [[ -f "$headers_file" ]] && cat "$headers_file" >&2 || true
    [[ -f "$body_file" ]] && cat "$body_file" >&2 || true
    exit 1
  fi

  if (( require_non_empty )) && [[ ! -s "$body_file" ]]; then
    echo "$description check failed for path '$route_path': empty response body" >&2
    exit 1
  fi
}

post_route_json() {
  local server_host=$1
  local route_host=$2
  local route_path=$3
  local json_body=$4
  local description=$5
  local headers_file="$TMP_ROOT/post_headers.tmp"
  local body_file="$TMP_ROOT/post_body.tmp"
  local status

  status=$(curl -sS \
    --http1.1 \
    --connect-timeout 3 \
    --max-time 10 \
    -H "Host: ${route_host}" \
    -H "X-Forwarded-Proto: https" \
    -H "Forwarded: proto=https" \
    -H "Connection: close" \
    -H "Content-Type: application/json" \
    -D "$headers_file" \
    -o "$body_file" \
    -w "%{http_code}" \
    -d "$json_body" \
    "http://${server_host}:8080${route_path}" || true)

  if [[ ! "$status" =~ ^[0-9]+$ ]] || (( status < 200 || status >= 300 )); then
    echo "$description failed for path '$route_path' (status=$status)" >&2
    [[ -f "$headers_file" ]] && cat "$headers_file" >&2 || true
    [[ -f "$body_file" ]] && cat "$body_file" >&2 || true
    exit 1
  fi

  if ! jq -e '.ok == true' "$body_file" >/dev/null 2>&1; then
    echo "$description did not return { ok: true }" >&2
    cat "$body_file" >&2 || true
    exit 1
  fi
}

seed_fixture_secrets() {
  # Check the fixtures we actually seed. The local encrypted file is not
  # an inventory of the secrets available to a deployed service.
  CHECK_FIXTURE_SECRETS=false
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/bun" ]]; then
    CHECK_FIXTURE_SECRETS=true
    printf '%s' 'available-at-import' | HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" secret set FIXTURE_BINDING --env production
  fi
  if [[ "$FIXTURE_REL" == "e2e/fixtures/compose/sdk" ]]; then
    CHECK_FIXTURE_SECRETS=true
    local -a secret=(env HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" secret)
    printf '%s' 'compose-sdk-secret' | "${secret[@]}" set SDK_FIXTURE_SECRET --env production --service web
    "${secret[@]}" bind SDK_FIXTURE_SECRET --env production --service worker
  fi
  if [[ "$FIXTURE_REL" == examples/go/* ]]; then
    CHECK_FIXTURE_SECRETS=true
    for name in API_KEY DATABASE_URL EXAMPLE_SECRET; do
      printf '%s' 'tako-example-secret' | HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" secret set "$name" --env production
    done
  fi
}

run_secret_checks() {
  local server_host=$1
  local route_host=$2
  local headers_file="$TMP_ROOT/secret_headers.tmp"
  local body_file="$TMP_ROOT/secret_body.tmp"
  local status
  local path

  if [[ "$CHECK_FIXTURE_SECRETS" != true ]]; then
    return 0
  fi

  echo "Running secret checks for route: $route_host on $server_host"

  for path in /api/secret /secret /; do
    status=$(
      fetch_route_path \
        "$server_host" "$route_host" "$path" "$headers_file" "$body_file" || true
    )
    if [[ "$status" =~ ^[0-9]+$ ]] && (( status >= 200 && status < 400 )); then
      if grep -Eq '"has_secret"[[:space:]]*:[[:space:]]*true|Secret check:[[:space:]]*present' "$body_file"; then
        return 0
      fi
    fi
  done

  echo "Secret check did not find an injected secret response." >&2
  [[ -f "$headers_file" ]] && cat "$headers_file" >&2 || true
  [[ -f "$body_file" ]] && cat "$body_file" >&2 || true
  exit 1
}

check_http_ok_optional() {
  local server_host=$1
  local route_host=$2
  local route_path=$3
  local description=$4
  local headers_file="$TMP_ROOT/http_headers_optional.tmp"
  local body_file="$TMP_ROOT/http_body_optional.tmp"
  local status

  status=$(fetch_route_path "$server_host" "$route_host" "$route_path" "$headers_file" "$body_file" || true)

  if [[ ! "$status" =~ ^[0-9]+$ ]] || (( status < 200 || status >= 400 )); then
    echo "$description check skipped for path '$route_path' (status=$status)" >&2
    [[ -f "$headers_file" ]] && cat "$headers_file" >&2 || true
    [[ -f "$body_file" ]] && cat "$body_file" >&2 || true
  fi
}

wait_for_file_text() {
  local file=$1
  local needle=$2
  local description=$3

  for _ in $(seq 1 80); do
    if [[ -f "$file" ]] && grep -Fq "$needle" "$file"; then
      return 0
    fi
    sleep 0.25
  done

  echo "Timed out waiting for $description: $needle" >&2
  [[ -f "$file" ]] && cat "$file" >&2 || true
  return 1
}

run_channels_workflows_checks() {
  local server_host=$1
  local route_host=$2
  local caller_host=${3:-$route_host}
  local events_file="$TMP_ROOT/channels-events-${server_host}.txt"
  local ready_file="$TMP_ROOT/channels-ready-${server_host}.txt"
  local stderr_file="$TMP_ROOT/channels-client-${server_host}.err"
  local direct_message="direct-${server_host}-$(date +%s%N)"
  local workflow_message="workflow-${server_host}-$(date +%s%N)"
  local sse_pid

  echo "Running channel/workflow SSE checks for route: $route_host on $server_host"

  rm -f "$events_file" "$ready_file" "$stderr_file"
  # Exercise the packed SDK's SSE reader through the deployed proxy.
  (
    cd "$PROJECT_DIR"
    exec bun - "$server_host" "$route_host" "$events_file" "$ready_file" <<'JS'
import { appendFileSync, writeFileSync } from "node:fs";
import { Channel } from "tako.sh/client";

const [server, route, events, ready] = process.argv.slice(2);
const subscription = new Channel("demo").subscribe({
  baseUrl: `http://${server}:8080`,
  from: "start",
  authorization: "e2e",
  headers: { Host: route, "X-Forwarded-Proto": "https", Forwarded: "proto=https" },
  onRecovery(reason) { console.error(`Channel recovery: ${reason}`); },
  onError(error) { console.error(error); process.exit(1); },
});
subscription.raw.addEventListener("open", () => writeFileSync(ready, "ready\n"));
subscription.raw.addEventListener("message", (event) => appendFileSync(events, `${event.data}\n`));
setTimeout(() => { subscription.close(); process.exit(1); }, 30_000);
JS
  ) 2>"$stderr_file" &
  sse_pid=$!

  cleanup_sse() {
    kill "$sse_pid" >/dev/null 2>&1 || true
    wait "$sse_pid" >/dev/null 2>&1 || true
  }

  for _ in $(seq 1 40); do
    if [[ -f "$ready_file" ]]; then
      break
    fi
    if ! kill -0 "$sse_pid" >/dev/null 2>&1; then
      echo "SSE connection exited before opening" >&2
      [[ -f "$stderr_file" ]] && cat "$stderr_file" >&2 || true
      cleanup_sse
      exit 1
    fi
    sleep 0.25
  done

  if [[ ! -f "$ready_file" ]]; then
    echo "SSE connection did not open" >&2
    [[ -f "$stderr_file" ]] && cat "$stderr_file" >&2 || true
    cleanup_sse
    exit 1
  fi

  post_route_json "$server_host" "$caller_host" "/publish" "{\"message\":\"$direct_message\"}" "Direct channel publish"
  local workflow_payload="{\"message\":\"$workflow_message\",\"id\":\"$workflow_message\"}"
  post_route_json "$server_host" "$caller_host" "/enqueue" "$workflow_payload" "Workflow enqueue"
  jq -e --arg id "$workflow_message" '.runId == $id' "$TMP_ROOT/post_body.tmp" >/dev/null

  if ! wait_for_file_text "$events_file" "$direct_message" "direct channel publish SSE event"; then
    cat "$stderr_file" >&2
    cleanup_sse
    exit 1
  fi
  if ! wait_for_file_text "$events_file" "$workflow_message" "workflow channel publish SSE event"; then
    cat "$stderr_file" >&2
    cleanup_sse
    exit 1
  fi

  post_route_json "$server_host" "$caller_host" "/enqueue" "$workflow_payload" "Duplicate workflow enqueue"
  jq -e --arg id "$workflow_message" '.runId == $id' "$TMP_ROOT/post_body.tmp" >/dev/null

  cleanup_sse
}

# A signal addressed to a run that has not reached its wait yet must be kept
# for that wait, never dropped.
run_run_signal_checks() {
  local server_host=$1
  local route_host=$2
  local run_id="approval-${server_host}-$(date +%s%N)"

  echo "Running run-addressed signal checks for route: $route_host on $server_host"
  post_route_json "$server_host" "$route_host" "/approval" "{\"id\":\"$run_id\",\"settleMs\":5000}" "Approval enqueue"
  jq -e --arg id "$run_id" '.runId == $id' "$TMP_ROOT/post_body.tmp" >/dev/null
  post_route_json "$server_host" "$route_host" "/signal" \
    "{\"runId\":\"$run_id\",\"event\":\"decision\",\"payload\":{\"approved\":true}}" "Early run signal"
  jq -e '.status == "buffered"' "$TMP_ROOT/post_body.tmp" >/dev/null
  post_route_json "$server_host" "$route_host" "/signal" \
    "{\"runId\":\"$run_id\",\"event\":\"decision\",\"payload\":{\"approved\":false}}" "Duplicate run signal"
  jq -e '.status == "duplicate"' "$TMP_ROOT/post_body.tmp" >/dev/null

  local status=""
  for _ in $(seq 1 60); do
    post_route_json "$server_host" "$route_host" "/approval/result" "{\"id\":\"$run_id\"}" "Approval result"
    status=$(jq -r '.status' "$TMP_ROOT/post_body.tmp")
    [[ "$status" != "timeout" ]] && break
  done
  if [[ "$status" != "succeeded" ]] || ! jq -e '.result.approved == true' "$TMP_ROOT/post_body.tmp" >/dev/null; then
    echo "The buffered signal did not reach the run's wait:" >&2
    cat "$TMP_ROOT/post_body.tmp" >&2
    exit 1
  fi

  post_route_json "$server_host" "$route_host" "/signal" \
    "{\"runId\":\"$run_id\",\"event\":\"decision\",\"payload\":{}}" "Late run signal"
  jq -e '.status == "finished"' "$TMP_ROOT/post_body.tmp" >/dev/null
}

run_network_primitive_checks() {
  local server_host=$1
  local caller_dir="$TMP_ROOT/network-caller-${server_host}"
  cp -R "$PROJECT_DIR/caller" "$caller_dir"
  cp "$PROJECT_DIR/tako-sdk.tgz" "$caller_dir/tako-sdk.tgz"
  cp "$PROJECT_DIR/tako-schema.json" "$caller_dir/mail-schema.json"
  bind_fixture_target "$caller_dir/tako.toml" "$server_host"
  bun - "$PROJECT_DIR/tako.toml" "$caller_dir/tako.toml" <<'JS'
import { readFileSync, appendFileSync } from "node:fs";
const vars = Bun.TOML.parse(readFileSync(process.argv[2], "utf8")).vars?.production ?? {};
appendFileSync(process.argv[3], "\n[vars.production]\n" + Object.entries(vars).map(([k, v]) => `${k} = ${JSON.stringify(v)}`).join("\n") + "\n");
JS
  (cd "$caller_dir" && git init -q && bun_install)
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$caller_dir/tako.toml" deploy --env production --yes
  test ! -e "$caller_dir/src/channels/demo.ts"
  test ! -e "$caller_dir/src/workflows/demo.ts"
  run_channels_workflows_checks "$server_host" "$ROUTE_HOST" "network-caller-e2e.example.com"
  post_route_json "$server_host" "network-caller-e2e.example.com" "/call" '{"message":"hello"}' "Chained direct network handlers"
  bun -e 'const body = await Bun.file(process.argv[1]).json(); if (body.result.echoed !== "HELLO") throw new Error(JSON.stringify(body));' "$TMP_ROOT/post_body.tmp"
  post_route_json "$server_host" "network-caller-e2e.example.com" "/run" '{"message":"child-result"}' "Durable child workflow result"
  bun -e 'const body = await Bun.file(process.argv[1]).json(); if (body.result.delivered !== "child-result") throw new Error(JSON.stringify(body));' "$TMP_ROOT/post_body.tmp"
  local status
  status=$(curl -sS -o /dev/null -w '%{http_code}' -H "Host: ${ROUTE_HOST}" -H 'X-Forwarded-Proto: https' -H 'Forwarded: proto=https' -H 'Content-Type: application/json' --data '{"name":"broadcast","request":{"operation":"enqueue","payload":{},"opts":{}}}' "http://${server_host}:8080/_tako/network")
  test "$status" = 403
}

run_store_checks() {
  local server_host=$1
  local route_host=$2
  local store_headers="$TMP_ROOT/store-headers-${server_host}.txt"
  local store_body="$TMP_ROOT/store-body-${server_host}.json"
  local events_a="$TMP_ROOT/store-events-a-${server_host}.txt"
  local events_b="$TMP_ROOT/store-events-b-${server_host}.txt"
  local store_message="store-${server_host}-$(date +%s%N)"
  local query_a='params=%7B%22chat%22%3A%7B%22id%22%3A%22chat-a%22%7D%7D'
  local query_b='params=%7B%22chat%22%3A%7B%22id%22%3A%22chat-b%22%7D%7D'
  local store_url="http://${server_host}:8080/_tako/stores/messages"
  local stream_url="http://${server_host}:8080/_tako/channels/sse/tako.store%3Amessages"
  local status sse_a sse_b
  local -a route_args=(
    --http1.1 --connect-timeout 3 --max-time 10
    -H "Host: ${route_host}"
    -H "X-Forwarded-Proto: https"
    -H "Forwarded: proto=https"
  )

  echo "Running authenticated Store read and invalidation checks on $server_host"
  status=$(curl -sS "${route_args[@]}" -o "$store_body" -w '%{http_code}' "$store_url?$query_a")
  if [[ "$status" != 401 && "$status" != 403 ]]; then
    echo "Private Store read unexpectedly returned $status" >&2
    exit 1
  fi
  status=$(curl -sS "${route_args[@]}" -H 'Authorization: Bearer e2e' \
    -o "$store_body" -w '%{http_code}' "$store_url")
  if [[ "$status" != 400 ]]; then
    echo "Store read without required params unexpectedly returned $status" >&2
    exit 1
  fi
  status=$(curl -sS "${route_args[@]}" -H 'Authorization: Bearer e2e' \
    -D "$store_headers" -o "$store_body" -w '%{http_code}' "$store_url?$query_a")
  if [[ "$status" != 200 ]]; then
    echo "Authenticated Store read returned $status" >&2
    cat "$store_body" >&2
    exit 1
  fi
  jq -e '.data.chatId == "chat-a" and .data.subject == "e2e-user" and .offline.maxAgeMs == 60000' "$store_body" >/dev/null
  grep -qi 'cache-control: no-store' "$store_headers"
  if grep -qi '^x-tako-internal-token:' "$store_headers"; then
    echo "Store response exposed an internal token header" >&2
    exit 1
  fi

  curl -sS -N "${route_args[@]}" --max-time 30 -H 'Authorization: Bearer e2e' \
    -H 'Accept: text/event-stream' "$stream_url?$query_a" >"$events_a" 2>"$events_a.err" &
  sse_a=$!
  curl -sS -N "${route_args[@]}" --max-time 30 -H 'Authorization: Bearer e2e' \
    -H 'Accept: text/event-stream' "$stream_url?$query_b" >"$events_b" 2>"$events_b.err" &
  sse_b=$!
  cleanup_store_sse() {
    kill "$sse_a" "$sse_b" >/dev/null 2>&1 || true
    wait "$sse_a" "$sse_b" >/dev/null 2>&1 || true
  }
  if ! wait_for_file_text "$events_a" 'tako.store.ready' 'Store A subscription readiness' || \
     ! wait_for_file_text "$events_b" 'tako.store.ready' 'Store B subscription readiness'; then
    cleanup_store_sse
    exit 1
  fi
  status=$(curl -sS "${route_args[@]}" -H 'Authorization: Bearer e2e' \
    -H 'Content-Type: application/json' -d "{\"chatId\":\"chat-a\",\"message\":\"$store_message\"}" \
    -o "$store_body" -w '%{http_code}' "http://${server_host}:8080/store/messages")
  if [[ "$status" != 200 ]] || ! jq -e '.ok == true' "$store_body" >/dev/null; then
    echo "Committed Store write and invalidation failed ($status)" >&2
    cat "$store_body" >&2
    cleanup_store_sse
    exit 1
  fi
  if ! wait_for_file_text "$events_a" 'tako.store.invalidate' 'Store A invalidation'; then
    cleanup_store_sse
    exit 1
  fi
  sleep 1
  if grep -Fq 'tako.store.invalidate' "$events_b"; then
    echo "Store A write invalidated the unrelated Store B parameter scope" >&2
    cleanup_store_sse
    exit 1
  fi
  status=$(curl -sS "${route_args[@]}" -H 'Authorization: Bearer e2e' \
    -o "$store_body" -w '%{http_code}' "$store_url?$query_a")
  if [[ "$status" != 200 ]] || ! jq -e --arg message "$store_message" \
    '.data.messages | any(.message == $message)' "$store_body" >/dev/null; then
    echo "Store read did not reflect its committed write ($status)" >&2
    cleanup_store_sse
    exit 1
  fi
  cleanup_store_sse
}

# Placement can choose either host for the broker. Compare process identity
# as well as container IDs so an in-place restart also fails the drill.
system_service_snapshot() {
  local entry host
  for entry in "${SERVERS[@]}"; do
    host=${entry%%:*}
    ssh_exec "$host" "/usr/local/bin/roka-runtime runtime-ctl list" |
      jq -c --arg host "$host" '
        .[] | select(.running and .labels["sh.tako.kind"] == "system") |
        {host: $host, role: .labels["sh.tako.service"], version: .labels["sh.tako.version"],
         id, runtime, pid, started_at}
      ' || return 1
  done | jq -ces --arg home "$DATABASE_SERVER" \
    --arg postgres "$(cat "$WORKSPACE/tako-db/postgres.image")" \
    --arg broker "$(cat "$WORKSPACE/tako-broker/nats.image")" '
    sort_by(.role) |
    if map(.role) == ["broker", "postgres"] and
       .[0].version == $broker and .[1].version == $postgres and .[1].host == $home and
       all(.[]; .runtime == "roka-run" and .id and .pid > 1 and .started_at)
    then . else error("Expected a running OCI broker and PostgreSQL writer with pinned images") end
  '
}

# Use the full network client to create the fixture's databases once. The
# second server reaches the same generation over the private network.
create_fixture_databases() {
  local server_host=$1
  local database databases
  local -a tako=(env HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml")
  databases=$(bun -e '
    const env = Bun.TOML.parse(await Bun.file(process.argv[1]).text()).envs.production;
    console.log([...new Set(Object.values(env.db ?? {}))].join("\n"));
  ' "$PROJECT_DIR/tako.toml")
  [[ -n "$databases" ]] || return 0
  while IFS= read -r database; do
    "${tako[@]}" db create "$database" --server "$server_host"
  done <<< "$databases"
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/channels-workflows" ]]; then
    "${tako[@]}" --json broker create | jq -e '.hostname == "broker.tako" and .online and (.hosts | length == 1)' >/dev/null
    "${tako[@]}" --json broker status | jq -e '.hostname == "broker.tako" and .phase == "serving"' >/dev/null
    system_service_snapshot > "$TMP_ROOT/system-services.before"
    "${tako[@]}" --json db list | jq -e --arg home "$server_host" '
      (.databases | any(.name == "messages" and .server == $home and .in_project)) and
      (.databases | length == 1)
    ' >/dev/null
    "${tako[@]}" --dry-run --json deploy --env production | jq -e '
      .dry_run and .create_databases == [] and
      .channel_broker == true and (.channel_database == null) and
      .workflow_broker == true
    ' >/dev/null
  fi
}

run_database_checks() {
  local server_host=$1
  local route_host=$2
  local status_json="$TMP_ROOT/sql-status-${server_host}.json"
  local query_json="$TMP_ROOT/sql-query-${server_host}.json"
  local export_file="$TMP_ROOT/messages-${server_host}.dump"
  local log="$TMP_ROOT/sql-${server_host}.log"
  local -a tako=(env HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml")

  echo "Running hosted database checks after deploying to $server_host"
  if ! "${tako[@]}" --json db status messages >"$status_json" 2>"$log"; then
    cat "$log" "$status_json" >&2 || true
    exit 1
  fi
  jq -e --arg server "$DATABASE_SERVER" '.databases[0].name == "messages" and .databases[0].server == $server' \
    "$status_json" >/dev/null
  if [[ "$server_host" == "$DATABASE_SERVER" ]]; then
    jq -e '.databases[0].status.bindings | index("cw-e2e/production") != null' "$status_json" >/dev/null
  else
    # Instances on this server reach the database through its home server.
    jq -e '.databases[0].status.remote_grants | index("cw-e2e/production") != null' "$status_json" >/dev/null
  fi

  local select_rows="SELECT id, chat_id, message FROM messages ORDER BY id"
  "${tako[@]}" --json db query messages "$select_rows" >"$query_json" 2>"$log"
  jq -e '.truncated == false and (.rows | length > 0)' "$query_json" >/dev/null

  "${tako[@]}" db export messages "$export_file" >"$log" 2>&1
  # The exported PostgreSQL dump is unencrypted.
  [[ -s "$export_file" && "$(stat -c %a "$export_file")" == 600 ]]

  # A SQL script is not a database file. The server must reject it and
  # leave the original rows intact.
  local invalid="$TMP_ROOT/invalid-${server_host}.dump"
  printf '%s\n' "INSERT INTO messages (chat_id, message) VALUES ('transfer', 'script');" >"$invalid"
  if "${tako[@]}" db import messages "$invalid" --yes >"$log" 2>&1; then
    echo "Database import accepted a SQL script" >&2
    exit 1
  fi
  "${tako[@]}" --json db query messages "$select_rows" 2>"$log" |
    jq -e --slurpfile before "$query_json" '.truncated == false and .rows == $before[0].rows' >/dev/null

  # Prove the import replaces live data by writing a row after the export.
  "${tako[@]}" --json db query messages \
    "INSERT INTO messages (chat_id, message) VALUES ('transfer', 'after export')" 2>"$log" |
    jq -e '.affected_row_count == 1' >/dev/null
  "${tako[@]}" db import messages "$export_file" --yes >"$log" 2>&1
  "${tako[@]}" --json db query messages "$select_rows" 2>"$log" |
    jq -e --slurpfile before "$query_json" '.truncated == false and .rows == $before[0].rows' >/dev/null
  run_store_checks "$server_host" "$route_host"
}

run_cli_post_deploy_checks() {
  local server_host=$1
  local app_name=$2
  local route_host=$3
  local release_version=$4
  local remote_app_name="${app_name}/production"
  local status_log="$TMP_ROOT/status-${server_host}.log"
  local releases_log="$TMP_ROOT/releases-${server_host}.log"
  local logs_log="$TMP_ROOT/logs-${server_host}.log"
  local log_marker="e2e-log-marker-${server_host}-$(date +%s%N)"
  local remote_log_dir="/opt/tako/apps/${remote_app_name}/logs"
  local remote_log_file="${remote_log_dir}/current.log"

  echo "Running CLI post-deploy checks for $app_name on $server_host"

  if ! HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci status >"$status_log" 2>&1; then
    echo "tako status failed on $server_host" >&2
    cat "$status_log" >&2 || true
    exit 1
  fi
  require_file_contains "$status_log" "Server e2e/$server_host" "tako status"
  require_file_contains "$status_log" "$app_name" "tako status"
  require_file_contains "$status_log" "production" "tako status"
  require_file_contains "$status_log" "$route_host" "tako status"
  require_file_contains "$status_log" "healthy" "tako status"

  if ! HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --file "$PROJECT_DIR/tako.toml" release list --env production >"$releases_log" 2>&1; then
    echo "tako release list failed on $server_host" >&2
    cat "$releases_log" >&2 || true
    exit 1
  fi
  require_file_contains "$releases_log" "$release_version" "tako release list"
  require_file_contains "$releases_log" "[current]" "tako release list"

  # A real deploy publishes to the Raft group even without a KV broker.
  # The target can answer live before the report has committed.
  local deadline=$((SECONDS + 40))
  until HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --json --file "$PROJECT_DIR/tako.toml" release list --env production >"$releases_log" &&
    jq -e --arg version "$release_version" '
      any(.servers[]; .source == "live" and .current == $version and .revision > 0
        and .reported.version == $version
        and (.reported.manifest_sha256 | test("^[a-f0-9]{64}$"))
        and (.reported.secrets_digest | test("^[a-f0-9]{64}$")))
    ' "$releases_log" >/dev/null; do
    if (( SECONDS >= deadline )); then
      echo "Release report did not converge on $server_host" >&2
      cat "$releases_log" >&2
      return 1
    fi
    sleep 1
  done

  ssh_exec "$server_host" "mkdir -p '$remote_log_dir' && printf '%s [out] [e2e] ${log_marker}\n' \"\$(date -u '+%Y-%m-%dT%H:%M:%S.000Z')\" >> '$remote_log_file' && grep -F '$log_marker' '$remote_log_file' >/dev/null"

  if ! HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" logs --env production --json --days 1 >"$logs_log" 2>&1; then
    echo "tako logs failed on $server_host" >&2
    cat "$logs_log" >&2 || true
    exit 1
  fi
  require_file_contains "$logs_log" "$log_marker" "tako logs --json"
  require_file_contains "$logs_log" '"source":"e2e"' "tako logs --json"
}

verify_image_release_layout() {
  local host=$1 release_root=$2
  local image manifest archive
  manifest=$(ssh_exec "$host" "cat '$release_root/app.json'") || return
  archive="${release_root%/releases/*}/archives/${release_root##*/}"
  # Release directories carry control data and an optional static cache.
  # All test projects build at least one local image, including Compose stacks.
  ssh_exec "$host" "/usr/local/bun/bin/bun - '$archive' '$release_root'" <<'TYPESCRIPT' || return
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

const [archive, release] = process.argv.slice(2) as [string, string];
const check = (ok: unknown, message: string): void => {
  if (!ok) throw new Error(message);
};
check(existsSync(join(archive, "image-release")), "missing image-release");
check(!existsSync(join(release, "images")), "release contains images");
const imageEntries = readdirSync(join(archive, "images"), { withFileTypes: true });
check(imageEntries.length > 0, "No bundled images");
for (const entry of imageEntries) {
  check(/^[0-9a-f]{64}$/.test(entry.name) && entry.isDirectory(), `bad image ${entry.name}`);
  const image = join(archive, "images", entry.name);
  check(readdirSync(image).join() === "index.json", "image bytes retained on server");
  const index = JSON.parse(readFileSync(join(image, "index.json"), "utf8"));
  check(index.id === `sha256:${entry.name}` && index.layers.length > 0, "invalid image index");
}
TYPESCRIPT
  if jq -e '.release_kind == "compose"' <<< "$manifest" >/dev/null; then
    printf '%s\n' "$release_root"
    return
  fi
  image=$(jq -er 'select(.release_kind == "container" and (has("native") | not)) | .container_image_id' <<< "$manifest") || return
  [[ "$image" =~ ^sha256:[0-9a-f]{64}$ ]] || return 1
  ssh_exec "$host" "
    test -s '$archive/images/${image#sha256:}/index.json' &&
    test ! -e '$release_root/index.ts' &&
    test ! -e '$release_root/migrations' &&
    test ! -e '$release_root/bin' &&
    test ! -e '$release_root/package.json' &&
    test ! -e '$release_root/node_modules' &&
    /usr/local/bin/roka-runtime runtime-ctl image '$image' >/dev/null
  " || return
  if jq -e '.public_dir != null' <<< "$manifest" >/dev/null; then
    release_root="$release_root/.static-${image#sha256:}"
    ssh_exec "$host" "test -d '$release_root/public'" || return
  fi
  printf '%s\n' "$release_root"
}

run_pruned_container_cold_start_check() {
  local host=$1 route=$2 release_dir image status install
  release_dir=$(resolve_current_release_link "$host")
  image=$(ssh_exec "$host" "cat '$release_dir/app.json'" | jq -er '.container_image_id')
  [[ "$image" =~ ^sha256:[0-9a-f]{64}$ ]]

  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" scale 0 --env production
  install=$(ssh_exec "$host" "cat '$release_dir/.tako-install'")
  [[ "$install" =~ ^[0-9a-f]{64}$ ]]
  # Remove exactly the inactive fixture image and check it really is absent.
  ssh_exec "$host" "/usr/local/bin/roka-runtime runtime-ctl image-remove '$image' && ! /usr/local/bin/roka-runtime runtime-ctl image '$image' >/dev/null 2>&1 && /usr/local/bin/roka-runtime runtime-ctl check"
  for _ in $(seq 1 10); do
    status=$(fetch_route_path "$host" "$route" / "$TMP_ROOT/pruned-container-headers" "$TMP_ROOT/pruned-container-body" || true)
    if [[ "$status" == 200 ]]; then
      require_file_contains "$TMP_ROOT/pruned-container-body" '<h1>Tako app</h1>' 'cold-started container response'
      ssh_exec "$host" "/usr/local/bin/roka-runtime runtime-ctl image '$image' >/dev/null"
      [[ "$(ssh_exec "$host" "cat '$release_dir/.tako-install'")" == "$install" ]]
      return
    fi
    sleep 0.5
  done
  echo "Pruned container failed to cold-start, last HTTP status $status" >&2
  return 1
}

assert_release_response() {
  local host=$1 route=$2 expected=$3 status
  local body="$TMP_ROOT/native-release-body" headers="$TMP_ROOT/native-release-headers"
  for _ in $(seq 1 40); do
    status=$(fetch_route_path "$host" "$route" /release-check "$headers" "$body" || true)
    if [[ "$status" == 200 && "$(cat "$body")" == "$expected" ]]; then
      return
    fi
    sleep 0.25
  done
  echo "Expected image release response '$expected', got HTTP $status" >&2
  return 1
}

run_bun_image_lifecycle_checks() {
  local host=$1 route=$2 first_release=$3
  local input="$PROJECT_DIR/migrations/input.txt"
  local failure_log="$TMP_ROOT/native-release-failure.log"
  local config_backup="$TMP_ROOT/native-tako.toml"

  ssh_exec "$host" "
    for tool in bun node npm pnpm yarn go; do
      if command -v \"\$tool\" >/dev/null; then exit 1; fi
    done
  "
  deploy_image_release() {
    HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  }

  assert_release_response "$host" "$route" first
  # Inspect the running HTTP role, including the actual executable. A JS
  # wrapper or a full build tree in the runtime stage would also pass HTTP.
  local image container
  image=$(ssh_exec "$host" "cat '$(resolve_current_release_link "$host")/app.json'" | jq -er '.container_image_id')
  [[ "$image" =~ ^sha256:[0-9a-f]{64}$ ]]
  container=$(ssh_exec "$host" "/usr/local/bin/roka-runtime runtime-ctl list" | jq -er --arg image "${image#sha256:}" \
    'first(.[] | select(.running and .labels["sh.tako.kind"] == "http" and (.image | ltrimstr("sha256:")) == $image) | .id)')
  [[ "$container" =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]*$ ]]
  ssh_exec "$host" "/usr/local/bin/roka-runtime runtime-ctl exec --stdin '$container' sh -eu" <<'SH'
    . /etc/os-release
    test "$ID" = debian
    test "$(bun --version)" = 1.5.0
    test "$(readlink /proc/1/exe)" = "$(command -v bun)"
    test -s /usr/local/bin/tako-app.aot
    tr '\000' '\n' < /proc/1/cmdline | grep -Fx -- /usr/local/bin/tako-app.aot
    test -x /usr/local/bin/tako-app
    test -f /app/migrations/input.txt
    test ! -e /app/migrations/run.ts
    test ! -e /app/index.ts
    test ! -e /app/package.json
    test ! -e /app/node_modules
    test ! -e /app/tako-sdk.tgz
SH
  local logs="$TMP_ROOT/native-instance-logs.json"
  for _ in $(seq 1 20); do
    HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" logs --env production --json --days 1 > "$logs"
    if grep -Fq 'Bun image fixture ready' "$logs"; then break; fi
    sleep 0.25
  done
  require_file_contains "$logs" 'Bun image fixture ready' 'image startup log'
  start_tako_server "$host"
  assert_release_response "$host" "$route" first
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" scale 0 --env production
  assert_release_response "$host" "$route" first

  for failure in fail-hook fail-ready; do
    printf '%s\n' "$failure" > "$input"
    if deploy_image_release >"$failure_log" 2>&1; then
      echo "Expected an image rollout failure for $failure" >&2
      return 1
    fi
    assert_release_response "$host" "$route" first
    [[ "$(basename "$(resolve_current_release_link "$host")")" == "$first_release" ]]
  done

  cp "$PROJECT_DIR/tako.toml" "$config_backup"
  sed -i 's|^release = .*|release = "bin/missing-helper"|' "$PROJECT_DIR/tako.toml"
  if deploy_image_release >"$failure_log" 2>&1; then
    echo 'Expected deployment to fail when the hook helper is missing' >&2
    return 1
  fi
  require_file_contains "$failure_log" 'bin/missing-helper' 'missing image hook helper'
  mv "$config_backup" "$PROJECT_DIR/tako.toml"
  assert_release_response "$host" "$route" first
  [[ "$(basename "$(resolve_current_release_link "$host")")" == "$first_release" ]]

  printf '%s\n' second > "$input"
  deploy_image_release
  assert_release_response "$host" "$route" second
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" release rollback "$first_release" --env production --yes
  assert_release_response "$host" "$route" first
  printf '%s\n' first > "$input"
}

run_go_image_rollback_check() {
  local host=$1 route=$2 first_release=$3
  local headers="$TMP_ROOT/go-headers" body="$TMP_ROOT/go-body"
  local source="$PROJECT_DIR/main.go" backup="$TMP_ROOT/go-main.go"
  cp "$source" "$backup"
  sed -i 's/Tako Go app/Tako Go updated/' "$source"
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  [[ "$(fetch_route_path "$host" "$route" / "$headers" "$body")" == 200 ]]
  require_file_contains "$body" 'Tako Go updated' 'Go image update'
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" release rollback "$first_release" --env production --yes
  [[ "$(fetch_route_path "$host" "$route" / "$headers" "$body")" == 200 ]]
  require_file_contains "$body" 'Tako Go app' 'Go image rollback'
  mv "$backup" "$source"
}

run_compose_lifecycle_checks() {
  local server_host=$1 route_host=$2 first_release=$3
  local body="$TMP_ROOT/compose-body.json" headers="$TMP_ROOT/compose-headers"
  local previous=0 visits current redis_id web_id deployment_pid
  local desired_web=5
  echo "Checking Compose redeploy, restart, rollback, and Redis persistence on $server_host"
  compose_assert_response() {
    local expected=$1 status
    status=$(fetch_route_path "$server_host" "$route_host" / "$headers" "$body")
    if [[ "$status" != 200 ]]; then
      echo "Compose response check failed: HTTP $status" >&2
      cat "$body" >&2
      return 1
    fi
    if ! jq -e --arg expected "$expected" '.message == $expected' "$body" >/dev/null; then
      echo "Expected Compose response from '$expected':" >&2
      cat "$body" >&2
      return 1
    fi
    visits=$(jq -r '.visits | tonumber' "$body")
    if (( visits <= previous )); then
      echo "Redis counter did not survive lifecycle transition: $previous -> $visits" >&2
      return 1
    fi
    previous=$visits
  }
  compose_assert_release() {
    current=$(resolve_current_release_link "$server_host")
    if [[ "$(basename "$current")" != "$first_release" ]]; then
      echo "Expected current release $first_release, got $current" >&2
      return 1
    fi
  }
  compose_container_id() {
    ssh_exec "$server_host" "/usr/local/bin/roka-runtime runtime-ctl list" | jq -r --arg service "$1" \
      '.[] | select(.running and .labels["sh.tako.compose.service"] == $service) | .id' | sort
  }
  compose_assert_web_count() {
    local actual
    actual=$(compose_container_id web | wc -l)
    if [[ "$actual" -ne "$desired_web" ]]; then
      echo "Expected $desired_web HTTP replicas, got $actual" >&2
      return 1
    fi
  }
  compose_assert_redis_unchanged() {
    compose_assert_web_count
    local actual
    actual=$(compose_container_id redis)
    if [[ "$actual" != "$redis_id" ]]; then
      echo "Unchanged Redis was replaced: $redis_id -> $actual" >&2
      return 1
    fi
  }
  compose_probe_start() {
    rm -f "$TMP_ROOT/compose-probe-stop"
    : > "$TMP_ROOT/compose-probe.log"
    (
      while [[ ! -f "$TMP_ROOT/compose-probe-stop" ]]; do
        fetch_route_path "$server_host" "$route_host" / "$TMP_ROOT/probe-headers" "$TMP_ROOT/probe-body"
        printf '\n'
        sleep 0.05
      done
    ) > "$TMP_ROOT/compose-probe.log" 2> "$TMP_ROOT/compose-probe-errors.log" &
    COMPOSE_PROBE_PID=$!
  }
  compose_probe_finish() {
    touch "$TMP_ROOT/compose-probe-stop"
    wait "$COMPOSE_PROBE_PID"
    unset COMPOSE_PROBE_PID
    if [[ $(wc -l < "$TMP_ROOT/compose-probe.log") -lt 10 ]] || grep -qv '^200$' "$TMP_ROOT/compose-probe.log"; then
      echo "Compose update dropped HTTP requests" >&2
      sort "$TMP_ROOT/compose-probe.log" | uniq -c >&2
      return 1
    fi
    echo "Compose update served $(wc -l < "$TMP_ROOT/compose-probe.log") consecutive successful requests"
  }
  redis_id=$(compose_container_id redis)
  web_id=$(compose_container_id web)
  [[ -n "$redis_id" && -n "$web_id" ]]
  local first_web_image
  [[ "$web_id" =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]*$ ]]
  first_web_image=$(ssh_exec "$server_host" "/usr/local/bin/roka-runtime runtime-ctl inspect '$web_id'" | jq -er '.image')
  [[ "$first_web_image" =~ ^(sha256:)?[0-9a-f]{64}$ ]]
  compose_assert_response 'Hello from Bun!'
  compose_probe_start
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" scale 5 --env production
  compose_probe_finish
  compose_assert_redis_unchanged
  # Scaling retains slot zero and creates independent routed HTTP instances.
  compose_container_id web | grep -Fx "$web_id" >/dev/null
  web_id=$(compose_container_id web)
  sed -i 's/Hello from Bun!/Updated Bun release!/' "$PROJECT_DIR/server.ts"
  # Exercise secret-only updates without changing the public example.
  sed -i '/REDIS_URL:/a\      ROTATION_TOKEN: ${ROTATION_TOKEN:-initial}' "$PROJECT_DIR/compose.yaml"
  compose_probe_start
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  compose_probe_finish
  compose_assert_redis_unchanged
  [[ $(compose_container_id web) != "$web_id" ]]
  compose_assert_response 'Updated Bun release!'
  web_id=$(compose_container_id web)
  # Secret changes apply on the next deploy: publish one and redeploy the same release.
  printf '%s' 'rotated$VALUE' | HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" secret set ROTATION_TOKEN --env production --service web
  compose_probe_start
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  compose_probe_finish
  compose_assert_redis_unchanged
  [[ $(compose_container_id web) != "$web_id" ]]
  web_id=$(compose_container_id web)
  while IFS= read -r replica_id; do
    [[ "$replica_id" =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]*$ ]]
    # Keep SSH from reading the remaining replica IDs on stdin.
    if [[ $(ssh_exec "$server_host" "/usr/local/bin/roka-runtime runtime-ctl exec '$replica_id' printenv ROTATION_TOKEN" </dev/null) != 'rotated$VALUE' ]]; then
      echo "Compose replica $replica_id did not receive the rotated secret" >&2
      return 1
    fi
  done <<< "$web_id"
  # Simulate termination after the durable deployment commit but before the
  # client finalizes the derived current symlink. Restart must repair it.
  local committed_release
  committed_release=$(resolve_current_release_link "$server_host")
  ssh_exec "$server_host" 'sudo -n /usr/local/bin/tako-e2e-verify-compose-inputs'
  ssh_exec "$server_host" "ln -sfn /opt/tako/apps/$APP_NAME/production/releases/$first_release /opt/tako/apps/$APP_NAME/production/current"
  start_tako_server "$server_host"
  [[ $(resolve_current_release_link "$server_host") == "$committed_release" ]]
  run_universal_http_checks "$server_host" "$route_host" /opt/tako
  compose_assert_response 'Updated Bun release!'
  compose_assert_redis_unchanged
  [[ $(compose_container_id web) == "$web_id" ]]
  # Simulate prepared image pruning after the old release was compacted.
  # The web service must be recoverable from its retained archive while Redis stays live.
  if ssh_exec "$server_host" "/usr/local/bin/roka-runtime runtime-ctl list" | jq -e --arg image "$first_web_image" \
    'any(.[]; .running and .image == $image)' >/dev/null; then
    echo "The previous Compose web image still has a running container" >&2
    return 1
  fi
  ssh_exec "$server_host" "/usr/local/bin/roka-runtime runtime-ctl image-remove '$first_web_image' >/dev/null && ! /usr/local/bin/roka-runtime runtime-ctl image '$first_web_image' >/dev/null 2>&1 && /usr/local/bin/roka-runtime runtime-ctl check"
  compose_probe_start
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" release rollback "$first_release" --env production --yes
  compose_probe_finish
  compose_assert_redis_unchanged
  compose_assert_release
  compose_assert_response 'Hello from Bun!'

  # A failed HTTP health check must recover the old release with its data.
  sed -i 's#127.0.0.1:3000/health#127.0.0.1:3000/missing#' "$PROJECT_DIR/compose.yaml"
  compose_probe_start
  if HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes >"$TMP_ROOT/compose-failed-deploy.log" 2>&1; then
    echo "Compose deployment with a failing health check unexpectedly succeeded" >&2
    return 1
  fi
  compose_probe_finish
  require_file_contains "$TMP_ROOT/compose-failed-deploy.log" "did not become healthy" "failing Compose HTTP health check"
  compose_assert_redis_unchanged
  compose_assert_release
  compose_assert_response 'Hello from Bun!'

  # Kill the daemon after a candidate exists but before HTTP readiness/commit.
  # Startup must adopt the committed web container and clean the candidate.
  web_id=$(compose_container_id web)
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes >"$TMP_ROOT/compose-interrupted-deploy.log" 2>&1 &
  deployment_pid=$!
  local candidate_seen=0
  for _ in $(seq 1 240); do
    if [[ $(compose_container_id web | wc -l) -gt "$desired_web" ]]; then candidate_seen=1; break; fi
    sleep 0.25
  done
  if (( candidate_seen != 1 )); then echo "No pending Compose candidate appeared" >&2; return 1; fi
  lifecycle_host "$server_host" interrupt-rollout
  if wait "$deployment_pid"; then echo "Interrupted deployment unexpectedly succeeded" >&2; return 1; fi
  wait_tako_management_http "$server_host"
  compose_assert_redis_unchanged
  [[ $(compose_container_id web) == "$web_id" ]]
  compose_assert_release
  compose_assert_response 'Hello from Bun!'
  sed -i 's#127.0.0.1:3000/missing#127.0.0.1:3000/health#' "$PROJECT_DIR/compose.yaml"
  sed -i 's/Updated Bun release!/Hello from Bun!/' "$PROJECT_DIR/server.ts"
  sed -i '/ROTATION_TOKEN:/d' "$PROJECT_DIR/compose.yaml"
  # The next deploy publishes the removal.
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" secret rm ROTATION_TOKEN --env production --yes

  desired_web=2
  compose_probe_start
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" scale 2 --service web --env production
  compose_probe_finish
  compose_assert_redis_unchanged
  while IFS= read -r replica_id; do
    grep -Fx "$replica_id" <<< "$web_id" >/dev/null
  done < <(compose_container_id web)
  desired_web=1
  compose_probe_start
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" scale --service web --reset --env production
  compose_probe_finish
  compose_assert_redis_unchanged
  compose_assert_response 'Hello from Bun!'
}

run_archive_rollback_checks() {
  local server_host=$1 route_host=$2 first_release=$3
  local root="/opt/tako/apps/$APP_NAME/production"
  local image archive
  image=$(ssh_exec "$server_host" "cat '$root/archives/$first_release/app.json'" | jq -er '.container_image_id')
  [[ "$image" =~ ^sha256:[0-9a-f]{64}$ ]]
  archive="$root/archives/$first_release/images/${image#sha256:}"
  local original_hash second_release release_dir
  original_hash=$(ssh_exec "$server_host" "sha256sum '$archive'/*")
  # Bun drops comments during compilation. Change a packaged file that the
  # running app serves so the new image and each rollback are observable.
  local input="$PROJECT_DIR/migrations/input.txt"
  printf '%s\n' archive > "$input"
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  second_release=$(basename "$(resolve_current_release_link "$server_host")")
  [[ "$second_release" != "$first_release" ]]
  assert_release_response "$server_host" "$route_host" archive
  ssh_exec "$server_host" "test ! -e '$root/releases/$first_release' && test -f '$root/archives/$second_release/image-release'"
  [[ "$(ssh_exec "$server_host" "sha256sum '$archive'/*")" == "$original_hash" ]]

  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" release rollback "$first_release" --env production --yes
  [[ "$(basename "$(resolve_current_release_link "$server_host")")" == "$first_release" ]]
  ssh_exec "$server_host" "test ! -e '$root/releases/$second_release' && test -f '$root/releases/$first_release/app.json'"
  release_dir=$(verify_image_release_layout "$server_host" "$root/releases/$first_release")
  assert_release_response "$server_host" "$route_host" first
  [[ "$(ssh_exec "$server_host" "sha256sum '$archive'/*")" == "$original_hash" ]]
  run_universal_http_checks "$server_host" "$route_host" "$release_dir"

  # Reusing the compacted release must restore its image without reuploading.
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  [[ "$(basename "$(resolve_current_release_link "$server_host")")" == "$second_release" ]]
  release_dir=$(verify_image_release_layout "$server_host" "$root/releases/$second_release")
  assert_release_response "$server_host" "$route_host" archive
  run_universal_http_checks "$server_host" "$route_host" "$release_dir"
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" release rollback "$first_release" --env production --yes
  assert_release_response "$server_host" "$route_host" first
  printf '%s\n' first > "$input"
}

run_compose_sdk_checks() {
  local server_host=$1 route_host=$2 first_release=$3
  local body="$TMP_ROOT/compose-sdk-body.json" headers="$TMP_ROOT/compose-sdk-headers"
  local web_id worker_id redis_id nginx_id marker status data volume
  echo "Checking Compose SDK services on $server_host"
  sdk_container_ids() {
    ssh_exec "$server_host" "/usr/local/bin/roka-runtime runtime-ctl list" | jq -r --arg service "$1" \
      '.[] | select(.running and .labels["sh.tako.compose.service"] == $service) | .id' | sort
  }
  sdk_get() {
    status=$(fetch_route_path "$server_host" "$route_host" "$1" "$headers" "$body" || true)
    if [[ "$status" != 200 ]]; then
      echo "Compose SDK request $1 failed: HTTP $status" >&2
      cat "$body" >&2 || true
      return 1
    fi
  }
  sdk_assert_data() {
    sdk_get /data
    if ! jq -e --argjson expected "$data" '. == $expected' "$body" >/dev/null; then
      echo "tako.dataDir changed contents or ownership, expected $data" >&2
      cat "$body" >&2
      return 1
    fi
  }
  sdk_wait_for_ticks() {
    # Either server can claim a scheduled run from the workflow journal.
    # Require a new successful tick even if an earlier deploy already ran it.
    local since
    since=$(date +%s%3N)
    for _ in $(seq 1 60); do
      HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" \
        --json workflow list --env production --name tick --status succeeded --limit 1 >"$body"
      if jq -e --argjson since "$since" \
        'any(.runs[]; (.id | startswith("cron:tick:")) and .created_at_ms >= $since)' "$body" >/dev/null; then
        return 0
      fi
      sleep 0.5
    done
    echo "No new successful cron tick was visible from $server_host" >&2
    cat "$body" >&2
    return 1
  }

  # The plain routed service keeps working beside the SDK services.
  status=$(fetch_route_path "$server_host" "nginx.$route_host" / "$headers" "$body" || true)
  if [[ "$status" != 200 ]] || ! grep -Fq "Baked-in Compose fixture" "$body"; then
    echo "Plain Compose service nginx did not serve its image content: HTTP $status" >&2
    return 1
  fi
  # Channels belong to SDK services; a plain service's route says so.
  status=$(fetch_route_path "$server_host" "nginx.$route_host" /_tako/channels/sse/demo "$headers" "$body" || true)
  if [[ "$status" != 404 ]] || ! grep -Fq "sdk: true" "$body"; then
    echo "Channel request on a plain service did not explain sdk: true (HTTP $status)" >&2
    cat "$body" >&2 || true
    return 1
  fi
  sdk_get /
  jq -e --arg app "$APP_NAME/production" '.app == $app' "$body" >/dev/null

  # Workflows enqueued by web run in the worker, which publishes to a channel
  # that a subscriber receives through the web route.
  run_channels_workflows_checks "$server_host" "$route_host"
  sdk_wait_for_ticks

  marker="data-$(date +%s%N)"
  post_route_json "$server_host" "$route_host" /data "{\"value\":\"$marker\"}" "Data directory write"
  sdk_get /data
  data=$(jq -ce --arg marker "$marker" 'select(.value == $marker and (.uid|type) == "number" and (.gid|type) == "number")' "$body")
  volume=$(lifecycle_host "$server_host" snapshot compose | jq -ce '.redis.volume | select(.starts | length == 1)')

  # A deploy replaces SDK services and keeps the data directory.
  echo "// redeploy $(date +%s%N)" >> "$PROJECT_DIR/index.ts"
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  sdk_assert_data
  run_channels_workflows_checks "$server_host" "$route_host"

  [[ $(lifecycle_host "$server_host" snapshot compose | jq -c .redis.volume) == "$volume" ]]
  run_lifecycle_checks "$server_host" "$route_host" compose
  volume=$(lifecycle_host "$server_host" snapshot compose | jq -ce .redis.volume)
  run_universal_http_checks "$server_host" "$route_host" /opt/tako
  sdk_assert_data

  # Only web and worker are bound to this secret.
  web_id=$(sdk_container_ids web)
  worker_id=$(sdk_container_ids worker)
  redis_id=$(sdk_container_ids redis)
  nginx_id=$(sdk_container_ids nginx)
  printf '%s' "rotated-$(date +%s%N)" | HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" secret set SDK_FIXTURE_SECRET --env production --service web
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  local service previous current
  for service in web worker redis nginx; do
    previous="${service}_id"
    current=$(sdk_container_ids "$service")
    if [[ -z "$current" || -z "${!previous}" ]]; then
      echo "Missing $service container during secret rotation" >&2
      return 1
    fi
    case "$service" in
      web|worker) [[ "$current" != "${!previous}" ]] && continue ;;
      redis|nginx) [[ "$current" == "${!previous}" ]] && continue ;;
    esac
    echo "Unexpected $service replacement behavior during secret rotation" >&2
    return 1
  done
  run_secret_checks "$server_host" "$route_host"
  run_channels_workflows_checks "$server_host" "$route_host"

  # Rollback restores the first release, its runtime, and the same data.
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" release rollback "$first_release" --env production --yes
  [[ "$(basename "$(resolve_current_release_link "$server_host")")" == "$first_release" ]]
  sdk_get /
  jq -e --arg build "$first_release" '.build == $build' "$body" >/dev/null
  sdk_assert_data
  run_channels_workflows_checks "$server_host" "$route_host"
  [[ $(lifecycle_host "$server_host" snapshot compose | jq -c .redis.volume) == "$volume" ]]

  # Deploy an independent project with the same service and volume names.
  # Copy only build inputs so no state or credentials travel with it.
  local peer="$TMP_ROOT/peer-$server_host" peer_route="peer.$route_host"
  mkdir "$peer"
  cp -R "$PROJECT_DIR"/{Dockerfile,compose.yaml,index.ts,isolation.ts,nginx,package.json,src,tako-sdk.tgz,tako.toml} "$peer/"
  sed -i 's/^name = "compose-sdk"$/name = "compose-peer"/' "$peer/tako.toml"
  sed -i "s/compose-sdk.example.com/$peer_route/g" "$peer/compose.yaml"
  printf '%s' 'peer-only' | HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$peer/tako.toml" secret set PEER_FIXTURE_SECRET --env production --service web
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$peer/tako.toml" deploy --env production --yes
  lifecycle_host "$server_host" isolation
  sdk_get /secret
  jq -e '.has_secret and .has_peer_secret == false' "$body" >/dev/null
  sdk_assert_data
  route_host=$peer_route
  sdk_get /secret
  jq -e '.has_peer_secret and .has_secret == false' "$body" >/dev/null
  sdk_get /data
  jq -e 'has("value") and .value == null' "$body" >/dev/null
  post_route_json "$server_host" "$route_host" /data '{"value":"peer-only"}' "Peer data write"
  sdk_get /data
  jq -e '.value == "peer-only"' "$body" >/dev/null
  route_host=$2
  sdk_assert_data
  echo "Verified private endpoints, secrets and volumes across two Compose projects"
}

run_universal_http_checks() {
  local server_host=$1
  local route_host=$2
  local release_app_dir=$3
  local root_headers="$TMP_ROOT/root_headers.tmp"
  local root_body="$TMP_ROOT/root_body.tmp"
  local root_status
  local root_content_type
  local root_ready=0
  local response_kind="text"
  local static_path=""
  local public_path=""
  local compiled_release_path=""
  local compiled_checked=0

  echo "Running universal HTTP checks for route: $route_host on $server_host"

  for _ in $(seq 1 80); do
    root_status=$(fetch_route_path "$server_host" "$route_host" "/" "$root_headers" "$root_body" || true)
    if [[ "$root_status" =~ ^[0-9]+$ ]] && (( root_status >= 200 && root_status < 400 )) && [[ -s "$root_body" ]]; then
      root_ready=1
      break
    fi
    sleep 0.5
  done
  if (( root_ready == 0 )); then
    echo "App root check failed for '/' (status=$root_status)" >&2
    [[ -f "$root_headers" ]] && cat "$root_headers" >&2 || true
    [[ -f "$root_body" ]] && cat "$root_body" >&2 || true
    exit 1
  fi

  root_content_type=$(tr -d '\r' < "$root_headers" | awk 'tolower($1) == "content-type:" {print tolower($2)}' | tail -n 1)
  if [[ "$root_content_type" == *"text/html"* ]] || grep -Eqi '<!doctype html|<html[[:space:]>]' "$root_body"; then
    response_kind="html"
  elif [[ "$root_content_type" == *"application/json"* ]] || jq -e . "$root_body" >/dev/null 2>&1; then
    response_kind="json"
  fi

  if [[ "$response_kind" == "html" ]] && ! grep -Eqi '<!doctype html|<html[[:space:]>]' "$root_body"; then
    echo "App root was classified as HTML but did not contain HTML markup." >&2
    exit 1
  fi
  if [[ "$response_kind" == "json" ]] && ! jq -e . "$root_body" >/dev/null 2>&1; then
    echo "App root was classified as JSON but body is not valid JSON." >&2
    exit 1
  fi

  echo "Root response kind: $response_kind"

  static_path=$(ssh_exec "$server_host" "cd '$release_app_dir/public' 2>/dev/null && find static -type f 2>/dev/null | head -n 1 | sed 's#^#/#'" || true)
  static_path=$(echo "$static_path" | tr -d '\r' | head -n 1)
  if [[ -n "$static_path" ]]; then
    check_http_ok_optional "$server_host" "$route_host" "$static_path" "Static file"
  fi

  public_path=$(ssh_exec "$server_host" "cd '$release_app_dir' && find public -type f 2>/dev/null | head -n 1 | sed 's#^public/#/#'" || true)
  public_path=$(echo "$public_path" | tr -d '\r' | head -n 1)
  if [[ -n "$public_path" ]]; then
    check_http_ok_optional "$server_host" "$route_host" "$public_path" "Public file"
  fi

  if [[ "$response_kind" == "html" ]]; then
    mapfile -t html_asset_paths < <(
      grep -aiEo "[[:space:]](src|href)=[\"']/[^\"'[:space:]>]+\.(js|mjs|css)(\?[^\"'[:space:]>]*)?[\"']" "$root_body" |
        sed -E 's/^[^=]*=.(.*).$/\1/' | sort -u
    )
    if (( ${#html_asset_paths[@]} > 0 )); then
      for asset_path in "${html_asset_paths[@]}"; do
        check_http_ok_optional "$server_host" "$route_host" "$asset_path" "Compiled asset"
        compiled_checked=1
      done
    fi
  fi

  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/nextjs" || "$FIXTURE_REL" == "e2e/fixtures/javascript/tanstack-start" ]]; then
    local framework_asset
    if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/nextjs" ]]; then
      require_file_contains "$root_body" 'Tako Next app' 'Next.js SSR'
      [[ "$(fetch_route_path "$server_host" "$route_host" /tako-mark.txt "$TMP_ROOT/next-headers" "$TMP_ROOT/next-marker")" == 200 ]]
      require_file_contains "$TMP_ROOT/next-marker" 'nextjs-static-asset' 'Next.js public asset'
      framework_asset=$(grep -aoE '/_next/static/[^"<>[:space:]]+\.(js|css)' "$root_body" | sed -n '1p')
    else
      require_file_contains "$root_body" 'Tako app' 'TanStack Start SSR'
      framework_asset=$(grep -aoE '/assets/[^"<>[:space:]]+\.(js|css)' "$root_body" | sed -n '1p')
      ssh_exec "$server_host" "test -s '$release_app_dir/public$framework_asset'"
    fi
    local framework_body="$TMP_ROOT/framework-asset"
    [[ "$(fetch_route_path "$server_host" "$route_host" "$framework_asset" "$TMP_ROOT/framework-headers" "$framework_body")" == 200 ]]
    test -s "$framework_body"
  fi

  if (( compiled_checked == 0 )); then
    compiled_release_path=$(ssh_exec "$server_host" "cd '$release_app_dir/public' 2>/dev/null && { find static -type f \\( -name '*.js' -o -name '*.mjs' -o -name '*.css' \\) 2>/dev/null; find assets -type f \\( -name '*.js' -o -name '*.mjs' -o -name '*.css' \\) 2>/dev/null; } | head -n 1 | sed 's#^#/#'" || true)
    compiled_release_path=$(echo "$compiled_release_path" | tr -d '\r' | head -n 1)
    if [[ -n "$compiled_release_path" ]]; then
      check_http_ok_optional "$server_host" "$route_host" "$compiled_release_path" "Compiled asset"
      compiled_checked=1
    fi
  fi

  if (( compiled_checked == 0 )); then
    echo "No compiled static asset candidates found; skipping compiled asset check."
  fi
}

start_tako_server() {
  local host=$1
  ssh_exec "$host" "sudo -n /usr/local/bin/tako-e2e-start-server"
  wait_tako_socket "$host"
  wait_tako_management_http "$host"
}

enroll_tako_server() {
  local host=$1
  local token_file="/var/lib/e2e-pair/$host/token"
  local deadline=$((SECONDS + 420))
  until [[ -s "$token_file" ]]; do
    if (( SECONDS >= deadline )); then
      echo "Installer did not issue a pairing token on $host" >&2
      return 1
    fi
    sleep 1
  done
  [[ "$(stat -c %a "$token_file")" == 600 && ! -e "$HOME_DIR/.ssh" ]]
  env -u SSH_AUTH_SOCK HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" \
    "$TAKO_BIN" --ci network server add --token-stdin --network e2e --name "$host" < "$token_file"
  env -u SSH_AUTH_SOCK HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci network sync e2e
  wait_tako_socket "$host"
  wait_tako_management_http "$host"
}

run_admin_recovery_checks() {
  local source="$TMP_ROOT/recovery-source"
  local host invitation client_home project deadline
  mkdir -p "$source"
  printf 'name = "admin-recovery"\n[envs.production]\nroute = "recovery.example.test"\nnetwork = "%s"\n' "$NETWORK_ID" > "$source/tako.toml"
  printf '%s' 'recovery-fixture-value' | HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" \
    "$TAKO_BIN" --ci --file "$source/tako.toml" secret set RECOVERY_TOKEN --env production
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$source/tako.toml" secret sync --env production
  for host in server-ubuntu server-alma; do
    if ssh_exec "$host" /usr/local/bin/tako-agent client invite "recovered-$host" >/dev/null 2>&1; then
      echo "Service account issued a recovery invitation" >&2
      return 1
    fi
    # Capture the token without logging it, as on a provider's root console.
    invitation=$(HOME="$HOME_DIR" ssh "${SSH_OPTS[@]}" "e2e-admin@$host" \
      sudo -n /usr/local/libexec/tako/tako-agent client invite "recovered-$host" --json | jq -er '.invitation')
    client_home="$TMP_ROOT/recovered-$host"
    project="$TMP_ROOT/recovered-project-$host"
    mkdir -p "$client_home" "$project"
    chmod 0700 "$client_home"
    cp "$source/tako.toml" "$project/tako.toml"
    printf '%s' "$invitation" | HOME="$client_home" TAKO_HOME="$client_home/tako" \
      "$TAKO_BIN" --ci network join --invitation-stdin
    unset invitation
    HOME="$client_home" TAKO_HOME="$client_home/tako" "$TAKO_BIN" --ci --json \
      network client list --network e2e > "$client_home/clients.json"
    jq -e --arg name "recovered-$host" \
      'any(.clients[]; .name == $name and .invited_by == "host recovery" and .access == "full")' \
      "$client_home/clients.json" >/dev/null
    # Materializing a fresh worktree exercises decryption with the new device's
    # wrapped key, without importing the original laptop's environment key.
    # Servers replicate membership and records on their own schedule, so a
    # device that just joined can reach a server that has not received the
    # secret yet. Retry like a person would until the peers converge.
    deadline=$((SECONDS + 60))
    while :; do
      HOME="$client_home" TAKO_HOME="$client_home/tako" "$TAKO_BIN" --ci \
        --file "$project/tako.toml" secret sync --env production
      HOME="$client_home" TAKO_HOME="$client_home/tako" "$TAKO_BIN" --ci --json \
        --file "$project/tako.toml" secret list > "$client_home/secrets.json"
      if jq -e 'any(.secrets[]; .name == "RECOVERY_TOKEN")' "$client_home/secrets.json" >/dev/null; then
        break
      fi
      if (( SECONDS >= deadline )); then
        echo "The recovered $host client never read the network's secret" >&2
        return 1
      fi
      sleep 2
    done
  done
  # The secret predates both joins. Reading it does not mean AlmaLinux
  # has received the Ubuntu membership yet. Wait before issuing one revoke.
  deadline=$((SECONDS + 60))
  while :; do
    HOME="$client_home" TAKO_HOME="$client_home/tako" "$TAKO_BIN" --ci --json \
      network client list --network e2e > "$client_home/clients.json"
    if jq -e 'any(.clients[]; .name == "recovered-server-ubuntu")' "$client_home/clients.json" >/dev/null; then
      break
    fi
    if (( SECONDS >= deadline )); then
      echo "The recovered AlmaLinux client never saw the Ubuntu client" >&2
      return 1
    fi
    sleep 2
  done
  HOME="$client_home" TAKO_HOME="$client_home/tako" "$TAKO_BIN" --ci \
    network client revoke recovered-server-ubuntu --network e2e
  HOME="$client_home" TAKO_HOME="$client_home/tako" "$TAKO_BIN" --ci network sync e2e
  HOME="$client_home" TAKO_HOME="$client_home/tako" "$TAKO_BIN" --ci --json \
    network client list --network e2e > "$client_home/clients.json"
  jq -e 'any(.clients[]; .name == "recovered-server-alma") and
    (all(.clients[]; .name != "recovered-server-ubuntu"))' "$client_home/clients.json" >/dev/null
  echo "Host recovery passed on Ubuntu and AlmaLinux"
}

# Each bucket gets its own ephemeral keys and S3 server. Trust only this
# run's CA in these disposable test machines, before starting S3 clients.
start_fixture_bucket() {
  local dir=$TMP_ROOT/$1 port=$2
  mkdir -p "$dir"
  printf 'name = "fixture-%s"\nruntime = "bun"\n[envs.development]\nstorages = { objects = "local" }\n' "$1" >"$dir/tako.toml"
  (cd "$dir" && exec "$TAKO_BIN" --ci run -- node "$WORKSPACE/e2e/docker/runner/object-storage.mjs" "$port") &
  for _ in {1..100}; do
    if [[ -s "$dir/credentials" ]]; then return; fi
    sleep 0.1
  done
  echo "Object storage fixture did not start" >&2
  exit 1
}

# Wait for SSH on all servers
ssh_wait server-ubuntu
ssh_wait server-alma

runner_ip=$(ssh_exec server-ubuntu 'echo "${SSH_CONNECTION%% *}"')
export NO_PROXY="${NO_PROXY:-},$runner_ip"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=tako-e2e \
  -keyout "$TMP_ROOT/ca.key" -out "$TMP_ROOT/ca.crt" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj /CN=tako-storage \
  -keyout "$TMP_ROOT/key.pem" -out "$TMP_ROOT/cert.csr" 2>/dev/null
openssl x509 -req -days 1 -in "$TMP_ROOT/cert.csr" -CA "$TMP_ROOT/ca.crt" \
  -CAkey "$TMP_ROOT/ca.key" -CAcreateserial -extfile <(echo "subjectAltName=IP:$runner_ip") \
  -out "$TMP_ROOT/cert.pem"
install -m644 "$TMP_ROOT/ca.crt" /usr/local/share/ca-certificates/tako-storage.crt
update-ca-certificates >/dev/null
ssh_admin server-ubuntu 'sudo tee /usr/local/share/ca-certificates/tako-storage.crt >/dev/null && sudo update-ca-certificates >/dev/null' <"$TMP_ROOT/ca.crt"
ssh_admin server-alma 'sudo tee /etc/pki/ca-trust/source/anchors/tako-storage.crt >/dev/null && sudo update-ca-trust' <"$TMP_ROOT/ca.crt"
start_fixture_bucket network 9443

# Exercise native enrollment and pinned HTTPS.
HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci network create e2e
NETWORK_ID=$(HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --json network list | jq -r '.networks[0].id')
ACTIVE_SERVERS=()
enroll_tako_server server-ubuntu
ACTIVE_SERVERS+=("server-ubuntu:gnu")
enroll_tako_server server-alma
ACTIVE_SERVERS+=("server-alma:gnu")

HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci network storage set --network e2e \
  --endpoint "https://$runner_ip:9443" --region us-east-1 --bucket tako-local --path-style \
  --credentials-stdin <"$TMP_ROOT/network/credentials"

# Perform remote maintenance using only the paired workstation's signed HTTPS access.
HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci network server drain server-ubuntu --network e2e --timeout 60
HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci network server resume server-ubuntu --network e2e

# Stage a workspace copy for the fixture. JS fixtures need a monorepo-style
# workspace; Go fixtures just need the SDK source for the replace directive.
mkdir -p "$(dirname "$PROJECT_DIR")"
cp -R "$FIXTURE_DIR" "$PROJECT_DIR"

if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/bun" ]]; then
  sibling_dir="$(dirname "$PROJECT_DIR")/unrequested-sibling"
  mkdir -p "$sibling_dir"
  printf '%s\n' '{"name":"unrequested-sibling","private":true}' > "$sibling_dir/package.json"
  printf '%s\n' 'repository input only' > "$JS_WORKSPACE_DIR/repository-only.txt"
  printf '%s\n' 'neighbor project input only' > "$sibling_dir/sibling-only.txt"
fi

if [[ -f "$PROJECT_DIR/go.mod" ]]; then
  # ── Go fixture setup ─────────────────────────────────────────────
  # Copy the Go SDK module so the fixture's replace directive resolves.
  mkdir -p "$JS_WORKSPACE_DIR/sdk/go"
  cp -R "$WORKSPACE/sdk/go/." "$JS_WORKSPACE_DIR/sdk/go/"
  (cd "$JS_WORKSPACE_DIR" && git init -q)
  # Keep the module replacement portable inside the Linux build context.
  sdk_relative=$(realpath --relative-to="$PROJECT_DIR" "$JS_WORKSPACE_DIR/sdk/go")
  sed -i "s|=> .*|=> $sdk_relative|" "$PROJECT_DIR/go.mod"
  (cd "$PROJECT_DIR" && go mod tidy 2>&1 || true)
else
  # ── JS fixture setup ─────────────────────────────────────────────
  # Stage a minimal JS monorepo copy so Bun workspace/catalog references resolve
  # like local dev before packaging the SDK used by the fixture.
  # Locked npm fixtures use the freshly built SDK as a local dependency.
  # Keep them out of the Bun workspace until that dependency exists.
  js_packages='["sdk/javascript"]'
  if [[ ! -f "$PROJECT_DIR/package-lock.json" ]]; then
    js_packages=$(jq --arg fixture "$FIXTURE_REL" '. + [$fixture]' <<< "$js_packages")
  fi
  jq --argjson packages "$js_packages" '.workspaces.packages = $packages' \
    "$WORKSPACE/package.json" > "$JS_WORKSPACE_DIR/package.json"
  if [[ -f "$WORKSPACE/bun.lock" ]]; then
    cp "$WORKSPACE/bun.lock" "$JS_WORKSPACE_DIR/bun.lock"
  fi
  mkdir -p "$JS_WORKSPACE_DIR/sdk"
  cp -R "$WORKSPACE/sdk/javascript" "$JS_WORKSPACE_DIR/sdk/javascript"
  rm -rf "$JS_WORKSPACE_DIR/sdk/javascript/node_modules" "$PROJECT_DIR/node_modules"
  # Ensure deploy uses this staged JS workspace as source root so Bun workspace
  # dependencies (for example tako.sh = workspace:*) resolve on the builder.
  (cd "$JS_WORKSPACE_DIR" && git init -q)
fi

if [[ -f "$PROJECT_DIR/package.json" ]]; then
  if ! command -v bun >/dev/null 2>&1; then
    echo "bun is required in the e2e runner image to build JS fixtures" >&2
    exit 1
  fi

  # Container build inputs do not inherit the runner environment.
  # Supply this disposable runner's network settings as explicit fixture vars.
  # Keep the committed fixture and the production environment boundary intact.
  bun - "$PROJECT_DIR/tako.toml" <<'JS'
import { readFileSync, writeFileSync } from "node:fs";
const path = process.argv[2];
let source = readFileSync(path, "utf8");
const config = Bun.TOML.parse(source);
const keys = ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy",
  "SSL_CERT_FILE", "CURL_CA_BUNDLE", "NODE_EXTRA_CA_CERTS", "BUN_CONFIG_MAX_HTTP_REQUESTS"];
// Compose reserves proxy and CA names for its own client, so a Compose
// fixture receives them prefixed and passes them to its build explicitly.
const name = key => (config.compose ? `E2E_${key}` : key);
const entries = keys
  .filter(key => process.env[key] && config.vars?.production?.[name(key)] === undefined)
  .map(key => `${name(key)} = ${JSON.stringify(process.env[key])}`).join("\n");
if (entries) {
  const section = /^\[vars\.production\][^\n]*$/m;
  source = section.test(source)
    ? source.replace(section, header => `${header}\n${entries}`)
    : `${source}\n[vars.production]\n${entries}\n`;
  writeFileSync(path, source);
}
JS

  (cd "$JS_WORKSPACE_DIR" && bun_install)
  (cd "$JS_WORKSPACE_DIR/sdk/javascript" && bun run build)

  SDK_SRC="$JS_WORKSPACE_DIR/sdk/javascript"
  if [[ -f "$PROJECT_DIR/package-lock.json" ]]; then
    # The generated images run npm ci against a locked local file dependency.
    # Only the SDK is built in the runner. Next builds in the image.
    mkdir -p "$PROJECT_DIR/tako-sdk"
    cp -R "$SDK_SRC/package.json" "$SDK_SRC/dist" "$PROJECT_DIR/tako-sdk/"
  else
    # A tarball gives Bun a package install with sibling dependency resolution.
    (cd "$SDK_SRC" && tar czf "$PROJECT_DIR/tako-sdk.tgz" --transform='s,^,package/,' package.json dist/)
    jq '.dependencies["tako.sh"] = "file:tako-sdk.tgz"' "$PROJECT_DIR/package.json" > "$PROJECT_DIR/package.json.tmp"
    mv "$PROJECT_DIR/package.json.tmp" "$PROJECT_DIR/package.json"
    # Refresh the staged workspace lockfile for the local SDK tarball.
    (cd "$PROJECT_DIR" && bun_install)
  fi
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/channels-workflows" ]]; then
    HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" gen
  fi
fi

ARCH_RAW=$(uname -m)
TARGET_ARCH="x86_64"
if [[ "$ARCH_RAW" == "aarch64" || "$ARCH_RAW" == "arm64" ]]; then
  TARGET_ARCH="aarch64"
fi

# Deploy test targets
SERVERS=("${ACTIVE_SERVERS[@]}")

ROUTE_HOST=$(detect_route_host "$PROJECT_DIR/tako.toml" "production")
if [[ -z "$ROUTE_HOST" ]]; then
  echo "Could not resolve production route host from $PROJECT_DIR/tako.toml" >&2
  exit 1
fi
APP_NAME=$(detect_app_name "$PROJECT_DIR/tako.toml")
if [[ -z "$APP_NAME" ]]; then
  echo "Could not resolve app name from $PROJECT_DIR/tako.toml" >&2
  exit 1
fi

if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/node" ]]; then
  start_fixture_bucket uploads 9444
  mapfile -t keys <"$TMP_ROOT/uploads/credentials"
  bind_fixture_target "$PROJECT_DIR/tako.toml" server-ubuntu
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" \
    storage add uploads --env production --provider s3 --bucket tako-local --force-path-style \
    --endpoint "https://$runner_ip:9444" --region us-east-1 --access-key-id "${keys[0]}" --secret-access-key "${keys[1]}"
  unset keys
fi
seed_fixture_secrets
DATABASE_SERVER=${SERVERS[0]%%:*}

if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/bun" ]]; then
  # Publish on the first server while the second network agent is offline.
  # The later deploy and secret check on the second server require it to catch up.
  replica_host=${SERVERS[1]%%:*}
  bind_fixture_target "$PROJECT_DIR/tako.toml" "$DATABASE_SERVER"
  ssh_admin "$replica_host" sudo -n systemctl stop tako-network-agent.service
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" secret sync --env production
  ssh_admin "$replica_host" sudo -n systemctl start tako-network-agent.service
  wait_tako_management_http "$replica_host"
  for entry in "${SERVERS[@]}"; do
    block_native_fixture_egress "${entry%%:*}"
  done
fi

for entry in "${SERVERS[@]}"; do
  server="${entry%%:*}"
  libc="${entry##*:}"

  echo "=== Testing deploy on $server ($libc) ==="

  bind_fixture_target "$PROJECT_DIR/tako.toml" "$server"
  if [[ "$server" == "$DATABASE_SERVER" ]]; then
    create_fixture_databases "$server"
  fi

  DEPLOY_LOG="$TMP_ROOT/deploy-${server}.log"

  if ! HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --file "$PROJECT_DIR/tako.toml" deploy --env production --yes --verbose >"$DEPLOY_LOG" 2>&1; then
    cat "$DEPLOY_LOG" >&2 || true
    echo "--- tako-server log from $server ---" >&2
    ssh_exec "$server" "cat /tmp/tako-server.log 2>/dev/null | tail -50" >&2 || true
    exit 1
  fi
  cat "$DEPLOY_LOG"

  # Check before any app traffic could trigger a cold start.
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/channels-workflows" ]]; then
    lifecycle_host "$server" warm "$APP_NAME/production"
  fi
  CURRENT_LINK=$(resolve_current_release_link "$server" || true)

  if [[ -z "$CURRENT_LINK" ]]; then
    echo "Failed to resolve deployed release symlink on $server" >&2
    exit 1
  fi
  CURRENT_VERSION=$(basename "$CURRENT_LINK")

  if ! ssh_exec "$server" "test -f '$CURRENT_LINK/app.json'" >/dev/null 2>&1; then
    echo "Missing app.json under $CURRENT_LINK on $server" >&2
    exit 1
  fi

  APP_RELEASE_DIR=$(verify_image_release_layout "$server" "$CURRENT_LINK")
  if [[ -f "$PROJECT_DIR/Dockerfile" ]]; then
    source_entry=$(ssh_exec "$server" "find '$CURRENT_LINK' \( -name Dockerfile -o -name tako.toml -o -name tako-sdk.tgz -o -name tako-sdk -o -name node_modules -o -name server.ts -o -name index.ts \) -print -quit")
    [[ -z "$source_entry" ]] || { echo "Container release included a build input: $source_entry" >&2; exit 1; }
  fi

  run_universal_http_checks "$server" "$ROUTE_HOST" "$APP_RELEASE_DIR"
  run_secret_checks "$server" "$ROUTE_HOST"
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/bun" ]]; then
    post_route_json "$server" "$ROUTE_HOST" /cache '{}' "Server-owned cache"
    run_bun_image_lifecycle_checks "$server" "$ROUTE_HOST" "$CURRENT_VERSION"
  fi
  if [[ "$FIXTURE_REL" == "e2e/fixtures/go/basic" ]]; then
    run_go_image_rollback_check "$server" "$ROUTE_HOST" "$CURRENT_VERSION"
  fi
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/node" ]]; then
    run_object_storage_checks "$server" "$ROUTE_HOST"
  fi
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/channels-workflows" ]]; then
    run_channels_workflows_checks "$server" "$ROUTE_HOST"
    run_lifecycle_checks "$server" "$ROUTE_HOST" standalone
    run_run_signal_checks "$server" "$ROUTE_HOST"
    cp /workspace/e2e/shared-channels.ts "$PROJECT_DIR/check-shared-channels.ts"
    (cd "$PROJECT_DIR" && bun check-shared-channels.ts "$server" "$ROUTE_HOST")
    run_network_primitive_checks "$server"
    run_store_checks "$server" "$ROUTE_HOST"
    run_database_checks "$server" "$ROUTE_HOST"
  fi
  run_cli_post_deploy_checks "$server" "$APP_NAME" "$ROUTE_HOST" "$CURRENT_VERSION"
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/node" ]]; then
    run_pruned_container_cold_start_check "$server" "$ROUTE_HOST"
  fi
  if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/bun" ]]; then
    run_archive_rollback_checks "$server" "$ROUTE_HOST" "$CURRENT_VERSION"
  fi
  if [[ "$FIXTURE_REL" == "examples/compose/bun-redis" ]]; then
    run_compose_lifecycle_checks "$server" "$ROUTE_HOST" "$CURRENT_VERSION"
  fi
  if [[ "$FIXTURE_REL" == "e2e/fixtures/compose/sdk" ]]; then
    run_compose_sdk_checks "$server" "$ROUTE_HOST" "$CURRENT_VERSION"
  fi

  echo "=== $server passed ==="
done

if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/bun" && "${#SERVERS[@]}" -gt 1 ]]; then
  echo "Checking that a multi-server image release runs its hook once"
  multi_servers=()
  for target in "${SERVERS[@]}"; do multi_servers+=("${target%%:*}"); done
  bind_fixture_target "$PROJECT_DIR/tako.toml" "${multi_servers[@]}"
  printf '%s\n' multi > "$PROJECT_DIR/migrations/input.txt"
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  hook_runs=0
  for server in "${multi_servers[@]}"; do
    status=$(fetch_route_path "$server" "$ROUTE_HOST" /release-check "$TMP_ROOT/multi-headers" "$TMP_ROOT/multi-body")
    [[ "$status" == 200 && "$(cat "$TMP_ROOT/multi-body")" == multi ]]
    status=$(fetch_route_path "$server" "$ROUTE_HOST" /hook-check "$TMP_ROOT/multi-headers" "$TMP_ROOT/multi-body")
    [[ "$status" == 200 ]]
    if [[ "$(cat "$TMP_ROOT/multi-body")" == multi ]]; then hook_runs=$((hook_runs + 1)); fi
  done
  [[ "$hook_runs" == 1 ]]

  echo "Checking multi-server rollback without repeating the release hook"
  multi_version=$(basename "$(resolve_current_release_link "${multi_servers[0]}")")
  printf '%s\n' after-multi > "$PROJECT_DIR/migrations/input.txt"
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" deploy --env production --yes
  for server in "${multi_servers[@]}"; do
    assert_release_response "$server" "$ROUTE_HOST" after-multi
    status=$(fetch_route_path "$server" "$ROUTE_HOST" /hook-check "$TMP_ROOT/multi-headers" "$TMP_ROOT/hook-before-$server")
    [[ "$status" == 200 ]]
  done
  HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" "$TAKO_BIN" --ci --file "$PROJECT_DIR/tako.toml" release rollback "$multi_version" --env production --yes
  for server in "${multi_servers[@]}"; do
    assert_release_response "$server" "$ROUTE_HOST" multi
    status=$(fetch_route_path "$server" "$ROUTE_HOST" /hook-check "$TMP_ROOT/multi-headers" "$TMP_ROOT/multi-body")
    [[ "$status" == 200 && "$(cat "$TMP_ROOT/multi-body")" == "$(cat "$TMP_ROOT/hook-before-$server")" ]]
  done
fi

if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/channels-workflows" ]]; then
  cp "$WORKSPACE/e2e/broker-channel-replay.ts" "$PROJECT_DIR/check-broker-replay.ts"
  (cd "$PROJECT_DIR" && HOME="$HOME_DIR" TAKO_HOME="$TAKO_HOME" \
    bun check-broker-replay.ts "$TAKO_BIN" "$ROUTE_HOST" "$DATABASE_SERVER" "${SERVERS[1]%%:*}")
  system_service_snapshot > "$TMP_ROOT/system-services.after"
  if ! cmp -s "$TMP_ROOT/system-services.before" "$TMP_ROOT/system-services.after"; then
    echo "A system service restarted during application or server recovery" >&2
    exit 1
  fi
fi

if [[ "$FIXTURE_REL" == "e2e/fixtures/javascript/tanstack-start" ]]; then
  run_admin_recovery_checks
fi

TESTED_SERVERS=$(printf '%s\n' "${SERVERS[@]}" | cut -d: -f1 | tr '\n' ' ')
echo "E2E deploy test passed for $FIXTURE_REL on${TESTED_SERVERS:+ $TESTED_SERVERS}"
