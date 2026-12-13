# Rootless multi-layer experiment

The [Rust helper](supervisor/src/layers.rs) prepares one shared, flattened image tree at deployment. Each invocation gets a separate writable OverlayFS view. The [exercise](layers.py) builds a local two-layer image, starts two concurrent overlay consumers, then optionally runs the trusted static Go HTTP fixture through crun. This experiment has no production entry point.

## Reproduce

Run on Linux as an unprivileged account with working user and mount namespaces, procfs, `openat2`, native rootless OverlayFS with `userxattr`, and a suitable local filesystem under the account's home directory. Install Python 3, util-linux, `/usr/bin/bwrap` and `/usr/bin/umoci` 0.6.0. The HTTP exercise also needs crun and a systemd user manager with CPU, memory and process limit delegation. Build the static Go workload on a client or CI worker for the guest architecture.

From `benchmarks/runtime` on the build machine run

```sh
sh workloads/build-go.sh out
cargo build --manifest-path supervisor/Cargo.toml --locked --release
cargo test --manifest-path supervisor/Cargo.toml --locked --release layers::
```

Copy the release binary, `out/go-http`, `layers.py` and `launch.py` to the test account. Put the two Python files together. Run the following in that directory on the guest, adjusting binary paths as needed.

```sh
python3 layers.py ./tako-runtime-bench ./go-http
```

Omit `./go-http` to exercise storage only. Use the local fixture exclusively. The optional argument is a trusted executable supplied by the operator. All launch configuration comes from the benchmark.

The Debian 13 guest passed both variants using the backports umoci package `0.6.0+ds-1~bpo13+1`. The checks cover an uncompressed base, a gzip update, deletion, late replacement and opaque whiteouts, overlapping writes and deletes in two replicas, unchanged lower contents and removal of the instance directories. The HTTP variant ran crun on a third overlay, verified its Unix socket peer and response, then stopped the process through its pidfd. These are functional checks. The workload and storage differ from the single-file startup comparator.

A second Debian 13 guest check prepared the pinned Linux amd64 Debian Bookworm slim manifest `sha256:311f7a192fd9a92b165a86b32fa3aae9005b11849bfb1db2d4fd784559ee464f` using `unshare --map-auto --map-root-user --mount --net --pid --fork --mount-proc`. A local check of the staged tar verified that all eleven privileged regular files lost their set-ID bits. Both setgid directories kept group inheritance in the guest. Host IDs depend on the account and subordinate ranges. The observed results were

| Image path        | Mode   | Host UID | Host GID |
| ----------------- | ------ | -------- | -------- |
| `/usr/bin/passwd` | `0755` | 1000     | 1000     |
| `/var/local`      | `2775` | 1000     | 100049   |
| `/var/mail`       | `2775` | 1000     | 100007   |

This check exercised preparation of the base filesystem only. The HTTP exercise uses the controlled Go fixture.

## How it works

