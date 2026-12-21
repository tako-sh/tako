---
title: "tako.toml Reference"
description: "Look up Tako project configuration for identity, runtimes, builds, routes, variables, storage, databases, KV stores, backups, images, workflows, and deployment targets."
---

`tako.toml` describes one app: identity, runtime, build, routes, variables, storage, database, and KV store bindings, backups, SSL provider, source-IP policy, workflows, networks, and target servers. App secrets, storage credentials, and provider credentials are encrypted in ignored `.tako/state.local.json` and encrypted network state, not stored in this file.

App-scoped commands use `./tako.toml` by default. `-c path/to/config` selects another config file and treats that file's parent directory as the app directory.

## Editor Support

A JSON Schema for `tako.toml` is published at `https://tako.sh/schemas/tako-toml.json`. `tako init` writes this directive as the first line of new files, and edits that Tako makes to `tako.toml` keep it:

```toml
#:schema https://tako.sh/schemas/tako-toml.json
```

Editors based on Taplo, such as the Even Better TOML extension for VS Code, read the directive to validate fields, complete keys, and show field descriptions on hover. Add the line to an existing `tako.toml` to opt in.

The schema catches unknown fields, wrong value types, and common shape mistakes such as an environment with both `route` and `routes`. It can be looser than the CLI's validation: rules that depend on other files or on combinations of fields, such as storage references, route patterns, or container release restrictions, are checked only by the CLI. The schema is designed never to reject a config the CLI accepts.

## Minimal Config

```toml
name = "my-app"
runtime = "bun"
preset = "tanstack-start"

[envs.production]
route = "my-app.example.com"
servers = ["prod-a"]
```

Unknown top-level fields are rejected. Paths such as `app_root`, `container`, and asset directories must be relative and cannot contain parent traversal (`..`).

`name` is optional but recommended. If omitted, Tako derives the app name from the selected config file's parent directory. Remote identity is `{name}/{env}`, so renaming the app or directory fallback creates a separate deployed app.

App names are DNS-compatible. They use lowercase letters, numbers, and hyphens, start with a lowercase letter, end with a lowercase letter or number, and contain at most 63 characters.

## Top-Level Fields

| Field       | Type           | Purpose                                                                                                                                                                                                                                                                                     |
| ----------- | -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `name`      | string         | Stable app identity. Must be DNS-friendly lowercase letters, numbers, and hyphens.                                                                                                                                                                                                          |
| `runtime`   | string         | Select `bun`, `node`, `go`, or `rust` with an optional version, such as `bun@1.5.0`.                                                                                                                                                                                                        |
| `compile`   | boolean        | Set to `true` to compile a Bun app during the image build. Defaults to `false`.                                                                                                                                                                                                             |
| `preset`    | string         | Runtime-local preset alias for Bun or Node.js, such as `vite`, `tanstack-start`, or `nextjs`. Go and Rust have no preset catalog.                                                                                                                                                           |
| `install`   | array or false | Run a program with literal arguments in the image on each server before activation. Omit for the image default or set to `false` to skip.                                                                                                                                                   |
| `main`      | string         | Entrypoint override. For Rust, use the Cargo binary name.                                                                                                                                                                                                                                   |
| `app_root`  | string         | JS channels, presence, stores, and workflows root, relative to `tako.toml`. Defaults to `src`; use `.` for root-level files.                                                                                                                                                                |
| `schemas`   | string[]       | External `tako-schema.json` files or HTTP(S) URLs. File paths are relative to `tako.toml` and may refer to sibling apps with `..`. Defaults to `[]`. `tako gen` compiles them into native types. Remote sources are pinned in `tako-schema.lock`; refresh with `tako gen --update-schemas`. |
| `dev`       | array          | Custom `tako dev` command. Overrides preset and runtime defaults unless a CLI command is passed.                                                                                                                                                                                            |
| `start`     | array          | Program and arguments to start in a generated image.                                                                                                                                                                                                                                        |
| `assets`    | array          | Additional directories merged into `/tako-public` in a generated image.                                                                                                                                                                                                                     |
| `container` | string         | Container file path for container releases.                                                                                                                                                                                                                                                 |
| `release`   | string         | One-shot command run on the leader server before rolling update.                                                                                                                                                                                                                            |

`image = "registry/name:tag"` selects a prebuilt container image. `container`, `image`, and `[compose]` are mutually exclusive.

