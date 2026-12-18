# tako-builder

A native, daemonless Linux OCI image builder for Tako. It replaces Docker/Buildx
on deploy clients for single-image and production Compose builds without a
daemon, Docker, containerd, or BuildKit.

> Status: native builder is the default production build path on Linux. Other
> hosts automatically fall back to Docker/Buildx; `TAKO_BUILDER=docker` forces
> the fallback and `TAKO_BUILDER=native` forces the native path. The macOS
> Linux-VM execution layer is not wired in this tree yet.

## What works

- Dockerfile parser: multi-stage `FROM` (registry refs, digests, scratch,
  previous stages/named contexts), `ARG`, `ENV`, `WORKDIR`, `COPY`
  (`--from` stage/named context/external image, `--chown` numeric or
  `/etc/passwd`/`/etc/group` names, `--chmod`, globs, JSON/shell forms,
  symlinks, hardlinks), `ADD` local copies and local tar archive
  extraction (plain/gzip/zstd), `RUN` (shell/JSON, `--network=none`,
  `--mount=type=cache|bind|tmpfs|secret`), `LABEL`, `USER` (build-time uid/gid
  and metadata), `EXPOSE`, `VOLUME`, `STOPSIGNAL`, `SHELL`, `CMD`,
  `ENTRYPOINT`, `ONBUILD`, `HEALTHCHECK`, and `RUN`/`COPY`/`ADD`
  heredocs.
- `.dockerignore` and `<Dockerfile>.dockerignore` with negation, `**`, globs.
- OCI registry pull and push: Docker Hub shorthand, other registries,
  multi-arch manifest lists, digest pins, bearer/basic auth, Docker config
  auths/credential helpers, concurrent verified blob downloads,
  content-addressed cache, bounded-memory OCI blob uploads, multi-platform
  index publication.
- Linux execution: user/mount/PID/UTS/IPC/network namespaces, pivot_root,
  proc/dev/hosts/resolv, overlayfs lower-layer cache, plain-extraction
  fallback, read-only bind mounts, per-id flocked cache mounts, file mounts
  for build secrets.
- Deterministic layers (epoch mtimes) and reproducible config/layer IDs.
- RUN cache keyed by ancestry, argv, env, cwd, network, uid/gid, mount config
  and secret content hashes. Cache hits skip rootfs materialization.
- Outputs: OCI layout, Docker-save archive, and Tako release bundle
  (`images/<config-id>.tar`) written directly without recompressing base layers.
- Tako production Compose builds and publication (native path):
  Compose build interpolation (`${VAR}`, `${VAR:-default}`, `${VAR:?err}`, `$$`),
  per-service build contexts/Dockerfiles/args/target/labels/platforms,
  `dockerfile_inline`, local `additional_contexts`, service build contexts,
  build secrets, shared-build deduplication, dependency ordering, multi-image
  Tako bundle packaging and multi-platform service repository publication.
- `tako build --push` uses the native builder when selected; Docker/Buildx
  remains the fallback host path.
- Linux rootless: non-root CLI/helper automatically re-execs under
  `unshare --map-auto --map-root-user --mount --propagation private` when
  util-linux `unshare` and subuid/subgid ranges are available.
- RUN safety: per-RUN timeout (default 1800 s, `--run-timeout 0` disables),
  child process-tree death signals, cached-layer digest verification, a
  seccomp syscall deny-list, and optional RUN output capture with failure tails.
- Resource limits: best-effort cgroup v2 memory (default 75% of host RAM),
  PID count (default 4096), and optional CPU quota for RUN steps on hosts with
  writable cgroup controllers. Env overrides: `TAKO_BUILDER_RUN_MEMORY_BYTES`,
  `TAKO_BUILDER_RUN_PIDS`, and `TAKO_BUILDER_RUN_CPUS` (`0` disables).
- Cache maintenance: stale workspaces and unreferenced blobs are pruned, and
  base lower trees/cache mounts are evicted least-recently-used under a size
  budget (`TAKO_BUILDER_CACHE_MAX_BYTES`, default 10 GiB).
- Disk guard: builds fail clearly when free space on the builder store or RUN
  workspace drops below `TAKO_BUILDER_MIN_FREE_BYTES` (default 512 MiB; `0`
  disables).
- Default selection: a Linux host whose user/mount namespace probe succeeds
  (root or rootless `unshare`) uses the native builder when the target
  architecture matches the host or binfmt emulation is registered; otherwise
  Docker/Buildx fallback. `TAKO_BUILDER` overrides selection.

## Not yet covered

- macOS execution: runs inside a lighter-derived lightweight Linux VM
  (Hypervisor.framework) on Apple Silicon/macOS 15+; fallback to Docker on
  other Macs. The VM integration itself is not implemented in this prototype.
- Cross-architecture builds (e.g. building `linux/amd64` on arm64) need
  Rosetta/QEMU binfmt; when emulation is not registered, Tako falls back to
  Docker for that foreign platform.
- `tako dev` Compose still uses Docker Compose.
- Dockerfile gaps: remote `ADD` and uncommon BuildKit flags such as
  `COPY --link/--parents/--exclude` or advanced mount options.
- Parallelism across independent Compose services/stages and full e2e
  matrix coverage remain.

## Usage

```sh
# standalone
TAKO_BUILDER_STORE=/tmp/tako-store cargo run -p tako-builder -- \
  build path/to/context --platform linux/arm64 \
  --docker-tar /tmp/image.tar --tag app:dev

# build and push
TAKO_BUILDER_STORE=/tmp/tako-store cargo run -p tako-builder -- \
  build path/to/context --platform linux/arm64 \
  --push ghcr.io/org/app:dev

# native builder is the default on capable Linux hosts; force either path with:
TAKO_BUILDER=native tako deploy
TAKO_BUILDER=docker tako deploy
```

Library entry point: `tako_builder::{BuildOptions, build}` and
`export_tako_bundle`. Relevant store env: `TAKO_BUILDER_STORE` (default
`$XDG_CACHE_HOME/tako/builder`). Diagnostic trace: `TAKO_BUILDER_TRACE=1`.
Legacy `TAKO_NATIVE_BUILDER=1` still forces the native path for tests.

## Layout

- `src/dockerfile.rs`, `src/plan.rs` — Dockerfile parsing and stage planning.
- `src/registry.rs` — registry auth/resolution/downloading.
- `src/exec.rs` — namespace/mount/pivot_root execution and RUN capture.
- `src/unpack.rs`, `src/layer.rs`, `src/tarwrite.rs`, `src/copy.rs` — layer
  extraction, filesystem diffing, deterministic tar building and COPY.
- `src/builder.rs` — build engine, cache, overlay materialization, mounts.
- `src/output.rs` — OCI/Docker/Tako bundle export.
- Tako integration lives in `tako-compose/src/client/native.rs` (Compose planner)
  and `tako/src/commands/deploy/images/container.rs` (deploy staging switch).