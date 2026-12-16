set working-directory := ".."

ARTIFACTS_DIR := "dist"

tako:
    cargo build -p tako --bin tako --release

_require-zigbuild:
    @if ! command -v cargo-zigbuild >/dev/null 2>&1; then \
        echo "error: cargo-zigbuild is required (install: cargo install cargo-zigbuild)" >&2; \
        echo "       also install zig: brew install zig (macOS) or pip3 install ziglang" >&2; \
        exit 1; \
    fi

tako-linux: _require-zigbuild
    mkdir -p {{ ARTIFACTS_DIR }}
    rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu 2>/dev/null || true
    cargo zigbuild -p tako --bin tako --bin tako-dev-server --release --target x86_64-unknown-linux-gnu
    cargo zigbuild -p tako --bin tako --bin tako-dev-server --release --target aarch64-unknown-linux-gnu
    cp target/x86_64-unknown-linux-gnu/release/tako {{ ARTIFACTS_DIR }}/tako-linux-x86_64
    cp target/x86_64-unknown-linux-gnu/release/tako-dev-server {{ ARTIFACTS_DIR }}/tako-dev-server-linux-x86_64
    cp target/aarch64-unknown-linux-gnu/release/tako {{ ARTIFACTS_DIR }}/tako-linux-aarch64
    cp target/aarch64-unknown-linux-gnu/release/tako-dev-server {{ ARTIFACTS_DIR }}/tako-dev-server-linux-aarch64
    @echo "Built binaries:"
    ls -la {{ ARTIFACTS_DIR }}/tako-linux-* {{ ARTIFACTS_DIR }}/tako-dev-server-linux-*

# Build the server, rootless runtime and privileged network helper.
# arch: x86_64 | aarch64
tako-server arch: _require-zigbuild
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p {{ ARTIFACTS_DIR }}
    case "{{ arch }}" in x86_64|aarch64) ;; *) echo "Invalid arch '{{ arch }}' (expected: x86_64 or aarch64)" >&2; exit 1 ;; esac
    target="{{ arch }}-unknown-linux-gnu"
    rustup target add "$target" 2>/dev/null || true
    cargo zigbuild -p tako-server -p tako-network-helper --release --target "$target"
    # The seccomp compiler must execute on the target Linux architecture.
    if [[ "$(uname -s)-$(uname -m)" == "Linux-{{ arch }}" ]]; then
        sh scripts/build-tako-run.sh --target-dir "target/$target"
    else
        case "{{ arch }}" in x86_64) platform=linux/amd64 ;; aarch64) platform=linux/arm64 ;; esac
        builder="tako-run-builder-{{ arch }}"
        docker build --platform "$platform" -f e2e/docker/builder/glibc.Dockerfile -t "$builder" .
        docker run --rm --platform "$platform" -v "$PWD:/workspace:ro" -v "$PWD/target/$target:/out" \
          "$builder" sh scripts/build-tako-run.sh --target-dir /out
    fi
    cp "target/$target/release/tako-server" "{{ ARTIFACTS_DIR }}/tako-server-linux-{{ arch }}-glibc"
    name="tako-server-linux-{{ arch }}-glibc.tar.zst"
    tar -cf - -C "target/$target/release" tako-server tako-network-helper tako-run | zstd -f -o "{{ ARTIFACTS_DIR }}/$name"
    cd "{{ ARTIFACTS_DIR }}"
    if command -v sha256sum >/dev/null; then
        sha256sum "$name" > "$name.sha256"
    else
        shasum -a 256 "$name" > "$name.sha256"
    fi
    echo "Built server archive {{ ARTIFACTS_DIR }}/$name"

tako-server-all: _require-zigbuild
    for arch in x86_64 aarch64; do \
        just build::tako-server "$arch" || exit 1; \
    done
