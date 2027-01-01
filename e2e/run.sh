#!/usr/bin/env bash
set -euo pipefail

FIXTURE=${1:-e2e/fixtures/javascript/tanstack-start}
REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
COMPOSE_FILE="$REPO_ROOT/e2e/docker/compose.yml"
PROJECT_NAME="${E2E_PROJECT_NAME:-tako-e2e}"
E2E_BIN_DIR="${E2E_BIN_DIR:-$REPO_ROOT/.e2e-bin}"
if [[ "$E2E_BIN_DIR" != /* ]]; then
  E2E_BIN_DIR="$REPO_ROOT/$E2E_BIN_DIR"
fi
E2E_BIN_STAMP_FILE="$E2E_BIN_DIR/.build-stamp"
E2E_CARGO_TARGET_DIR="$E2E_BIN_DIR/build-target"
GLIBC_BUILDER_IMAGE="tako-e2e-builder-glibc"
# CI or constrained local engines can reuse already-built test artifacts.
E2E_USE_PREBUILT="${E2E_USE_PREBUILT:-0}"
COMPOSE=(docker compose -p "$PROJECT_NAME" -f "$COMPOSE_FILE")
BUILD_TRUST=()
RUN_TRUST=()
TRUST_OVERRIDE=""
CACHE_OVERRIDE=""
export E2E_PROXY_CA="${E2E_PROXY_CA:-${CODEX_PROXY_CERT:-}}"
if [[ -n "$E2E_PROXY_CA" ]]; then
  test -s "$E2E_PROXY_CA"
  BUILD_TRUST=(--secret "id=proxy_ca,src=$E2E_PROXY_CA")
  RUN_TRUST=(--mount "type=bind,src=$E2E_PROXY_CA,dst=/run/e2e-proxy-ca.pem,readonly" --env CARGO_HTTP_CAINFO=/run/e2e-proxy-ca.pem --env CURL_CA_BUNDLE=/run/e2e-proxy-ca.pem)
  TRUST_OVERRIDE=$(mktemp)
  cat > "$TRUST_OVERRIDE" <<'YAML'
services:
  image-builder:
    environment:
      SSL_CERT_FILE: /etc/e2e-proxy-ca.pem
    volumes:
      - ${E2E_PROXY_CA}:/etc/e2e-proxy-ca.pem:ro
  server-ubuntu: &trusted
    build:
      secrets: [proxy_ca]
    volumes:
      - ${E2E_PROXY_CA}:/etc/tako-e2e-proxy-ca.pem:ro
    environment:
      SSL_CERT_FILE: /etc/tako-e2e-proxy-ca.pem
      CURL_CA_BUNDLE: /etc/tako-e2e-proxy-ca.pem
      NODE_EXTRA_CA_CERTS: /etc/tako-e2e-proxy-ca.pem
  server-alma: *trusted
  runner: *trusted
secrets:
  proxy_ca:
    file: ${E2E_PROXY_CA}
YAML
  COMPOSE+=(-f "$TRUST_OVERRIDE")
fi
if [[ -n "${E2E_BUN_CACHE_DIR:-}" ]]; then
  export E2E_BUN_CACHE_DIR
  test -d "$E2E_BUN_CACHE_DIR"
  CACHE_OVERRIDE=$(mktemp)
  cat > "$CACHE_OVERRIDE" <<'YAML'
services:
  runner:
    environment:
      BUN_INSTALL_CACHE_DIR: /opt/e2e/bun-cache
    volumes:
      - ${E2E_BUN_CACHE_DIR}:/opt/e2e/bun-cache
YAML
  COMPOSE+=(-f "$CACHE_OVERRIDE")
fi

current_e2e_build_stamp() {
  local arch inputs_hash
  local -a binary_inputs=(
    Cargo.lock Cargo.toml .cargo/config.toml e2e/run.sh e2e/docker/builder scripts/build-roka.sh scripts/fetch-roka.sh release
    tako ':(glob)tako-*/**' vendor
    scripts/install-tako-server.sh presets website/docs sdk/javascript/skills
  )
  arch=$(uname -m)
  inputs_hash=$(
    git -C "$REPO_ROOT" ls-files -coz --exclude-standard -- "${binary_inputs[@]}" |
      sort -zu |
      while IFS= read -r -d '' path; do
        printf '%s\0' "$path"
        if [[ -f "$REPO_ROOT/$path" ]]; then
          git -C "$REPO_ROOT" hash-object "$path"
        else
          printf 'deleted\n'
        fi
      done | git -C "$REPO_ROOT" hash-object --stdin
  )
  printf '%s-%s\n' "$arch" "$inputs_hash"

}

