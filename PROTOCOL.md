# Tako Runtime Protocol

This document records the small set of contracts shared by the CLI, server, and SDKs. Exact message fields and serialized shapes live in typed code and tests.

Tako-owned wire formats, identity exports, and storage schemas use version `0`. Change every producer and consumer in the same update without independent version counters or compatibility shims. External standards and dependency versions keep their required values.

Native enrollment and local device keys use version 0. Requests bind independent
Ed25519 SSH, X25519 WireGuard, X-Wing encryption, and ML-DSA-65 signing keys.
Application signatures require both Ed25519 and ML-DSA-65 over a versioned,
namespace-bound transcript. Secret-key envelopes use version 0 HPKE X-Wing /
HKDF-SHA256 / AES-256-GCM, with the existing scope context as authenticated data.
CI identity exports use `tako-identity-v0-` followed by Z85 of a streaming
Zstandard-compressed JSON payload whose canonical base64 runs are packed as raw
bytes. Revoked records that no remaining member, server pin, or current device
depends on are omitted before serialization. The 48 KiB encoded limit and
independent decompression bound preserve the keys and active profile without
unbounded expansion.
Native management requires pinned ML-DSA-65 certificates and TLS 1.3 with
X25519MLKEM768 and 256-bit traffic ciphers. Classical-only peers fail closed.
WireGuard peers use short-lived, recipient-sealed preshared keys that live only
in memory. See [transport leases](tako-network/src/transport.rs),
[network cryptography coverage](website/docs/networks.md#cryptography-coverage),
and [release verification](release/README.md).

The network agent stores membership, revocations, and shared records in its redb
journal. Full servers periodically fetch changes from peers through signed
`POST /v0/network/replicate` requests over pinned HTTPS. A known snapshot digest
lets an unchanged peer omit the state from its reply. Receivers merge immutable
records and versioned shared records durably. An authenticated former server
can receive the revocations that invalidate its own admission so it isolates on
return. Enforcement acknowledgments belong to the enforcing server's current
boot. The reply can include the sender's short-lived signed service placement
lease. Clients pull and publish records through signed, pinned HTTPS. Secret
records are sealed to each reader.
Database directory records are plaintext. A server that cannot open a record
yet returns it without the reader's key, and the client asks another server for
it. The issuing server consumes each single-use invitation. Only full members
can read or publish secret records.

Secret deletion publishes a tombstone. Publication retries reuse the original
revision and ciphertext from the durable outbox until the request expires.
See [shared-record publication](tako-network/src/runtime/shared.rs) and the
[secrets guide](website/docs/secrets.mdx). Host recovery uses
[`sudo tako-server admin invite`](website/docs/networks.md#recover-access),
which requires host root access and a surviving network agent with intact state.

A member's `permissions` is `"full"`, `{"deploy": ["app/env", ...]}` or
`{"platform":{"workspace":"…","member":"…"}}`. Full
members (every server, and clients added without `--deploy`) may do everything,
including SSH to the `tako` account and WireGuard peering. Deploy clients may
only release to their scopes using `prepare_release`, `prepare_image_upload`,
`prepare_deploy`, `deploy`, `run_release`, `finalize_release`,
`cleanup_prepared_deploy`, `cleanup_release`, `snapshot_database` and
`migrate_database` for their app, `secrets_digest`, `status`, `list_releases`,
`rollback` and `stage_rollback`. Every other management command and log reads need full access. A
deploy client may make an environment's first deploy and change its routes, SSL
provider and plain storage bindings; creating a database or changing
an app SQL or channel replay grant needs full access. Servers reject a deploy or rollback route that another app environment
already claims, for every client. From a deploy client they also reject a new
route that overlaps another app environment's route (it could take some of its
requests); routes the environment already holds may stay. Servers neither peer with deploy clients nor authorize
a shell for them. Every laptop member carries its client name; a laptop
without one is invalid. Rows from earlier versions are not read.
Revocation applies only to the revoked device: an approval stays valid when its
approver was live, unrevoked and validly approved at the approval's
`created_at`. A device cannot revoke itself, and the last full client cannot be
revoked.

### Platform authorization

A full client sets or clears local trust on each server with
`POST /v0/network/platform/configure`. This redb policy is outside the replica.
It binds a workspace, the Platform signing public key and an explicit maximum
set of deploy, application secret read and application secret write scopes.
Write scopes must also be readable.

`POST /v0/network/platform/join` admits a new laptop to the native challenge
flow with a device-bound grant. The resulting membership has no standing
authority. The signed native request includes the optional Platform grant in
its transcript. A grant contains the exact JSON payload string and a hex Ed25519
signature over `tako-platform-access-v0.` followed by the payload bytes.
[Verification](tako-network/src/platform.rs) checks the network, device,
workspace, member, lifetime (at most 900 seconds) and policy bounds.
Management operations use the grant's deployment scopes with the existing
native checks. Servers wrap application secret keys only for the authorized
read response and never replicate those transient wrappers. This additional
issuer signature does not replace native device signatures or pinned TLS.

### Production image releases

The CLI and server use protocol version `0`. The release control record must
carry the same `protocol_version`. The CLI checks the server before deployment.
Each deployment reads `server_info.arch` over authenticated management and
maps it to `linux/amd64` or `linux/arm64`. The inventory does not store the
architecture. Only the client or CI runs compilers, Dockerfile builds and
Compose builds. Generated recipes use the same transport as user Dockerfiles.

Every release declares a `release_kind`. A `container` declares exactly one of
`container_image_id` (the full SHA-256 OCI config ID of a client-built image)
and `container_image` (a registry reference). A `compose` release carries
`ComposeConfig` and a JSON service model. Built services use
`tako-bundle/<config-digest-hex>:release`. Registry services retain their
image references. The runtime model rejects build directives, bind mounts,
external environment files and file-based configs or secrets. The server runs
the supported service model through the [Tako OCI service](RUNTIME.md).
The service pins each task to the runtime that prepared it. The private
`CheckRuntimeWithTcp` request reports the selection for new tasks. The installer
uses it to restart a controller that lacks task-level TCP readiness checks.
`ProbeTcp` accepts a task ID and its published host port. The runtime maps the
port to its target and connects directly to the task IP inside the runtime
network namespace. Bundles use tako-run only. All builds run on the
client or in CI. No container engine or build toolchain is needed on the server.

The local control protocol uses one length-prefixed JSON request per Unix
connection. Both endpoints verify peer credentials. The 32-bit big-endian size
excludes the prefix and is capped at 16 MiB. A successful asset response
includes the exact byte count of the tar stream that follows it. Task
operations take full, immutable 64-character IDs. Creation requires a unique
name and validated service settings. Inspection omits the task environment,
secret bytes, launch arguments and probe output. Disconnecting a log or exit
observer never stops an application. The protocol is private to the service
account and is never mounted into a workload.

The `prepare_image_upload` RPC returns the release path, independent
`upload_required` and `preparation_required` flags, and `cached_layers`.
Each cache entry maps an OCI layer diff ID (SHA-256 of uncompressed bytes)
to its compressed length in a retained release for this app and environment.
The active release takes priority. No other app or environment can supply an
omitted layer, even when two releases share the same bytes on disk.
The CLI sends any required upload to `POST /v0/management/release-images`
over pinned HTTPS. The `release_images` authorization action commits to
the application and environment scope and the SHA-256 of the UTF-8 descriptor
`release_images_upload\n{app}\n{version}\n{size}\n{expanded_size}\n{sha256}`.
The values come from `x-tako-app`, `x-tako-version`, `x-tako-images-size`,
`x-tako-images-expanded-size` and `x-tako-images-sha256`. Sizes are decimal
bytes before and after restoring omitted ranges. The lowercase hex digest
covers the entire transmitted body.

The `application/vnd.tako.release-images` body begins with a four-byte
big-endian length followed by that many bytes of JSON containing `manifest`,
`compose`, `sizes` and `omitted`. The manifest identifies the destination,
version, images and runtime settings. The Compose model is null for standalone
images. Each distinct bundled config ID, in sorted order, has one untagged
image tar with a complete length in `sizes` and a list in `omitted`. Each
layer uses its own Zstd level 3 frame. Each omitted range describes a complete
layer by diff ID (`id`), byte `offset` and compressed `length` in that tar.
The CLI streams the remaining bytes in order, including tar headers and
padding. The server fills each range from an earlier image in the upload
or from an authorized retained release. It verifies the exact member boundaries
and digests before publication. On a cache miss the CLI retries once without
relying on retained layers. Registry references contribute no image bytes.

The control record is limited to 4 MiB, the transmitted and reconstructed
bodies to 512 MiB each, and the number of bundled images to 128. Uncompressed
layers may total up to 2 GiB per release. Disk reservations use the reconstructed size.
The server allows four concurrent uploads with a 30-second idle
limit and an overall limit of five minutes plus six seconds per started MiB.

Before publication the server checks the scope, version, content length,
body digest, image platform, config ID and uncompressed layer digests. It
rejects tags, unexpected tar entries, unreferenced bytes, legacy archives
and executable releases. It rechecks authorization before
atomically publishing the control metadata and image indexes. The server
reconstructs `app.json` and the optional Compose model from the control record.

The private store keys each layer by the SHA-256 of its stored bytes.
This digest is distinct from the uncompressed diff ID on the wire. A release
pins its layers using hard links in `images/<config-digest-hex>/`. Rebuilding
an image reads only the links in that release and verifies the reconstructed
archive before importing it into the runtime. A collector can unlink a store entry when only
its own link remains. The store and archives must share a filesystem.

`prepare_release` prepares the images before activation. A standalone
manifest can supply `install` as a literal argument array. An empty array
skips installation. When the field is absent, the server reads the JSON
argument array in the image label `sh.tako.install`, if present. Each server
runs the command inside the image without app bindings. The CLI waits for
all targets before invoking the leader's release hook or activating any
target. Public assets in a declared `public_dir` come from the image.
Incompatible releases must be rebuilt on the client or in CI.

A single target accepts `rollback`. With multiple targets the CLI sends
`stage_rollback` with `app`, `version` and phase `"prepare"` to each server.
Each response carries a fresh `token` bound to that server's preparation,
even for an image that skips installation. If all targets succeed, the CLI
sends each its own `{"activate":{"token":"…"}}` phase. On preparation failure
it sends `{"cancel":{"token":"…"}}` to the targets that succeeded. A stale
token cannot activate or cancel a later attempt. Rollback skips the deploy hook.

The optional `sdk` record carries `language`, `name` and `version` detected
from the application's dependency files. The server reports it in
`list_releases` for information only.

`list_releases { app }` returns `{ app, releases, replicas }` for the exact
project/environment permitted by the caller's grant. Only `releases` describes
the responding server's local archives. A server without a local deployment can
return an empty local list alongside committed reports from its peers. Each
`replicas` entry has `server` (16 hex digits of the network device ID),
`revision` (the last committed Raft index for this owner), and `releases`.
A reported item holds `release` (including that owner's `current` flag),
`manifest_sha256` of the archived app.json and an optional `secrets_digest`.
The digest identifies the applied record versions. It cannot recover old
values. Releasing the same version again updates its pin.

Servers rebuild the inventory after a local commit, pruning, deletion or
restart. Each report covers at most ten retained versions of one deployment,
with up to 768 UTF-8 bytes each of description and commit message. A server
proposes only its own inventory. The leader authenticates the reporting peer
and checks its base revision before proposing a change. An empty replacement
withdraws a deployment and advances the owner's revision. The catalog is
bounded at 4 MiB, with a 128 KiB limit per update. Local deployment success
does not wait for a control quorum. Reports can lag until quorum returns.

The CLI prefers a live response, even an empty one. On connection failure or
timeout, it selects the highest observed revision from the same network for
that owner, including empty withdrawals. Only live responses contribute to
the aggregate `current` flag. Neither rollback readiness nor authorization
uses these reports. Image archives stay on their target servers.

Standalone releases use the same image for HTTP, workflow workers and the
release hook. The `hook` and worker `command` fields carry argument arrays for
the container entrypoint. The `workers` map gives each group's command, worker
count and concurrency. A `server_workers` table can override the groups for
a named server. The `run_release` RPC selects the release's hook and accepts
no command line. The server sets `TAKO_RELEASE_ROLE` to `http`, `worker` or
`hook`. HTTP also receives `TAKO_INSTANCE_ID` and workflow workers receive
`TAKO_WORKFLOW_WORKER`. Compose services define their roles in the model.

The deploy database plan uses one home per network database name, not per app target. A full client may create missing declared SQL or replay databases when exactly one trusted server belongs to the network. Creation publishes a directory record and generation-specific backup key before the release uses the database. Existing records keep their home. With multiple servers, a missing database requires explicit administrator placement; a deploy-only identity cannot create one, choose a different home, or issue a grant. Planning in `deploy --dry-run` reads cached membership and database records, without provisioning or contacting the home. Successful deploy output reports each database actually created once, with name and server.

No management command carries secret values. Before a deploy, the CLI publishes its secret drafts and sends `secrets_digest { app, published }` to the leader server, which waits until it holds every published record version (`{ kind, name, revision }`) and returns `{ digest }`: a hash over the addresses and IDs of current records applicable to this deployment. Removing a bound value drops it from that set. `PrepareRelease`, `RunRelease`, `PrepareDeploy` and `Deploy` carry that `secrets_digest`. Each target server waits, bounded, until its own digest matches, then opens the values with its own key grants through the local network agent and supplies app secrets, provider credentials (`ssl.cloudflare`) and S3 access keys itself. Clients send bindings without secret parts: S3 storage bindings name their `resource` and the SSL binding carries only the provider; servers drop any secret parts a client sends. A `Deploy` without a digest keeps the secrets and credentials the server last applied. Preparation uses the pinned app secrets, including Compose interpolation on a first deploy, without persisting them; activation persists them after preparation succeeds. Rollback keeps the deployment's currently applied values and their pin, even when the target version originally used different credentials. `get_secrets_hash` returns only a hash of the last-applied app secrets.

Server upgrades reload the candidate binary. If a failure happens after reload starts, Tako restores and restarts the previous binary before leaving upgrade mode.

Each upgrade attempt uses a fresh owner ID. If another management operation holds the lock, the server rejects `EnterUpgrading` immediately. It records ownership and upgrade mode in one transaction. If the entry reply is lost, the CLI sends `ExitUpgrading` with the same owner ID. Only that owner can release the lock.

Before the controlled reload, the CLI writes a one-shot upgrade-owner marker under the server data directory. The candidate consumes it and preserves the matching persisted upgrade fence through state restoration and the post-readiness check. An ordinary reload has no marker, so it still clears a stale upgrade lock.

## Executable owners

The local development daemon reports `protocol_version` in its `Info` response. The CLI requires the current version before startup or registration listing; missing or mismatched versions require restarting the daemon. Registration rows are parsed strictly, so malformed entries cannot silently become an empty app list.

| Contract                                            | Owner                                                                                              |
| --------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| Protocol version, commands, responses, and payloads | [`tako-core/src/protocol.rs`](tako-core/src/protocol.rs)                                           |
| Command serialization                               | [`tako-core/src/protocol/tests.rs`](tako-core/src/protocol/tests.rs)                               |
| Process bootstrap envelope                          | [`tako-core/src/bootstrap.rs`](tako-core/src/bootstrap.rs)                                         |
| Hosted database protocol and engine                 | [`tako-db/src/`](tako-db/src/)                                                                     |
| Hosted KV store protocol and engine                 | [`tako-kv/src/`](tako-kv/src/)                                                                     |
| Native process environment                          | [`tako-core/src/instance_env.rs`](tako-core/src/instance_env.rs)                                   |
| JSONL framing and limits                            | [`tako-socket/src/lib.rs`](tako-socket/src/lib.rs)                                                 |
| Native readiness handshake                          | [`tako-server/src/instances/spawner/readiness.rs`](tako-server/src/instances/spawner/readiness.rs) |

These sources win if this overview drifts.

## Transport boundaries

Tako has two control paths with different trust boundaries.

- The management path handles deploys and operator commands. Local server control uses the management Unix socket. Remote management exposes the same operations through signed HTTP requests on the configured private management address.
- The internal path handles workflow RPCs and server-side channel publishing. Each command carries its app identity. The production Unix socket authenticates the connecting peer's Unix identity against that app; the bootstrap token authenticates internal HTTP probes, not these socket commands.

The Unix transports use newline-delimited JSON. `tako-socket` caps one frame at 1 MiB. A connection can carry successive request/response pairs; SDK clients may pool and reuse connections. Streaming responses are defined by the owning API.

Management-only commands are rejected on the internal socket. Runtime-only commands are rejected on the management socket. Both paths share `tako_core::Command` so message shapes cannot drift between duplicate enums.

## Installing and pairing a server

An unpaired Linux host exposes only `GET /v0/pairing` (readiness) and
`POST /v0/pairing` on its bootstrap listener. The installer-issued
`tako-pair-0.` envelope carries a DNS or IP authority, a SHA-256 fingerprint
of the host's ML-DSA-65 TLS certificate and a random 256-bit token. The
workstation verifies the leaf pin and the TLS 1.3 CertificateVerify signature
with X25519MLKEM768 key exchange before sending the token. Redirects, proxies,
session resumption and early data are disabled. The management HTTPS and
WireGuard ports in the prepared membership can differ from the bootstrap endpoint.

The installer atomically replaces the digest of an unclaimed token, which expires
in ten minutes. A claim records the network, name, workstation device and
digest of a separately generated 256-bit resume secret. It is durable before
any server identity leaves the host. A workstation saves its resume secret
before sending the claim. Concurrent holders of the installer token cannot
change that binding. The server answers a key-possession challenge and, for
an online issuer, signs only Begin and Complete messages for its enrollment.
For a new network the initial snapshot is limited to its creator and this server.
For an active network the host locks to the issuer it signed Begin for. The
issuer attests its own current registry and the admitted server using both
identity keys. The host verifies that attestation, its time and its claim binding
before it accepts records for replication. The workstation signs the snapshot
and the claim binding with both its enrolled Ed25519 and ML-DSA-65 keys.
Installation checks the effective full member, network, server keys and ports
before persisting `native-network.json`.
This file closes the pairing exchange and triggers normal service activation,
including after a reboot.

### Optional Console reporting

Console registration authorizes outbound telemetry only. The host generates a
separate P-256 key locally. It sends an empty HTTPS POST to
`/api/servers/enroll` with a single-use bearer token, `X-Tako-Key` (base64 DER
SubjectPublicKeyInfo), and `X-Tako-Signature` (base64 DER ECDSA/SHA-256 over
`tako-enroll-0\n<token>`). A 204 consumes the token and binds the public key to
one Console record. No native pairing token or network private key is involved.

The reporter POSTs JSON to `/api/metrics` with the same public key, a Unix
seconds timestamp in `X-Tako-Time`, and a signature over
`tako-metrics-0\n<timestamp>\n<exact body bytes>`. Each `\n` is one LF. Both
transcripts end at the last byte of the payload. Console checks clock skew
(up to 60 seconds) and accepts at most one report per minute per server.
This contract carries no commands or secret material.

The optional offline `network export --inventory` projection is a JSON object
with `version: 0`, `networkId`, `servers` (each with `id` and `name`) and
`resources` (each with `name`, `kind` of `db` or `kv`, and `serverId`). IDs use
the native lowercase hex encoding. This file is an inventory hint only. It
cannot establish membership, authorize reports or replace a trusted profile.

A project owns configuration, release history and environment access. Each
deployment is identified by a project and an environment. A standalone
project has one service. A Compose project can have several named services.
Each running copy of a service is an instance. The internal names
`ProjectEnv`, `ProjectStatus` and `ServiceTarget` preserve the signed scope
strings, status response fields and on-disk locations used by existing servers.

During interactive login, a full client can call the server-admin
`service_inventory` command. It returns a map of deployment IDs to service
samples. Each sample carries `name`, `kind` (standalone, http, worker, tcp or
dependency), running `instances`, nullable `cpuMillis` (1000 per core) and
nullable `memoryBytes`. The reviewed Console projection adds `projects` with
`name`, `environments` and optional `services` groups (`environment`, `items`).
It aggregates replicas by project, environment and service. Incomplete discovery
omits affected snapshots. The offline export remains unchanged.

## Internal socket error replies

Every reply is `tako_core::Response`: `{"status":"ok","data":...}` or `{"status":"error","message":"...","code":"..."}`. `message` is free text for logs and is not a contract. `code` is present only where an SDK or app must branch; a reply without it is unclassified, and management replies never carry one. Readers treat a code they do not know as unclassified. Codes are the entry names of the `socket` scope in `errkit.json` (generated into `tako-core/src/error_codes.rs`, named by `tako_core::ErrorCode::name`):

| `code`                   | Meaning                                                                                                                                                            | Replies to                                                                                            |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------- |
| `run_not_owned`          | The run is no longer owned by this claim (lease expired, cancelled, finished)  .                                                                                   | `heartbeat_run`, `save_step`, `complete_run`, `cancel_run`, `fail_run`, `defer_run`, `wait_for_event` |
| `run_id_conflict`        | The supplied run ID belongs to a different workflow or payload.                                                                                                    | `enqueue_run`; network `enqueue`                                                                      |
| `invalid_request`        | The command is malformed, not accepted on this socket, or has an invalid run ID, address, channel payload, or close target. Retrying cannot succeed.               | any command; network requests                                                                         |
| `channel_unknown`        | The publisher's loaded build, or the recipient app, does not define the channel.                                                                                   | `channel_publish`, `channel_close`; network `publish`                                                 |
| `channel_params_invalid` | Params are not a flat object of at most 16 KiB, name a null or reserved param, or fail the params schema.                                                          | `channel_publish`, `channel_close`; network `publish`                                                 |
| `channel_closed`         | The stream has a retained close marker.                                                                                                                            | `channel_publish`; network `publish`                                                                  |
| `signal_inbox_full`      | A run-addressed signal would take the run's inbox past 1,000 entries or 8 MiB of payload. Nothing was stored.                                                      | `signal` with `run_id`                                                                                |
| `unavailable`            | Draining, an unhealthy worker, network or publisher overload, an unreachable destination, the stream limit, or a busy or disconnected workflow store. Retry later. | `enqueue_run`, `network_call`, `channel_publish`, `channel_close`, `kv`, workflow commands            |

After editing the `socket` scope of `errkit.json`, run `bun run errors` and commit the generated files. Errkit generates the Rust catalogs. The same command derives the readable wire names for the server and all three SDKs. Keep the six-character IDs in the catalog and the entry names on the socket.

SDKs decide lost ownership only from `run_not_owned` on a worker write, never from message text: other messages, such as the `run_id_conflict` one, echo caller-chosen values. A network recipient replies with the same shape; a rejection from its own internal socket keeps its code, not its message. JavaScript exposes the code as `TakoError.reason` (with `code: "TAKO_RPC_ERROR"`), Go as `*ServerError.Code` matched by sentinels such as `ErrRunNotOwned` with `errors.Is`, and Rust as `tako::ErrorCode` (`ErrorCode::of(&io::Error)` for network calls, `StoreError::Rejected(Option<ErrorCode>)` for Store invalidations).

## Server-local cache

The server-local cache uses the internal socket, not a network address.
`{command:"cache", app, operation:"get"|"delete", key}` reads or removes a key
in the authenticated app/environment; optional `shared:true` selects a separate
store shared by apps on that server in the caller's environment. Omitted or
false selects the private store. The caller cannot select another environment.
`"put"` also takes `json` (serialized
JSON, at most 256 KiB) and a positive integer `ttl_ms`. Keys are nonblank and
at most 1 KiB of UTF-8. Get replies carry the JSON **string** on a hit (including
`"null"`) or `null` on a miss. Writes reply with `null`. Management rejects
this command. `tako-server` owns private `data/tako/cache.redb` files and
`<server-data>/shared-cache/<environment-digest>/cache.redb`; SDKs never open them.
The dev daemon and one-shot local run host use the same implementation.

## Network primitives

`network_call` is an internal-socket command with `{app, address, request}`. `app` remains the authenticated caller identity. `address` is a bare primitive name or `namespace.primitive`; a qualified namespace selects another app in the caller's environment. URLs, paths, extra dots, and caller-selected environments are rejected. `tako-core/src/network.rs` owns the invocation shapes and address grammar.

Requests are `call` with JSON input for direct handlers, `enqueue` with payload and options, `result` with a run ID, or `publish` with message and params. Direct handlers run without enqueueing and return JSON. The recipient supplies workflow retry defaults or channel lifecycle settings. Enqueue acknowledges a run ID; publish acknowledges the stored or ephemeral message. Result reads return null for a missing workflow/run pair, otherwise `{status,result,error}`. Result reads are short requests; clients poll rather than holding routing capacity while a workflow runs. Network delivery is attempted once. A separate client socket pool reserves storage capacity, and both client and server reject network overload immediately so nested handlers cannot queue behind waiting ancestors.

For native networks, the router selects an authenticated placement and sends `POST /_tako/network` over the private mesh. The body carries an agent-signed invocation under `tako-network-invocation-v0`, binding network, source server, destination server, caller app/environment, target app/environment, issuance time, nonce, and invocation. The caller comes from authenticated socket credentials. Protected local agent IPC signs the proof; proxies do not read identity keys. Receivers require a fresh admitted server identity matching the actual WireGuard peer, verify destination and signature, and reject expiry or replay. Generic enrolled laptops and Compose peers cannot invoke this path. Proofs cannot be relayed to another placement. Public ingress rejects it. Only after verification does the proxy wake the app and send `POST /network` with its internal host/bootstrap token; the response must echo the token. Local development and non-network same-server routing use that recipient endpoint directly. Requests and responses are bounded to 1 MiB; redirects and environment HTTP proxies are disabled. Management endpoints reject `network_call`.

JavaScript implements recipient dispatch, including flat `<app_root>/network-handlers/` functions addressed by filename. Rust implements recipient dispatch for direct handlers through `#[tako::handler("name")]`, one explicit `tako::handler::Registry` shared by the binary and the schema exporter, and the Axum adapter (`tako::axum::router_with_handlers` / `serve_with_handlers`). A Rust recipient handles `call`, uses the same success/error/unknown-handler envelopes, returns `invalid_request` for input that fails deserialization, keeps application error values private to the recipient, and applies the 1 MiB bounds. JavaScript, Go, and Rust implement socket callers. `tako gen` exports `tako-schema.json` (JSON Schema 2020-12 with version 0 `x-tako` app/primitive metadata). Root `schemas` imports local paths or HTTP(S) URLs. A committed `tako-schema.lock` embeds hashed remote schemas; updates are explicit. Consumers compile standalone TypeScript contracts (`tako.imports.ts`), Go DTOs (`tako_imports.go`), or Rust Serde DTOs (`tako_imports.rs`). Go DTO exporters describe native JSON contracts without adding recipient dispatch; the Rust schemars exporter can consume the same registry the Axum adapter dispatches. `tako.exports.d.ts` remains a JavaScript convenience export. Generation changes no package exports. Type imports do not alter network authorization or runtime registration.

## Process bootstrap

Tako exports app secrets as individual environment variables to managed apps, workers, hooks and `tako run`. Secret values override app variables. They can be inherited by child processes. `tako_core::bootstrap::validate_secret` defines the allowed names and entry size. Plain images receive only the secrets selected by `container_options.secret_env`.

`TAKO_BOOTSTRAP_DATA` carries SDK metadata. The JSON object contains the app-scoped `token`, a sorted `secretNames` array (empty when no secrets are configured), `storages`, `databases` (binding name to `{ "url", "authToken" }`), and `kv` (binding name to `{ "token" }`). SDKs populate secret accessors from the named runtime variables. The envelope omits app secret values. Service bindings can include credentials, so treat the entire envelope as private. `tako-core::bootstrap` owns the format. Upgrade the CLI, server and SDKs together and rebuild app and worker images before using this contract.

Local development HTTP processes receive `HOST=127.0.0.1` and `PORT=0`. The SDK binds an available loopback port, completes any readiness hook, and writes the resolved port to file descriptor 4. The server does not route traffic to the process before this handshake completes.

Tako-managed processes also receive `TAKO_APP_NAME` and `TAKO_INTERNAL_SOCKET`. SDKs require those variables as a pair before making workflow or channel RPCs.

Production SDK containers receive the bootstrap envelope through `TAKO_BOOTSTRAP_DATA`. For envelopes up to 60 KiB (UTF-8), the value is inline JSON. For larger envelopes, the value is exactly `file:/run/tako-bootstrap.json` and the SDK reads the JSON from that read-only mount. The SDK never follows other file paths. This keeps large payloads out of the Linux process environment. The runtime creates the read-only file inside each generation’s private bundle. HTTP apps, hooks, workers and Compose services use the same transport.

HTTP containers bind `HOST=0.0.0.0` and the configured `PORT` (default 3000). Container workflow processes receive the internal socket mount and the same app identity contract.

Standalone image releases carry `container_options`, including the container port, persistent data mount, optional numeric user mapping, and SDK mode. The host app data directory is mounted at the configured container path and `TAKO_DATA_DIR` is translated to that path, for HTTP containers and container workflow processes alike. Plain containers (`sdk = false`) receive no bootstrap token and use an ordinary HTTP health probe. Plain containers receive only explicitly selected secret variables. SDK containers retain the authenticated `/status` contract during both startup and steady-state health checks.

Compose releases carry `release_kind = "compose"` and the shared `ComposeConfig`. Each target runs the group with its own named volumes. `ComposeServiceConfig` (from `services.<name>.x-tako`) carries `envs`, `http`, optional `tcp_port` and `sdk`. `http` and `sdk` are omitted when false. Routes in any environment, including `development`, or `http: true` give the HTTP service its own backend pool. `sdk: true` without routes or `http` makes it an SDK worker or job. An `x-tako` with none of these fails validation. Untagged services remain ordinary OCI containers. Source metadata is captured in `ComposeConfig.services`, validated before service normalization, and resolved for the deployment environment. HTTP ports come from Compose expose/ports or image EXPOSE. An SDK HTTP service with no candidate uses 3000. Readiness of plain HTTP services uses runtime health checks plus a private `HEAD /` HTTP response check (any status, `Host: localhost`). The server prepares immutable service images without persisting interpolated secrets. Project identity is derived from the persistent project data path, independent of release version. Production creates immutable service generations with stable network aliases and resources. Fingerprints compare resolved configuration and image IDs. Unchanged containers are adopted. Each tagged stateless service defaults to start-first replacement with readiness and draining. Writable persistent volumes and other services default to stop-first. `deploy.update_config.order` and `monitor` control per-service updates. A pending marker precedes mutations. The active release, routes, per-release route/source-IP history, and encrypted credentials commit atomically. Recovery reconciles the committed release and cleans abandoned generations. HTTP instance cleanup owns only its container. Named volumes survive stop and deletion and are not backed up by Tako. Referenced release files are protected from pruning.

`ProjectKind::Standalone` serializes as `application` and `ProjectKind::Compose` as `application_group` in `ProjectStatus.kind`. The `managed_services` field serializes as `applications` and contains each `x-tako` service's identity, `kind` (`http`, `tcp` or `worker`), `sdk`, state, routes and instances, including explicitly stopped services with no instances. A worker's state comes from its containers. `ProjectStatus.services` reports original service names, state, health, and exit codes. `services_error` reports query failures.

`tcp_port` declares a private TCP endpoint and excludes routes, HTTP and SDK mode. Signed placements use `project/environment[:tcp_port]` for a standalone service and `project/environment/service[:tcp_port]` for a named Compose service. HTTP placements omit the port. The runtime relay supplies its environment subnet on DNS requests. Each entry in `ProjectStatus.service_urls` is a credential-free HTTP or TCP URL under `.internal`. Only the runtime bridge for that environment can reach the corresponding listener. For a remote backend the gateway sends a big-endian u16 length and the placement identity before the application data over WireGuard TCP 9849. The receiver checks server membership and a current local placement. It cannot relay a second time.

Compose services with `sdk: true` receive all group secrets as individual environment variables and the container runtime contract for their group, which is one Tako app: `TAKO_APP_NAME` (the group's deployment ID), `TAKO_INTERNAL_SOCKET=/run/tako/internal.sock`, `TAKO_BOOTSTRAP_DATA` (the inline or mounted envelope described above with the group's token, secret names, S3 storages and database bindings), `TAKO_DATA_DIR=/tako/data`, `TAKO_BUILD` and `ENV`, plus `HOST=0.0.0.0` and the selected `PORT` for HTTP apps. The group's socket directory `{data_dir}/runtime/compose/<project>` (root `runtime/compose` 0700, project 0711) is mounted read-only at `/run/tako`; the app data directory is mounted read-write at `/tako/data` with its group added. The socket there is a pinned listener for the group: it serves the shared socket's command set, accepts a command only when its `app` is the group (`internal socket app mismatch` otherwise), checks no Unix identity, and has mode 0666. `internal.sock` is a relative symlink to `internal-<pid>.sock`, so it resolves through the mount and a successor process re-binds it in place; the shared socket's link is relative too. The group token is a random 32-byte value stored encrypted with the group's credentials and committed with the deployment that first has an SDK service; it is reused afterwards and is the internal token of the group's SDK HTTP instances. Every `x-tako` service also receives the non-secret `TAKO_COMPOSE_SERVICE=<service>`, and SDKs use it to explain a missing `sdk: true` on first use of secrets, channels or workflows. The server injects runtime settings into SDK services after fingerprinting. SDK service fingerprints include separate digests of the envelope and the sorted secret map, plus `TAKO_BUILD` and the mounts. A new build or a rotated secret replaces the affected SDK services. Production never puts the envelope in the Compose client's environment. SDK HTTP readiness is `GET /status` with `Host: <app>.tako` and `x-tako-internal-token`; it requires a 2xx response that echoes the token, in addition to runtime health checks. A deploy fails if an SDK service sets the runtime variables (or `HOST`/`PORT` for HTTP apps) itself or mounts over `/run/tako`, `/run/tako-bootstrap.json` or `/tako/data`, or if the group binds local storage. Channel, presence and store requests are authorized by the SDK service that owns the matched route, with the group token; on a route owned by a plain service the proxy answers 404 with an error that names `sdk: true`. Publishes from any SDK service go to the group's channel store.

A Compose group with an SDK service has a workflow runtime whose workers are external: always-on Compose services that use the group's socket. Its supervisor never spawns processes, waking and schedule bootstrap do nothing, and enqueue is accepted unless the runtime drains. A deploy prepares and installs the new release's runtime before starting its SDK containers; a failed rollout reinstalls the previous release's runtime. Only a worker of the current build registers schedules; schedules stored before a server restart stay active. Compose groups with SDK services reject Tako-managed worker commands, counts and concurrency.

Management `start` and `stop` carry `{app, service?}`. Omitting `service` selects the deployment; for Compose this includes all services in the group. A service selector must name an `x-tako` service. Scale without a service selects the group's only HTTP app. Group and per-app stopped intent is stored separately from replica counts and committed with deployment state, so deploy, rollback, and restart preserve both. Starting a group preserves individually stopped apps; starting an app while its group is stopped is rejected. Explicitly stopped dependencies remain stopped when their consumers start or redeploy, even with `depends_on`. Scale updates the configured count without resuming stopped apps. Child deletion is rejected; remove a service through a group deployment or delete the entire group. Stopping a standalone application also prevents request-triggered cold starts and stops workflows. Starting it resumes workflows and the configured minimum, warming one instance when the minimum is zero.

## Local object storage

The Rust development and production proxies own signed `/_tako/storages/<binding>/<key>` GET/PUT routes. The SDK only signs URLs; it does not handle these requests or read/write local storage files. Proxies select the application from its matched route, then validate that app's binding and HMAC before opening storage. The signed payload is `METHOD\nBINDING\nENCODED_KEY\nEXPIRES` using the binding's signing key and HMAC-SHA256.

`tako-storage` delegates object operations to Apache `object_store`. Local roots are in the application's private Tako data area. Development roots also include a stable hash of the registration/config identity. Object and directory writes are synced before acknowledgment. Local uploads share the production 128 MiB request-body limit. Storage requests do not require a running app worker.

Local binding paths and logical object keys use `object_store::path` encoding in the private filesystem. This keeps literal `%`, `#`, and backslash characters distinct from backend staging names. Signed URLs continue to encode the original logical key.

## Health probes

The server probes `GET /status` with `Host: <app>.tako` and an `X-Tako-Internal-Token` header. Tako SDK adapters own this internal endpoint. A healthy response must be successful and echo the token header so an unrelated public `/status` route cannot satisfy the probe.

The token is infrastructure-only. SDKs must not expose it to application code or public responses.

`ProjectStatus.recovery` is present only while the server has replaced instances since the last deploy, scale, or stable minute. It carries `restart_count`, `last_exit` (`reason` of `crashed`, `unhealthy`, or `failed_to_start`; the observed `exit_code` or `signal` when the process exited by itself; `at_unix_secs`), and `next_restart_at_unix_secs` while replacement is backing off.

## Workflow storage

Each deployed project and environment has a JetStream file stream named `WF_<sha256(deployment_id)>`. A workflow deployment requests the network broker and opens this stream. No SQL deployment alias, database grant or user-visible workflow credential is required. Operator queries open existing streams only. Local development uses a project-local database.

The server replays compressed version-0 JSON frames into an in-memory SQLite index. Each frame holds ordered changes to the workflow tables in lexicographic order by table name, encoded as triples of table index, SQLite rowid and a column array or null for deletion. A full frame replaces the index. Only row values cross the wire. A writer publishes against the last applied stream sequence and commits its index after the broker acknowledges the append. A conflicting sequence forces a refresh and retry. An ambiguous write returns an uncertain result. A later operation replays the actual stream before evaluating any commands. Lease comparisons use the stream leader timestamp from the same stream-info response as the expected sequence. Eligibility, schedules and history use the caller clock.

After 1,024 commits the writer considers a full checkpoint every 128 commits. Only a committed full frame allows purging the prefix before its sequence. A compressed checkpoint above 7 MiB skips compaction. The index and retained history can grow, and there is no off-network workflow archive. Servers must keep clocks synchronized across broker leadership changes.

## Workflow claim ownership

`ClaimRun.worker_id` identifies a worker process for concurrency accounting.
Every successful claim returns a fresh opaque `RunPayload.worker_id`. The worker
must echo that returned identifier on all heartbeats, checkpoints, and lifecycle
mutations. Reclaiming a run produces a different owner even within the same
process, so a delayed earlier attempt cannot mutate the new attempt's state.
SDK process identities also include randomness to avoid PID reuse across hosts
or restarts. Ownership checks fence database writes, not external side effects;
workflow execution remains at least once.

## Workflow checkpoints

`save_step` stores the first JSON result for a step name within an app and run.
A successful reply contains `data.result`, including when the result is null.
If a reply is lost and the worker saves a different value on retry, the server
returns the original result. Workers cache and use that result for the current
execution, including child calls, sleep wake times and wait deadlines. This
keeps execution consistent with replay. Step bodies can still run more than once.

## Workflow results and child calls

`CompleteRun` carries a JSON `result` (null for no return value). The store atomically commits it with the succeeded status, guarded by the current claim owner. The hosted store persists it in `tako_workflow_runs.result` and removes it with retained run history. `GetRunResult {app,name,id}` is an authenticated runtime-socket command; a mismatched workflow name is a missing run, and the app/environment scope is enforced by the same peer authentication as enqueue. It is not a management command.

JavaScript `.run()` combines enqueue and result waiting. In a workflow, the SDK saves a child ID and call identity before enqueueing, repeats an uncertain enqueue with that ID, and checkpoints the terminal outcome. A pending child of the same app parks the parent with `WaitForRun {app,id,worker_id,step_name,target_name,target_id,timeout_at_ms?}`, which replies `{delivered}`. The parked run waits on the reserved event `__run:<target_id>`, and every transaction that finishes the target wakes it with the target's `RunResult` saved as the step result: completion, bail, final failure, operator cancel, and a reclaim that ends the run dead. A target that has already finished, is missing, or belongs to another workflow than `target_name` saves its outcome at once, and the run is due immediately; a timeout saves `null`. The wait and the finishing of its target are each one transaction in the same database, so a parent can never park after its child finished unseen. Children reached through a network handle may live in another store, so the SDK polls them with `DeferRun` instead, backing off from one second to one minute. Either way the parent releases its claim/concurrency slot without spending a retry. Result waits checkpoint their deadline across replay; a timeout does not cancel the child. Named `ctx.run` steps scope child-call order. IDs remain deduplicated only while child history is retained. Detached `.enqueue()` and direct handler `call()` do not gain automatic workflow checkpoints.

## Workflow signals

`WaitForEvent {app,id,worker_id,step_name,event_name,timeout_at_ms?}` parks the claimed run on an event and replies `{delivered}`. `Signal {app,event_name,payload,run_id?}` delivers a payload; event names starting with `__` are reserved for Tako and rejected with `invalid_request`.

Without `run_id`, a signal is a broadcast: every run parked on `event_name` gets the payload as its step result and is due now. Nothing is kept for a run that is not parked yet. The reply is `{woken}`.

With `run_id`, a signal goes to that run only and the reply is `{status}`:

| `status`    | Meaning                                                                                                                                                                                              |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `delivered` | The run was parked on `event_name`; the payload became its step result and the run is due now.                                                                                                       |
| `buffered`  | The run is not parked on `event_name`; the payload is stored in the run's inbox.                                                                                                                     |
| `duplicate` | The run already holds a value for `event_name`: a buffered signal, or a saved step named `event_name` (SDK waits use the event name as their step name). The first value wins; this one is not kept. |
| `finished`  | The run has finished. Nothing is stored.                                                                                                                                                             |
| `missing`   | No retained run has this ID. Nothing is stored.                                                                                                                                                      |

Run-addressed event names are 1–255 bytes without control characters. `WaitForEvent` consumes a buffered payload for its `event_name` in the same transaction that would park the run: the payload becomes the step result, the inbox entry is removed, the run is due now, and the reply is `{delivered: true}`. The worker loses its claim either way. The database's write lock orders a signal with the wait, so a run-addressed signal is either delivered to a parked run or consumed by its next wait; it cannot fall between the two. Signals reach the inbox only after their transaction commits.

An inbox holds at most 1,000 entries and 8 MiB of payload JSON per run. A signal past either limit is rejected with `signal_inbox_full` and nothing is stored; delivery to a parked run needs no inbox room. Entries a run never consumes stay until the run is pruned with its history, so a reused run ID starts with an empty inbox. `GetWorkflowRun` lists the 100 oldest entries (name, receipt time, payload size) with the total count.

A wait whose deadline has passed is timed out: its step is `null`. What counts is when the value arrived, never how soon the run registers its wait or is claimed. A signal or awaited outcome that arrives after the deadline leaves the wait timed out, including one buffered (or a target that finished) after the deadline but before `WaitForEvent`/`WaitForRun` registers the wait; such a late buffered signal stays in the inbox unconsumed. A run-addressed signal that finds its wait already timed out reports `duplicate`.

A raw `WaitForEvent` whose `step_name` differs from its `event_name` saves the payload under `step_name`, so a later signal for the event is buffered for the next wait rather than reported as a duplicate. Step names starting with `__` are reserved for Tako's own checkpoints; SDK workers fail a run that uses one.

SDK workers save a wait's deadline as the step `__wait:<step_name>` (`{timeoutAt}` in Unix ms) before the first `WaitForEvent`, and reuse it on replay, so the timeout counts from the first time the run reached the wait.

## Workflow schedules

A starting worker sends `RegisterSchedules {app,build?,schedules}` with the complete set from every worker group. The build is the worker's `TAKO_BUILD`. Each installed runtime accepts its own build's first successful registration. An empty set removes every schedule. An explicit deployment or rollback allocates a revision. The server commits that revision with the local release, and the shared store checks it atomically with schedule replacement, including after server recovery, so an older release restarting cannot overwrite a newer registration.

Each `ScheduleSpec` is `{name,cron,max_attempts?}`. Five-field Unix cron runs in UTC with Sunday numbered 0 or 7. Seconds-first expressions with an optional year and the existing aliases use the Rust `cron` grammar. JavaScript sends `retries + 1` and Go sends `WithMaxAttempts` as the total attempt budget. The default is three attempts.

## Workflow run operations

Operators inspect and repair runs with four management commands: `ListWorkflowRuns {app,status?,name?,limit?}`, `GetWorkflowRun {app,id}`, `RetryWorkflowRun {app,id}`, and `CancelWorkflowRun {app,id}`. They are app-scoped like other application commands; list and get are read-only. The internal socket rejects them, so an app process cannot list or change runs, its own included. The worker's `CancelRun` is a different command: it carries the claim owner and ends the run from inside its handler.

Every server of the environment answers from the same hosted store, so any reachable server can serve these commands. A stopped app's runs stay readable.

List returns the newest runs first, 50 by default and at most 200. Get returns every run field, the 100 most recent saved steps, the run's event waits, and its oldest 100 buffered signals with `signals_total`. Replies must fit one 1 MiB JSONL frame, so the server caps stored text: the payload and result at 32 KiB, each step result at 2 KiB, and errors at 8 KiB (1 KiB in lists). Workflow, step and event names and claim owners are cut to 256 bytes. A reply serializes to at most 768 KiB: a list stops early and sets `has_more`, and a run drops its oldest steps; waits and buffered signals are never dropped. A capped JSON value carries `truncated: true`, its stored size, and a UTF-8-safe text preview instead of the value. A run parked until a signal reports no due time.

Retry accepts only `dead` and `cancelled` runs. The run becomes `pending`, due now, with its attempts reset and its saved steps kept, so the handler resumes after its last checkpoint. Cancel accepts `pending` and `running` runs and removes their event waits. A running attempt loses its claim: its later heartbeats, checkpoints, and lifecycle writes are rejected with the same `run_not_owned` error as a reclaimed attempt's, and reclaim leaves the cancelled run alone. SDK workers treat that code on a worker write as lost ownership. They stop the attempt at its next checkpoint without failing, retrying, or completing the run; side effects already started are not undone.

## Ephemeral channels

Channel registry metadata, authorization responses, and internal publish lifecycle metadata carry optional `ephemeral: true`. Omission or false selects durable delivery. Ephemeral definitions omit `replayWindowMs`; supplying both is invalid. Durability is a definition setting and cannot be changed by client input or an authorization grant.

Ephemeral publication uses a bounded in-memory broadcast bus shared by handles for the same deployed app database path. Event allocation, local delivery and publication enqueueing share an in-memory order independent of the durable writer lock. Publishing and ingest do not access the replay database. `eventId.origin` is `live_` followed by a random 32-byte base64url incarnation, and `eventId.sequence` starts at one for that incarnation. Receiving handles remember at most 256 origins and their latest sequences in memory; repeats and older sequences are discarded while remembered, sequence gaps do not invalidate durable replay, and recreating the state forgets duplicate history. Ephemeral events have no lifecycle or creation timestamp for replay. Durable events retain their persisted origin, sequence and gap handling.

Native brokers forward local ephemeral events once to connected peers, regardless of local subscriber count; peers deliver locally without rebroadcasting. A connection-local identity on queued inbound commands rejects frames from an obsolete connection after peer replacement, in addition to membership-generation checks. Ephemeral broker commands, publication buffers, peer queues and proxy-notification queues are separate from durable traffic. Peer and notification queues reserve 64 packets and 2 MiB per receiver for each delivery class, with independent shared byte budgets; ephemeral overflow drops new events without evicting peers or fencing durable replay. A full ephemeral inbound command queue drops remote live events so subsequent durable/control frames can be admitted. Shared connection loss still fences durable replay.

Only active reachable subscriptions receive events; subscriber buffers hold 64 messages, lagging subscribers skip evicted events, and reconnects have no replay. Acceptance acknowledges local best-effort fanout, not remote/browser receipt. Per-origin order is preserved within an incarnation; concurrent origins have no total order. A lost publish acknowledgement is ambiguous, so retrying can create a second event. Applications tolerate loss and repeats and recover authoritative state independently. Ephemeral `ChannelMessage` values have an empty `id`; SSE frames omit the replay ID. Local development reads the channel registry for params and the auth scheme and takes the delivery mode from the app's authorize answer, as production does.

## Channel streams

### Hosted channel replay

An explicit `[envs.<env>.channels].db` names the hosted Limebase database of the channel runtime, including Store invalidations. Otherwise the CLI selects an app/environment-owned database for a channel-capable release (JavaScript definition files under `app_root`, dynamically registering native runtimes, SDK-enabled containers, or Compose with an SDK service). The generated name is deterministic; the directory record must identify the same owner, not merely match by name. All app servers use the recorded home. Local development serves the project's `.tako/data/tako/channels.limebase` from the dev daemon's database host.

The server persists hosted replay as `Deploy.databases["@channels"]`, a `DatabaseBinding` that cannot be named by an app SQL alias. The loopback database host authenticates its server-only token; remote forwarding uses a distinct `<app>/<env>#channels` grant and peer key. `RunRelease` cannot request this binding. No SDK bootstrap, worker, release command, or app migration receives it. Replay access alone does not authorize an app-scoped SQL migration or release snapshot. If an operator explicitly grants ordinary SQL on the same user-selected database, that grant covers the entire database, including all replay tables.

The hosted database owns the sequence, epoch, stream heads, replay floors, close markers and messages under the deployed app ID. Identical channel names and params in two app IDs do not address the same stream, even in one physical database. Each channel's `replayWindowMs` is the only retention: there is no byte, message-count or maximum-age cap. A durable append and its bookkeeping commit together, including deleting its own stream's expired messages; maintenance deletes what quiet streams leave behind. peers receive wake notifications, not additional copies of the event. Readers also poll the shared heads. Hosted cursors use the `s1` format with that app's epoch and stream identity. A missed wake or broker restart need not invalidate retained shared history. Replacing the database through restore or import changes the staged replay epochs so pre-replacement cursors reset. Ephemeral delivery and native presence leases use broker memory, not these tables.

An app without a hosted binding has no channel store; channel requests fail until a channel-capable release is deployed. A new replay database starts with an empty timeline. Deploy is not an atomic cutover across servers and transports. Readers must tolerate reset and reload authoritative state. Hosted replay has its database home's availability and optional backups; it is bounded and offers neither permanent history nor exactly-once delivery.

### Stream identity and delivery

A channel stream is identified by the channel name and its validated params. Subscribers, WebSocket connections, client WebSocket publishes, replay, cursors, budgets, and fan-out are per stream, for durable and ephemeral channels, on one server and across the mesh. Absent params and an empty object select the channel's single unparameterized stream. Presence keeps one transport stream per presence name; its membership is scoped by params separately.

SSE subscribe requests use `/_tako/channels/sse/<name>` and dedicated WebSocket connects use `/_tako/channels/ws/<name>`. A dedicated WebSocket accepts client frames (auth, presence updates and publishes) of at most 1 MiB, the event limit; the JavaScript SDK refuses a larger `send()`. These requests carry params as flat query pairs, excluding the reserved WebSocket cursor key `last_message_id`. The server coerces each value by the type its params schema declares for that property (`integer`, `number`, `boolean`; anything else stays a string) and validates the result against the schema, in production and local development. Each distinct param value selects a stream, so a param the schema does not declare under `properties` is rejected (`400`, `invalid channel params: unknown param '<name>'`, before authorization and before any stream bookkeeping) unless the schema explicitly sets `additionalProperties: true`, whatever JSON Schema's own default; a schema without properties accepts no params. A channel or presence params schema must be one object schema with its params under top-level `properties`: a schema that is not an object, has a `type` other than `object`, uses `$ref`, `$dynamicRef`, or `patternProperties` at the top level, or has a top-level combinator (`allOf`, `anyOf`, `oneOf`, `not`, `if`/`then`/`else`, `dependentSchemas`) one of whose subschemas, at any depth of nested combinators, names a param under `properties` that the top-level `properties` does not declare (the error names it), or declares `patternProperties`, `additionalProperties` other than `false`, `$ref`, or `$dynamicRef` fails every subscribe, connect, publish, and close with `invalid channel schema: ...` (a logged `500` on subscribe), and the JavaScript and Go definitions reject it when the channel is defined. A top-level combinator that only adds constraints over the declared params, such as `oneOf: [{ required: ["userId"] }, { required: ["teamId"] }]`, or `if: { properties: { kind: { const: "team" } } }, then: { required: ["teamId"] }` with `kind` and `teamId` declared, is allowed and enforced. The server checks every channel and presence params schema once when it loads a build's channel registry and logs a warning for each invalid one; the registry still loads. The reserved query keys below are not params and are unaffected. WebSocket requests are checked the same way before the upgrade. The JavaScript `defineChannel`/`definePresence`, Go `Channels.Register`, and Rust `PresenceDefinition` emit `additionalProperties: false` when no schema (or, in JavaScript, no explicit setting) is given; Store schemas are unchanged. Canonicalization matches Stores and presence: object keys are sorted, null entries are dropped, and integral numbers compare equal (`1` and `1.0`).

The internal `channel_publish` command is `{ "command": "channel_publish", "app", "channel", "params", "build", "payload" }`. `channel` is the public name. `params` is a JSON object, at most 16 KiB, or omitted/null for the unparameterized stream; values must have the types subscribers' query values are coerced to. A query cannot carry null, so a `null` param value is rejected (`channel param '<name>' is null`) rather than dropped: dropping it would select a different stream, the unparameterized one if it was the only param. `build` is the publisher's `TAKO_BUILD`. When the server has loaded the channel registry for that build, it rejects a channel that build does not define (`channel publish failed: bad request: channel '<name>' is not defined by build <build>`; the same for `channel_close`), validates `params` against the channel's params schema, including the undeclared-param rule, and rejects mismatches; without a loaded registry only the shape is checked; it never loads the registry for a publish. Stores ignore `params` and keep scoping invalidations by `payload.scopeParams`. The acknowledgement and every delivered `ChannelMessage` carry the public channel name; the internal stream key is never sent to clients or apps. Names starting with `tako.stream:` are reserved and rejected as routes and publish targets.

Channel params are flat scalars. The JavaScript SDK serializes each subscribe/connect param as a query value (dropping `undefined` and null, rejecting objects, arrays, and non-finite numbers) and, for a publish, sends what the server would bind for that query: each value is serialized the same way, then coerced by the definition's declared property type. A value a JavaScript number cannot carry exactly would bind different streams on the two sides, so with a definition the SDK rejects, when a handle is bound and again on subscribe, connect, publish, and close, an `integer` param that is not a safe integer (magnitude above 2^53 - 1, number, `bigint`, or numeric string) and a `number` param that is not finite (such as `1e400`). `channel_publish` omits `params` for the unparameterized stream and `build` when `TAKO_BUILD` is unset. A network `publish` request's `params` are validated against the recipient's definition and select the stream as a local publish does. Go has no server-side channel publish.

Replay cursors are opaque strings that name their stream (`s1.<epoch>.<stream>.<position>`), so a cursor from one params binding, or a bare numeric position, is stale on another stream and the client resets. Stream bookkeeping is released once a stream retains no messages and has had no activity for longer than its longest connection lifetime plus a grace period; a released stream restarts at the store's current head, so cursors from its earlier life reset. An app keeps bookkeeping for at most 100,000 streams (the default total replay message budget). Starting another stream derived from params (a channel stream or a Store scope) beyond that fails with a logged storage error (`500` for a subscribe, `channel publish failed: storage error: channel stream limit reached ...` for a publish); existing streams and unparameterized channel names are never refused, and a mesh event for a new stream at the limit is acknowledged and dropped: that server's readers of the stream never receive it, without a gap or reset, and the network agent logs a warning naming the app and the limit at most once a minute, with the number of events dropped. The store keeps a per-app stream count beside the metadata, so the limit check reads one row however many streams exist. Maintenance runs every second with bounded work: age pruning visits at most 1,000 streams per tick, continuing after the last one next tick, and at most 1,000 idle streams are released per tick, both through indexes. Readers compute expired history themselves (rows older than the replay window, or every row of a stream idle past its inactivity TTL), so late pruning never serves expired messages or resumes an expired cursor. The hosted store stamps every message and stream activity, and judges every age (reader floors, pruning, idle release), by the database server's clock, so servers whose clocks differ from it agree on what has expired.

Subscribe and connect requests may add the reserved query pair `from=start` to read every retained message of the stream instead of starting at its head. Any other `from` value is rejected with 400. An explicit cursor (`Last-Event-ID` for SSE; the `last_message_id` query or `tako.auth` `lastMessageId` for WebSocket) wins over `from`. If retention already dropped the beginning, the reader gets what is retained, without a reset. Ephemeral streams retain nothing, so `from=start` reads live messages only. `from` and `last_message_id` are never channel params: they are stripped from the params query (after percent-decoding), and publish or close params naming them are rejected.

The internal `channel_close` command is `{ "command": "channel_close", "app", "channel", "params", "build", "lifecycle" }`. `channel`, `params`, and `build` select and check the stream exactly as for `channel_publish`; `lifecycle` is the definition's lifecycle in the shape of a publish payload's `lifecycle` and may be omitted. It appends a durable terminal marker, a row of the reserved type `tako.close`, and replies `{ "id", "channel", "type": "tako.close", "data": null }` with the public channel name (`eventId` as for publish acknowledgements). Closing a closed stream succeeds and returns the existing marker. Ephemeral channels, Stores, and presence spaces cannot be closed (`channel close failed: bad request: ...`). While the marker is retained, `channel_publish` to that stream fails with `channel publish failed: channel stream is closed` and leaves the stream untouched (its lifecycle and activity time are applied only with an accepted append, so rejected publishes cannot keep an inactivity-TTL stream alive); no publish payload, server-side or WebSocket client, may use the type `tako.close`. The marker replicates over the mesh like a message, survives restarts, and is never delivered as an application message. Close wins on every replay node. Once a stream has a retained marker, ingest acknowledges and drops any later event for it, a publish or a second marker, without storing or delivering it; the origin's sequence still advances, so the drop is no replication gap. The exception is an event made after the marker had expired, which the stream's own server accepted because it had reopened: each durable mesh event also carries `created_at_unix_ms`, the origin's creation time, every peer stamps its stored copy with it (so a message and a marker age out at the same moment on every node, whenever each one prunes), bounded by its own clock: a stamp is never later than the peer's current time, never more than 2 seconds earlier, and never earlier than the newest row already stored for that stream (or than the peer's current time, when that row is stamped later), so creation times grow with replay positions in every stream. A peer still holding a marker applies any later event from the server that made that marker: each server's events arrive in the order it made them, and it accepts publishes to the stream only once it has reopened it, however late its marker reached the peer. It applies an event from another server whose creation time as sent, capped at the peer's current time plus 2 seconds (so a fast clock cannot turn a publish that raced the close into a reopen), is later than the marker's stored stamp and at or past its expiry by the stream's replay window, the store age cap, or the inactivity TTL counted from the close, allowing 2 seconds of clock skew between servers; the marker counts as expired when it has under the window and TTL of the event's `lifecycle` (the definition its server used) or under the peer's stored ones, since a deploy that changed the window leaves the event's server judging its marker by either. It first deletes the marker and the closed history, as the reopened server did, which sets the stream's replay floor to the marker: a cursor below the marker gets the stale-cursor reset, while one exactly at it, whose reader already got the close, stays valid, as at the reopened server once its maintenance deleted the marker. An event without `created_at_unix_ms` keeps close-wins. A close is therefore ordered after its own server's earlier publishes, which reach peers first, while a publish from another server that races the close may be dropped (servers that applied it before the marker keep it). Each durable mesh event (`ChannelPublication::Event`) carries an optional `lifecycle` (`replayWindowMs`, `inactivityTtlMs`, `keepaliveIntervalMs`, `maxConnectionLifetimeMs`): the origin stream's lifecycle after the append. A peer creates or updates the stream with it, so a stream first seen through replication, and its marker, are retained as long as on the origin rather than under the default ten-minute window; an event without it keeps the peer's current lifecycle (the default for a new stream). The closed state lasts as long as the stream's retained history: once retention deletes the marker the stream is open again, and an idle released stream starts fresh.

Readers receive every message before the marker, then the terminal signal, then the server ends the connection. SSE sends `id: <marker cursor>\nevent: tako.close\ndata: {}\n\n` and ends the response. WebSocket sends a close frame with code 4200 and reason `stream-closed` (`ChannelCloseCode::StreamClosed`, errkit code `SVUM3R`); a WebSocket client publish that races the close gets the same frame. A reader whose cursor is at or after the marker, or that connects at the head of a closed stream, receives the terminal signal at once; one connecting with `from=start` or an earlier cursor replays the retained messages first. The terminal signal is final: clients must not reconnect. `tako.reset`, close code 4410, a 1000 `connection expired` close, and an ended SSE response without `tako.close` remain reconnectable.

The JavaScript SDK's `channel(params).close()` sends `channel_close` with params normalized as for `channel_publish`, `build` when `TAKO_BUILD` is set, and the definition's lifecycle; params and build are omitted when empty or unset, as for publish. It rejects ephemeral definitions and runs only in the server runtime. Its `from: "start"` subscribe/connect option sends `from=start` only when no cursor is given. The SDK treats SSE `tako.close` and WebSocket 4200 as final, calling `close()` on a custom `EventSource`, and never delivers the marker as an application message. JavaScript `defineChannel` and Go `Channels.Register` reject channel and presence params schemas that declare `from` or `last_message_id`; Store params travel as JSON and are not affected. Go has no server-side channel publish or close, network `publish` has no close operation, and neither Go nor Rust has a channel subscribe client.

Opening the replay writer clamps previously stored future message and activity timestamps to the current local time, preserving message order and allowing old rows to age out without changing message IDs. On native networks the channel writer is the network agent's broker. It accepts lifecycle settings atomically with each publish; transport failures never select a weaker publish path. Server upgrades restart the running network agent and standby before releasing upgrade mode, including when the primary binary is already current.

### Shared WebSocket transport

`GET /_tako/channels/ws` upgrades to one multiplexed WebSocket per app/environment. The JavaScript SDK pools writable WebSocket channels and Presence by origin, normalized credentials, factory identity, and configuration generation within each tab. SSE subscriptions and Store notification streams keep their dedicated HTTP connections. `connection: "dedicated"` uses `/_tako/channels/ws/<name>`. SSE uses `/_tako/channels/sse/<name>`; the SSE path rejects WebSocket upgrades, and WS paths require an upgrade. Transport names are path namespaces, so channels named `ws` or `sse` remain valid.

Client JSON commands are `{ "type": "subscribe", "id", "channel", "query", "headers"?, "token"?, "cursor"?, "from"? }`, `{ "type": "unsubscribe", "id" }`, and `{ "type": "send", "id", "data" }`. `query` is the encoded params query. Each subscription resolves the current production app instance, then runs the existing `connect` authorization and params validation; a WebSocket grant is required, and Stores cannot join. Only the definition's declared auth header is read from `headers`; an optional `token` supplies that header when it is absent, matching dedicated `tako.auth` semantics for custom header names. Cookies, origin, and routing authority come from the physical handshake. Each subscription owns its replay cursor and presence membership. Unsubscribe cancels pending authorization and delivery and drops its presence session; the existing presence lease covers lost cleanup. Reused IDs cannot receive frames queued by an older subscription generation.

Presence cleanup completes any in-flight backend update before issuing removal, including cancellation during the first join. This prevents a successful delayed write from restoring a membership after cleanup; the lease still covers failed or lost cleanup.

The SDK's `resetChannelConnections()` closes all pooled subscriptions with retryable `1012` and advances the pool generation. Applications must call it after session cookies change on login/logout/account switching, before new subscriptions mount; HttpOnly changes cannot be detected automatically. Token-based account changes also require reset to retire existing subscriptions. `configureChannels` resets active pools after installing the new configuration. Pending token resolutions cannot join retired connections. React hooks reconnect; low-level callers own reconnection. Dedicated connections provide fresh handshakes when the application cannot integrate session reset.

Server commands are `{ "type": "subscribed", "id" }`, `{ "type": "unsubscribed", "id" }`, `{ "type": "data", "id", "data": "<JSON fragment>", "end": boolean }`, and `{ "type": "closed", "id", "code", "reason" }`. `subscribed` is sent only after the replay position and live watchers are installed. UTF-8 fragments are ordered within a subscription and can interleave across subscriptions; consumers deliver only complete messages. Logical close codes preserve `4200` (terminal stream), `4410` (reset), `4400`/`4401`/`4403`/`4404` (invalid request or authorization), `4429` (capacity), and `1009` (oversize). Closing one subscription does not close the socket. If the app authorize endpoint becomes unavailable (logical `1013`), the physical socket closes with `1012` so reconnection resolves the current app instance after a redeploy or scale-to-zero.

Limits: 32 subscriptions including pending auth, 64 KiB incoming command frames, 1 MiB complete delivered events, 8 KiB raw UTF-8 fragments, a 16-frame outgoing queue, and 16 pending publish commands per subscription. Shared replay reads one record at a time; bounded serialization stops above the message budget. Socket writes and auth time out after 10 seconds. If a terminal subscription frame cannot enter the bounded output queue before its deadline, a separate signal closes the physical connection with retryable `1012`; clients cannot remain attached to a silently ended subscription. Connection pings run every 25 seconds and expire after 75 seconds without client traffic. Large application records must be streamed as smaller events. No batching delay is added. React hooks reconnect independently; low-level `connect()` returns one logical socket whose owner handles reconnection. Releasing the last logical socket closes the physical connection after the current turn.

## Presence

JavaScript, Go, and Rust presence definitions use the channel registry and authorization endpoint, with wire names prefixed by `tako.presence:`. Channel and presence names therefore have separate namespaces. The connect authorization result supplies the trusted `subject`; it must succeed before the server creates a presence session or returns membership.

Presence uses the channel WebSocket route. After authorization, the server sends `{ "type": "tako.presence.ready" }`. The client then sends `{ "type": "tako.presence", "data": ... }` to join or replace its metadata. Client updates cannot choose a subject or connection ID. Metadata is JSON and is limited to 16 KiB.

Server snapshots are `{ "type": "tako.presence", "connectionId": "...", "members": [{ "connectionId": "...", "subject": "...", "data": ... }] }`; anonymous entries omit `subject`. These control frames have no replay ID and are never stored as channel messages. The React hook waits for `ready` before joining so its update cannot precede a browser's first-frame auth envelope.

Membership is scoped by deployed app/environment, wire name, and canonical validated params. Every authorized connection within one scope sees the same members. Params are serialized with recursively sorted object keys, then the wire name and params tuple is hashed with SHA-256 to produce a fixed-size storage key; query ordering does not create separate spaces. Each connection gets a server-generated ID, including separate tabs for one subject.

The client renews a 45-second lease with an update every 15 seconds. Disconnect cleanup removes its record; expiry covers network loss and process crashes. Snapshots poll shared state at approximately one-second intervals. Native brokers keep leases in memory and exchange them with trusted peers; leases are never stored in the replay database. Local dev uses the same WebSocket session loop and an in-memory store, and authorizes connections through the app as production does.

## Stores

JavaScript, Go, and Rust store definitions reuse the channel registry and
authorization endpoint with `tako.store:` wire names. Public reads use
`GET /_tako/stores/<name>?params=<JSON-object>`; live subscriptions use the SSE
channel route with that prefixed name and the same `params` JSON query envelope.
The client URL-encodes the complete object, preserving arrays, objects, nulls,
and numeric/string distinctions. Store channels reject WebSocket/client publishing.
Both routes validate the decoded params object against the registered schema and independently
authorize the subscribe operation. Names use
`^[A-Za-z0-9][A-Za-z0-9._-]{0,255}$`; validated params are JSON objects capped at
16 KiB.

After authorization, the proxy calls `POST /stores/load` on the app's internal
host using the bootstrap token. The request is `{ "store": "<public-name>",
"params": {...}, "subject"?: "<verified-subject>" }`; the subject comes only
from authorization. The SDK responds with `{ "data": ..., "offline"?: {
"maxAgeMs": <positive-safe-integer>, "version": "<1–128-byte-string>" } }`.
Bodies and responses are capped at 1 MiB. Public responses are `no-store`; the
proxy never forwards the bootstrap token or private loader error details.
Loader data is sent only to its requesting reader.

The trusted internal `channel_publish` command publishes an invalidation to the
base `tako.store:<name>` with payload `{ "type": "tako.store.invalidate",
"data": {}, "scopeParams": {...} }`. The native transport derives an opaque
storage key from the wire name and canonical params using SHA-256; it normalizes
equivalent integral numeric values before hashing. Params are consumed as routing
metadata and never sent to subscribers. App/environment identity remains part of
the underlying channel store namespace. Publication affects exactly one params
scope; there is no wildcard invalidation.

Every SSE connection starts from the current notification cursor and sends
`{ "type": "tako.store.ready", "data": {} }` after its change watcher and
cursor are established. Subsequent notifications are
`{ "type": "tako.store.invalidate", "data": {} }`. Store frames carry no
client replay cursor. Clients reload after ready and invalidation, coalesce
notifications during loads, and reload again after reconnect; no snapshot or
intermediate database-state replay is promised.

Development uses the same Store validation and authorization as production,
with in-memory notification storage. Production uses the hosted channel replay database, which
carries notifications across servers. Invalidations omit lifecycle settings to preserve subscriber settings and include `build` when `TAKO_BUILD` is set. Store invalidation is
separate from the application database transaction. Durable commit-and-notify
requires an application-owned outbox.

Offline caching is a client concern gated by the response's opt-in policy and
an explicit client cache scope/version. The browser stores no credentials,
bounds persisted data, honors expiry, and purges the active result and cache
entry on authorization denial. Offline writes and conflict resolution are not
part of this protocol.

## Changing the protocol

Update the typed owner, every producer and consumer, and the serialization or integration tests in one change. Update this document only when a cross-component boundary or invariant changes. User-facing behavior belongs in the website docs and SDK READMEs.

The internal-socket commands the SDKs send, the replies they parse, and the bootstrap envelope have JSON fixtures in `test-support/wire/`. `tako-core` tests generate them from the typed owners; the JavaScript, Go, and Rust SDK tests check their request builders and reply parsers against the same files.

## Public development tunnels

The public tunnel relay (`tako-sh/tunnel`) and `tako-dev-server` negotiate
`tako-tunnel-v0` as their WebSocket subprotocol. Each binary WebSocket message is a
named MessagePack value; byte payloads use MessagePack binary values. The mirrored
`tunnel_wire.rs` files own this contract and must change together. The relay
rejects clients without the subprotocol with HTTP 426. There is no legacy fallback.

HTTP exchanges are `Request` → `Response` headers → `ResponseChunk`* →
`ResponseEnd`. `ResponseError` means the body was truncated; a dropped connection
also fails unfinished bodies. `Cancel` aborts the request task. Each response has
a 128 KiB byte credit window. Each chunk consumes `max(length, 1024)` credits to
bound tiny-frame overhead; the relay sends `ResponseCredit { id, bytes }` for
that amount when its downstream body is consumed. Both peers enforce the budget.
Chunks are at most 64 KiB and are flushed without batching SSE events.
Each session allows 256 concurrent HTTP requests and 32 WebSockets. When a
session runs out of HTTP slots, bodyless GET and HEAD requests can wait up to
5 seconds in a queue capped at 256 waiters across the relay. The wait counts
toward the 30-second header deadline. Response bodies have no total timeout.

The relay admits requests before reading uploads. Uploads must finish within
15 seconds and fit in 2 MiB. WebSocket messages are limited to 1 MiB. Bodyless
GET and HEAD requests bypass the 128 shared slots for pending uploads, other
HTTP requests awaiting headers and WebSocket handshakes. Active streams are
limited to 512 per SSH key and 2,048 across the relay, including up to 256
WebSockets. Exhausted capacity or an expired queue wait returns HTTP 503.

Registration challenges are opaque authenticated tokens with a five-minute
expiry. Clients sign the returned nonce unchanged. Only a successfully signed
registration consumes replay-cache space: up to 64 per SSH key fingerprint and
4,096 across the relay until expiry. A key's OpenSSH comment remains part of its
stable URL identity but does not change its quota principal.

WebSocket exchanges start with `WebSocketOpen` → `WebSocketResponse` (HTTP status
and headers). The relay waits up to 30 seconds before upgrading the browser and
uses only the subprotocol selected by the local app. Rejections preserve status
and end-to-end headers with an empty body; local connection failures return 502
and local handshake timeouts return 504. Success precedes all `WebSocketFrame`
messages; `WebSocketClose` cancels both pending handshakes and active sockets.

`Ping { nonce }` / `Pong { nonce }` provides application liveness every 25 seconds
with a 75-second acknowledgement deadline. Reconnects use bounded jitter and only
reset backoff after a stable connection. Session-owned tasks are aborted on every
exit, including cancellation of the session future.

Before merging paired changes, run the conformance test helper in the Tunnel
checkout against `../tako`. It builds both real peers and checks registration,
HTTP/SSE, WebSockets, cancellation, replacement, and shutdown. Tunnel's CI can
also verify a selected Tako revision using its `tako_ref` workflow input.

## Hosted databases

One server owns and serves each hosted SQL database in an encrypted directory managed by embedded Limebase (Turso). Its name (`^[a-z][a-z0-9_-]{0,62}$`) identifies it within the network. Network state holds two records per database at scope `tako/databases`: a `Database` record named by the database name whose JSON value is `{ name, server, generation, created_at_unix_secs, channel_owner? }` (home server device ID, a random 32-hex generation chosen at creation, and the owning app/environment for implicitly created replay databases), and a `DatabaseKey` record named `<name>.<generation>` holding the base64 database key. Members with any deployment permission may read directory records; only full members read database keys and publish either record. Deletion publishes tombstones for both. `tako db create` refuses a live name. Concurrent creates have no network compare-and-swap: each generation has its own key, and a create that observes it lost publication undoes its own generation. `[envs.<env>].db` declares app SQL aliases; `[envs.<env>.channels].db` names a replay database without creating an SQL alias. `[db.<name>].backup` overrides the environment's `backup.storage`; `id`, `server`, and `access` there are rejected.

The server stores databases at `<data_dir>/databases/<name>/database/data/` inside an owner-only directory and serves them over Hrana HTTP (JSON): `POST /v2/pipeline` for `@libsql/client`, `POST /v3/pipeline` and `POST /v3/cursor` for `@tursodatabase/serverless`, plus `GET /v2`, `GET /v3`, and `GET /health`. Apps reach `127.0.0.1:9845`. Each binding gets a random bearer token, generated by the server, that maps to one app environment and one database; tokens stay stable while the binding names the same database on the same server, and a rollout accepts the old and new tokens until it commits. Streams expire after 10 seconds idle. Requests are bounded to 32 MiB and responses to 64 MiB, counted as encoded JSON. A request waits at most 30 seconds for one of the database's 32 request slots (`503` otherwise) and only then counts as active; its body must then arrive within 30 seconds (`408` otherwise), freeing the slot. A pipeline or cursor request holds at most 65,536 requests, batch steps, and condition terms together, counted while it is parsed (`400` otherwise). A server buffers at most 256 MiB of request bodies, pipeline results, and cursor output across every database: a request reserves its `Content-Length` (or 32 MiB without one; a larger declared length is answered `413` unread) before its body is read, waiting within the same 30 seconds as for a slot; a pipeline's results hold their bytes until the response has been sent, and a pipeline that finds none left stops, closes its stream, and is answered `503`; each queued cursor line counts at its full size. A database whose registration failed is retried every minute. When a server stops serving its databases (drain or reload), requests still waiting for a slot are refused rather than admitted. Its open connections close after their current request, a request whose stream it closed meanwhile gets `503` saying the transaction was rolled back, and a valid token for a database it no longer serves gets `503` (retry) rather than `401`. Queries and migrations from full clients wait for a request slot within the same 30-second admission timeout as app requests. A deploy pins the databases it binds until it ends; `DeleteDatabase` refuses a pinned database, and a deploy refuses one being deleted. The SDK consumes startup metadata before running app entrypoints. The Rust SDK captures metadata before main on Linux and macOS, then parses it on first use. App secret variables remain available to child processes. A stream stores at most 256 SQL texts, 1 MiB in total, and every open stream of a server together at most 64 MiB (`SQL_STORE_LIMIT`). A named argument with a `:`, `@`, or `$` prefix binds exactly that parameter; a bare name binds whichever prefixed form the statement uses. Two arguments that bind the same parameter are rejected (`ARGS_INVALID`). Column names, error messages, and each result's fixed fields count against the response limit along with rows; a result past it becomes a `RESPONSE_TOO_LARGE` error. A cursor row larger than the response limit fails its step with `RESPONSE_TOO_LARGE`, and output the client has not read is held to 64 entries and 4 MiB (one larger row waits alone). A skipped batch step satisfies neither an `ok` nor an `error` condition. A cursor whose client stops reading for 30 seconds is stopped: its stream closes, its transaction rolls back, and the response ends with an error. A paused database answers `503`. Each listener holds at most 1,024 connections and accepts more as others close; a connection that sends no request headers within 30 seconds, first or between requests, is closed, as is one whose response makes no write progress for 30 seconds. Turso bounds individual values and rows. Tako charges their encoded sizes against the response limit and server buffer before buffering output. Pipeline and cursor output keeps its reservation until the connection has written it: each response chunk carries it, and the connection drops a chunk only after writing it. Clients cannot set `cache_size`. Work directories of imports and exports are marked in use with each chunk, so the 24-hour cleanup of interrupted work leaves active transfers alone.

Limebase checks each client statement before preparation. It rejects `ATTACH`, `VACUUM`, extension loading, and creation of temporary or virtual tables. Clients can run selected introspection pragmas and set `foreign_keys`, `user_version`, and `auto_vacuum`. Connections start with `foreign_keys` on. Statements have a 30-second deadline.

`RunRelease.databases` and `Deploy.databases` carry `DatabaseBinding { name, server, peer_key? }` per binding. The CLI resolves the database home from the network directory, provisioning a missing record only under the deploy rules above. The server checks local bindings name databases it hosts. Scoped deploys may assert provisioned targets but cannot change them; the server preserves committed keys. For a network binding, the app's server forwards to the home's private address at port 9847 with `x-tako-database-scope` (app/environment for app SQL and temporary release bindings; app/environment plus `#channels` for replay), `x-tako-database` (name), and `x-tako-database-key`. The firewall accepts 9847 only from server peers. `GrantDatabases { app, databases, keep_existing }` sets or widens that scope's grant on the home and returns its `peer_key`. A full client passes it to the app's servers. Grants widen before rollout and narrow after all targets succeed, so a partial rollout can leave a wider grant. The home requires an effective server WireGuard address and the appropriate grant key. Local bindings block deletion; deleting a database revokes its grants. Loopback bearer tokens never leave the app's server.

Management commands name databases by `name`. `CreateDatabase { name, engine?, generation, backup_key_base64, backup?, recovery }` creates one. Set `recovery` to `false` for a new database. A move sets it to `true` so the target cannot publish any backups until it successfully restores a confirmed backup, even when the destination is empty. To resume a move onto an existing copy, `ConfigureDatabaseBackup` takes `recovery_generation`. The server checks that generation and blocks uploads before changing the destination. The other commands are `DeleteDatabase`, `DatabaseStatus`, `ConfigureDatabaseBackup`, `GrantDatabases`, `SnapshotDatabase`, `ListDatabaseSnapshots`, `RestoreDatabase`, `QueryDatabase` (at most 1,000 rows and 8 MiB, to fit the 16 MiB management relay), and the chunked transfers `BeginDatabaseImport`/`DatabaseImportChunk`/`FinishDatabaseImport` and `BeginDatabaseExport`/`DatabaseExportChunk`/`FinishDatabaseExport` (512 KiB base64 chunks, SHA-256 checked, sessions expire after an hour). They require full access, except `SnapshotDatabase` with `app` and reason `release`, which an app deployer may send for a database that app uses. `SnapshotDatabase` updates the encrypted Limebase backup. A release requests this update before its release command when backups are configured. For both SQL and KV, `ListDatabaseSnapshots` returns at most one entry in `snapshots`, the latest confirmed backup. `RestoreDatabase { name, target, backup_key_base64? }` requires `target: "latest"`. It restores that backup and replies `{ database, restored: { transaction, captured_at_unix_ms }, warnings }`, where `transaction` is the confirmed revision. `QueryDatabase` runs each statement in its own transaction and rejects one that would leave a transaction open. `MigrateDatabase { name, owner, migrations: [{ name, sql }], dry_run, app? }` applies pending migrations (file names `<number>[_<name>].sql`, ordered by number, numbers unique) and replies `{ applied, pending, warnings }`. Each file and its row in the database's `_tako_migrations (app, name, sha256, applied_at)` table, keyed by `owner`, commit in one `BEGIN IMMEDIATE` transaction with foreign keys off and `PRAGMA foreign_key_check` required to pass; Tako refuses transaction statements (`BEGIN`, `COMMIT`, `END`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`) in the file before execution, so a refused file commits nothing; a recorded file whose SHA-256 differs fails the command, and a recorded file that is missing warns. With `app`, an app deployer sends it for a database its environment uses, and `owner` must be the app's name. `ResetDatabase { name, owner?, migrations }` replaces the database with an empty one through the same path as a restore; `migrations` (of `owner`) are applied to the empty database first, so the swap installs it with its schema and a failing migration leaves the database unchanged. `CreateDatabase` that fails after creating the directory or its row removes both. `DeleteDatabase { name, generation?, keep_snapshots }` also deletes the database's backup objects, unless `keep_snapshots` is set, and replies with `warnings` when it cannot; with `generation`, it refuses a database of that name of another generation (one created again meanwhile), and the CLI removes the network record only while it still names that generation. The CLI preserves backups when removing the temporary copy after a confirmed `restore --server` failure or an old copy after a move (`delete --server`). `DatabaseInfo` carries the database's `generation`. A move can resume when it finds a copy of the same generation on its target. It refuses a different database of that name.

Every 10 seconds the scheduler checks for changes to back up. Limebase manages each encrypted SQL or KV archive under `_tako/databases/<name>/<generation>/`. The `holder` marker identifies the active archive and the server allowed to upload. Deletion blocks further uploads. The archive starts at `native/`, with display metadata in the adjacent `latest.json`. Each restore copies the latest confirmed revision to `moves/<suffix>/native/` with a fresh suffix, even on the same server. The server rechecks the source revision and conditionally switches the holder before installing the restored directory. Delayed uploads can only affect the old archive. The displaced directory stays at `<data_dir>/databases/<name>/previous/` until the next swap. It is not a selectable backup. With backup storage configured, import and reset attempt a backup before replacing the database and warn on failure.

For SQL transfers, `tako db export` downloads an unencrypted Turso database file produced by Limebase. Use a `.db` filename and keep the file private. The CLI verifies the download checksum before publishing the file with owner-only permissions. On `tako db import`, the server verifies the upload checksum and Limebase validates the file before it replaces the live data. Tako rejects triggers on runtime tables it must update during replacement and checks foreign keys after those updates. `TAKO_DATA_DIR` and `TAKO_SHARED_DATA_DIR` are plain file directories that Tako does not back up.

A server opens its databases and serves 127.0.0.1:9845 before it restores apps, applying each app's bindings before its processes start; resolving other servers' addresses, grants, the peer listener, and backups start once the private network is up. A process that exits stops serving databases before its apps when a reloaded successor is ready, and after them otherwise.

`tako dev` and `tako run` use embedded Limebase to serve bindings from encrypted directories at `.tako/data/databases/<name>.limebase` over the same protocol on a random loopback port, without consulting the network state. Dev registration carries `databases` as binding name → absolute directory path; the daemon serves them for the registration and keeps their tokens across re-registration.

## Network broker

Full-access clients send `CreateBroker` or `BrokerStatus`. Creation is idempotent. The reply contains `hostname` (`broker.tako`), `phase` (absent, starting, expanding, serving), `generation`, `hosts`, `voters`, `learners`, `leader`, `online` and `error`. Status also samples `probe_replicas` for connected servers. This reports current replicas of the health stream on a cluster, or one for a connected singleton. IDs are unsigned 64-bit values from the first 16 hexadecimal digits of the device ID. A zero ID or collision is invalid. No placement credentials appear in this response.

Each workspace admits one broker. The control log keys placements by broker ID. Native DNS reserves `broker.tako` for the default broker and `broker-<name>.tako` for future named brokers. The protected local service export includes `brokers`, a map from each connected, serving broker hostname to one or three sorted, unique, nonzero Raft IDs. The network agent derives AAAA records only from enforced server membership. Records expire with the local export (15 seconds) or membership, whichever expires first. Broker records never enter application leases, Compose DNS, or HTTP routing.

Each server runs a raft-rs controller. The original server initializes the group. The control listener accepts only effective server peers on their private addresses at TCP 9851. Each connection carries a big-endian u32 byte length, a JSON frame and a one-byte receipt. Raft frames carry base64 protobufs up to a 6 MiB encoded frame limit to accommodate snapshots. Other frames are limited to 512 KiB. A receipt confirms queueing. A Raft commit requires a voting majority. The receiver checks the Raft sender and destination against the WireGuard peer and local IDs. A redb transaction persists the applied snapshot, vote, term, commit and remaining log suffix before messages are sent. Membership changes admit learners before promoting two caught-up servers together through joint consensus. Extra servers stay learners.

JetStream runs separately on the selected servers. Private NATS clients use port 9852 and routes use 9853. Each server uses one broker connection for all deployments. JetStream uses file storage with `sync_interval: always`, local encryption keys and explicit replication of one or three. Streams discard new writes on capacity exhaustion. Reads use `STREAM.MSG.GET` through the stream leader. Direct follower reads are disabled. New streams reserve 8 MiB. An explicit maximum-bytes rejection permits reservation growth, up to 512 MiB per KV stream and 2 GiB per workflow stream. Other write errors never trigger an automatic republish.

Expansion rotates the client credential, stops the singleton writer and reopens its storage on an authenticated loopback listener. The source backs up and validates streams, then restores into a separate cluster with three replicas. Original storage remains encrypted on disk. Only the source can request activation of that generation after verifying the last sequences and replica catch-up. A committed serving placement releases clients and allows removal of temporary snapshots.

## Hosted KV stores

A KV store is a hosted database whose engine is `kv`: a named JetStream namespace holding JSON values by key, each with an optional absolute expiry. KV stores share databases' records, names, grants, pins, backups, transfers, and management commands: the `Database` record's JSON adds `"engine": "kv"` (absent for SQL databases), `StoredDatabase` and `DatabaseInfo` carry `engine`, `CreateDatabase` takes `engine` (default `sql` for Limebase SQL), and `DatabaseBinding` adds `engine` (omitted for SQL databases). A binding's engine must match the record's, and `same_target` compares it. Channel replay needs a SQL database. The CLI refuses `[envs.<env>.channels].db` naming a store the environment binds under `kv`, deploys refuse a KV record as the replay database, and servers refuse a KV binding under the replay alias. Deploys create missing SQL databases on a one-server network but never KV stores, which `tako kv create` places. Bindings of both engines share an app's one binding map on the server, so `[envs.<env>].db` and `[envs.<env>].kv` may not reuse a binding name. `QueryDatabase`, `MigrateDatabase`, and `ResetDatabase` refuse a KV store. Deploys configure KV stores' backups (`[kv.<name>].backup`, else the environment's `backup.storage`), grant them, request backups before release commands, and skip migrations.

Apps send `{command:"kv", app, token, operation:"get"|"put"|"delete", key}` on the internal socket; `put` adds `json` (serialized JSON, at most 256 KiB) and an optional positive `ttl_ms` (omitted: no expiry). Keys are 1 byte to 1 KiB of UTF-8. The socket authenticates `app` as for every command; the server then resolves the token's binding and accepts it only for that app environment (a release command's scope counts as its environment). A release command with KV bindings runs as the app's Unix user and receives `TAKO_INTERNAL_SOCKET` and `TAKO_APP_NAME` (the app environment) along with its `TAKO_BOOTSTRAP_DATA`. The server runs KV requests on a blocking pool of their own (256 at once; more wait), and the JavaScript SDK sends them on 64 pooled connections of their own, so requests to a slow home server never hold up other internal socket commands. The Go and Rust SDKs open a connection per request. Get replies carry the JSON **string** of a live value (including `"null"`) or `null`; writes reply with `null`. Failures are `invalid_request` for a bad key, value, or TTL, and `unavailable` for a binding that changed or is unknown, a store this server is not serving, or an unavailable broker. `QueryKv { name, request }` runs the same `get`/`put`/`delete` request as a full client and replies the same way, with the same codes.

The server validates an SDK binding locally. For a remote binding it also verifies the grant digest, deployment scope and store generation in the broker catalog. The catalog maps a namespace under its administrative server to a generation and opaque bucket ID. Each bucket gets a file-backed stream with one record per subject. Subject tokens are SHA-256 digests of keys. A value holds a big-endian u64 absolute expiry in milliseconds (zero for none), a big-endian u16 key length, the UTF-8 key and the original JSON bytes. Empty payloads are tombstones. Server checks enforce millisecond deadlines independently of JetStream reclamation.

The administrative server owns grants, configuration and the backup schedule. SDK requests use the network broker directly through the local server. Capture walks the live namespace and verifies its generation and sequence before publishing an export. Concurrent mutations can require another capture. The server stages a consistent export in Limebase for encrypted backups.

KV uses the same native encrypted Limebase backup as SQL. `RestoreDatabase` replaces the entire store with its latest confirmed revision. A key's absolute expiry survives recovery.

`BeginDatabaseExport` and `BeginDatabaseImport` use a portable redb file for KV transfers. It contains tables `entries` (`&str` → `(u64 expires_at_ms, &[u8] json)`) and `meta` (`format` = 0, `created_at_ms`, `keys`). The exporter writes to `<path>.partial` and renames it into place. `FinishDatabaseImport` verifies the entries and replaces the store's contents by atomically switching the catalog pointer to a new bucket after loading its contents.

`tako dev` and `tako run` serve KV bindings from `.tako/data/kv/<name>/` through their internal sockets: the dev daemon finds the calling app's registration by its socket app name, and `tako run` pins its socket to `local/<env>`. Dev registration carries `kv` as binding name → absolute store directory path.

Development registration carries raw `ComposeConfig` plus `compose_default_host` and optional `compose_base_host`. The daemon applies development hostname defaults (HTTP apps only) and variant substitution, reloads `x-tako` metadata on restart, and replaces the route patterns and service ports after readiness. `sdk: true` services receive the production contract with development values: the dev app name, the registration's bootstrap token, `TAKO_BUILD=dev`, and a pinned socket under `{dev data dir}/runtime/compose/<project>` mounted at `/run/tako`. The override file under `.tako/compose/` references `${TAKO_DEV_BOOTSTRAP_DATA}`, which only the development Compose client's environment holds, so no secret value is written into the project. The daemon registers an external-worker workflow runtime for the group.
