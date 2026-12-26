---
title: "How Tako Works"
description: "Learn how Tako handles local development, rolling deploys, TLS, health checks, request routing, scaling, and runtime management."
---

Tako is a local CLI plus a server runtime. The CLI manages the [Tako project file](/tako-toml/), local development, builds, deploy orchestration, generated files, secrets, credentials, server inventory, and operational commands. `tako-server` runs on your hosts and owns routing, TLS, app processes, rolling updates, scale-to-zero, logs, backups, durable channels, workflow workers, image optimization, and signed remote management.

## Open Source and Platform

**Tako Open Source** includes the CLI, server runtime and SDKs. You can deploy, enroll other clients and manage multiple servers without a Tako account. Your apps continue to run and the CLI can reach your servers directly if Console is unavailable.

**Tako Platform** gives teams a shared workspace in **Tako Console**. Use Console to manage workspace roles, grant deploy and secret access per environment, and monitor servers. You keep your servers, data and private keys. [Connect a network](/networks/#import-existing-infrastructure-into-console) to review its inventory or [connect a host](/servers/#connect-to-tako-console) to report metrics. Neither grants Console deployment access.

## Main Pieces

| Piece         | Role                                                                                                                                    |
| ------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `tako`        | Local CLI for init, dev, deploy, logs, releases, scale, delete, servers, secrets, credentials, storage, databases, and generated files. |
| `tako-server` | Remote runtime with a Pingora proxy, TLS, app supervision, state storage, database backups, logs, metrics, and management APIs.         |
| SDKs          | Runtime helpers for JavaScript/TypeScript (`tako.sh`), Go (`tako.sh`), and Rust (`tako`).                                               |
| `tako.toml`   | Tako project file with the project name, runtime, routes, environments, builds, resource bindings, workflows, and deployment targets.   |
| Presets       | Framework defaults for entrypoints, asset roots, and dev commands. JavaScript presets include Vite, TanStack Start and Next.js.         |

## Local Development

`tako dev` registers the selected project file with a persistent local daemon. The daemon serves your app through trusted HTTPS on `.test` and `.tako.test` hostnames, watches the project file and generated-file inputs, streams logs, and keeps enough state to attach another CLI session later.

On macOS, Tako uses split DNS plus a launchd-managed loopback proxy so routes use normal `https://app.test/` URLs. On Linux, Tako uses a loopback alias and system routing rules for portless HTTPS when supported. The underlying HTTPS daemon listens on `127.0.0.1:47831`.

Development routes come from `[envs.development].route` or `[envs.development].routes` when present. If you configure managed `.test` or `.tako.test` routes, they replace the default `{app}.test` host. External development routes are additional aliases and must be pointed at the dev proxy by you.

The app starts immediately when `tako dev` starts, goes idle after 30 minutes without an attached CLI client, and wakes on the next request. `Ctrl-C` unregisters the app and removes routes. Pressing `b` backgrounds the app in the daemon. Interactive sessions can toggle LAN `.local` aliases with `l` and temporary public tunnel URLs with `t`; tunnel hostnames are stable for the same app and Tako Identity.

## Deploy Flow

Deploys build locally and roll out on every mapped server:

1. Validate config, routes, server targets, secrets, storage credentials, SSL credentials, channel/presence/store/workflow storage requirements, and backup settings.
2. Resolve the source root, app subdirectory, runtime, preset, entrypoint, assets, variables, and release command.
3. Build images on the client or CI runner for each distinct Linux platform.
4. Transfer images and the release manifest over signed HTTPS.
5. Each server verifies and imports images or pulls registry references, then runs the [production install](/deployment/#installing-production-dependencies) if configured.
6. Run the configured `release` command once on the leader server, if present.
7. Roll new instances into traffic and drain old instances.
8. Finalize `current` and prune old or excess releases.

Tako's rootless OCI service starts standalone containers and Compose services through tako-run. The proxy routes requests through private loopback ports. The runtime and network services run separately from the proxy, so a proxy reload can reconnect to healthy containers.

## Runtime Model

Tako waits for the application to pass its health check before changing traffic.

HTTP containers listen on `0.0.0.0:3000` by default. Tako mounts the app data directory at `container_options.data_dir` (`/tako/data` by default) and sets `TAKO_DATA_DIR` to that path. SDK-enabled instances also receive the internal socket at `/run/tako/internal.sock`. A configured workflow `run` starts a separate container from the same image with the same data and socket mounts.

Secrets and storage bindings are encrypted on the server. Tako exports each app secret as a separate runtime variable. At startup the SDK reads secret names and service bindings from `TAKO_BOOTSTRAP_DATA`. This variable contains the bootstrap envelope for payloads up to 60 KiB. For larger payloads it contains `file:/run/tako-bootstrap.json`, and the SDK reads the envelope from that read-only mount. Use a current SDK in each image, including workers and release commands.

## Routing

Routes are declared per environment and can be exact hosts, wildcard hosts, host-plus-path routes, or wildcard-plus-path routes. Tako chooses the most specific match, serves static files from the deployed `public/` directory when possible, and otherwise proxies to an app instance. Static responses carry an `ETag` and revalidate with `304 Not Modified`. Route conflicts are rejected during deploy.

Public `/_tako/*` paths are reserved after a request matches an app route:

- `/_tako/channels/ws` serves shared WebSocket channels and Presence; `/_tako/channels/ws/<name>` serves dedicated WebSockets, and `/_tako/channels/sse/<name>` serves dedicated SSE streams.
- `/_tako/image` serves the public image optimizer.
- `/_tako/storages/<binding>/<key>` is served directly by the Rust proxy for signed local storage uploads and downloads, independently of app workers. The SDK creates URLs and does not perform storage file I/O.

Channels are broadcast streams for app events. All authorized subscribers to the same channel and params can read the same messages, each subscriber keeps its own cursor, and receiving a message does not remove it for other subscribers.

Unknown production routes return `404`. Unknown managed local development hosts return a helpful `421` that lists registered dev routes.

The production proxy accepts request bodies up to 128 MiB. Channel WebSocket frame payloads use the same limit. Each client IP may have 2,048 active requests by default; operators can override that ceiling with `TAKO_MAX_REQUESTS_PER_IP`.

## HTTP Response Cache

To share a response across visitors, return `Cache-Control: public, max-age=60` or `Cache-Control: s-maxage=60`. Use `s-maxage` to set the proxy lifetime independently of the browser lifetime. Use `private` or `no-store` for personalized responses.

The production proxy caches complete `200` responses to public `GET` requests with a known body length up to 256 KiB. A `HEAD` request can reuse a cached response. Cookies, authorization, conditional requests, ranges and client cache directives bypass the cache. Responses with `Set-Cookie`, `private`, `no-cache`, `no-store` or a `Vary` field other than `Accept-Encoding` bypass it too. The proxy separates apps, releases, services, hosts, schemes, paths and query strings. It checks the accepted encoding before reusing encoded responses. Successful writes invalidate the matching URL.

Each server shares one memory budget across apps. The default is 1/64 of host RAM, between 32 and 64 MiB. Set `tako-server --http-cache-mib 48` to choose a budget or use `0` to disable it. One eighth is reserved for responses still arriving. When the cache fills, the app using the most bytes gives up its least recently used response first.

Large responses pass through. Optimized image variants use a separate disk cache. The SDK's `tako.cache` uses redb and is independent of the proxy cache.

## TLS And Source IP

Public routes use Let's Encrypt by default. Exact Let's Encrypt routes use HTTP-01 unless the environment has `ssl.cloudflare`, in which case they use Cloudflare DNS-01. Wildcard Let's Encrypt routes always require `ssl.cloudflare`. `ssl = "cloudflare"` uses Cloudflare Origin CA certificates instead.

`source_ip` controls client-IP derivation per environment. `auto` detects Cloudflare when possible, then configured trusted proxies, then direct peers. `direct`, `cloudflare-proxy`, and `trusted-proxy` provide stricter modes.

## Scaling And Health

The server stores the desired instance count separately from the project file. New deploys start with one desired instance. `tako scale` changes the persisted count per server, and the value survives restarts, deploys, and rollbacks.

Scaling to zero enables on-demand cold starts. Deploy still keeps one warm instance immediately after rollout so the app is reachable, then idle timeout can stop it later. A cold request waits for readiness, queues behind an in-progress cold start up to the server limit, and gets a generic 502/503/504 response if startup fails.

If an instance exits or fails its health checks, the server replaces it. The first loss is replaced at once; repeated losses wait with jittered backoff from about 1 second doubling to 30 seconds. A periodic check every few seconds starts any instances still missing below the desired count, so a failed or postponed replacement is retried without a deploy. The backoff resets after the app stays healthy for a minute, and a successful deploy or `tako scale` clears it. Apps scaled to zero are started only by requests.

During rolling deploys, new instances do not receive public traffic and old instances are not drained until every replacement batch stays healthy for a short stability window. If active health probing marks a new batch unhealthy during that window, deploy rolls back and keeps the previous release serving.

Draining an instance, for a deploy or a scale-down, stops new requests to it and waits up to 30 seconds for its in-flight requests to finish, server-sent event streams included. Connections the app upgraded (it answered `101 Switching Protocols`, as for a WebSocket) do not hold the drain: once the other requests finish, the server sends `SIGTERM` and kills the process if it has not exited after a grace period (15 seconds for native processes). Sockets still open to that instance are closed, and clients should reconnect. On `SIGTERM` the JavaScript SDK lets in-flight requests and streams finish for up to 8 seconds, then closes the rest abruptly so clients see an error rather than a response that looks complete; an app that serves its own WebSockets can close them with code `1012` (service restart). Long-lived subscriptions belong on channels and presence: those connections are served by `tako-server`, not by app instances, and stay open across deploys. Idle scale-down still counts every open connection, so an instance with an open socket is never treated as idle.

Health checks call `/status` with `Host: <app>.tako` and `X-Tako-Internal-Token`. SDK adapters handle this endpoint and echo the token. Browser-facing production 5xx bodies stay generic; detailed startup, proxy, storage, channel, and image diagnostics go to app logs.

## Data And Backups

Each deployed app has durable data under the server data directory:

```text
/opt/tako/apps/{app}/{env}/data/
├── app/   # exposed to app code as TAKO_DATA_DIR; mounted into containers
└── tako/  # Tako-owned workflow/channel/cache state
```

`TAKO_SHARED_DATA_DIR` exposes `/opt/tako/shared/data/app` to apps on this server. Per-app users retain private directories and use a common group for shared files. Local development shares a directory under the same `TAKO_HOME`. Standalone containers and Compose services receive `/tako/shared-data` as a managed mount.

These directories hold plain files. Tako does not back them up or discover databases in them; see [Backups](/backups/) for what it does protect.

### Hosted databases

`tako-server` runs each [hosted SQL database](/databases/) with embedded Limebase (Turso) in an encrypted directory under `databases/<name>/` in its data directory. Apps connect to `127.0.0.1:9845` over the libSQL HTTP protocol. Each binding gets its own token in the SDK bootstrap envelope, scoped to one database and app environment. Connections enable foreign keys by default. Limebase [restricts client SQL](/databases/#limits-and-security) before execution.

A database's name identifies it within the network. Its records live in the encrypted network state: one with its server, readable by every member that may deploy, so deploys resolve bindings by name, and one with its backup encryption key, readable by full clients. Apps on any server of the network can bind it: on other servers than the database's, their own server forwards requests over the private WireGuard network to the database's server on port 9847, identifying the app environment rather than sending its token. An administrator's deploy grants the environment the database on its server, which issues a key for that grant; the deploy hands the key to the app's servers. The database's server accepts a forwarded request only from another network server carrying that key, and the network firewall opens port 9847 to servers only.

When `[envs.<env>].backup.storage` or `[db.<name>].backup` names a destination, Limebase backs up the encrypted SQL database there. Only the latest confirmed backup can be restored. Replacing a database (restore, import, or reset) pauses its requests with `503` responses for the swap.

### KV stores

A [KV store](/kv/) uses an encrypted Limebase database under `databases/<name>/store/` in the server data directory of one server, owned by `tako-server` like a hosted database. Apps send `get`, `put`, and `delete` requests through the internal socket with their binding's token from the bootstrap envelope, which resolves to one store for one app environment. KV stores share the databases' network records, so one name identifies a database or a store, and their grants: on other servers than the store's, the app's own server checks the token and forwards the request over the private WireGuard network to the store's server on port 9848, presenting the key of the environment's grant. The network firewall opens port 9848 to servers only. Every write is on disk before it is acknowledged. Each store can recover from its latest confirmed Limebase backup. Portable KV imports and exports use redb files.

## Remote Management

Normal app operations use signed, pinned HTTPS authenticated by the enrolled device's identity and network permissions. SSH is used for bootstrap, recovery, and server maintenance. WireGuard carries private network traffic; deploys do not require a workstation WireGuard interface.

Image uploads and log reads use dedicated signed HTTP endpoints. App-scoped commands such as deploy, status, logs, scale, release, delete, and secret sync do not use SSH for the normal path.

## Observability

`tako logs` reads app stdout/stderr plus app-scoped server diagnostics. Global `--json` emits structured stdout for agents and automation: history mode returns one object with a `logs` array, while `--tail --json` emits JSONL events. `tako-server` also exposes Prometheus metrics on localhost by default at port `9898`, including request counts, latency, active connections, cold starts, TLS handshake failures, and instance health.