`[container_options]` supports `port` (default 3000), `sdk` (default true), `health_path` (default `/status`), optional `health_host` for plain images, `data_dir` (default `/tako/data`), optional `user = { uid = 1000, gid = 1000 }`, `secret_env = ["DATABASE_URL"]`, `command = ["arg"]`, and `entrypoint = "/program"`. Paths must be absolute, non-root paths without parent traversal. Use these options with a standalone image. See [Container releases](/docker/).

`[compose]` accepts only `file`, inside the app directory. A Compose project is an application group; services with `x-tako` are apps, and services without it remain ordinary services. Put per-app routes in `services.<name>.x-tako.envs.<environment>` in Compose, using `route` or `routes` and optional `source_ip`. Group environments in `tako.toml` keep deployment settings and cannot define routes. Tako infers app ports from Compose exposure or image `EXPOSE` and uses Docker health checks. Each target runs the entire project with independent volumes. Use `x-tako.tcp_port` for private TCP services. See [Docker Compose](/docker-compose/) for networking, volumes, and update behavior.

With `container`, `image`, or `[compose]`, the image or Compose service defines the startup command. Include all required files in each image.

For a Bun or Node.js [fetch handler](/fetch-handler/), set `main` and leave `start` unset so the SDK starts the HTTP server. For a script with its own listener, `start` selects a program and its arguments inside the image. With `compile = true`, `start = ["bun", "server.ts"]` and `start = ["bun", "run", "server.ts"]` compile the script directly. Use source mode when startup needs a package script or runtime flag. For a plain HTTP listener without the SDK, set `container_options.sdk = false` and configure its health check.

## Runtime versions

