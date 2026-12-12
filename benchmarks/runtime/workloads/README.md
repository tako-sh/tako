# Runtime benchmark workloads

Run these commands from `benchmarks/runtime/workloads`. Use a fresh output
directory for each build so an older OCI blob never counts toward disk usage.
Record the commit, toolchain versions, architecture and image IDs with the run.

## Matched native and OCI binaries

On Linux with Python 3, Go, and Rust with a static C runtime available:

```sh
out=$(mktemp -d)
go version
rustc -Vv
./build-go.sh "$out"
./build-rust.sh "$out"
python3 smoke.py "$out/go-http" "$out/rust-http"
python3 ../launch.py "$out/go-oci" --workload go --engines native --samples 5
```

Each script generates `NAME-http`, `NAME-oci/` and `NAME-image.tar` for Go or Rust
(lowercase names). The build verifies that the two images contain the exact
native executable, verifies SHA-256 digests and sizes on disk, and prints the
image tag, config hash and binary hash. The OCI layout uses the `latest` ref
and one uncompressed scratch layer. The tar is a tagged Docker archive. To
seed the Podman comparison, run `podman load -i "$out/go-image.tar"` as the
benchmark user before timing. Repeat for Rust. The launcher expects
`localhost/tako-bench-go:latest` and `localhost/tako-bench-rust:latest`.
Run each architecture on a matching host. For cross-building Go, set
`GOARCH=amd64` or `GOARCH=arm64` before running the build script.

The HTTP fixtures default to `0.0.0.0:3000`. Set `HOST` and `PORT` to change
the TCP endpoint or `LISTEN_UNIX` for a private, unused Unix socket path.
They emit one JSON line with `ready_ns` and `pid` after listening, then one
with `first_request_ns` at the first GET. Times are Unix nanoseconds.
The PID belongs to the app's PID namespace. HEAD probes do not count as
first requests. GET / returns `ok`. SIGTERM drains requests before exit.

Use the client's monotonic clock for elapsed request times. The app's wall
clock helps separate listening from request delivery and can jump during
clock adjustments. Compare clients on the same host and keep transport and
probe behavior fixed. Use `Connection: close` and sequential requests for
the minimal Rust fixture, which handles one request per connection. It
implements only the HTTP subset used by the local benchmark.

## Deployment fixtures

For Tako runs replace the example domains and `prod` server with an isolated
benchmark environment. Keep image builds, imports and warmup outside launch
timing. Record deployment costs separately.

- **Generated Go** — Run `tako deploy --env production` from `go/`. This exercises
  the production image recipe. Use the scratch pair above for direct runtime
  comparisons and record the generated deployment separately.
- **User Dockerfile** — Run `docker build -f go/Dockerfile.scratch -t bench-go go`.
  The multi-stage build uses the same Go source and compiler flags. Compare
  the executable hash before attributing differences to runtime overhead.
- **Registry** — Reuse the same published image by immutable registry digest.
  From `go/` run `tako deploy --env production --image "$IMAGE_REF"`, with
  `IMAGE_REF` set to the registry repository and `@sha256:…` manifest digest.
  Measure uncached pulls and warm starts separately.
- **Compose** — The web service forwards to `http://api:3000/` over the private
  network. Run `docker compose -f compose/compose.yaml up --build` for a
  standalone check at `http://127.0.0.1:3000/`, or deploy from `compose/`.
  Verify the response body so a gateway error cannot count as a success.
  Report first successful response time for both services together.

## Compiled Bun and Hono

```sh
docker build -t bench-bun --build-arg APP=minimal bun
docker build -t bench-hono --build-arg APP=framework bun
```

The pinned Bun builder compiles an executable for Debian bookworm.
The Hono variant adds routing, security headers and a JSON endpoint at
`/items/123`. Both use the same event and socket contract. Bun's timestamps
use the performance clock's epoch, so nanosecond units do not imply
nanosecond accuracy. For native comparisons extract `/bun-http` from each
built image and run it on a matching Linux system. Keep its shared library
requirements intact. The scratch-only launcher handles Go and Rust.

## Workflow worker

Build the checkout's JS SDK first. The staging script uses GNU tar and Bun
to create a standalone project with that exact SDK and a fresh lockfile.

```sh
(cd ../../../sdk/javascript && bun run build)
./stage-worker.sh "$out/worker"
```

Configure a dedicated workflows database in the staged `tako.toml`. Deploy
from the staged directory and POST a unique string to `/ping`. Check the
returned value and record completion time. The HTTP app enqueues a workflow
and waits for the single worker. Compare first and repeated calls, including
after a runtime restart. Capture worker identity from the host runtime since
separate PID namespaces can both report PID 1. Keep the always-running
worker's memory separate from the HTTP app's scale-to-zero measurements.
