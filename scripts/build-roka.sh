#!/bin/sh
# Build the pinned Roka release natively for the server architecture.
# Source builds preserve Tako's glibc 2.31 compatibility. The builder's
# libseccomp predates syscalls in Roka's policy, so link a pinned version
# into the build script only, leaving no runtime library dependency.
set -eu
cd "$(dirname "$0")/.."
target_dir=${1:-${CARGO_TARGET_DIR:-target}}
mkdir -p "$target_dir"
target_dir=$(cd "$target_dir" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
mkdir "$scratch/roka"
sh scripts/fetch-roka.sh "$scratch/roka" >&2
(
  cd "$scratch"
  curl -fsSL --retry 3 -o src.tar.gz https://github.com/seccomp/libseccomp/releases/download/v2.6.0/libseccomp-2.6.0.tar.gz
  echo '83b6085232d1588c379dc9b9cae47bb37407cf262e6e74993c61ba72d2a784dc  src.tar.gz' | sha256sum -c -
  tar -xzf src.tar.gz
  cd libseccomp-2.6.0
  ./configure --prefix="$scratch" --disable-shared --enable-static
  make -j4
  make install
) >&2
export LIBSECCOMP_LIB_PATH="$scratch/lib" LIBSECCOMP_LINK_TYPE=static
cd "$scratch/roka"
cargo build --locked --release --target-dir "$target_dir" \
  -p roka -p roka-oci -p roka-run --bin roka --bin roka-runtime --bin roka-run
