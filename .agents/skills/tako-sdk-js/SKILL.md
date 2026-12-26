---
name: tako-sdk-js
description: >-
  tako.sh SDK: fetch handler interface, tako runtime object, generated tako.d.ts type augmentation,
  defineChannel/definePresence/defineStore/defineWorkflow, replay recovery,
  live data and offline reads, Vite and Next.js adapters.
type: framework
library: tako.sh
sources:
  - tako-sh/tako:sdk/javascript/src
---

# Tako SDK (`tako.sh`)

Use `runtime = "bun"` or `runtime = "node"` and set `main` to the fetch handler.
Keep an existing version suffix such as `node@24.24.0`. It selects the runtime
for the build and for JavaScript images that run from source or standalone output.
Install `tako.sh` as a production dependency and commit the lockfile. Source
images omit `node_modules`. Each server installs production dependencies once
per rollout. Check registry access and the [install settings](https://tako.sh/docs/tako-toml/#production-install)
when a deploy or rollback fails during installation.

Set `compile = true` to compile the handler, workflows and selected release hook during the build. This requires Bun 1.5 or later. The final image uses the matching `oven/bun` base by default. Use `[build].include` for files read from disk.
The SDK initializes bindings before loading each role. Hook modules must
default-export a function.

> **CRITICAL**: The `tako.sh` package is **required** — it provides the SDK entrypoints for the image and local development. Tako v0 uses plain ES modules everywhere — no `Tako` global. Runtime state (env, secrets, logger, build info) is accessed through the `tako` object from `tako.sh`; channels and workflows are imported from their own files.

> **CRITICAL**: Framework helpers are opt-in. Use `tako.sh/vite` for TanStack Start or another Vite build whose server entry exports a fetch handler, and `tako.sh/nextjs` for Next.js. Vite alone does not establish framework compatibility. Plain fetch-handler apps do not need either helper. Select the matching guide at https://tako.sh/docs/framework-guides/.

## Core Concept: The Fetch Handler

Tako apps export a standard fetch handler as the default export:

```typescript
// src/index.ts — this is a complete Tako app, no SDK import needed
export default function fetch(request: Request, env: Record<string, string>) {
  return new Response("Hello World!");
}
```

The handler signature is:

```typescript
type FetchHandler = (request: Request, env: Record<string, string>) => Response | Promise<Response>;
```

Two export forms are supported:

```typescript
// Form 1: default export is the fetch function
export default function fetch(req: Request, env: Record<string, string>) {
  return new Response("OK");
}

// Form 2: default export is an object with a fetch method
export default {
  fetch(req: Request, env: Record<string, string>) {
    return new Response("OK");
  },
};
```

On deploy or scale-down, Tako waits up to 30 seconds for an old instance's in-flight requests, `text/event-stream` responses included, before stopping it. On `SIGTERM` the SDK stops accepting connections and lets in-flight requests and streams finish for up to 8 seconds, then closes the rest abruptly, so clients see an error and retry instead of accepting a cut-off stream as complete. The fetch handler cannot accept WebSocket upgrades. For long-lived subscriptions use [channels](#channels): `tako-server` serves them, so deploys do not close them.

## Package Exports

| Import path        | Purpose                                         | Key exports                                                                                                          |
| ------------------ | ----------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `tako.sh`          | Isomorphic runtime + authoring helpers          | `tako`, `imageUrl`, `imageSrcSet`, `defineChannel`, `definePresence`, `defineStore`, `defineWorkflow`, runtime types |
| `tako.sh/server`   | Server-only runtime re-export                   | `tako`, `TakoRuntime`                                                                                                |
| `tako.sh/client`   | Browser-safe realtime clients                   | `Channel`, `configureChannels`, `Store`, `clearStoreCache`                                                           |
| `tako.sh/react`    | React hooks for realtime data                   | `useChannel`, `usePresence`, `useStore`                                                                              |
| `tako.sh/vite`     | Vite plugin for SSR builds                      | `tako()` plugin function                                                                                             |
| `tako.sh/nextjs`   | Next.js standalone adapter + wrapper            | `withTako()`, `createNextjsAdapter()`, `createNextjsFetchHandler()`                                                  |
| `tako.sh/runtime`  | Browser-safe runtime internals                  | `loadSecrets`, `createLogger`, `Logger`                                                                              |
| `tako.sh/internal` | Server-only plumbing for framework-adapter boot | `handleTakoEndpoint`, `initServerRuntime`, channel/workflow helpers                                                  |

## Runtime state: `tako.sh` + `tako.d.ts`

`tako generate` emits a project-local `tako.d.ts` that augments `tako.sh` with typed environment names, typed `tako.secrets` keys, typed `tako.storages` names, typed `tako.db` and `tako.kv` bindings, channel metadata, store metadata, workflow metadata, and user-defined env vars on `process.env` / `import.meta.env`. Tako-owned runtime values are typed through `tako.sh` exports such as `tako.env`, `tako.build`, and `tako.dataDir`, not through generated env-var globals. It writes to the app's package (the nearest directory with a `package.json` between `app_root` and `tako.toml`, else the project root) and keeps an existing declaration in that directory's `app/`, `src/`, or root. `tako gen` and `tako g` are aliases. When `<app_root>/channels/` or `<app_root>/workflows/` already exists, it also scaffolds empty definition dirs/files so they default-export `defineChannel("<file-stem>")` or `defineWorkflow(...)` stubs. Generated channel stubs use the file stem as the initial name, but `tako generate` does not rewrite existing explicit names. Generated `TakoChannels` entries use the declared name as the key and `import("tako.sh").InferChannel<typeof import("./channels/<file>").default>` for params, messages, and transport metadata. App code imports `tako` from `tako.sh` for project runtime state:

```typescript
import { tako } from "tako.sh";

export default function fetch(request: Request) {
  tako.logger.info("request", { env: tako.env, build: tako.build });
  return new Response(
    `env=${tako.env} build=${tako.build} db=${tako.secrets.DATABASE_URL ? "ok" : "missing"}`,
  );
}
```

### Surface

| Export             | Description                                                                                       |
| ------------------ | ------------------------------------------------------------------------------------------------- |
| `tako`             | Frozen runtime object with env, ports, paths, logger, secrets, storages, databases, kv, and cache |
| `tako.env`         | `ENV` value (`"development"`, `"production"`, ...)                                                |
| `tako.isDev`       | `true` when `tako.env === "development"`                                                          |
| `tako.isProd`      | `true` when `tako.env === "production"`                                                           |
| `tako.port`        | Port assigned to this app instance                                                                |
| `tako.host`        | Host/address Tako bound this app instance to                                                      |
| `tako.build`       | Build identifier (from `TAKO_BUILD`)                                                              |
| `tako.dataDir`     | Persistent app-owned data directory — writes survive restarts                                     |
| `tako.appDir`      | Directory the app is running from (equivalent to `process.cwd()`)                                 |
| `tako.secrets`     | Typed secret bag (interface regenerated from the local secret state and published cache)          |
| `tako.storages`    | Typed storage bag (interface regenerated from `tako.toml`)                                        |
| `tako.db`          | Typed database bindings, each `{ url, authToken }` for libSQL drivers                             |
| `tako.kv`          | Typed KV store bindings, each with `get`, `put` (optional `ttl`), and `delete` of JSON values     |
| `tako.cache`       | Client for the server-owned, bounded JSON cache                                                   |
| `tako.logger`      | Structured JSON logger (`tako.logger.info(...)`)                                                  |
| `Env`              | TypeScript union of configured environment names                                                  |
| `TakoSecrets`      | TypeScript interface of secret names                                                              |
| `TakoStorages`     | TypeScript interface of storage names                                                             |
| `TakoDb`           | TypeScript interface of database binding names                                                    |
| `TakoDbConnection` | `{ readonly url: string; readonly authToken: string }`                                            |
| `TakoKv`           | TypeScript interface of KV store binding names                                                    |
| `TakoKvStore`      | `{ readonly url: string }`                                                                        |
| `TakoRuntime`      | TypeScript type of the exported `tako` object                                                     |

### Secrets

`tako.secrets` is a Proxy that:

- Reads declared app secrets from `process.env` at startup. Generated types also declare these optional server variables on `process.env` only. Child processes normally inherit them. Pass an explicit `env` to restrict access.
- Individual access works: `tako.secrets.MY_KEY` returns the string value
- Resists bulk serialization: `toString()`, `toJSON()` return `"[REDACTED]"`
- Is typed — the `TakoSecrets` interface augmentation in `tako.d.ts` lists every key present in the local secret state and published cache

The generated declaration file is type-only and is not imported by app code. In the browser, use `tako.sh/client` for realtime clients, or `tako.sh/react` for hooks.

## Cache

Server-side JavaScript can cache JSON-serializable values with explicit get/put/delete calls:

Keys are private by default. Use `{ shared: true }` on `get` and `delete`, and `{ ttl, shared: true }` on `put`, to let apps on the same server and in the same environment read, overwrite, or delete a shared key. A shared miss never falls back to private data.

```typescript
import { tako } from "tako.sh";

const profile = await tako.cache.get<Profile>(`profile:${userId}`);
if (!profile) {
  const fresh = await fetchProfile(userId);
  await tako.cache.put(`profile:${userId}`, fresh, { ttl: 60_000 });
}

await tako.cache.delete(`profile:${userId}`);
```

`get(key)` returns `undefined` for missing, evicted, or expired keys. `put(key, value, { ttl })` stores up to 256 KiB of serialized JSON; `ttl` is milliseconds and keys are limited to 1 KiB. `delete(key)` removes one key. The runtime owns a persistent redb cache per app/environment on each server; it is never backed up. It requires the internal socket (native, SDK-enabled Compose services, and socket-equipped workers; standalone HTTP containers have none). A writable `TAKO_DATA_DIR` is not a substitute. Each server has its own cache, so a value put on one server is a miss on the others; use [`tako.kv`](#kv-stores) for values every server must read, such as challenges and sessions.

## Images

JavaScript can create public optimized image URLs with `imageUrl`:

```typescript
import { imageUrl } from "tako.sh";

const photo = imageUrl("/photos/p_123.jpg");
const url = imageUrl("/avatars/u_123.png", { width: 640 });
const avifUrl = imageUrl("https://cdn.example.com/uploads/avatars/u_123.png", {
  width: 640,
  format: "avif",
});
```

The helper returns `/_tako/image?src=...&w=...` and is synchronous. Explicit URL quality values must also match `[images].qualities` (default `[75]`); SDK validation alone does not make a variant server-allowed. Width must be one of `320, 640, 960, 1200, 1920`; quality is `1..100`; format is `webp` or `avif`. Omit `format` for the optimizer default; Tako defaults to WebP, and `format: "avif"` is only valid when the app's `[images].formats` allows AVIF. Local public paths are available by default. Remote URLs must match `[images].remote_patterns` in `tako.toml`. Sources may be JPEG, PNG, GIF, WebP, or AVIF; animated GIF and WebP sources keep animation for optimized resize and crop URLs when emitted as WebP. AVIF output is available for still images; animated sources that request AVIF fall back to WebP. The server verifies the app's configured image guardrails before fetching or transforming.

Use `imageSrcSet` for responsive public images. It returns `{ src, srcSet, sizes }`
for an `<img>` element:

```tsx
import { imageSrcSet } from "tako.sh";

const hero = imageSrcSet("/images/hero.jpg", {
  width: 1200,
  layout: "constrained",
});

export function Hero() {
  return <img {...hero} alt="Application overview" />;
}
```

Layouts are `constrained` (the default), `full-width`, and `fixed`. Override
`widths` and `sizes` for custom responsive markup; each width must be supported
by the helper and allowed by the app's image configuration.

## Storage

Attach S3-compatible storage with the CLI, then use `tako.storages.<name>` from server-side app code:

```bash
tako storage add uploads \
  --provider s3 \
  --bucket app-uploads \
  --endpoint https://<account>.r2.cloudflarestorage.com \
  --region auto
```

```typescript
import { tako } from "tako.sh";

const downloadUrl = await tako.storages.uploads.createDownloadUrl("receipts/r_123.png", {
  expiresInSeconds: 3600,
});

const uploadUrl = await tako.storages.uploads.createUploadUrl("avatars/u_123.png", {
  contentType: "image/png",
});
```

Storage URLs are private by default. S3-compatible bindings use SigV4; local
bindings use signed app-local GET/PUT routes under `/_tako/storages/<binding>/<key>`.
Local objects belong to their server and are not backed up; use S3-compatible
storage when objects must survive losing the server.
`createImageUrl(key, { public: true, width })` uses the storage `public_base_url`
and the public image optimizer. `createImageSrcSet(key, { public: true, width,
layout })` returns responsive public image attributes. Private storage image
transforms are not implemented yet; use `createDownloadUrl` for private direct
object URLs.

## Databases

Tako-hosted Limebase (Turso) databases are bound by name in `tako.toml` and reached over the libSQL HTTP protocol. Create one with the CLI (administrator permission), bind it in `tako.toml`, then use the binding with `@libsql/client` or `@tursodatabase/serverless`:

```bash
tako db create main --server <server>
```

```toml
[envs.production]
db = { main = "main" } # binding = database name
```

```typescript
import { createClient } from "@libsql/client";
import { tako } from "tako.sh";

const main = tako.db.main;
if (!main) throw new Error("No database is bound as main");
const db = createClient(main); // { url, authToken }

const { rows } = await db.execute({ sql: "SELECT * FROM users WHERE id = ?", args: [id] });
await db.batch([{ sql: "INSERT INTO events (kind) VALUES (?)", args: ["signup"] }], "write");
```

- `tako.db.<binding>` is `undefined` when the environment does not bind that name. Bindings come from `[envs.<env>].db = { <binding> = "<database>" }` in `tako.toml`. A database's name identifies it in the network, which records its server; `tako db list` shows them. Apps on every server of the network can bind it. Its backups go to the environment's `backup.storage`, or to `[db.<database>].backup`.
- Logging or serializing a connection redacts `authToken`. Never return it to the browser; database access is server-only.
- `tako dev` and `tako run` serve bindings from `.tako/data/databases/<database>.limebase`, created on first use. `tako run --env <other>` gets no databases: hosted databases are reachable only from deployed apps.
- Migrations: put numbered SQL files in `migrations/` (`migrations/<binding>/` when the project binds several names), such as `0001_initial.sql`; `tako db migration new <name>` creates one named by the UTC time. Tako applies pending ones on deploy (before the release command and rollout), in `tako dev`, and in `tako run`, each once in its own transaction. Never edit an applied file; add a new one. Keep them compatible with the running release. A tool's own migrator can instead run as the `release` command (it receives temporary bindings); the SDK’s loopback URL works only inside the container.
- `tako db reset <name> --local` empties the local database and reapplies migrations. Without `--local` it resets the hosted one, even if a backup fails. A database bound in production also needs `--force`. `tako db migration list` shows what is pending.
- `tako db export` writes an unencrypted Turso database file (`.db`). Protect the file as sensitive data. `tako db import` accepts an unencrypted Turso file and replaces the destination database after server validation.
- Drizzle: `drizzle(createClient(tako.db.main))` from `drizzle-orm/libsql`. Prisma: `@prisma/adapter-libsql` with the same `url` and `authToken`.
- Use a write transaction (`db.transaction("write")`) for read-modify-write logic. Idle transactions roll back after 10 seconds; statements stop after 30 seconds.
- Limebase rejects `ATTACH`, `VACUUM`, extension loading, and creation of temporary or virtual tables. Clients can set `foreign_keys`, `user_version`, and `auto_vacuum`. Tako enables foreign keys by default.
- Use the current SDK for SQL bindings in production. The SDK forwards a process-local libSQL HTTP URL to the deployment’s private socket. In Compose, set `x-tako.sdk: true` on each service that needs the group’s bindings.
- In Docker Compose, a service gets secrets, channels, workflows and `tako.dataDir` only with `x-tako: { sdk: true }`; without it those calls throw an error that names the setting. Run a Compose workflow worker as its own service with `bun node_modules/tako.sh/dist/entrypoints/bun-worker.mjs` (or the Node worker).

## KV stores

Tako-hosted KV stores hold JSON values by key, each with an optional TTL, on one server of the network, reachable from apps on every server. Use them for values any server may need next: login and WebAuthn challenges, one-time tokens, sessions, and feature flags. Create one with the CLI (administrator permission), bind it in `tako.toml`, then call `get`, `put`, and `delete` on the binding:

```bash
tako kv create auth-sessions --server <server>
```

```toml
[envs.production]
kv = { sessions = "auth-sessions" } # binding = store name; bind several stores in one table
```

```typescript
import { tako } from "tako.sh";

const sessions = tako.kv.sessions;
if (!sessions) throw new Error("No KV store is bound as sessions");

// TTL in milliseconds; without one the key stays until deleted.
await sessions.put(`challenge:${userId}`, { challenge }, { ttl: 300_000 });
// On whichever server handles the response, then remove it so it is single-use.
const issued = await sessions.get<{ challenge: string }>(`challenge:${userId}`);
await sessions.delete(`challenge:${userId}`);
```

- `tako.kv.<binding>` is `undefined` when the environment does not bind that name. Bindings come from `[envs.<env>].kv = { <binding> = "<store>" }`; several apps and environments can bind one store and share its keys, so prefix keys with the app or feature. An environment's `db` and `kv` share one set of binding names, and store names share the network's namespace with databases; `tako kv list` shows the stores and their servers. A deploy fails when a bound name is not a KV store in the network.
- `get<T>(key)` resolves to the value or `undefined` for a missing or expired key; a stored `null` comes back as `null`. `put(key, value, { ttl })` replaces the value and its TTL; `delete(key)` succeeds for a missing key. Keys are 1 byte to 1 KiB; values are at most 256 KiB of JSON. There are no atomic counters, compare-and-set, scans, or transactions: concurrent read-modify-write of one key can lose an update. Use a hosted database for that.
- Rejections are `TakoError` with `code: "TAKO_RPC_ERROR"` and `reason` `invalid_request` or `unavailable` (binding changed, store's server unreachable or restarting). A store has no size limit beyond its server's disk, and nothing is evicted. Requests go through the internal socket with the binding's token; logging or serializing a binding never shows the token, and KV calls are server-only.
- Every write is on disk before it is acknowledged. With `[envs.<env>].backup.storage` or `[kv.<store>].backup`, Limebase backs up the encrypted store. `tako kv backup <store>` updates the backup and `tako kv backups <store>` shows the latest confirmed backup. `tako kv restore <store>` recovers only that backup, discarding later writes. Pass `--server <server>` to recover on a replacement server. KV imports and exports use portable redb files.
- `tako dev` and `tako run` serve bindings from `.tako/data/kv/<store>/` through their internal sockets. Development uses `[envs.development].kv`, else every `kv` binding of any environment. `tako run --env <other>` gets no KV stores.
- On another server than the store's, the app's own server forwards each request over the private network, adding a round trip; place a store where most of its traffic runs.
- SDK-enabled containers reach KV over the deployment’s private internal socket. In Compose, set `x-tako.sdk: true` on each service that needs the group’s bindings. `tako.cache` stays the per-server, evicting JSON cache for recomputable values.
- Verify with `tako kv status <store> --json` (`backup`, `bindings`, `remote_grants`), `tako kv put <store> tako:check '"ok"' --ttl 60` and `tako kv get <store> tako:check`, and from the app by putting a key through one server and getting it through another.

## Vite Plugin

For TanStack Start and other Vite builds with a fetch-compatible server entry:

```typescript
// vite.config.ts
import { defineConfig } from "vite";
import { tako } from "tako.sh/vite";

export default defineConfig({
  plugins: [tako()],
});
```

**On `vite build`:** Emits `<outDir>/tako-entry.mjs` — a wrapper that normalizes the compiled server module into a default-exported fetch handler. Point `main` in `tako.toml` at this file.

**On `vite dev`:** Adds `.test` / `.tako.test` to allowed hosts and binds to `127.0.0.1`. The bound port is reported to `tako dev` over fd 4.

## Next.js Adapter

For Next.js standalone builds:

```typescript
// next.config.ts
import { withTako } from "tako.sh/nextjs";

export default withTako({});
```

`withTako()` sets `output = "standalone"` and `compress = false` (Tako's proxy
compresses responses), points `adapterPath` at the Tako adapter,
and adds `*.test` / `*.tako.test` to `allowedDevOrigins`. It configures `next/image`
to use Tako's public image optimizer globally, aligning generated widths with
Tako's defaults. Remote image sources must be permitted by `[images].remote_patterns`.

On `next build`, the adapter:

- copies `public/` into `.next/standalone/public/` when standalone output exists
- copies `.next/static/` into `.next/standalone/.next/static/` when standalone output exists
- writes `.next/tako-entry.mjs`

The generated wrapper prefers `.next/standalone/server.js` when it exists. Otherwise it falls back to `next start`.

Set `runtime = "node"` and `preset = "nextjs"`. Use a `build` script that runs
`next build`. Verify `.next/tako-entry.mjs` and `.next/standalone/server.js`.
Tako packages the SDK, standalone dependencies and assets during the build.
Use `tako dev` for local HTTPS and `tako preview` to test the production image.
See https://tako.sh/docs/nextjs/ for the required adapter settings.

### Enabling runtime operations inside Next.js routes

The Tako Next.js adapter runs the standalone server (or the `next start` fallback)
in a child process and proxies to it. Runtime hooks installed in the parent aren't
installed in that child. Add a Next.js `instrumentation.ts` at your project root
to install the runtime once per server process:

```typescript
// instrumentation.ts
export async function register() {
  if (process.env.NEXT_RUNTIME === "nodejs") {
    const { initServerRuntime } = await import("tako.sh/internal");
    initServerRuntime();
  }
}
```

After this, server-side routes and server actions can call workflow `.enqueue(...)`,
`signal(...)`, channel `.publish(...)`, and Store `.invalidate(...)`. Store
invalidation uses the channel publisher, so it needs the same initialization.
Without these hooks, workflow calls report an unavailable runtime and channel or
Store publication can fail. Verify the write and its resulting reader update
through the Tako-provided URL.

## Types

```typescript
import type { FetchHandler, TakoStatus } from "tako.sh/internal";

// FetchHandler = (request: Request, env: Record<string, string>) => Response | Promise<Response>

// TakoStatus — returned by the internal health endpoint
interface TakoStatus {
  status: "healthy" | "starting" | "draining" | "unhealthy";
  app: string;
  version: string;
  instance_id: string;
  pid: number;
  uptime_seconds: number;
}
```

## Channels

Use `defineChannel("live-progress", { ephemeral: true })` for memory-only events. Omitted or false preserves durable delivery. Ephemeral channels support local dev, single-server production, and native server networks, using broker memory rather than the replay database. Native peers forward live events without per-event database access; disconnected peers miss events, acceptance is local best-effort fanout, and ordering is per originating broker rather than global. They deliver only to connected subscribers, use a bounded 64-message buffer, skip evicted events for slow clients, and never replay on reconnect. Messages have `id: ""` and SSE omits replay IDs. Combining `ephemeral: true` with `replayWindowMs` throws. Verify two connected clients receive an event and a disconnected client does not replay it after reconnect.

Pub-sub routes with SSE and WebSocket transport, durable by default with a bounded replay window. Channels are broadcast streams, not work queues: all authorized subscribers to the same channel read the same messages, and each subscriber keeps its own cursor. Production stores replay by deployed app id (`{name}/{env}`); `tako dev` keeps it in the project's `.tako/data/tako/channels.limebase`, served over the same libSQL HTTP protocol as production.

### Defining channels (file-based)

Drop one file per channel in `<app_root>/channels/*.ts` that default-exports `defineChannel("<name>", ...).$messageTypes<M>()`. The first argument is the wire channel name; generated files conventionally use the file stem, but discovery trusts the explicit name and rejects duplicate declared names. Server code imports the file directly to publish.

```typescript
// <app_root>/channels/chat.ts
import { defineChannel } from "tako.sh";

interface ChatMessages {
  msg: { text: string; userId: string };
  typing: { userId: string };
}

export default defineChannel("chat", {
  paramsSchema: (t) => t.Object({ roomId: t.String({ minLength: 1 }) }),
  auth: {
    headerName: "authorization",
    async verify(input) {
      // input.params.roomId is typed; operation = "subscribe" | "publish" | "connect"
      const userId = await getUserId(input.header);
      if (!userId || !(await canJoinRoom(userId, input.params.roomId))) return false;
      return { subject: userId };
    },
  },
  transport: "ws",
  replayWindowMs: 24 * 60 * 60 * 1000,
  inactivityTtlMs: 0,
  keepaliveIntervalMs: 25_000,
  maxConnectionLifetimeMs: 2 * 60 * 60 * 1000,
}).$messageTypes<ChatMessages>();
```

- The first argument is the channel name. `defineChannel("chat")` maps to `/_tako/channels/chat`; generated files conventionally use the file stem as the initial name.
- `paramsSchema` serializes to JSON Schema; tako-server validates query params before app auth. Params select the stream: `chat({ roomId: "a" })` and `chat({ roomId: "b" })` have separate messages, replay, and subscribers. Params do not grant access, so `verify` must check that the caller may use the requested params. Keep params flat (string, number, boolean); nested objects and arrays are rejected. An `integer` param must be a safe integer (at most 2^53 - 1 in magnitude, `bigint` included) and a `number` param finite, or binding, subscribe, publish, and close throw: declare snowflake ids and other large identifiers as `t.String()`. Only declared params exist: tako-server rejects (400) a param `paramsSchema` does not list, and a channel without `paramsSchema` takes none (opt out with `additionalProperties: true`). `paramsSchema` must return one `t.Object({...})` (combine objects with `t.Composite([...])`): `defineChannel` and `definePresence` throw on `t.Intersect`, `t.Union`, `t.Ref`, or any schema whose params are not under top-level `properties`. A top-level combinator passed as an option that only constrains declared params is allowed, for example `t.Object({ userId: t.Optional(t.String()), teamId: t.Optional(t.String()) }, { oneOf: [{ required: ["userId"] }, { required: ["teamId"] }] })`; its subschemas may also name declared params under `properties`, such as a `const` that tells `oneOf` branches apart. `from` and `last_message_id` are reserved route names: `defineChannel` throws if `paramsSchema` declares either. Context that must not split the stream (client version, locale) belongs in headers or the credential, not params.
- `.$messageTypes<M>()` is a type-level narrower that declares the message map — runtime no-op. Omit for channels with no typed messages.
- `auth` is optional. Omit or set `false` for public channels.
- `transport: "ws"` enables WebSocket; the default is receive-only SSE. WebSocket frames are stored and broadcast as sent. Handle application mutations in your app's HTTP endpoints.
- Durable publishes are stored before delivery; ephemeral channels do not persist messages. Messages are not claimed or removed when one subscriber receives them. `replayWindowMs` defaults to 10 minutes and can be overridden per durable channel.
- SSE subscriptions reconnect until closed. React `useChannel` reconnects WebSocket subscriptions with the latest replay cursor. Lower-level `Channel.connect()` returns a logical subscription by default, so non-React callers must implement its reconnection.

Auth return values: `false` deny · `true` allow anonymously · `{ subject }` allow with identity.

### Publishing messages (server-side)

Import the channel module. The export is a typed handle (unparameterized) or a callable taking its params (parameterized). `publish` payloads are type-checked against the declared message map.

```typescript
// Unparameterized channel: direct surface
import status from "../channels/status";
await status.publish({ type: "ping", data: { at: Date.now() } });

// Channel with params: bind the params of the stream to publish to.
// Only subscribers bound to the same params receive it.
import chat from "../channels/chat";
await chat({ roomId: "room1" }).publish({
  type: "msg",
  data: { text: "hello", userId },
});

// End the stream for good. Readers get every earlier message, then stop.
await chat({ roomId: "room1" }).close();
```

`close()` appends a durable terminal marker: later publishes to that stream fail, closing twice returns the same marker, and the stream stays closed while `replayWindowMs` retains the marker. It throws on ephemeral channels and outside the server runtime (browser). Errors from tako-server surface as `TakoError`, like publish errors: a publish to a closed stream has `reason: "channel_closed"`, rejected params `"channel_params_invalid"`, and a channel the build does not define `"channel_unknown"`. The hosted replay database orders publishes and closes, so finish publishing before closing, even when publishers run on different servers. Close only after the last attempt that could publish: in a workflow, close on success and on final failure (for example, catch after `ctx.run` step retries, close, then `ctx.fail(error)` so run retries do not publish to the closed stream).

#### Resumable streams (LLM replies)

Give each reply its own stream (`paramsSchema: (t) => t.Object({ replyId: t.String() })`, with `verify` checking the caller may read that reply). A workflow step publishes chunks every ~250 ms (each publish is a durable write; never one per token) carrying the cumulative `content`, so repeated steps and replays never duplicate text, and closes the stream when done or failed. The browser uses `useChannel("reply", { params: { replyId }, from: "start" })`, renders the latest `content`, and stops at `closed`. After a refresh it replays then continues live (or reports `closed` at once). The proxy serves readers from the replay store, so the app can sleep. Once `replayWindowMs` drops the messages and marker, a new reader gets nothing and waits, so render finished replies from the app database and subscribe only while it says the reply is streaming. See https://tako.sh/docs/channels/#stream-a-reply-that-survives-a-refresh.

### Subscribing / connecting (client-side)

In the browser, use the `Channel` class from `tako.sh/client` with the declared channel name and optional params. `subscribe()` returns an `EventSource`-shaped subscription; `connect()` returns a `WebSocket`-shaped socket.

```typescript
import { Channel } from "tako.sh/client";

// SSE channel — listen to the raw EventSource
const status = new Channel("status");
const token = await getToken();
const sub = status.subscribe({ authorization: token });
(sub.raw as EventSource).addEventListener("message", (e) => {
  const msg = JSON.parse((e as MessageEvent<string>).data) as { type: string; data: unknown };
  // ...
});
sub.close();

// WebSocket channel with params
const room = new Channel("chat", "ws", { roomId: "room1" });
const socket = room.connect({ authorization: token });
(socket.raw as EventTarget).addEventListener("message", (e) => {
  const msg = JSON.parse((e as MessageEvent<string>).data);
  // ...
});
socket.send({ type: "typing", data: { userId: "me" } });
```

`authorization` is optional. Omit it for public or cookie-auth channels; use `headers.Authorization` when the app expects a custom authorization value.

`from: "start"` on `subscribe()` / `connect()` replays every retained message before live ones (`from` in shared subscription commands, query `from=start` for SSE/dedicated WS); an explicit `lastEventId` / `lastMessageId` wins. Shared WS sends `lastMessageId` as `cursor`; dedicated WS uses `last_message_id`. `onClose` runs once when the server closed the stream (SSE `tako.close`, WebSocket close code 4200); the subscription stops without reconnecting, a custom `eventSourceFactory` source is closed for you, and `socket.send()` throws afterwards. Do not reconnect a raw `connect()` subscription after 4200.

For React apps, prefer `useChannel` from `tako.sh/react` — it wraps `Channel` with buffered state, reconnects, and an `onMessage` callback.

### Channel replay recovery

The built-in SSE reader retries routine disconnects with its latest cursor.
HTTP `410` and internal `tako.reset` events clear the cursor and start a fresh
subscription. Neither signal becomes a business message. `onRecovery(reason)`
receives `"reconnecting"` or `"history-expired"`; `onError` is for terminal
failures, including HTTP 401, 403, and 404. `close()` or an abort `signal` stops
retries. With `from: "start"`, `"history-expired"` means discard local state:
the stream replays from its start, and message ids can change across the reset
(with `useChannel`, call `clear()` in `onResync`).

`useChannel` handles SSE recovery and WebSocket close code 4410. It reports
`status: "connecting"` with no routine recovery error, then returns to `"open"`.
`usePresence` rejoins after the same 4410 reset; other 44xx closes are terminal.
Use optional `onRecovery` for diagnostics and `onResync` to reload authoritative
application state after expired history:

```tsx
import { useChannel } from "tako.sh/react";

export function useLiveUpdates(reloadState: () => Promise<void>) {
  return useChannel("updates", {
    onResync: async () => {
      await reloadState();
    },
  });
}
```

`reloadState` belongs to the app and must reconcile live events with its snapshot.
Callbacks may be async but do not delay reconnect. The built-in reader and channel
hook log callback failures and continue. The existing message buffer remains
until `clear()`, unmount, or a change of connection identity. A custom channel needs this application recovery when
missing events affect state; reconnect alone cannot restore those events.
Non-React SSE clients can reload on `onRecovery("history-expired")`. A raw
`connect()` returns one logical subscription by default and requires application reconnection logic.
A custom `eventSourceFactory` owns cursor reset and recovery callbacks itself.
The terminal close (`tako.close`, code 4200) is final and never a business
message; `tako.reset`, 4410, a 1000 `connection expired` close, and an SSE
response that ends without `tako.close` stay reconnectable.

In production, durable replay lives in the environment's Tako-hosted Limebase
database (one home server, reached by the others over the private network).
`[envs.<env>.channels].db = "<name>"` binds one created with
`tako db create <name>`; without it, a deploy to a network with exactly one
trusted server creates a generated `channels-<slug>-<hash>` database, and a
larger network needs the explicit setting. Ephemeral channels and presence
leases stay in broker memory. Replay gaps, expired history, and a restore or
import of the replay database trigger quiet SDK resync, not business reset
messages; reload authoritative state. Credential failures stop deployment
rather than switching backends. See
https://tako.sh/docs/channels/#deploy-replay-storage for database selection and
multi-server placement.
Verify replay expiry, a current-state reload, async callback failure, and clean
shutdown as well as ordinary delivery. See https://tako.sh/docs/channels/.

### Presence

Define presence spaces in `<app_root>/presence/*.ts` with `definePresence` from `tako.sh`. Auth has the same `headerName`, `cookieName`, `paramsSchema`, and `verify` pattern as channels. Return `false` to deny, `true` for anonymous access, or `{ subject: user.id }` for a verified identity. Omit `auth` for public access.

```ts
// src/presence/lobby.ts
import { definePresence } from "tako.sh";
import { verifyToken } from "../lib/auth";

export default definePresence("lobby", {
  auth: {
    async verify({ header }) {
      const user = await verifyToken(header?.value);
      return user ? { subject: user.id } : false;
    },
  },
});
```

```tsx
import { usePresence } from "tako.sh/react";

const { members, connectionId, status, error, update } = usePresence("lobby", {
  authorization: token,
  data: { typing: false },
});
// In an event handler:
update({ typing: true });
```

`members` contains `{ connectionId, subject?, data }`, including the current membership. Every hook call creates a distinct member entry even when several subscriptions share a physical socket; multiple tabs belonging to the same subject remain separate. Only the server controls identity; member data is untrusted client-provided JSON (up to 16 KiB). `data` supplies initial metadata; `update()` replaces it. The hook waits for authorization, sends heartbeats every 15 seconds, reconnects with current metadata, clears stale state on disconnect, and leaves on unmount. Authorization failures stop retries until connection options change. Membership converges within approximately one second. Connections without updates expire after 45 seconds, so a reconnect can briefly overlap its old connection. Presence has no durable replay. Validated params scope membership: different `chatId` values have separate member lists. Auth must verify access to the requested chat. Channel and presence names have separate namespaces.

In production, native brokers keep expiring server-bound presence leases in memory and exchange them with trusted servers; leases never enter the replay database. Database backups and restores do not include membership. Local dev uses an in-memory store and runs the same auth callbacks as production, as with channels. Use durable channels for retained events and presence for current membership.

### Stores

Use Stores for live reads from an existing database, rather than managing
record snapshots as channel events. Put one default-exported `defineStore`
definition per `<app_root>/stores/*.ts` file:

```ts
// src/stores/messages.ts
import { defineStore } from "tako.sh";
import { listMessages } from "../lib/db";
import { authorizeChat } from "../lib/auth";

export default defineStore("messages", {
  paramsSchema: (t) => t.Object({ chatId: t.String() }),
  auth: {
    async verify({ header, params }) {
      const user = await authorizeChat(header?.value, params.chatId);
      return user ? { subject: user.id } : false;
    },
  },
  load: ({ params, subject, signal }) => listMessages(params.chatId, { subject, signal }),
  offline: { maxAgeMs: 3_600_000, version: "0" },
});
```

The helpers above belong to the app. Loader results use JSON serialization;
`Jsonify` infers the serialized client shape, including dates as strings and
custom `toJSON` results. BigInts, cycles, and non-finite numbers fail the read.
Use enumerable data properties or `toJSON` for custom classes.
`auth.verify` receives `{ store, params, header?,
cookie? }` and returns `false`, `true`, or `{ subject }`; omit `auth` for public
reads. Loader `subject` is verified, never supplied by client params. Schema and
auth apply independently to every read and subscription, including local dev.
Use `headerName: false` plus `cookieName` for cookie-only auth.

```tsx
import { useStore } from "tako.sh/react";

const { data, status, isStale, error, refresh } = useStore("messages", {
  params: { chatId },
  authorization: token,
  cacheScope: userId,
  cacheVersion: "0",
});
```

Run `tako generate` to infer params and data through `TakoStores` and
`InferStore`; do not import the server definition into a client component.
`status` is `loading`, `ready`, `offline`, or `error`; `data` is initially
undefined, and `isStale` exposes cached or disconnected results. `enabled: false`
pauses reads. Each hook owns a reader; share through a provider if needed.
Vanilla clients use `Store` from `tako.sh/client` with `subscribe`, `getSnapshot`,
and `refresh`.

After a committed write, import the definition server-side and call
`await messages.invalidate({ chatId })`. This affects only the exact validated
params scope; an empty scope is not a wildcard. Snapshots load separately per
reader and never broadcast. Reconnects reload current data after subscription
readiness; invalidations during loads trigger another read. Subscription 410 and
internal reset signals clear replay state without becoming Store data. Optional
`onRecovery` reports diagnostics; no resync callback is required. A valid offline
lease keeps data readable and stale with `status: "offline"` and `error: null`
during routine recovery when no other failure is active. Without a valid lease, stale data is hidden and an error
can surface. Authorization failures, malformed data, and expired cache entries
remain visible failures. HTTP 410 on the data read endpoint is terminal. External writers must also invalidate; Tako does
not perform SQL dependency tracking or CDC. Publication failures reject without
rolling back committed writes. Use a transactional app outbox for durable
commit-and-notify.

Offline persistence needs both backend `offline` and a stable, non-secret client
`cacheScope` for the user/tenant. Never use a bearer token as a scope. Default
IndexedDB storage is bounded (64 entries, 16 MiB total, 1 MiB per entry), and TTL
is capped at seven days. Both cache versions default to `"1"`; bump backend
`offline.version` and client `cacheVersion` together after incompatible shape
changes. Credentials are never persisted. On logout, call
`await clearStoreCache(scope)` from `tako.sh/client`, then disable or unmount
readers; scope clearing also stops active matching readers and notifies other
tabs when available. An authorization denial clears active and persisted data.
Offline clients cannot learn about remote revocation; only persist appropriate
data. The app shell must already be available: no PWA/service worker, offline
write queue, or conflict-resolution engine is installed.

Store names follow `^[A-Za-z0-9][A-Za-z0-9._-]{0,255}$`; params are capped at
16 KiB and complete read responses at 1 MiB. Invalidations use the environment's
hosted channel replay database, so every server reads the same bounded history.
See https://tako.sh/docs/stores/ for the complete lifecycle. Verify scoped
invalidation, reconnection, user switching, and offline expiry, not just the
initial render.

### React

`tako.sh/react` exposes `useChannel`, `usePresence`, and `useStore`. For channels, SSE is the default; pass `transport: "ws"` for WebSocket.

```tsx
import { useChannel } from "tako.sh/react";

function ChatRoom({ room, token }: { room: string; token?: string }) {
  const { messages, status, error } = useChannel<{ body: string }>("chat", {
    params: { roomId: room },
    authorization: token,
  });
  if (error) return <p>error: {error.message}</p>;
  return (
    <ul>
      {messages.map((m) => (
        <li key={m.id}>{m.data.body}</li>
      ))}
    </ul>
  );
}
```

WebSocket with `send`:

```tsx
const { messages, send } = useChannel("chat", {
  params: { roomId: room },
  transport: "ws",
});
```

Return shape (`ChannelConnection<T>`): `messages` (capped at 500, oldest-first), `status` (`"connecting" | "open" | "closed"`), `closed` (`true` once the server closed the stream; final, no reconnect), `error`, `clear()`, and `send(data)` on WebSocket only (throws after close). Options include `from: "start"` (replay retained messages first; reconnects resume by cursor) and `onClose`.

#### Reacting to messages imperatively

Pass an `onMessage` handler when you want to fire a side effect on each incoming message (toast, external store, ref update) without wiring a `useEffect` around the messages array. The hook uses a latest-ref internally, so the handler does not need to be memoized and swapping it does not reconnect:

```tsx
useChannel("notifications", {
  onMessage: (msg) => toast(msg.data.text),
});
```

#### Sharing one connection across components

Each `useChannel` call opens its own SSE/WebSocket. When multiple components in the same tree need the same channel, call the hook once in a provider and fan out via context:

```tsx
const BroadcastCtx = createContext<ChannelConnection<Msg> | null>(null);

export function BroadcastProvider({ children }: { children: React.ReactNode }) {
  const ch = useChannel<Msg>("demo-broadcast");
  return <BroadcastCtx.Provider value={ch}>{children}</BroadcastCtx.Provider>;
}

export function useBroadcast() {
  const ctx = useContext(BroadcastCtx);
  if (!ctx) throw new Error("useBroadcast outside BroadcastProvider");
  return ctx;
}
```

One connection, one buffer, any number of consumers.

### Shared WebSocket ownership

WebSocket channels and Presence share a physical WebSocket per origin, credentials, and configuration within each browser tab. SSE subscriptions and Store notifications remain separate HTTP streams. Every logical WebSocket subscription has independent auth, params, cursor, and cleanup. React hooks unsubscribe on unmount, so leaving a page removes its presence while layout subscriptions stay connected. Lost cleanup is covered by presence leases; membership does not prove active viewing.

`connect().raw` is a logical `EventTarget`. Use the returned handle's `send()` and `close()`, or its abort `signal`. Aborting a WebSocket `useChannel` or `usePresence` also cancels pending retries and sets the hook's `error`; an already-aborted signal opens no socket. Pass a new signal to restart. `connection: "dedicated"` opens an independent socket; `configureChannels({ connection: "dedicated" })` changes only the WebSocket default. A physical disconnect affects its subscriptions; React hooks rejoin with independent cursors, while low-level `connect()` callers own reconnecting. Both the declaration and authorization response must allow WS; SSE-only definitions cannot join over WS.

Call `resetChannelConnections()` from `tako.sh/client` after login/logout/account-switch responses update cookies and before opening new subscriptions. Cookies are captured by the physical handshake, and browsers cannot notify the SDK about HttpOnly cookie changes. Reset closes all shared subscriptions with retryable `1012`; React hooks reconnect, and low-level callers reconnect themselves. Clear application state for the previous user too. Use dedicated connections if the auth integration cannot reset the shared pool. Calling `configureChannels` also resets active pooled connections. Configured tokens are sent per subscription and mapped to its declared auth header; explicit values for that header take precedence. Reset on session changes even if a token resolver's function identity stays the same.

Shared connections allow 32 subscriptions, 64 KiB client command frames including the envelope, and 1 MiB complete delivered events. A full local pool makes `connect()` throw; hooks expose the error and retry with backoff. Larger delivered events close only their subscription with code `1009`. Stream large AI outputs as smaller application events. Unserializable or oversized client messages throw before sending, without disconnecting peers. The SDK reassembles transport fragments before notifying listeners and discards incomplete messages after disconnection. If terminal delivery times out on the bounded server queue, the physical connection closes with retryable `1012`. Replay reads one record at a time; no timer-based batching is enabled.

### Network routes

| Direction      | Method | Path                         | Transport                                                |
| -------------- | ------ | ---------------------------- | -------------------------------------------------------- |
| Shared WS      | GET    | `/_tako/channels/ws`         | Multiplexed WebSocket                                    |
| Subscribe      | GET    | `/_tako/channels/sse/<name>` | SSE (`text/event-stream`)                                |
| Connect        | GET    | `/_tako/channels/ws/<name>`  | Dedicated WebSocket (`Upgrade: websocket`)               |
| Shared publish | WS     | `/_tako/channels/ws`         | `send` command with subscription ID and application data |
| Publish        | WS     | `/_tako/channels/ws/<name>`  | JSON text frame                                          |
| Auth callback  | POST   | `/channels/authorize`        | Internal (`Host: <app>.tako`)                            |

The old `/_tako/channels/<name>` paths have no v0 compatibility aliases. Upgrade server and browser SDK together. `tako.auth` first frames belong to dedicated WS; shared WS carries credentials on each subscription.

## Network primitives

Managed server and worker code can use `call("users.lookup", input)` for a direct private response, `workflow("mail.send-email").enqueue(payload, options?)` for a run ID, `.run(payload, options?)` to enqueue and wait, `.result(id, options?)` to wait for a retained result, and `channel("web.progress", params?).publish({ type, data })` for publication acceptance. Bare names select the current app; qualified names select another app in the same network and environment. Recipient dispatch currently requires the JavaScript managed HTTP runtime. Go and Rust can call it. Types are not authorization rules.

Define one function per `<app_root>/network-handlers/<name>.ts`, using `export default defineNetworkHandler(async (input: Input) => result)` or a plain function. The filename supplies the address. Handlers may call other handlers; they execute without enqueueing and have no automatic retries. A transport timeout can leave execution ongoing. Inside a workflow, put direct calls in `ctx.run` when their results need checkpoints, and use application idempotency keys for side effects.

Workflow handlers return JSON results (no return becomes null), persisted with succeeded status and retained with the run. Annotate the input parameter to infer the output, or supply `defineWorkflow<Payload, Result>`; specifying only the first generic leaves results unknown. `.result()` and `.run()` accept `{ timeout: "30s" }` or milliseconds; default is no timeout. Timeout does not cancel a run. `WorkflowResultError` carries `runId` and status `dead`, `cancelled`, `missing`, or `timeout`.

Within a workflow, `.run()` durably saves the child ID before enqueue, reuses it after an uncertain acknowledgment, and caches the terminal outcome. Pending children park the parent and free its worker slot without spending retries: an imported `defineWorkflow` child wakes the parent when it finishes, while a `workflow("app.name")` child is re-checked with a backoff from 1s to 60s. Use a stable optional `{ step: "child-name" }`, or keep call order stable within each enclosing named `ctx.run`. Keep the target and input stable across replay. Retention bounds deduplication; detached `.enqueue()` still needs an explicit stable ID when repeated. Child workflows own their execution retries (default two retries after the first attempt, unless overridden).

`tako gen` exports `tako-schema.json` beside `tako.toml`, or in the app's package when `app_root` is inside a nested package. Apps with no channels, workflows, network handlers, or `schemas` get no network files. List producer schema paths or HTTP(S) URLs under root-level `schemas`; generated `tako.imports.ts`, convenience `tako.exports.d.ts`, and local `tako.d.ts` stay together in the app's package, normally project root. Imported contract names combine app, primitive, and kind, such as `MailSendEmailWorkflow`. Consumers do not re-export imports. Tako does not edit package exports.

```toml
# tako.toml — paths resolve from this file, including sibling apps
schemas = ["../mail/tako-schema.json", "https://schemas.example.com/users/v0/tako-schema.json"]
```

Commit `tako-schema.lock`: it embeds hashed remote schemas and supports offline generation. Use `tako gen --update-schemas` to refresh; ordinary generation rereads local files and uses the remote lock. Migrate handwritten imports by listing producer schemas, removing the handwritten file, and rerunning generation. No `github:` shorthand or external JSON Schema references are supported. JSON data only; optional and nullable remain distinct. Native consumers get Go/Rust DTOs from the same schema; 64-bit integers must use decimal strings or explicit JavaScript-safe bounds. Unsupported native structural types fail instead of becoming unknown.

Rejected calls throw `TakoError` with `code: "TAKO_RPC_ERROR"`; branch on `error.reason` (`"run_id_conflict"`, `"invalid_request"`, `"channel_unknown"`, `"channel_params_invalid"`, `"channel_closed"`, `"unavailable"`, or undefined when the server gave none), never on message text, which stays a generic `"Internal Server Error"`.

Only addressable channel names appear in network exports; local names containing dots/slashes remain local. Raw channel `.definition` exports retain params and use an unknown message map when message metadata is erased. Private app calls authenticate through the app socket and signed cross-server proofs; generic network peers cannot invoke the dispatcher. Include `tako.d.ts` in the TS project. Verify producer/consumer generation, a real handler chain, and child workflow replay with stored results and idempotent effects. See [Network Primitives](https://tako.sh/docs/network-primitives).

## Workflows

Durable background tasks with retries, schedules, and step checkpointing.

### Authoring workflows

Drop a file in `<app_root>/workflows/<name>.ts` with a default export. The first arg is the workflow name (conventionally the kebab-case file basename), the second is a `WorkflowOpts` object with `handler` plus optional runtime settings:

```typescript
// <app_root>/workflows/send-email.ts
import { defineWorkflow } from "tako.sh";

export default defineWorkflow<{ userId: string; to: string }>("send-email", {
  retries: 3, // retries after first attempt (default 2)
  schedule: "0 9 * * *", // cron: daily at 9am (5-field)
  worker: "email", // worker group; omitted means "default"
  backoff: { base: 1_000, max: 3_600_000 }, // exponential backoff
  handler: async (payload, ctx) => {
    ctx.logger.info("send-email started");
    const user = await ctx.run("fetch-user", (step) => {
      step.logger.info("fetching user");
      return db.users.find(payload.userId);
    });
    await ctx.run("send", (step) => {
      step.logger.info("sending email");
      return sendEmail(user, payload.to);
    });
  },
});
```

Runs, steps, and schedules live in a hosted database that every server of the environment shares: a run enqueued on one server can run on another, and each schedule fires once per due time. `[envs.<env>.workflows].db = "<name>"` binds one explicitly; it may be the same database as `[envs.<env>.channels].db`, but do not also bind it as app SQL. Without it, a deploy to a network with exactly one trusted server creates `workflows-<slug>-<hash>`. On a network with several servers, run `tako db create <name> --server <server>` and set `[envs.<env>.workflows].db`; otherwise deploy refuses with that hint. `tako dev` keeps runs in the project's `.tako/data/tako/workflows.limebase`, served over the same libSQL HTTP protocol as production.

### Enqueuing

Import the workflow module. The default export is a typed handle with `.enqueue(payload, opts?)` — payload is constrained to the declared `P`.

```typescript
import sendEmail from "../workflows/send-email";

await sendEmail.enqueue({ userId: "u1", to: "a@b.c" });

await sendEmail.enqueue(payload, {
  runAt: new Date(Date.now() + 60_000), // delay
  retries: 9, // override workflow default
  id: "digest:2026-04-14", // the actual run ID
});
```

Omit `id` to generate a new run ID. A supplied ID reuses the retained run in any status when the workflow and payload match. A different workflow or payload conflicts: `enqueue` throws a `TakoError` with `reason: "run_id_conflict"`. IDs are unique within the app and environment, must contain 1–255 bytes with no NUL characters, and remain reserved until history is deleted. Finished history is retained for 184 days by default; `[workflows].retention` can override it or use `"forever"`.

No generated file is needed for workflow enqueue typing — the types flow from the workflow module itself.

### Workflow context (`ctx`)

The handler's second argument is the workflow context. Use `ctx` in examples.

| Member                        | Description                                                               |
| ----------------------------- | ------------------------------------------------------------------------- |
| `ctx.run(name, fn, opts?)`    | Memoized step — replays stored result on retry instead of re-executing    |
| `ctx.sleep(name, durationMs)` | Durable sleep — short sleeps inline, long sleeps (≥30s) defer the run     |
| `ctx.waitFor<T>(name, opts?)` | Park until `signal(name)` arrives or timeout; returns `T \| null`         |
| `ctx.bail(reason?)`           | End cleanly as `cancelled` (no retries)                                   |
| `ctx.fail(error)`             | End as `dead` immediately (no retries)                                    |
| `ctx.logger`                  | Workflow-scoped logger                                                    |
| `ctx.signal`                  | `AbortSignal`, aborted when this attempt loses the run (cancel, lease)    |
| `ctx.runId`                   | The id of the current run                                                 |
| `ctx.workflowName`            | The name of the current workflow                                          |
| `ctx.attempt`                 | The current run attempt number (1-indexed; bumps on each run-level retry) |

Step names must be unique within a run and must not start with `__` (reserved for Tako's checkpoints): `ctx.run`, `ctx.sleep`, and `ctx.waitFor` share one namespace. In loops, put an index or id in the name (``ctx.run(`reserve:${item.sku}`, ...)``). Using a name twice in one execution of the handler fails the run as `dead` immediately with an error naming the step; it never returns the first result. A step replayed from an earlier attempt still returns its saved result once per execution.

`ctx.run` options:

- `retries?: number` — in-step retry attempts (default 0)
- `backoff?: { base?, max? }` — in-step backoff
- `retry: false` — any throw inside `fn` immediately fails the run

The `ctx.run(name, fn, opts?)` callback receives a step context named `step`.

| Member              | Description                                |
| ------------------- | ------------------------------------------ |
| `step.logger`       | Step-scoped logger (`<workflow>:<step>`)   |
| `step.stepName`     | The current step name                      |
| `step.runId`        | The id of the current run                  |
| `step.workflowName` | The name of the current workflow           |
| `step.attempt`      | The current run attempt number (1-indexed) |
| `step.signal`       | Same `AbortSignal` as `ctx.signal`         |

`ctx.waitFor` options:

- `timeout?: number` — ms until the step resolves to `null` (default: park indefinitely). It counts from the first time the run reached the wait; the SDK saves the deadline as step `__wait:<name>`.

### Signals

```typescript
import { signal } from "tako.sh";

// Broadcast: wake every run already waiting on waitFor("approval:order-abc").
// Runs that have not reached the wait yet never see it. Returns the woken count.
await signal("approval:order-abc", { approved: true });

// One run: delivered if it waits, otherwise kept until its waitFor("payment").
// Use when the sender can be faster than the workflow (webhooks).
const status = await signal("payment", { paid: true }, { runId: `fulfill:${orderId}` });
// "delivered" | "buffered" | "duplicate" | "finished" | "missing"
```

Run-addressed signals are first-value-wins per event name (a step name holds one value). A run holds at most 1,000 unconsumed signals and 8 MiB of payload; past that `signal` throws `TakoError` with `reason: "signal_inbox_full"` and stores nothing. Event names starting with `__` are reserved. For "one of several outcomes", send one event whose payload says which; do not `Promise.race` durable waits.

### Run lifecycle

`pending → running → succeeded | cancelled | dead`

- Throwing a regular error triggers the run-level retry path (exponential backoff).
- `ctx.bail()` → `cancelled`, no retries.
- `ctx.fail()` → `dead`, no retries.

### Tako project file (tako.toml)

Generated Bun and Node.js source images support each worker group selected by `worker: "name"`. The default concurrency is 10 runs per process. With `workers = 0`, a worker starts on demand and exits after 300 seconds idle. A positive count sets how many worker processes to start.

```toml
[workflows]
workers = 0
concurrency = 10

[workflows.email]
workers = 2

[servers.lax.workflows]
concurrency = 20

[servers.lax.workflows.email]
workers = 4
```

Settings apply in order from app defaults to app group, server defaults, and server group. To use a different packaged executable, set `run` to the app-relative executable path followed by literal arguments. Container releases support one managed worker command. Compose uses its own worker services.

## Common Mistakes

### 1. CRITICAL: Adding Vite to a plain fetch-handler app

```typescript
// WRONG — plain fetch handler app doesn't need the Vite plugin
// vite.config.ts with tako() plugin + src/index.ts with a fetch handler

// CORRECT — omit Vite for a plain fetch-handler app; Vite dev servers need the plugin for readiness
// For plain apps, just export a fetch handler and set main in tako.toml
```

### 2. HIGH: Forgetting the Next.js helper for standalone deploys

```typescript
// WRONG — plain Next config without the Tako helper
export default {};

// CORRECT — let Tako configure standalone output and adapterPath
import { withTako } from "tako.sh/nextjs";

export default withTako({});
```

### 3. HIGH: Serializing the secrets object

```typescript
import { tako } from "tako.sh";

// WRONG — bulk access is redacted
console.log(JSON.stringify(tako.secrets)); // "[REDACTED]"

// CORRECT — access individual secrets by name
const dbUrl = tako.secrets.DATABASE_URL;
```

### Files in the data directories

`tako.dataDir` / `TAKO_DATA_DIR` is private app data. `tako.sharedDataDir` / `TAKO_SHARED_DATA_DIR` is local shared data for apps on one server (or projects using the same local `TAKO_HOME`). Tako does not back up files in either directory. Use a hosted database through `tako.db` for application SQL.
