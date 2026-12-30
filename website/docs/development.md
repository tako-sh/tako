---
title: Local Development
description: "Learn how tako dev provides trusted HTTPS, custom .test domains, hot reload, variants, and a persistent local background daemon."
---

`tako dev` runs your app behind trusted local HTTPS and real hostnames:

```bash
tako dev
tako dev vite dev
tako dev -- cargo run
```

Default URL:

```text
https://<app>.test/
```

The CLI is a client for a persistent `tako-dev-server` daemon. It starts the daemon when needed, registers the selected Tako project file (`tako.toml` by default), streams logs, and attaches to existing sessions. `tako dev --json` skips the logo and TUI and writes JSONL to stdout: a ready object with the app URL, then log and event records.

After upgrading Tako, an older daemon may still be running. The CLI checks its protocol before starting or listing apps and reports a mismatch rather than an empty app list. Run `tako dev --restart` to replace an incompatible daemon. This stops its other local apps; run `tako dev` in each project you want to start again.

For an agent, inspect existing apps with `tako dev list --json`, then use `tako dev --background --json` or the `tako_dev` MCP tool. These return after readiness instead of holding the tool call open. Verify through the returned HTTPS URL; raw framework ports bypass Tako. See [Background development for agents](#background-development-for-agents) for restart and finite-log behavior.

## What `tako dev` Does

- Ensures local TLS files and the local CA exist.
- Installs or repairs platform routing/proxy setup when needed.
- Registers the project file with the daemon.
- Generates files such as `tako.d.ts` or Go secret accessors.
- Starts the app runtime and waits for fd-4 readiness from the HTTP process.
- Watches the project file, secrets, channels, presence, stores, workflows, and generated-file locations.
- Restarts the app runtime when effective env, secrets, channels, presence, stores, or workflows change.
- Updates routes without restart when development routes change.

For [network primitives](/network-primitives/), run both apps under this daemon and use `app.primitive` addresses. List producer schemas under root-level `schemas`. Changes to local schema files or definitions in `network-handlers/`, `channels/`, and `workflows/` refresh JavaScript network types. Generated declaration changes do not restart the app. Remote sources stay pinned until `tako gen --update-schemas`; rerun `tako gen` after changing types imported from elsewhere in the project. Generate native Go/Rust files explicitly before building those apps.

Tako does not watch arbitrary source files for restart. Framework dev servers and runtimes own hot reload.

Generated JavaScript storage and database declarations include binding names across the selected project file's environments. Secret declarations include names from the environments loaded by the command, including its selected environment and local drafts. Declaring a name does not bind it at runtime: the selected environment still determines the values and resources available to the app.

Local startup has no readiness deadline, so native builds such as `cargo run` can finish compiling. Every 30 seconds, Tako logs an informational “App has not started after 30s; still waiting…” message with the total elapsed time (30s, 60s, 90s, and so on). The app becomes ready when it signals its bound port; an exited process or a closed or invalid readiness pipe is a startup failure. Stop, restart, and config reload can interrupt the wait. This does not change deployment or Compose health-check timeouts.

## Routes

For a Dockerfile project, `tako dev` runs a local command. Select it on the command line or set `dev` in `tako.toml`. For example, a [Node.js fetch handler](/fetch-handler/) can use `dev = ["node", "node_modules/tako.sh/dist/entrypoints/node-dev.mjs", "src/index.js"]`. Use `tako preview` to test the production image.

Pass a command after `tako dev` to wrap it in the Tako dev lifecycle for one run:

```bash
tako dev vite dev
tako dev npm run dev
tako dev -- vite dev
```

The command-line override wins over `dev` in `tako.toml`. Use `--` when the child command conflicts with a Tako subcommand such as `stop` or `list`, or when the child command starts with a flag.

For Rust apps, `tako dev` runs `cargo run --bin <name>`. It uses `main` from `tako.toml` first, then the inferred Cargo target. If neither is available, it runs `cargo run`. An explicit command can run an unknown runtime without a Tako preset, or choose another Cargo binary with `tako dev -- cargo run --bin my-app`. Tako still injects `HOST`, `PORT`, bootstrap data, and the fd-4 readiness pipe, so the app uses the same SDK entry point as in production. Set `dev` in `tako.toml` to make plain `tako dev` use a custom command.

The local dev proxy does not apply Tako's deployed-response Brotli/gzip compression, so browser debugging shows the app response body directly.

Without development routes, Tako registers:

```text
https://<app>.test/
```

Configure local routes in `tako.toml`:

```toml
[envs.development]
routes = ["app.test", "api.app.test/api/*"]
```

Managed `.test` and `.tako.test` routes replace the default route. External development routes are additive unless you have configured at least one managed route; you must point external DNS or tunnels at the local proxy yourself.

Both `.test` and `.tako.test` are available. `.tako.test` is a fallback when another tool owns `.test`.

## Platform Networking

On macOS, Tako writes split-DNS resolver files for `.test` and `.tako.test`, uses a dedicated loopback alias (`127.77.0.1`), and installs a launchd socket-activated dev proxy:

```text
127.77.0.1:443 -> 127.0.0.1:47831
127.77.0.1:80  -> 127.0.0.1:47830
```

On Linux, Tako uses the same loopback alias with iptables redirect rules for HTTPS, HTTP, and DNS. On NixOS, it prints a `configuration.nix` snippet instead of applying imperative setup.

The HTTPS daemon itself listens on `127.0.0.1:47831`. Readiness checks contact the local endpoint directly and treat redirects as a response without following them. Tunnel forwarding requires a loopback proxy address and bypasses system HTTP proxies.

## Local CA

Tako creates one root CA per Tako home. The public cert is stored at `{TAKO_HOME}/ca/ca.crt`, and the private key is stored beside it with mode `0600`.

On first run, Tako asks for elevated access to install the CA into the system trust store. Once trusted, browser HTTPS warnings go away. The CA cert path can also be used as `NODE_EXTRA_CA_CERTS` for tools that need to trust local routes.

## App Lifecycle

The app starts when `tako dev` starts. If no CLI client is attached for 30 minutes, the daemon stops the process but keeps routes registered. The next HTTP request wakes the app and waits for readiness.

Statuses:

| Status    | Meaning                                                   |
| --------- | --------------------------------------------------------- |
| `running` | Process is live and serving.                              |
| `idle`    | Process is stopped, routes remain, next request wakes it. |
| `stopped` | App is unregistered and routes are removed.               |

`Ctrl-C` unregisters the app, removes routes, and stops the app runtime. Press `b` to background the app and leave it registered in the daemon.

## Interactive Controls

| Key      | Action                                |
| -------- | ------------------------------------- |
| `r`      | Restart the app runtime.              |
| `l`      | Toggle LAN `.local` aliases.          |
| `t`      | Toggle a temporary public tunnel URL. |
| `b`      | Background the app and exit the CLI.  |
| `Ctrl-C` | Stop and unregister the app.          |

LAN mode rewrites managed `.test` and `.tako.test` routes to `.local` aliases and advertises concrete hostnames with mDNS. Wildcard routes cannot be advertised with mDNS, so phones and tablets need an explicit concrete subdomain route.

Tunnel mode creates a temporary public HTTPS URL through the Tako tunnel service. URLs are stable for the same app and Tako Identity and stay enabled until you turn tunnel mode off or unregister the app. If the tunnel connection drops, Tako keeps the URL reserved and reconnects automatically.

## Local environments

`tako dev` uses `development` by default. Select a configured environment to run
tests alongside your normal app from the same config:

```toml
[vars.test-e2e]
TEST_MODE = "1"

[envs.test-e2e]
route = "myapp-test-e2e.test"
db = { main = "myapp-tests" }
storages = { uploads = "local" }
```

```bash
tako dev --env test-e2e --background --json
tako dev list --env test-e2e --json
tako dev --env test-e2e --restart --background --json
tako dev stop --env test-e2e
```

The selected environment supplies routes, variables, secrets, storage bindings,
and database and KV store bindings; `ENV` and `tako.env` reflect it. Shared `[vars]` still apply.
Custom local environments bind only their own databases and KV stores. Their database credentials,
KV namespace IDs and app data live under `.tako/data/envs/<env>/` (names longer than 255 bytes use `~` followed by their SHA-256 digest); ordinary development keeps
`.tako/data/`. These files are local even if that environment also deploys
to a server. External storage bindings still use their configured provider.

Each config/environment pair has its own daemon registration, logs, process, and
restart/stop lifecycle. A custom environment's default hostname is
`<app>-<env>.test`; explicit routes should be distinct across running environments.
Network primitive calls select the destination in the caller's environment.
Compose uses the selected service `x-tako.envs.<env>` routes and an isolated local
Compose project.

`--env` works with `stop` and `list` before or after the subcommand. Without it,
`list` and `stop --all` include every local environment; plain `stop` selects
`development` for the current config. `stop --all --env test-e2e` stops only that
environment. MCP tools accept `env`, including `tako_dev_logs`.

## Variants

```bash
tako dev --variant staging
tako dev --var staging
```

Variants run a DNS variant of the selected local environment, such as
`myapp-staging.test` or `myapp-test-e2e-staging.test`.

## Restart

```bash
tako dev --restart
```

`--restart` hard-restarts the app process with the current config instead of attaching to the running session.

## Logs

Interactive `tako dev` prints a header, then streams logs and lifecycle state directly to stdout. App output is grouped with scopes such as `app`, `worker`, and `tako`.

Dev logs are stored in a per-app/per-config JSONL stream at `{TAKO_HOME}/dev/logs/{app}-{hash}.jsonl`. New owning sessions truncate the stream. Attached sessions replay existing records and then follow new records.

When stdout is not a terminal, `tako dev` falls back to plain output with no raw mode.

Tako manages DNS and LAN aliases only for `.test` and `.tako.test`. External hostnames are routed by the local proxy but are not advertised with mDNS and are not resolved by Tako DNS.

Unknown managed `.test` or `.tako.test` hosts return a helpful 421 response listing registered routes. Unknown `.local` LAN hosts and external hosts return a generic 421.

## LAN Mode

Press `l` during `tako dev` to expose managed local routes on `.local` aliases. For example:

```text
app.test -> app.local
```

Wildcard dev routes participate in proxy routing but cannot be advertised with mDNS.

## Tunnel Mode

Press `t` during `tako dev` to create a temporary public HTTPS URL for the current app. Tunnel hostnames use:

```text
<app>-<id>.tako.website
```

The id is derived from the app name and the local Tako Identity public key, so the same app gets the same URL when the same identity is available. On macOS, Tako tries iCloud Keychain for the identity and falls back to local storage when synced Keychain access is unavailable. Other platforms use local identity storage. The tunnel service issues a nonce and only creates the tunnel after the client signs it, so tunnel mode does not require login or namespace setup.

Registration and the tunnel connection honor system proxy settings (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`) and platform certificate trust, so tunnel mode works behind an outbound HTTP(S) proxy. Forwarding from the tunnel to the local app stays on the loopback dev proxy and ignores system proxies.

Starting a tunnel for the same app and identity replaces any previous active tunnel for that URL. Tunnels do not have a fixed session TTL. If the local tunnel connection is lost, `tako dev` keeps tunnel mode on, shows the URL as reconnecting, retries with randomized, bounded exponential backoff, and prints when reconnecting starts and when the tunnel reconnects. Tunnels turn off when you disable tunnel mode or unregister the app.

One Tako Identity can have up to five active tunnel URLs connected at the same time. Reconnecting or replacing the same app URL does not consume another slot. Starting a sixth active tunnel accepts the new tunnel and closes the oldest active tunnel for that identity; the closed client turns tunnel mode off and prints why it was closed.

When a tunnel URL is inactive or disconnected, browser requests get a Tako-styled error page. Clients that send `Accept: application/json` get JSON, and other clients get plain text.

Each tunnel supports 256 concurrent HTTP requests and 32 WebSockets. When all HTTP slots are busy, GET and HEAD requests without a body can wait up to 5 seconds for a slot. The relay queues up to 256 such requests across all tunnels. A full queue or an expired wait returns HTTP 503.

Uploads are limited to 2 MiB. Large downloads stream in chunks of up to 64 KiB with a 128 KiB window per response. The 30-second response header deadline includes queueing. Once headers arrive, downloads and SSE streams have no total time limit. SSE apps should send periodic events or comments to stay within intermediary idle timeouts.

WebSocket messages are limited to 1 MiB. Slow WebSockets close without blocking other requests. WebSocket upgrades wait for local app acceptance and use the subprotocol it selects. If the app rejects the handshake, the public URL returns its HTTP status and response headers with an empty body.

`tako dev list` shows the current tunnel URL for apps with tunnel mode enabled.

## Environment Variables

Development processes receive:

| Name                   | Value                                                                    |
| ---------------------- | ------------------------------------------------------------------------ |
| `ENV`                  | Selected environment; defaults to `development`                          |
| `NODE_ENV`             | `development` for JS runtimes                                            |
| `BUN_ENV`              | `development` for Bun                                                    |
| `PORT`                 | `0`; SDK binds an OS-assigned port and reports it to Tako                |
| `HOST`                 | `127.0.0.1`                                                              |
| `TAKO_BUILD`           | `dev`                                                                    |
| `TAKO_SHARED_DATA_DIR` | Persistent directory shared by projects using the same local `TAKO_HOME` |
| `TAKO_DATA_DIR`        | Persistent app-owned dev data dir                                        |
| `TAKO_APP_ROOT`        | JS app root, default `src`                                               |

User variables come from `[vars]` plus `[vars.<selected-environment>]`.

Tako exports each app secret as a runtime variable. `TAKO_BOOTSTRAP_DATA` carries the internal token, `secretNames`, `storages`, `databases` and `kv`. The SDK consumes it at startup.

## One-Off Local Commands

Use `tako run` to run local scripts with the same project vars and SDK bootstrap shape:

```bash
tako run scripts/foo.ts
tako run --eval 'console.log(tako.env)'
tako run -- cargo run --bin migrate
```

`--env` defaults to `development`. Bun runs JavaScript and TypeScript files and accepts inline TypeScript with `--eval`. Go runs `.go` files with `go run`. Use `--` followed by the executable and its arguments for other commands, such as `tako run -- node scripts/example.mjs`.

The command runs from the app directory, sets `ENV`, `TAKO_BUILD=local`, `TAKO_DATA_DIR`, `TAKO_SHARED_DATA_DIR`, runtime defaults, and JS `TAKO_APP_ROOT`, then exports app secrets as environment variables. It passes SDK metadata and storage, database and KV bindings through `TAKO_BOOTSTRAP_DATA`. SDK-aware scripts use the same app SDK surfaces; JS/TS scripts can import `tako` and read `tako.secrets`, `tako.db`, and `tako.kv`.

## Local infrastructure

Start Docker or Podman before using a database, KV store, workflow, durable channel, Store invalidation or image transform. Tako pulls pinned Linux images on demand. A stateless project can run without starting any of these services.

| Service | Starts when | Local storage |
| --- | --- | --- |
| PostgreSQL 19 | A project binds a database | A persistent container volume shared by local databases |
| NATS JetStream | A project binds KV or uses durable workflow or replay state | The `broker/` directory in Tako’s user data directory |
| Image worker | A request needs an image transform | No persistent worker state. Idle workers exit after five minutes. |

PostgreSQL and JetStream listen on random loopback ports and keep running when you stop an app. Development uses one writer and one broker replica. It does not need a high availability cluster, Patroni or etcd. Presence and ephemeral events stay in memory.

`tako dev` and `tako run` share development bindings. Other environments selected with `tako run --env` get no database or KV bindings. To isolate a test suite, set `TAKO_POSTGRES_ROOT` and `TAKO_BROKER_ROOT` to absolute paths before starting the daemon and CLI. With `TAKO_HOME` set, the default broker directory is `$TAKO_HOME/broker`.

Keep the broker’s `instance.json` and `data/` together. JetStream encrypts its files and syncs every write to disk. KV, workflows and replay have separate storage quotas. Losing the encryption key makes the stored data unreadable. Keep project metadata in `.tako/` out of version control.

## Databases In Dev

`tako dev` serves PostgreSQL bindings through the same SDK as production. Install Docker or Podman. Keep the credentials in `.tako/data/databases/<database-name>.pg` private. See [local databases](/databases/#develop-locally).

With `tako dev --env <env>`, a custom environment binds only
`[envs.<env>].db` and stores their credentials at
`.tako/data/envs/<env>/databases/<database-name>.pg`.

## KV Stores In Dev

`tako dev` serves each local JetStream namespace through the dev daemon's internal socket, so `tako.kv.<binding>` (Go `tako.GetKV`, Rust `tako::kv`) works as in production. Bind names in `[envs.development].kv`, or let development use every `kv` name the other environments bind. The file `.tako/data/kv/<store-name>/namespace` identifies the store. Deleting it disconnects the project from its keys. Tokens change between sessions, so read stores from the binding. `tako run` serves the same stores through its own internal socket for one-off scripts. A custom environment binds only `[envs.<env>].kv` and keeps its namespace IDs under `.tako/data/envs/<env>/kv/<store-name>/`. See [KV stores](/kv/#develop-locally).

## Secrets And Storage In Dev

Set development secrets:

```bash
tako secret set DATABASE_URL --env development
```

Use the matching JavaScript, Go, or Rust [Secrets example](/secrets/#read-from-application-code) to read the value through your backend SDK.

Storage bindings from `[envs.development].storages` are delivered through `tako.storages`. In development, undeclared storage resource names default to local storage. Backup storage is not exposed to the SDK unless the same resource is also bound as app storage.

Use `tako.cache` for server-side caching of JSON-serializable values. `get<T>(key)` returns `T | undefined`, `put(key, value, { ttl })` stores a value with a TTL in milliseconds, and `delete(key)` removes one key. The runtime owns the [bounded disk cache](/cache), which persists across restarts and is never backed up.

See [Secrets](/secrets/) for value rotation and SDK access, [Storage](/storage/) for upload/download URLs, [Cache](/cache/) for key isolation and TTLs, and [Images](/images/) for public optimization. These primitives have their own configuration and persistence boundaries.

## Channels, Presence, Stores, And Workflows

JS channels, presence spaces, stores, and workflows are discovered under `<app_root>/channels/`, `<app_root>/presence/`, `<app_root>/stores/`, and `<app_root>/workflows/`. `tako dev` watches those directories and refreshes generated metadata when files change.

Presence uses the dev daemon’s in-memory store with separate membership for each validated params scope. See [Presence](/presence/) for the React hook and production auth policy.

[Stores](/stores/) loads backend data with live invalidation and optional cached offline reads. Store reads and subscriptions enforce authorization in development, as channel and presence subscriptions do. Invalidate a store after committed writes; each validated params scope has its own notification stream.

Channel subscriptions and WebSocket connections run the app's auth callback as in production, after the daemon wakes the app. If the app cannot answer its channel registry or authorize endpoint, the request fails with `503` instead of being allowed. Channels are broadcast streams, not work queues. Multiple local clients subscribed to the same channel read the same app events, with independent cursors for reconnect replay. The daemon stores [replay](/channels/#deploy-replay-storage) and Store invalidations in local JetStream. Presence and ephemeral events live in memory.

Local workflows use the same JetStream journal as deployed workflows. Run history and channel replay are scoped to the project file path and environment. The dev daemon handles dispatch and scales the workflow worker to zero. The worker exits after a short idle window and restarts for the next runnable enqueue, signal, cron tick, or retry, so code edits take effect on fresh work.

Worker stdout/stderr is tee'd into the same log stream with `scope: "worker"`.

## Vite And Framework Dev Servers

Direct Vite dev commands must use the `tako.sh/vite` plugin for fd-4 readiness. During `vite dev`, the plugin adds local route hostnames to `allowedHosts`, binds to Tako's assigned port when `PORT` is set, reads SDK metadata before SSR code runs, and routes framework logs into Tako's log stream.

The Next.js adapter's `withTako()` adds `.test` and `.tako.test` to `allowedDevOrigins` and configures the Tako image loader.

## Diagnostics

```bash
tako doctor
```

Doctor checks daemon status, local DNS, TLS files, macOS proxy state, Linux routing setup, and startup hints. If the daemon is not running, doctor reports that state and exits successfully.

## Background development for agents

Use `tako dev --background --json` to start the app and return a ready object
without keeping a terminal attached. The dev daemon owns the app process.
`tako dev list --json` inspects running apps and `tako dev stop` stops the app for
the selected project file. Re-run `tako dev --restart --background --json` after
changing configuration, or use an attached `tako dev` session for config watching.

While editing, use your framework's hot reload. Before handing someone a preview
of your changes, restart the same app and environment once, then exercise the
changed behavior at the URL you plan to share. For a public preview, use
`tako dev --tunnel --restart --background --json` and open the returned `url`.
The tunnel forwards to a loopback listener using Tako's private CA. It works in
a fresh cloud shell without sudo, system trust changes, or local DNS setup.
Recover the public URL later from the app's `tunnel` field in `tako dev list --json`.

The [Tako MCP server](/agents/) uses this finite startup mode automatically.
Its `tako_dev_logs` tool reads recent local app logs without a continuous stream.