1. The operator supplies a SHA-256 manifest digest and a local OCI blob directory. [Admission](supervisor/src/layers/admission.rs) ignores tags and the index. It resolves relative blob paths under a pinned directory without following links or crossing mounts. It verifies the manifest and config, Linux architecture, descriptor sizes and digests, ordered diff IDs and tar structure. Raw, gzip and Zstandard streams are bounded. An inline config must decode from base64 and match its declared size and SHA-256. Embedded layers and external URLs are refused.
2. A private staging directory receives a synthetic layout containing only local uncompressed layers and the minimum filesystem metadata. After verifying both the original stored digest and expanded diff ID, the helper clears setuid and setgid bits from regular-file headers in the private tar and updates each changed header checksum. It rehashes the modified stream and generates matching private descriptors and diff IDs before extraction. No executable is materialized with those bits. Programs that rely on gaining privileges through execution will behave differently. Keep original distribution bytes and manifest pins in Tako's release store. The private layout is disposable.
3. [umoci 0.6.0](https://github.com/opencontainers/umoci/blob/v0.6.0/oci/layer/tar_extract.go) applies layers and whiteouts in order. Only the deployment step needs umoci and bubblewrap. The sandbox exposes read-only tools, libraries and input, a fresh network namespace, private procfs, minimal devices, a 16 MiB temporary filesystem and one writable host directory for output. The helper clears the environment, retains only namespace-scoped `CHOWN`, `FOWNER`, `DAC_OVERRIDE` and `FSETID`, and times out after 120 seconds. The last capability lets umoci preserve directory setgid inheritance for mapped groups. Setuid directories and privileged link modes are rejected. It consumes no generated runtime bundle.
4. The supervisor uses a private, mode-0700 working directory. A successful unpack publishes `prepared/` without replacing any existing tree. The identity records the original manifest digest and exact UID and GID mappings. Preparation takes an exclusive directory lock. Concurrent overlay consumers take shared locks and reject mismatches.
5. Each consumer mounts the shared tree as the lower of a `nosuid,nodev,userxattr` overlay with freshly allocated work and upper directories. Only the overlay view goes to crun. The callback receives its absolute path in `TAKO_BENCH_ROOTFS` and must wait for all consumers before returning. The helper unmounts before deleting any instance files. A failed unmount leaves the directory for investigation.
6. The HTTP exercise uses the [fixture policy](launch.py) with a read-only application root, no capabilities, no-new-privileges and a syscall allowlist. The outer `unshare` already provides a separate user namespace. A systemd user scope enforces a combined 128 MiB, 64-task and one-CPU budget for the launcher and workload. crun's own cgroup manager is disabled for this exercise. The test verifies the workload's effective cgroup limits before sending HTTP.

## Boundaries

- Run the helper only in a fresh mapped user namespace with private mount propagation. The test maps UID and GID zero to the calling account. It avoids umoci's ownership-squashing `--rootless` mode. Unmapped metadata fails admission. For multiple owners, add `--map-auto` alongside `--map-root-user` and provision subordinate IDs before preparation. Repeat the same mapping at launch. Non-root application access to shared persistent volumes still needs guest tests.
- This supports a strict subset of OCI images. It accepts up to 1,024 layers, 1 MiB per metadata blob, 512 MiB of stored layers, 2 GiB of expanded tar streams, a 64 MiB Zstandard window, 200,000 entries and 64 path components. It rejects duplicate names within a layer, absolute member names, parent traversal in member names, device nodes, FIFOs, sparse files and extended headers including PAX xattrs and GNU long names. Ordinary distribution images can contain these features. No general Dockerfile compatibility claim follows.
- Symbolic links may point to absolute image paths or use relative parents within the image. Admission checks targets lexically against the image root, rejects targets above it or beneath `/proc`, `/sys` or `/dev`, and rejects later archive writes through symlink ancestors. Hard links require a previous regular member of the same layer and a relative target without symlink or parent traversal. Never follow a stored link from the host. Lookups still require in-root resolution even after these checks.
- The caller is trusted. A digest from an unauthenticated sender cannot establish provenance. The overlay command executes a **trusted host program** in the caller's namespace. Never derive it from an image entrypoint or application request. The host owner can still modify the backing directory. Immutability relies on a private trusted store and the application seeing only its isolated runtime mounts.
- A flattened lower shares files among replicas of one prepared image. Different image chains can duplicate extracted files. Staging needs space for verified bytes, expanded layers and the extracted tree. The preparation process still needs independent resource and disk quotas. Bounding tar bytes and entry count does not bound filesystem allocation or total CPU.
- The test assumes orderly shutdown. A crash can leave private staging or instance directories. Durable generation leases, recovery after interruption, garbage collection, storage migration, target-platform testing and a review of the sandbox and tar parser boundaries remain necessary before production use. See [storage assessment](../../RUNTIME_STORAGE.md).

## Compiled Bun on the pinned Debian root

Use an amd64 Linux builder with Bun and Skopeo. The comparison packager
uses the same build flags and Debian base as the Bun benchmark Dockerfile.
It adds the compiled executable and an empty socket mount point in a new
gzip layer. The OCI config selects the executable. No separate runtime
installation or node_modules directory is copied into the root.

```sh
out=$(mktemp -d)
ref=sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
skopeo --override-os linux --override-arch amd64 copy \
  "docker://docker.io/library/debian@$ref" "oci:$out/bookworm:slim"
(
  cd workloads/bun
  bun install --frozen-lockfile --ignore-scripts
  for app in minimal framework; do
    bun build --compile --bytecode --format=esm --target=bun --no-install \
      --no-compile-autoload-dotenv --no-compile-autoload-bunfig \
      "$app.ts" --outfile "$out/$app-http"
  done
)
for app in minimal framework; do
  python3 -B bun_image.py build "$out/bookworm" "$out/$app-http" "$out/$app-image" >"$out/$app.pin"
done
```

Transfer the two OCI layouts and their trusted pins to the disposable test
guest. Use absolute paths for `out` and `runtime`. Run the next commands as
the test user from the directory containing the scripts. Each preparation
needs both the caller's mapping and subordinate IDs. Run only known fixtures.

```sh
for app in minimal framework; do
  work=$(mktemp -d "$HOME/bun-$app-XXXXXXXX")
  pin=$(cat "$out/$app.pin")
  (cd "$work" && unshare --map-auto --map-root-user --mount --net --pid --fork --mount-proc \
    -- "$runtime" layers prepare "$out/$app-image" "$pin")
  python3 -B bun_image.py measure "$work" "$pin" "$app" "$runtime" > "$out/$app.jsonl"
  python3 -B report.py "$out/$app.jsonl"
done
```

The guest records one fresh scope, private overlay and crun invocation
per measurement. The app runs with a restricted syscall profile and no
capabilities. The scope limits apply to all processes involved. The inner
request timer begins at the crun invocation after mounting. The outer timer
includes scope creation, overlay and teardown. The runtime reads the app
from the prepared root. This does not exercise a registry pull or the
production release command.