`tako init` records the installed runtime version from the [project directory](/cli/#project-setup). You can edit it at any time. Use a full version such as `node@24.24.0` to select a specific release. A shorter version such as `node@24` or `go@1.27` follows the corresponding upstream tag. The version must be available for your target architecture in the official Linux image for that runtime.

A bare runtime like `bun` uses the stable version bundled with your Tako CLI. Builds read the selection from `tako.toml` and never depend on the developer’s installed version. `tako dev` uses your local tools. Changing the pin does not install software on your workstation or server host.

## Production install

The top-level `install` applies to standalone images. For Bun and Node.js source apps, omitting it selects a frozen production install. Compiled Bun, Next.js standalone, Go and Rust skip this step by default. For a Dockerfile or registry image, an explicit `install` overrides the `sh.tako.install` image label (a JSON argument array). An unlabeled image skips installation by default. Use `install = false` for a self-contained image. `true` is invalid. The generated Bun launcher disables Bun’s automatic downloads at startup.

To override both install commands, put the production argument array before the first TOML table and the build shell command under `[build]`. For the pnpm example below, pin pnpm in the lockfile root’s `package.json`, for example `"packageManager": "pnpm@10.34.10"`.

```toml
runtime = "node"
main = "dist/index.js"
install = ["pnpm", "install", "--prod", "--frozen-lockfile"]

[build]
install = "pnpm install --frozen-lockfile"
run = "pnpm run build"
```

The [production install](/deployment/#installing-production-dependencies) runs inside the image on every target for each rollout, including rollback. A `release` hook runs on the deploy leader after installation. Use it for operations that need app bindings.

## Routes And Environments

```toml
[envs.production]
route = "app.example.com"
servers = ["la", "nyc"]
idle_timeout = 300
ssl = "letsencrypt"
source_ip = "auto"
storages = { uploads = "prod_uploads" }
backup = { storage = "private_backups" }

[envs.staging]
routes = ["staging.example.com", "example.com/api/*"]
servers = ["staging"]
release = ""
```

Each environment can use either `route` or `routes`, not both. Non-development deploy environments must define at least one route. `development` is reserved for `tako dev`; deploy validation ignores `servers` there.

Routes support exact hosts, wildcard hosts, host-plus-path routes, and wildcard-plus-path routes. Path-only routes are invalid.

Environment tables accept route declarations, `network`, `servers`, `storages`, `db`, `kv`, `channels`, `workflows`, `backup`, `source_ip`, `ssl`, `idle_timeout`, and `release`. Put environment variables in `[vars]` or `[vars.<env>]`, not in `[envs.<env>]`.

`[envs.<env>].network` is the stable 32-character lowercase hexadecimal network ID from `tako network list --json`. Local aliases are not accepted in the config. Set it explicitly or let the first deploy record its chosen network, then commit the config. `development` runs locally and cannot set `network`. See [Choose an environment's network](/networks/#choose-an-environments-network).

Within the environment's network, `servers` selects deployment hosts by enrolled name or server device ID. Omit `servers` to target every trusted server in the network. A supplied list must be nonempty, and every entry must identify exactly one trusted server. Native management uses pinned HTTPS. See [Native networks](/networks/).

```toml
[envs.production]
servers = ["edge-a", "edge-b"]
route = "app.example.com"
```

`idle_timeout` must be greater than zero and defaults to 300 seconds. `ssl` defaults to `letsencrypt` and can be `cloudflare`. `source_ip` can be omitted or set to `auto`, `direct`, `cloudflare-proxy`, or `trusted-proxy`.

Environment-level `release` overrides the top-level hook. Use an empty string to disable the hook in one environment. See [Release commands](/deployment/#release-commands).

## Variables

```toml
[vars]
API_URL = "https://api.example.com"
FEATURE_FLAG = true

[vars.staging]
API_URL = "https://staging-api.example.com"
```

Variables merge in this order: `[vars]`, then `[vars.<env>]`, then Tako runtime values. TOML strings, numbers, booleans, and datetimes are accepted and converted to process-env strings. Arrays and tables are invalid variable values.

`ENV` is reserved and ignored with a warning if set by the user. Set framework log variables such as `LOG_LEVEL` yourself when needed.

## Build

Simple build:

```toml
[build]
install = "bun install --frozen-lockfile"
run = "bun run build"
cwd = "packages/web"
include = ["dist/**", "package.json"]
exclude = ["**/*.map"]
```

Multi-stage build:

```toml
[build]
include = ["migrations/**"]

[[build_stages]]
name = "shared-ui"
cwd = "packages/ui"
install = "bun install --frozen-lockfile"
run = "bun run build"
exclude = ["**/*.map"]

[[build_stages]]
name = "web"
cwd = "apps/web"
run = "bun run build"
```

Use `[build]` for a simple build or `[[build_stages]]` for multiple stages. Build stage precedence is `[[build_stages]]`, then `[build]`, then the runtime default. Bun and Node.js run the package’s `build` script when present. Go builds `app`, and also `worker` when `cmd/worker/main.go` exists. Rust builds the Cargo package or workspace binary with a committed `Cargo.lock`.

For compiled apps and Next.js, set `[build].include` in either build mode to package extra runtime files such as `migrations/**`. Bun and Node.js source images already contain the filtered workspace, so `include` does not restrict which files they ship. Include globs are relative to the project root and apply after all stages run. With `[[build_stages]]`, set commands and exclusions on the individual stages. Each stage accepts `name`, `cwd`, `install`, `run`, and `exclude`, and requires a non-empty `run`.

Tako searches upward from the app for the nearest JavaScript lockfile. The default build install, the default production install and an explicit top-level `install` run at the lockfile root. Without a lockfile, an explicit command runs in the app directory. The app starts in its own directory.

| Runtime | Lockfile | Default build install | Default production install for source apps |
| --- | --- | --- | --- |
| Node.js | `package-lock.json`, `npm-shrinkwrap.json` or `pnpm-lock.yaml` | `nub ci` | `nub ci --prod` |
| Node.js or Bun | `bun.lock` or `bun.lockb` | `bun install --frozen-lockfile` | `bun install --production --frozen-lockfile` |
| Bun | `package-lock.json` or `npm-shrinkwrap.json` | `npm ci --include=dev` | `npm ci --omit=dev --prefer-offline` |
| Bun | `pnpm-lock.yaml` | `pnpm install --frozen-lockfile` | `pnpm install --prod --frozen-lockfile` |

For Node.js projects using npm or pnpm lockfiles, Tako bundles [Nub](https://github.com/nubjs/nub) in the stages that need it. Keep your existing lockfile. With automatic build installation, the default build command is `nub run --node build`, which runs the package script using the configured Node.js runtime. The application still starts with Node.js. Neither the developer nor the server needs a separate Nub installation.

**Dependency scripts need approval.** If Nub reports `ERR_NUB_IGNORED_BUILDS`, review each named package and approve only the scripts you trust. For an npm project, add an entry such as `"allowScripts": { "esbuild": true }` in the lockfile root’s `package.json`. For a pnpm project, add `allowBuilds: { esbuild: true }` in `pnpm-workspace.yaml` beside the lockfile. Commit the approval and rerun `tako preview`. An unapproved dependency can stop installation. Project lifecycle scripts such as your own `postinstall` can still run.

If the same directory has multiple lockfiles, remove the unused ones or select the matching `packageManager` in that directory’s `package.json`. Automatic Node.js installs with Nub do not require a pnpm version pin. For Bun with a pnpm lockfile, or when a build, startup or lifecycle script calls pnpm, set an exact version such as `"packageManager": "pnpm@10.34.10"`. Tako makes the pinned pnpm executable available to scripts even when Nub handles installation.

When you omit `[build].install`, a source app installs dependencies during the build if it has a build script, a `run` command, or build stages. Compiled Bun and Next.js install build dependencies by default. Set `install = false` under `[build]` to skip that step or supply a shell command there.

With `[[build_stages]]`, set `install` on the stages instead. For JavaScript, put `cwd` on the stages too. Any stage with an explicit `install`, including `false`, disables the automatic build install for the whole build. Each custom install runs in that stage’s `cwd` before its `run`. These settings are independent of the [production install](/tako-toml/#production-install).

The following `[build]` fields apply to generated images. Both setup commands run while building the image, so tools installed by `runtime_setup` are available on every server.

| Field           | Purpose                                                                        |
| --------------- | ------------------------------------------------------------------------------ |
| `builder_image` | Base image for installing build dependencies and running build commands.       |
| `runtime_image` | Base image for the final stage. Bun and Node.js apps include their runtime.    |
| `builder_setup` | Shell command to install tools in the build stage.                             |
| `runtime_setup` | Shell command to install tools or system libraries in the final stage.         |

Tako installs the selected toolchain into a custom base before the setup command runs. For example, `runtime = "node@24.24.0"` with `runtime_image = "debian:bookworm-slim"` adds Node.js and npm to Debian. The setup command runs in `/app` before Tako copies project files into that stage. Compiled apps ship build output and assets. Compiled Bun apps require Bun 1.5 or later and default to the same `oven/bun` base in both stages.

Use a glibc-compatible Linux base with the runtime’s shared libraries, a shell for setup commands, and any required build tools. Keep native dependencies compatible across stages. Pin base images by digest for reproducible builds. For a different ABI such as Alpine’s musl, supply a Dockerfile with matching binaries.

For a source app with a production install, the package manager needs write access to the workspace. If your custom runtime image uses a non-root user, set `container_options.user = { uid = 1000, gid = 1000 }` before `[build]`, replacing the numbers with that user’s IDs. Tako gives this user ownership of `/app` and its files. Without this setting, the image’s default user must already be able to write there.

Simple `[build].cwd` must stay inside the project. Multi-stage `cwd` can use `..` for monorepos but cannot escape the source workspace.

## Images

```toml
[images]
remote_patterns = ["https://cdn.example.com/uploads/**"]
local_patterns = ["/images/**"]
sizes = [320, 640, 960, 1200, 1920]
qualities = [75]
formats = ["webp", "avif"]
```

The default sizes are `[320, 640, 960, 1200, 1920]`, qualities `[75]`, and formats `["webp"]`. Each array replaces its default and must be non-empty; sizes must be positive and qualities must be between 1 and 100. An explicit URL quality must appear in `qualities`; a request without one uses 75. The example above enables AVIF as well as WebP.

The JavaScript `imageUrl` and `imageSrcSet` helpers currently accept only the five default widths, even if you configure additional server sizes. Keep helper-generated widths in the server allowlist. Non-default quality values also need to be allowed by the server.

Local image paths default to `["/**"]`; setting `local_patterns` replaces that default. Remote images are denied unless they match `remote_patterns`. Patterns are glob-like URL strings: `*` matches one segment and `**` matches the rest of a path. Remote patterns without a protocol match both `http` and `https` on their standard ports. An explicit port must match exactly; a pattern with a protocol and no port permits only that protocol's default port. Query strings do not participate in path matching. Sources with dot segments, encoded path separators, backslashes, or control characters are rejected.

## Storage

```toml
[envs.production]
storages = { uploads = "prod_uploads" }

[storages.prod_uploads]
provider = "s3"
bucket = "app-uploads"
endpoint = "https://example.r2.cloudflarestorage.com"
region = "auto"
force_path_style = false
public_base_url = "https://cdn.example.com/uploads"
```

Top-level storage resources store non-secret metadata. S3 resources require `bucket`, `endpoint`, and `region`; endpoints and public base URLs must use HTTPS. Set `force_path_style = true` when your S3-compatible provider needs path-style bucket URLs instead of virtual-hosted bucket URLs. Credentials are set by `tako storage add` or `tako storage credentials` and stored encrypted in ignored `.tako/state.local.json` and encrypted network state.

`local` is a built-in resource name. Bind to it with `storages = { uploads = "local" }`; do not declare `[storages.local]`. Local storage deploys only to single-server environments. In `development`, undeclared storage resources default to local storage.

## Databases

```toml
[envs.production]
db = { main = "main" }

[envs.development]
db = { main = "main" }

# Optional: back this database up to another storage than backup.storage.
[db.main]
backup = "private_backups"
```

`[envs.<env>].db` maps app-facing binding names, read as `tako.db.<binding>`, to database names in the environment's network. On a one-server network a full client's deploy creates missing databases there. On a larger network, first run `tako db create <name> --server <server>` with full access; the database can live outside this app's target servers. Development uses encrypted Limebase directories at `.tako/data/databases/<database-name>.limebase`. Without `[envs.development].db`, development binds the app SQL aliases from the other environments.

`[db.<name>]` is optional and has one field:

| Field    | Purpose                                                                                                                                                                                                                                                                                         |
| -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `backup` | Private S3 storage resource that receives the database's encrypted Limebase backups, instead of the deploying environment's `backup.storage`. It must use provider `s3` and no `public_base_url`. Without either, the database is not backed up; removing them and deploying stops its backups. |

`id`, `server`, and `access` are rejected: run `tako db list` to see where databases live. Binding and database names start with a lowercase letter and contain lowercase letters, digits, `-`, and `_`, at most 63 characters. SQL migrations live in `migrations/` (see [Migrations](/databases/#migrations)). Production SQL bindings require the SDK. In Compose, enable it with `x-tako.sdk: true` on each service that needs access. See [Databases](/databases/).

## Channel replay

```toml
[envs.production.channels]
db = "chat-prod-replay"
```

The table is optional. When present, `db` is the name of a hosted Limebase database used by the channel runtime, not an app SQL alias. On a network with one trusted server, a full client's channel-capable deploy provisions a generated database for the app and environment and records its name here. On a larger network, create the database on the server you choose and name it here. Multiple environments can explicitly name one database without sharing rooms. `tako dev` keeps replay in the project's `.tako/data/tako/channels.limebase`. See [Deploy Replay Storage](/channels/#deploy-replay-storage) before changing a running environment's database.

## Workflow Storage

```toml
[envs.production.workflows]
db = "shop-workflows"
```

The table is optional. When present, `db` is the name of the hosted Limebase database that holds the environment's workflow runs; it is not an app SQL alias and app code never receives its token. On a network with one trusted server, a full client's deploy of a release that runs workflows provisions a generated database for the app and environment and records its name here. On a larger network, create the database with `tako db create <name> --server <server>` and name it here. Channels and workflows may name the same database. `tako dev` keeps runs in the project's `.tako/data/tako/workflows.limebase`. See [Workflows](/workflows/#storage-and-multiple-servers).

## KV Stores

```toml
[envs.production]
db = { main = "main" }
kv = { auth = "sessions", limits = "rate-limits" }

[envs.staging]
kv = { auth = "sessions_staging" }

# Override backup.storage for this store.
[kv.sessions]
backup = "private_backups"
```

`[envs.<env>].kv` maps app-facing binding names, read as `tako.kv.<binding>` (Go `tako.GetKV`, Rust `tako::kv`), to the names of KV stores created with `tako kv create`. Databases and KV stores share the network's records, so a deploy fails when the bound name is missing from the network or belongs to a database. An environment's `db` and `kv` share one set of binding names: binding a name in both is a validation error. Binding and store names follow the database naming rules.

Development uses `[envs.development].kv` when it is set; otherwise it binds every `kv` name used by any environment, taking the store from the first environment in name order. `tako dev` and `tako run` serve those stores from `.tako/data/kv/<store-name>/`.

`[kv.<name>]` is optional and has one field, `backup`: the private S3 storage resource that receives the store's encrypted Limebase backups, instead of the deploying environment's `backup.storage`, with the same rules as `[db.<name>].backup`. A name cannot have both a `[db.<name>]` and a `[kv.<name>]` table. `tako kv delete` removes a deleted store's bindings and `[kv.<name>]` table and preserves the rest of the file. Production KV bindings require the SDK. In Compose, enable it with `x-tako.sdk: true` on each service that needs access. See [KV stores](/kv/).

## Backups

```toml
[envs.production]
backup = { storage = "private_backups" }

[storages.private_backups]
provider = "s3"
bucket = "app-data"
endpoint = "https://example.r2.cloudflarestorage.com"
region = "auto"
```

`backup` names the default backup storage of the hosted databases and KV stores the environment binds, unless `[db.<name>].backup` or `[kv.<name>].backup` names another. Files in the app's data directories are not backed up. See [Backups](/backups/) for SQL and KV recovery commands.

Backup storage must be private S3-compatible storage. `public_base_url` and local storage are rejected for backups. Backup resources are not exposed to `tako.storages` unless they are also listed in `[envs.<env>].storages`.

## SSL Credentials

Use `ssl = "letsencrypt"` for the default. Exact routes can use HTTP-01 without provider credentials. Wildcard Let's Encrypt routes require `ssl.cloudflare` because they use Cloudflare DNS-01. If `ssl.cloudflare` is present, exact Let's Encrypt routes also use DNS-01.

Use `ssl = "cloudflare"` for Cloudflare Origin CA certificates. This also requires `ssl.cloudflare`.

Set provider credentials with:

```bash
tako credential set ssl.cloudflare --env production
```

Provider credentials are encrypted in ignored `.tako/state.local.json` and encrypted network state, not stored in `tako.toml`.

## Workflows

```toml
[workflows]
retention = "184d"

[workflows.email]
run = ["./worker", "email"]
```

For an image worker, `run` names a program in the image followed by literal arguments.

`retention` controls when finished workflow runs and their saved steps become eligible for cleanup. It defaults to `"184d"`, covering six calendar months; set `"forever"` to keep them. Use a positive whole number followed by `s`, `m`, `h`, or `d`, such as `"1h"` or `"30d"`. Cleanup is best effort and runs in bounded batches while the workflow runtime is active. Pending and running workflows are never pruned. Set retention only in the app's `[workflows]` section, not in a per-server worker group.

Tako supervises a separate worker pool per group. Generated Bun and Node.js source images discover groups from workflow definitions and use the SDK worker by default. Compiled Bun includes the worker in the compiled app. Go images can include a worker from `cmd/worker`. For a Dockerfile or registry image, configure `run` with the worker executable and arguments.

Worker settings resolve in this order, from lowest to highest priority: defaults (`workers = 0`, `concurrency = 10`), `[workflows]`, `[workflows.<group>]`, `[servers.<server>.workflows]`, and `[servers.<server>.workflows.<group>]`. Set `workers = 0` to start a worker on demand and scale it to zero after 300 seconds idle. A positive count sets the number of processes to start for that group. `concurrency` must be a positive integer. It sets how many runs each worker can handle at once, including workers started on demand. The server caps each managed worker at 500 active runs even if you set a higher value. Group and server names follow the app-name rules.

Workflow runs live in a hosted database that every server of the environment shares. On a one-server network, a full client's deploy creates it and records the binding. On a larger network, create it with `tako db create <name> --server <server>` and name it in `[envs.<env>.workflows].db`. See [Workflows](/workflows/#storage-and-multiple-servers).

## Complete Example

```toml
name = "my-app"
runtime = "bun"
preset = "tanstack-start"
app_root = "src"
release = "migrations/run.ts"

[build]
run = "bun run build"

[vars]
API_URL = "https://api.example.com"

[vars.staging]
API_URL = "https://staging-api.example.com"

[envs.production]
route = "app.example.com"
servers = ["la", "nyc"]
storages = { uploads = "prod_uploads" }
db = { main = "main" }
kv = { auth = "sessions" }
backup = { storage = "private_backups" }
ssl = "letsencrypt"
source_ip = "auto"

[storages.prod_uploads]
provider = "s3"
bucket = "app-uploads"
endpoint = "https://example.r2.cloudflarestorage.com"
region = "auto"
public_base_url = "https://cdn.example.com/uploads"

[storages.private_backups]
provider = "s3"
bucket = "app-backups"
endpoint = "https://example.r2.cloudflarestorage.com"
region = "auto"
```
