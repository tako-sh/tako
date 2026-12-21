# tako-builder

A native, daemonless Linux OCI image builder for Tako. It replaces Docker/Buildx
on deploy clients for single-image and production Compose builds without a
daemon, Docker, containerd, or BuildKit.

Leave `TAKO_BUILDER` unset to use the native builder on capable Linux hosts
and Docker/Buildx elsewhere. Automatic mode retries unsupported features with
Docker before publishing. Build failures and registry errors stop the build.
Set `TAKO_BUILDER=native` to require native support or `TAKO_BUILDER=docker`
to skip the native builder entirely. Other values are rejected.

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
- Resource limits: best-effort cgroup v2 memory (75% of host RAM) and PID
  count (4096) for RUN steps on hosts with writable cgroup controllers.
- The native store defaults to a 5 GiB budget. Set
  `TAKO_BUILDER_CACHE_MAX_BYTES` to override it. Usage counts allocated
  blocks, including directories and one copy of hard-linked files within
  each tree. At 80% usage the collector
  aims for 60%, evicting the oldest items within each priority class first.
  Idle limits in eviction order are 1 hour for ordinary step results, 6 hours
  for compilation mounts, 12 hours for marked dependency steps, 48 hours for
  package downloads, 12 hours for extracted runtime bases, 24 hours for
  extracted builder bases, 7 days for registry runtime layers and 14 days
  for registry builder layers.
  The generated Dockerfile comment `# tako:dependencies` marks the following
  install step. All RUN inputs still participate in cache lookup.
- Matching RUN steps and identical base extractions share locks across
  processes. The builder keeps one read-only extraction per base layer chain
  and ID mapping. Stages derived from earlier stages share the original base.
  Each writable stage uses OverlayFS when possible. On other Linux hosts GNU
  `cp` tries a reflink and falls back to a private disk copy. Plain extraction
  remains available when copying fails or space is tight. Both cache tiers
  use the same budget. Evicting a tree leaves the original registry blobs
  available for local extraction.
- Cached WORKDIR and stage-to-stage COPY results can skip preparing either
  filesystem. Local COPY inputs are always read with current ignore rules.
  The builder can defer applying a previously validated layer until a command
  needs it. Set `TAKO_BUILDER_TRACE=1` to see extraction, copy and mount times.
- Keep the returned `BuiltImage` alive through export and any dependent builds.
  Each build pins its blobs, extracted trees and cache mounts until it
  finishes. The returned image pins only its final layers. Collection can
  reclaim unrelated work while builds or exports overlap. Active builds and
  outputs can temporarily exceed the budget.
  `--no-cache` skips lookup and publication of step results. Base images
  remain reusable.
- Disk guard: builds fail clearly when free space on the builder store or RUN
  workspace drops below 512 MiB.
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
- Parallelism across independent Compose services is supported; parallel
  stages/platforms and full e2e matrix coverage remain.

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
`$XDG_CACHE_HOME/tako/builder`). Set `TAKO_BUILDER_TRACE=1` to enable diagnostic tracing. Leave it unset or set it to `0` to disable tracing.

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