remove_fixture() {
  local remaining
  "${COMPOSE[@]}" down --volumes --remove-orphans || return 1
  # Compose can warn about an in-use volume and still exit successfully.
  remaining=$(docker volume ls --quiet --filter "label=com.docker.compose.project=$PROJECT_NAME") || return 1
  if [[ -n "$remaining" ]]; then
    printf 'E2E project volumes still in use after teardown:\n%s\n' "$remaining" >&2
    return 1
  fi
}

cleanup() {
  local exit_code=$?
  if [[ $exit_code -ne 0 ]]; then
    for server in server-ubuntu server-alma; do
      "${COMPOSE[@]}" exec -T "$server" sh -c '
        uid=$(id -u tako)
        systemctl --no-pager --failed || true
        journalctl --no-pager --lines=80 -u "user@$uid.service" -u "user-runtime-dir@$uid.service" -u tako-runtime-ready.service || true
        journalctl --no-pager --lines=80 --user-unit=roka-runtime.service --user-unit=roka-runtime-network.service --user-unit=roka-runtime-anchor.service || true
        systemctl --no-pager --full status e2e-install.service tako-pairing.service tako-pairing-complete.service tako-network-agent.service tako-network.service tako-agent.service tako-proxy.service || true
        journalctl --no-pager --lines=100 -u e2e-install.service -u tako-pairing.service -u tako-pairing-complete.service -u tako-network-agent.service -u tako-network.service || true
        journalctl --no-pager --lines=50 -u tako-agent.service --grep="restor|Workflow store|Failed to start workflows|Started workflows" || true
        if [ -f /tmp/tako-server.log ]; then tail -100 /tmp/tako-server.log; fi
      ' || true
    done
    "${COMPOSE[@]}" logs --no-color --tail=200 server-ubuntu server-alma runner image-builder || true
    "${COMPOSE[@]}" exec -T image-builder df -h /var/lib/docker || true
  fi
  if [[ $exit_code -ne 0 && "${E2E_KEEP_FAILED:-0}" == 1 ]]; then
    echo "Keeping failed E2E servers for inspection (E2E_KEEP_FAILED=1)." >&2
  elif ! remove_fixture; then
    echo "Failed to remove disposable E2E project $PROJECT_NAME" >&2
    if [[ $exit_code -eq 0 ]]; then exit_code=1; fi
  fi
  if [[ -n "$TRUST_OVERRIDE" ]]; then rm -f "$TRUST_OVERRIDE"; fi
  if [[ -n "$CACHE_OVERRIDE" ]]; then rm -f "$CACHE_OVERRIDE"; fi
  exit "$exit_code"
}
trap cleanup EXIT

export E2E_BIN_DIR

cd "$REPO_ROOT"

EXPECTED_E2E_BIN_STAMP=$(current_e2e_build_stamp)

