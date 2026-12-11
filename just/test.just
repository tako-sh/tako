set working-directory := ".."

default: all

all: workspace sdk sdk-go cli e2e

# Fast unit tests only (no heavy integration tests) — suitable for pre-commit
unit: unit-rust unit-js unit-go

unit-rust:
    #!/usr/bin/env bash
    set -euo pipefail
    # Git fixtures must discover their own repository when run from a commit hook.
    unset $(git rev-parse --local-env-vars)
    # Private state rejects symlink ancestors, including macOS's /var alias.
    TMPDIR=$(cd "${TMPDIR:-/tmp}" && pwd -P)
    export TMPDIR
    cargo test --workspace --lib --bins
    cargo test -p tako-cli --test cli_integration

unit-js:
    bun run --filter 'tako.sh' build
    bun test --cwd sdk/javascript

unit-go:
    go test ./...
    cd sdk/go && go test ./...

workspace:
    cargo test --workspace

# Hosted database engine, protocol, and HTTP tests.
database:
    cargo test --locked -p tako-db

# Continuous database backups: capture, upload, restore, and retention.
terse:
    cargo test --locked -p tako-backup
    cargo test --locked --manifest-path vendor/terse-litestream/Cargo.toml

# Reproduce a storage history workload; omit the seed to run the built-in corpus.
histories seed="":
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "{{ seed }}" ]; then
        export TAKO_TEST_HISTORY_SEED="{{ seed }}"
    fi
    cargo test --locked -p tako-channels -p tako-workflows --lib histor -- --nocapture

sdk:
    bun run --filter 'tako.sh' build
    bun run --filter 'tako.sh' typecheck
    bun test --cwd sdk/javascript

sdk-go:
    go test ./...
    cd sdk/go && go test ./...
    for dir in examples/go/*/; do echo "Building $dir..." && (cd "$dir" && go build -o /dev/null .); done

cli:
    cargo build -p tako-network --example cli-fixture
    cargo build -p tako-cli --bin tako
    TAKO_BIN="$(pwd)/target/debug/tako" bun test --cwd e2e/cli

# Set CORROSION_BIN to Tako's checksum-verified Corrosion executable.
corrosion:
    python3 e2e/network/corrosion-state.py

e2e fixture="":
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "{{ fixture }}" ]; then
        ./e2e/run.sh "{{ fixture }}"
    else
        for fixture in $(find e2e/fixtures -mindepth 3 -maxdepth 3 -type f -name tako.toml -exec dirname {} \; | sort); do
            ./e2e/run.sh "$fixture"
        done
        ./e2e/run.sh examples/compose/bun-redis
    fi