# Build Linux binaries when missing or stale for the current checkout.
if [[ "$E2E_USE_PREBUILT" != 1 ]] && { [[ ! -f "$E2E_BIN_DIR/glibc/tako" ]] || [[ ! -x "$E2E_BIN_DIR/glibc/tako-network" ]] || [[ ! -x "$E2E_BIN_DIR/glibc/roka" ]] || [[ ! -x "$E2E_BIN_DIR/glibc/roka-runtime" ]] || [[ ! -x "$E2E_BIN_DIR/glibc/roka-run" ]] || [[ ! -f "$E2E_BIN_STAMP_FILE" ]] || [[ "$(cat "$E2E_BIN_STAMP_FILE" 2>/dev/null)" != "$EXPECTED_E2E_BIN_STAMP" ]]; }; then
  echo "Building fresh E2E binaries at $E2E_BIN_DIR..."
  mkdir -p "$E2E_BIN_DIR/glibc" "$E2E_CARGO_TARGET_DIR"

  docker build \
    --build-arg HTTP_PROXY --build-arg HTTPS_PROXY --build-arg NO_PROXY \
    ${BUILD_TRUST[@]+"${BUILD_TRUST[@]}"} \
    --file e2e/docker/builder/glibc.Dockerfile \
    --tag "$GLIBC_BUILDER_IMAGE" \
    .
  docker run --rm \
    ${RUN_TRUST[@]+"${RUN_TRUST[@]}"} \
    --env HTTP_PROXY --env HTTPS_PROXY --env NO_PROXY \
    --env CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
    --env CARGO_TARGET_DIR=/e2e-target \
    --env TAKO_BUILD_SHA="$(git rev-parse HEAD 2>/dev/null || true)" \
    --volume "$REPO_ROOT:/workspace" \
    --volume "$E2E_CARGO_TARGET_DIR:/e2e-target" \
    --volume tako-e2e-cargo-git:/usr/local/cargo/git \
    --volume tako-e2e-cargo-registry:/usr/local/cargo/registry \
    --workdir /workspace \
    "$GLIBC_BUILDER_IMAGE" \
    sh -ec 'sh scripts/build-roka.sh && exec cargo build "$@"' sh \
      -p tako-server -p tako-network-helper -p tako-cli \
      --bin tako --bin tako-dev-server --bin tako-agent --bin tako-proxy --bin tako-image-worker --bin tako-runtime --bin tako-network --bin tako-provision --bin tako-updater \
      --locked --release
  cp "$E2E_CARGO_TARGET_DIR/release/tako" \
     "$E2E_CARGO_TARGET_DIR/release/tako-dev-server" \
     "$E2E_CARGO_TARGET_DIR/release/tako-agent" \
     "$E2E_CARGO_TARGET_DIR/release/tako-image-worker" \
     "$E2E_CARGO_TARGET_DIR/release/tako-proxy" \
     "$E2E_CARGO_TARGET_DIR/release/tako-updater" \
     "$E2E_CARGO_TARGET_DIR/release/tako-provision" \
     "$E2E_CARGO_TARGET_DIR/release/tako-runtime" \
     "$E2E_CARGO_TARGET_DIR/release/tako-network" \
     "$E2E_CARGO_TARGET_DIR/release/roka" \
     "$E2E_CARGO_TARGET_DIR/release/roka-runtime" \
     "$E2E_CARGO_TARGET_DIR/release/roka-run" \
     "$E2E_BIN_DIR/glibc/"

  chmod +x "$E2E_BIN_DIR/glibc/"* 2>/dev/null || true
  printf '%s\n' "$EXPECTED_E2E_BIN_STAMP" > "$E2E_BIN_STAMP_FILE"
fi

remove_fixture
if [[ "$E2E_USE_PREBUILT" == 1 ]]; then
  for binary in tako tako-dev-server tako-agent tako-proxy tako-image-worker tako-runtime tako-network tako-provision tako-updater roka roka-runtime roka-run; do
    test -x "$E2E_BIN_DIR/glibc/$binary"
  done
  for service in server-ubuntu server-alma runner; do
    docker image inspect "$PROJECT_NAME-$service" >/dev/null
  done
else
  "${COMPOSE[@]}" build server-ubuntu server-alma runner
fi
"${COMPOSE[@]}" run --rm --no-deps --entrypoint sh runner \
  -c "rm -f /opt/e2e/keys/id_ed25519 /opt/e2e/keys/id_ed25519.pub && ssh-keygen -t ed25519 -N '' -f /opt/e2e/keys/id_ed25519 -q"
"${COMPOSE[@]}" up -d --force-recreate server-ubuntu server-alma
# Generated runtime images and user Dockerfiles use the same client-side builder.
"${COMPOSE[@]}" up -d --wait image-builder
"${COMPOSE[@]}" exec -T image-builder docker --host=unix:///builder/docker.sock info --format 'E2E builder storage driver: {{.Driver}}'
"${COMPOSE[@]}" run --rm runner "$FIXTURE"
