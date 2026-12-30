---
title: CLI Reference
description: "Look up Tako command groups, global options, environment selection, and structured output for local development, deployment, and operations."
---

```bash
tako [--version] [-v|--verbose] [--ci] [--json] [--dry-run] [-f|--file <FILE>] [--ssh-passphrase <PASSPHRASE>] [--network <NETWORK>] <command>
```

Progress, prompts, and diagnostics normally go to stderr. Command results and machine-readable data go to stdout. Interactive `tako dev` owns stdout for its live interface and logs; `tako run` preserves child stdout.

Use `tako <command> --help` or the connected MCP tool's schema for the exact arguments supported by your installed CLI. This reference explains command groups and behavior; task pages cover complete workflows.

## Global Options

| Option                          | Meaning                                                                                                  |
| ------------------------------- | -------------------------------------------------------------------------------------------------------- |
| `--version`                     | Print the CLI version and exit.                                                                          |
| `-v`, `--verbose`               | Append-only transcript with timestamps, log levels, and debug diagnostics.                               |
| `--ci`                          | Deterministic non-interactive output: no colors, spinners, raw mode, or prompts.                         |
| `--json`                        | Emit structured JSON on stdout. Progress, diagnostics, and errors stay on stderr.                        |
| `--dry-run`                     | Preview supported changes. A command that cannot preview its changes exits with an error before running. |
| `-f`, `--file <FILE>`           | Select a [Tako project file](/tako-toml/) (default `./tako.toml`). The `.toml` suffix is optional.       |
| `--ssh-passphrase <PASSPHRASE>` | Use a passphrase for encrypted local SSH keys.                                                           |
| `--network <NETWORK>`           | Network to act on, by local alias or stable ID. See [Choosing a network](#choosing-a-network).           |

Project commands that honor `-f`: `agents`, `mcp`, `init`, `dev`, `run`, `logs`, `deploy`, `release`, `delete`, `secret`, `credential`, `storage`, `db`, `kv`, `generate`, and project-context `scale`, `status`, and `doctor`.

Preview changes with `--dry-run` on `agents`, `deploy`, `scale`, `delete`, `connect`, `disconnect`, `ssh`, `secret sync`, `secret clear`, `db create/backup/restore/import/export/delete`, `kv create/backup/restore/import/export/delete`, and `workflow retry/cancel`. Network membership commands also support previews, including server add, revoke, remove, drain, and resume. Read-only commands still report their results.

The selected project file sets each environment's network in `[envs.<env>].network`. Its parent directory is the project root and contains local `.tako/` state. Project files in the same directory have independent network settings but share secret drafts. Unpublished drafts cannot move to another project or network. See [alternate configurations](/secrets/#use-an-alternate-configuration).

Set `TAKO_HOME` to a private directory to keep CLI configuration, data, and caches together. Use the same value across commands to reuse your network profiles and dev server. Run `tako doctor --json` to check `paths.config` and `paths.data`. Local project state stays in `.tako/` beside your project file. The server installer requires `/opt/tako` for its own home.

For finite commands, `--json` prints one final object. Commands without a specialized schema use `{"ok":true,"command":"<command>"}`. Failures print `{"ok":false,"error":{"message":"..."}}` on stdout and the human-readable error on stderr. Specialized objects: `status` includes `servers` and, in a project, `project`; `doctor` includes paths, CA, dev server, apps, proxy checks, and network reachability; `network server list`, `secret list`, `credential list`, `dev list`, and `release list` include their collections; `secret clear` includes `environment`, the `cleared` secret names, and `dry_run`. Streaming exceptions keep stdout as JSONL until interrupted: `tako logs --tail --json` emits one log record per line, and `tako dev --json` emits a ready object, then log and event records, with no logo or TUI. `tako run` is also an exception: child stdout stays untouched and no JSON result object is appended.

Installed CLIs send an anonymous event per command so we can count unique users and see which commands run. Set `TAKO_TELEMETRY=0` to opt out. See [Usage stats](#usage-stats).

### Choosing a network

Every command accepts the global `--network <alias-or-id>`, before or after the subcommand. It takes this machine's [alias](/networks/#name-networks-on-this-machine) for a network or its stable ID; the shared network name is not looked up. There is no default network.

Project commands pick an environment's network from `--network`, then `[envs.<env>].network` in the selected project file, then this machine's only network. Otherwise an interactive terminal asks, and without a terminal the command fails and lists this machine's aliases. Inside a project, pass `--env` and let the project file select the network. `deploy` records the network's stable ID in that file; with a `--network` that differs from the configured ID, it asks to move the environment and fails without a terminal. `secret set`, `rm`, and `sync` record a network only when the environment has none yet. Other uses of `--network` apply for that run only. `development` never has a network. See [Choose an environment's network](/networks/#choose-an-environments-network).

Network commands take the network as an argument or with `--network`, else use the only network, else ask in a terminal, else fail.

## Tako Platform sign-in

```bash
tako auth login
tako auth status --json
tako auth logout
```

Console sign-in is optional. **Tako Open Source** runs on your infrastructure without an account. In an interactive terminal, `login` offers to [preview a network](/networks/#import-existing-infrastructure-into-console) for **Tako Platform**. Use `--network <alias-or-id>` to select one. Use `--cached` to skip contacting native servers or `--no-import` to skip discovery entirely. Non-interactive login only signs in. Use `--no-browser` to open the printed link yourself. Check the account and code before approving.

`status` lists workspaces and roles for the current session. The token is stored in a private file under the CLI configuration directory, scoped to the Console origin. Set `TAKO_CONSOLE_URL` to an HTTPS origin for a separate Console installation. The default is `https://app.tako.sh`. Local tests can use loopback HTTP. When offline, `logout` removes local credentials. Revoke the session in **My account** once reconnected.

For [delegated CLI access](/networks/#delegate-cli-access-with-tako-platform), an owner configures the network policy, then grants permissions in Console.

```bash
# Owner on a full client
tako auth enable studio-OAaEq --network fleet --deploy website/staging

# Teammate on a separate device
tako auth login --workspace studio-OAaEq
```

Repeat `--deploy APP/ENV`, `--read-secrets APP/ENV` or `--write-secrets APP/ENV` for each permission. Write includes read. Each enable command replaces the network policy. Use `tako auth disable --network fleet` from a full client to withdraw trust locally on reachable servers. The normal login and inventory flows never enable delegation.

## Project Setup

```bash
tako init
```

Creates the [Tako project file](/tako-toml/) (`tako.toml` by default), updates `.gitignore` so `.tako/` stays ignored, detects runtime and preset, and asks for the project name and production route. Install project dependencies, including the SDK, separately. If the production route is a wildcard route, init can collect and encrypt the Cloudflare credential required for Let's Encrypt DNS-01. Interactive init then offers coding agent setup with a default of yes; non-interactive init leaves agent settings alone.

For generated images, `tako init` checks the runtime version in the directory that will contain `tako.toml`. This also applies when you pass `-f apps/web/tako.toml`. It checks mise first, then the runtime on `PATH` if mise cannot locate it. It records a value such as `runtime = "bun@1.4.5"`. If the tool is missing or returns an unsupported version, init uses Tako’s stable version. Reinitializing the same runtime preserves an existing version pin.

```bash
tako generate
tako gen
tako g
```

Refreshes generated files:

- JS/TS: `tako.d.ts` with environment names, secret names, storage, database, and KV store bindings, channel metadata, typed Store params and data, workflow metadata, and env var names.
- Go: `tako_secrets.go` with typed secret accessors.

For JS/TS, generation writes to the app's package (the nearest directory with a `package.json` between `app_root` and `tako.toml`), defaulting to the project root, and keeps an existing `tako.d.ts` in that directory's `app/`, `src/`, or root. Empty existing `channels/` or `workflows/` directories get demo definitions. Declaration files are never scaffolded as handlers.

Generation exports the app's language-neutral `tako-schema.json` beside `tako.toml`, or in a JavaScript app's package; a JavaScript app with no network primitives or `schemas` gets no network files. Root-level `schemas` lists local files or HTTP(S) URLs to import. JavaScript gets generated `tako.imports.ts` and convenience `tako.exports.d.ts` beside its existing `tako.d.ts`; Go gets `tako_imports.go`, and Rust gets `tako_imports.rs`. Native outputs use `build.cwd` or project root. Native exporters use `tako-schema/main.go` or `examples/tako_schema.rs`; see [Network Primitives](/network-primitives/) for DTO setup and runtime limits. No package exports are edited.

Remote schemas are pinned, with their content, in `tako-schema.lock`. Commit it for reproducible offline generation. `tako gen --update-schemas` fetches remote sources again; ordinary generation reuses the lock and rereads local paths. Handwritten `tako.imports.ts` files must migrate to `schemas` before generation can replace them.

## `tako agents`

```bash
tako agents
tako agents --agent codex,claude-code --yes
tako agents --agent cursor --dry-run --json
```

Installs bundled workflow and SDK skills and configures the local MCP server for
Codex, Claude Code, Cursor, and VS Code Copilot. Detects clients by default;
`--agent` selects them explicitly (repeatable or comma-separated). `--yes` skips
the setup confirmation. `--dry-run` previews files without writing. All settings
are project-local; existing unrelated configuration is preserved. Re-run to
refresh after upgrading Tako. See [Coding agents](/agents/).

## `tako mcp`

```bash
tako mcp
tako mcp -f /path/to/project/tako.toml
```

Serves Tako tools, bundled docs, and SDK skills over MCP stdio. Designed to be
started by a coding agent; stdout is reserved for MCP protocol messages,
including with `--json`. Tools use existing CLI credentials and permissions.
See [Coding agents](/agents/) for manual client configuration and tool behavior.

## `tako dev`

```bash
tako dev
tako dev vite dev
tako dev -- cargo run
tako dev --variant preview
tako dev --var preview
tako dev --tunnel
tako dev --tunnel --restart --background --json
tako dev --restart
tako dev --background --json
tako dev --env test-e2e --background --json
```

Starts or attaches to a local dev session behind trusted HTTPS and real hostnames. `--variant foo` uses a variant hostname such as `myapp-foo.test`; `--restart` restarts the process with the current config instead of attaching. It starts the dev daemon, prepares DNS/proxy/CA setup, generates files, exports app secrets and loads SDK bindings, waits for fd-4 readiness, and registers routes.

`--tunnel` requests a public HTTPS preview and skips system DNS, proxy and CA
installation. A fresh machine only needs the daemon's unprivileged loopback
listener. The ready record's `url` is the public URL, including when attaching
to a running app. Plain `tako dev` keeps local routing in non-interactive shells.

`--env` defaults to `development`. A custom environment must be configured in
`[envs.<env>]`, `[vars.<env>]`, or Compose service `x-tako.envs.<env>`.
It selects variables, secrets, routes, storage,
and local database and KV store bindings, with independent registration and local data.
See [Local environments](/development/#local-environments).

Pass a command after `tako dev` to override the configured dev command for that run:

```bash
tako dev vite dev
tako dev npm run dev
tako dev -- vite dev
```

Use `--` when the child command conflicts with a Tako subcommand such as `stop` or `list`, or when the child command starts with a flag. An explicit command also runs an unknown runtime without a Tako preset (`tako dev -- node server.js`), or selects a different Rust Cargo binary (`tako dev -- cargo run --bin my-app`), while Tako still supplies the runtime environment and readiness pipes.

Interactive controls:

| Key      | Action                                                             |
| -------- | ------------------------------------------------------------------ |
| `l`      | Toggle LAN mode for managed local routes.                          |
| `t`      | Toggle a temporary public tunnel URL.                              |
| `r`      | Restart the app.                                                   |
| `b`      | Leave the app running in the background and exit the attached CLI. |
| `Ctrl+c` | Stop the app and exit.                                             |

The interactive status panel always shows local routes plus LAN and tunnel state. LAN and tunnel rows include their own enable/disable hints on the same rows; tunnel also shows starting and reconnecting states while it connects. Tunnel hostnames use `{app}-{id}.tako.website`; the id is derived from the app name and Tako Identity, so the same app gets the same URL when the same identity is available. If the tunnel connection drops, Tako keeps the URL reserved and reconnects automatically. One Tako Identity can have up to five active tunnel URLs connected at the same time; starting a sixth closes the oldest active tunnel for that identity. When a tunnel turns off, `tako dev` prints a log line with the close reason.

Inactive tunnel URLs show a Tako error page in browsers and machine-readable errors for API clients.

Subcommands:

```bash
tako dev stop [name]
tako dev stop --all
tako dev list
tako dev ls
tako dev stop --env test-e2e
tako dev list --env test-e2e --json
```

`stop` without a name stops the selected project and environment (`development` by default).
`--all` stops all registered dev apps; adding `--env` filters them. `list` shows
all environments unless filtered with `--env`, including each environment, config,
and active tunnel URL. JSON app records include `env` and `config`.

`--background` exits after registration and readiness while the dev daemon keeps
the app running. Combine it with `--json` for one ready object, then inspect
with `tako dev list` and stop with `tako dev stop`. Global `--json` skips the interactive UI. `tako dev --json` prints a ready object with `app`, `url`, and `hosts`, then JSONL `log` and `event` records. `tako dev list --json` prints one object with an `apps` array.

## `tako doctor`

```bash
tako doctor
```

Prints local diagnostics for the dev daemon, local DNS, TLS files, and platform-specific proxy setup. For each local network, it completes a WireGuard handshake with every server and reports whether the UDP endpoint is reachable, gets no reply, or is refused. A server is not checked while `tako connect` or a `tako ssh` session for that network is active or starting, because a probe would move the server's peer endpoint away from that transport. Global `--json` emits one object with `paths`, `ca`, `dev_server`, `apps`, platform `proxy` checks, and `networks` instead of the human report. An unreadable local network index appears as one `networks` entry with `status: "error"` and a `message`. Each server in `networks` has `status` (`reachable`, `no_reply`, `refused`, `skipped`, or `error`), `wireguard_endpoint`, `rtt_ms`, and `message`.

Inside a project, doctor adds a `Project` section of checks: a route that needs `ssl.cloudflare` (a wildcard Let's Encrypt route, or the Cloudflare provider) without it set; secrets and credentials that expired or expire within 30 days; a database or KV store bound in `tako.toml` with no record in the network state; and a target server that hasn't yet received key grants for the environment's current secret records. Each check reads local state or makes one network request. A check that needs an unreachable network, or secrets a deploy client can't read, is skipped with a note. `--json` adds `project`: `{"app", "checks": [{"name", "status": "ok"|"warning"|"skipped", "message"}]}` with check names `wildcard_ssl`, `expiring_values`, `database_records` and `key_grants`, or `null` outside a project.

## `tako run`

```bash
tako run scripts/foo.ts
tako run jobs/foo.go --dry
tako run --eval 'console.log(tako.env)' -- --dry
tako run --env staging scripts/foo.ts
tako run -- cargo run --bin migrate
```

Runs a one-off command locally from the app directory with Tako project context. `--env` defaults to `development`.

Bun runs JavaScript and TypeScript files and accepts inline TypeScript with `--eval`. Go runs `.go` files with `go run`. Use `--` followed by the executable and its arguments for other commands, such as `tako run -- node scripts/example.mjs`.

The child process receives `[vars]` plus `[vars.<env>]`, `ENV`, `TAKO_BUILD=local`, `TAKO_DATA_DIR`, runtime defaults, and `TAKO_APP_ROOT` for JS apps. Tako decrypts local app secrets for the selected environment into individual environment variables and passes SDK metadata through `TAKO_BOOTSTRAP_DATA`. SDK-aware scripts use the same app SDK surfaces; JS/TS scripts can import `tako` and use `tako.secrets`, `tako.storages`, `tako.db`, and `tako.kv`. Development uses the same [local PostgreSQL and JetStream containers](/development/#local-infrastructure) as `tako dev`. The project keeps database credentials and KV namespace IDs under `.tako/data/`. Other environments get no databases or KV stores, with a warning: `tako run` never connects to hosted ones.

Secrets are not process env vars. `tako run` is local-only in v0; it does not run commands on deployed servers.

## Preview a production image

```bash
tako preview [--port <port>] [--env <env>] [--service <name>]
```

Runs the production HTTP container in the foreground on local Docker. The default URL is `http://127.0.0.1:3000`. Use `-p` or `--port` to change the host port. The container keeps its configured listener. `--env` defaults to `production` and selects non-secret variables and build settings. Press Ctrl+C to tear down the preview.

For a Compose group, preview exposes its sole HTTP service automatically. If several qualify, choose one in the terminal or pass `--service <name>`. In non-interactive runs, including `--ci` and `--json`, an ambiguous selection lists the eligible service names.

With `--json`, stdout receives a `starting` event with the URL. Wait for an HTTP response to confirm readiness. Container logs go to stderr. See [Preview locally](/deployment/#preview-locally) for requirements and limitations.

## Deploy And Runtime Operations

```bash
tako build --push <repository:tag> [--platform <linux/amd64|linux/arm64>] [--env <env>]
tako deploy [--image <repository@sha256:digest> | --service-image <service=repository@sha256:digest>] [--env <env>] [-y|--yes] [--description <text>]
tako deploy --registry <registry/repository> [--env <env>]
tako deploy --platform [--artifact <version>] [--env <env>]
tako deploy --env production --dry-run --json
```

`tako build` publishes both Linux platforms by default. Repeat `--platform` to select platforms. On capable Linux hosts the command uses the native builder; other hosts use Docker Buildx. Both paths need access to the destination registry. It can run in CI without a Tako network identity. Save the digest references returned by `--json` for promotion. See [Build images](/deployment/#build-images).

`tako deploy` uses the environment's [network](#choosing-a-network) and records its ID in `[envs.<env>].network` in the selected project file; in an interactive terminal it offers to add a server when that network has none yet. Builds images on the client, transfers them over signed HTTPS, prepares every mapped server, runs the optional release command on the leader, rolls instances, and finalizes the release. Before a release command, Tako requests a backup of each bound [database](/databases/) and [KV store](/kv/) with backup storage configured. `--env` defaults to `production`. `development` is reserved for `tako dev`. Deploy requires the CLI, server, and release manifest to use the same protocol version; a mismatch fails before release commands, workflows, or app processes start. `--yes` skips confirmation.

Use [`--registry`](/deployment/#share-a-build-across-servers) to publish once to a repository you choose. Use [`--platform`](/deployment/#deploy-to-a-platform-assignment) to take both the repository and server assignment from Console. Add `--artifact <version>` to reuse a retained Platform publication with the current project configuration. These modes exclude `--image` and `--service-image`. JSON results include the deployed `version` and an `images` map of published references keyed by service or `app` for a single image.

On a network with one trusted server, a full client's deploy can create missing app SQL databases. A successful JSON deploy reports each new database in `created_databases` with its name and server. With multiple trusted servers, choose a home using `tako db create <name> --server <server>`. A restricted deploy client needs a full client to provision database access first.

`--dry-run --json` previews database creation in `create_databases`. The `channel_broker` and `workflow_broker` flags indicate potential broker use detected from the project. Runtime registrations determine actual use. Planning reads cached network state and leaves resources untouched. Check readiness separately with `tako broker status`.

```bash
tako logs [--env <env>] [--tail] [--days N]
```

Shows app logs from all servers mapped to the environment. History defaults to three days. `--tail` streams. Global `--json` emits a final object with a `logs` array in history mode; with `--tail`, it emits JSONL records.

```bash
tako scale <instances> [--service <service>] [--env <env>] [--server <server>] [--app <app>]
tako scale --reset [--service <service>] [--env <env>] [--server <server>] [--app <app>]
```

Changes desired instance count on targeted servers. From a project, app identity is resolved from the config. Outside a project, pass `--app`, either as a base app with `--env` or as a full `{app}/{env}` deployment id.

For a Compose group with exactly one HTTP app, that app is the default scale target. With multiple HTTP apps, supply `--service`; SDK workers and untagged Docker services are always selected with `--service`. The count is a persistent override that survives deploys, rollbacks, and restarts. `--reset` clears the selected service override and applies its current Compose `deploy.replicas` default (one when omitted). Supply either a count or `--reset`. These flags require a Compose app. Scaling a stopped app or group updates its count for the next start without resuming it. See [Compose scaling](/docker-compose/#scale-individual-services) for limits and shared-volume behavior.

```bash
tako stop [--service <service>] [--env <env>] [--server <server>] [--app <app>]
tako start [--service <service>] [--env <env>] [--server <server>] [--app <app>]
```

Stops or starts an existing deployment. From a project, pass `--env` to use its configured servers, or select `--server` (defaulting to the production environment when `--env` is omitted). Outside a project, pass `--server` and either `--app <app>/<env>` or `--app <app> --env <env>`. Both commands support global `--dry-run` and `--json`.

For Compose, `--service` selects an `x-tako` service, including SDK workers; omitting it selects the whole group, including its ordinary services. Stopped apps retain their routes and configured replica counts. The stopped state survives deploys, rollbacks, and server restarts; requests do not wake them. Starting a group preserves apps that were individually stopped. Start the group before starting one of its apps. Explicitly stopped dependencies stay stopped even when a consumer starts or is redeployed. See [Compose start and stop](/docker-compose/#start-and-stop-apps).

For standalone images, stop also stops workflow workers. Unlike `scale 0`, it prevents automatic cold starts. Start resumes the configured instance count and workflows; for an app configured with zero minimum instances, it warms one instance without changing that minimum.

```bash
tako delete [--env <env>] [--server <server>] [-y|--yes]
tako rm ...
tako remove ...
tako undeploy ...
tako destroy ...
```

Deletes one deployment target, drains and stops the app, removes runtime state and its database and KV store bindings, and removes the server-side app data tree for that app/environment on the selected server. Hosted databases and KV stores are not deleted; use `tako db delete` or `tako kv delete`.

**Deleting the last server copy using the environment’s broker history permanently removes workflow runs and channel replay.** An idle copy that has never opened durable history does not retain it. Inspecting runs from a different server does not create a copy. Revoking a failed server preserves that history for its replacement. Recreating a deleted project and environment starts fresh. If the broker is unavailable, retry deletion when it recovers. To keep the history for a later restart, use `tako stop`.

For Compose, `tako delete` removes the entire group on the selected server and preserves named volumes. To remove one service, edit the Compose file and redeploy.

## Releases

```bash
tako release list [--env <env>] [--platform]
tako release ls [--env <env>] [--platform]
tako release rollback <release-id> [--env <env>] [--platform] [-y|--yes]
```

With `--platform`, these commands target the servers currently assigned in Console. Without it, they use the project's normal server selection. The JSON list includes `artifact_versions` for reuse with `tako deploy --platform --artifact`. A Platform deployment reports the reusable publication ID in `artifact_version` and the resulting release ID in `version`.

Release descriptions default to the commit subject for clean checkouts, `Uncommitted changes based on: <commit subject>` for dirty checkouts, or `Local source snapshot` without Git history. Set `tako deploy --description "Fix reconnect handling"` to override the description. The dirty status remains visible with a custom description. `release list --json` includes `description`, `commit_message`, `git_dirty`, and `sdk` for each release. `sdk` is `{ "language", "name", "version" }` for the Tako SDK detected at deploy time, or `null` when the release has none.

Run `tako release list --env production --json` to compare a rollout across servers. Each entry in `servers` lists its `current` version, retained `versions`, and `source`. A reachable server reports `live`. If the connection fails, another server in the same network can supply the target's `last_reported` history and report `revision`. Treat that history as a hint. Only a live server can mark a build current in the combined `releases` list. A target with no usable response is `unavailable`.

Compare `servers.<name>.reported` across targets to check the last committed build version, `manifest_sha256`, `git_commit`, `artifact` and `secrets_digest`. The Git ID describes the deployment checkout. The artifact identifies a local image configuration, a registry reference pinned by digest or a map of Compose service images. The secrets digest identifies the applied secret record versions. The report can lag a live deployment, including a redeploy of the same build after rotating secrets. `servers.<name>.retained` contains that server's last reported history. The combined list keeps the newest ten versions plus older active versions.

Rollback checks each target's local archive, keeps its currently applied secrets, and reports partial failures individually. A peer's release history cannot substitute for a missing image.

## Networks

```bash
tako network create <name> [--alias <alias>]
tako network client add <name> [--network <alias-or-id>] [--deploy <app/env>]... [--expires-in <seconds>] [--identity] [--yes]
tako network client list [--network <alias-or-id>] [--all]
tako network client revoke <name> [--network <alias-or-id>] [--include-invited] [--yes]
tako network join [--alias <alias>] [--invitation-stdin]
tako network sync [network]
tako network export [network] --output <file>
tako network list [--json]
tako network rename <alias-or-id> <new-alias>
tako network status [network] --json
tako network server revoke <server> [--network <alias-or-id>]
tako network server drain <server> [--network <alias-or-id>] [--timeout <seconds>]
tako network server resume <server> [--network <alias-or-id>]
tako connect [network]
tako disconnect [network]
tako ssh <server> [--network <alias-or-id>] [-- <command>...]
```

A positional `[network]` takes an alias or stable ID, like `--network`; passing both with different networks is an error. Without either, these commands use this machine's only network, ask in an interactive terminal when it has several, and fail otherwise. Project commands choose the network of the selected environment instead; see [Choosing a network](#choosing-a-network).

Each machine names its networks by local aliases, unique on that machine; the shared network name is immutable and may repeat across networks. `create` uses the name as the alias; when that alias is taken here, an interactive terminal asks for another, suggesting `<name>-2`, and without a terminal `create` fails and asks for `--alias`. `join` asks for the alias in a terminal, suggesting the network name or `<name>-2` when taken; `--alias` skips the question, and without a terminal `join` uses the name when free and otherwise fails and asks for `--alias`. Rejoining a network this machine already has keeps its alias. `rename` changes only this machine's alias. `list` prints `alias`, or `alias (name)` when they differ; `list --json` returns `{"networks": [{"alias", "name", "id", "device"}]}`. Aliases start with a lowercase letter, use lowercase letters, digits, and `-`, are at most 63 characters, and can't look like a network ID.

Invitations are single-use, expire after 3600 seconds by default (`client add --expires-in` accepts 60–86400), and are redeemed through their issuing server. `join` prompts for the invitation or a client identity, or reads either from stdin. `network sync` pulls published ciphertext without publishing worktree drafts.

Each device generates and retains its own keys. Without `--deploy`, a client gets full access, including the `tako` SSH shell and `connect`; repeat `--deploy` to restrict it to deploying exact app/environment scopes. Deploy clients cannot `connect` or `ssh`. `client add --identity` prints a client identity instead of an invitation: the new client's keys and network profile in one string, on stdout, for machines that keep no state, such as CI. Set it as `TAKO_CLIENT_IDENTITY` and every command acts as that client, keeping its keys in a private temporary directory rather than the Tako home. The identity holds exactly one network, so commands use it without `--network`; a network configured for the environment in `tako.toml` must be that one; `join` with an identity stores it like a joined device. Anyone holding an identity is that client until `client revoke`, so prefer `--deploy` for identities; a full-access identity prints a warning. `client revoke` revokes only that client and lists the clients it invited, which keep their access; `--include-invited` also revokes them and every client they invited, after a confirmation that names them all (`--yes` skips it). It refuses when that set includes the client running the command or would leave the network without a full client, before revoking any of them. Export contains public network configuration, not private keys or app secrets.

`drain` and `resume` require full access and a unique member name or device ID. Drain defaults to 120 seconds and accepts `0..3600`; zero requests immediate force. Inspect the structured completion report, not only the drained intent. See [Native server maintenance](/operations/#native-server-maintenance).

`ssh` uses embedded WireGuard and userspace TCP without sudo or system network changes; OpenSSH is required. When the WireGuard handshake gets no reply, it fails after 10 seconds and names the UDP port and host. `connect` enables local applications, private DNS, short server names, and approved SSH aliases such as `ssh edge-a` for scp, rsync, loopback port forwarding, and VS Code Remote-SSH. It explains the required local administrator access before prompting. `connect` also reports servers without a WireGuard handshake and disconnects any other connected network. `disconnect` removes those managed settings; without a network it disconnects whichever is connected. No external WireGuard executable is required. Normal native management uses pinned HTTPS without a tunnel or SSH agent. See [Native networks](/networks/) for platform requirements, enrollment, endpoints, and private service names.

## Host recovery

Run on a surviving Linux server through its provider console or root SSH:

```bash
sudo /usr/local/libexec/tako/tako-agent client invite [--expires-in <seconds>] [--json]
```

Requires root and a running native network agent with intact state and keys. Prints a single-use invitation for an independent full client, with a default validity of 3600 seconds (60–86400 accepted). Join from the replacement machine with `tako network join`. See [Recover access](/networks/#recover-access).

## Servers

```bash
tako network server add [--network <alias-or-id>] [--name <name>] [--token-stdin | --resume]
tako network server list
tako network server ls
tako status
tako network server reload <name> [--network <alias-or-id>] [--force]
tako network server upgrade [name] [--network <alias-or-id>] [--allow-breaking]
tako network server revoke [name] [--network <alias-or-id>] [-y|--yes]
tako network server remove [name] [--network <alias-or-id>] [--uninstall] [-y|--yes]
tako network server rm [name] [--network <alias-or-id>] [--uninstall] [-y|--yes]
```

Run the [server installer](/servers/#server-setup) on the Linux machine first. `network server add` prompts for the one-time pairing token and verifies the host pin before presenting it. Automation supplies the token with `--token-stdin`. Select a network by alias or ID, omit it for the only local network, or select one interactively. SSH maintenance commands accept `--ssh-host`, `--ssh-port`, and `--ssh-key`.

`status` prints a deployment snapshot grouped by server, with compact server summary, resources, routes, and app rows. The summary shows how long the host and the Tako server have been up. `Resources` shows the CPU count and load average, memory use (and swap, when the host has any), and free space on the filesystem holding the server's data directory. Memory and disk use turn yellow at 80% and red at 90%; the 1-minute load turns yellow once it reaches the CPU count. `--json` reports the raw figures under `resources` on each server (`host` stays the server's address), `null` when the server reports none: `{"uptime_secs", "cpu": {"cores", "load_average": [<1m>, <5m>, <15m>]}, "memory": {"total_bytes", "available_bytes", "swap_total_bytes", "swap_free_bytes"}, "disk": {"path", "total_bytes", "used_bytes", "available_bytes"}}`. Disk sizes follow `df`: `used_bytes` excludes the blocks reserved for root. A part the server can't read is left out. With several networks, an interactive terminal (without `--json`) asks for all networks or one; `--network` narrows it to one, and without a terminal it shows every network. An app whose instances the server had to replace shows a `Restarts` row with the restart count, the last exit (crashed, unhealthy, or failed to start, with its exit code or signal), and when the next restart is due while restarts are backing off. `--json` reports the same under `recovery` in each app status.

Inside a project (the current directory's `tako.toml`, or `-f`), `status` also shows its resources without reading or showing any value. Under each server, `Databases` lists the Tako-hosted databases and KV stores homed there and which of the project's app environments bind them. After the servers, an `App` block lists each environment: its configured network and target servers, the number of app secrets (`tako secret list` shows their names), which provider credentials are set, its storage bindings and whether S3 credentials exist, and each database and KV store binding with its server. A deploy client sees the databases, KV stores, and servers and a note that secrets need a full client. `--json` adds `databases` (`name`, `bound_by`) to each server and a top-level `project` object, `null` outside a project: `{"app", "environments": [{"name", "network", "access": "local"|"full"|"deploy"|"unknown", "servers", "secrets": <count>|null, "credentials": [<name>]|null, "storages": [{"binding", "resource", "credentials": true|false|null}], "databases": [{"binding", "database", "server"}], "kv": [{"binding", "database", "server"}], "note"}]}`. `null` means this device can't see that value.

Maintenance commands accept the exact selector shown by `network server list --json`, `<alias>/<server>`, which names its own network by this machine's alias. Two servers with the same name in one network get `<alias>/<server>/<device-id>`. A bare server name resolves in `--network`, or in the only network; with several networks, pass `--network`. `upgrade` without a name upgrades every server in that network. Without a name, `revoke` and `remove` prompt with that network's servers, or with every `<alias>/<server>` when the machine has several networks and no `--network`; see [Server maintenance](/servers/#server-maintenance). `network server reload` performs a zero-downtime service reload by default. Its `--force` flag restarts the agent. `network server upgrade` restores and restarts the previous binary if the upgrade fails. `network server revoke` revokes the server's network membership without deleting app data; clients it approved keep theirs. `network server remove` (alias `rm`) takes the server out of the network for good over maintenance SSH: it lists the apps on the server, publishes the revocation, then deletes every app, its releases, volumes, databases, and backups on the server, and the server's network identity and state. Tako stays installed, so running its installer can issue a fresh token for enrollment; `--uninstall` also removes the service, binaries, and service files. Revocation failure stops before deletion; cleanup failure after revocation reports removal as incomplete and names the helper to finish it over SSH. Offline peers enforce the revocation when they reconnect. You cannot remove or revoke the last server. Non-interactive runs require `--yes`. `--dry-run` performs neither revocation nor deletion. `--json` reports `{"network", "server", "apps", "uninstalled"}`; `apps` is `null` when the server could not list them.

Before `remove` or `revoke`, the CLI checks that a majority of control voters will remain reachable and agree on membership. A learner has no vote. To remove the original server in a two-server network, add a third server first. Wait for three voters and, if you use a broker, for replication to finish. The CLI protects the original copy during migration. Remove one server at a time and check `tako broker status` before the next removal. `--yes` skips confirmation only.

## Secrets

```bash
tako secret set <NAME> [--env <env>] [--expires-on <when>] [--service <service> | --no-bind]
tako secret bind <NAME> [--env <env>] [--project <project>] [--service <service>]
tako secret unbind <NAME> [--env <env>] [--project <project>] [--service <service>]
tako secret import <file> [--yes]
tako secret add <NAME> ...
tako secret rm <NAME> [--env <env>] [--yes]
tako secret list
tako secret sync [--env <env>] [--network <alias-or-id>] [--retry-expired | --discard-local <NAME>]
tako secret clear --env <env> [--yes]
tako secret key export [--env <env>]
tako secret key import [--env <env>] [--passphrase]
```

[Workspace secrets](/secrets/) are scoped to the network and environment. `set` uppercases the name and binds new values to the current project by default. `--service` restricts initial access to one Compose service. `--no-bind` creates an unbound value. Rotation preserves access. Use `unbind` to revoke one project or service and `rm` to delete the value and all bindings. `import` stages a Console export with its complete binding set. `list --json` includes a binding map by environment and project.

Secrets are strings in the app’s runtime environment. Generated SDK accessors read the same values. Values are encrypted in ignored worktree-local `.tako/state.local.json`; keys are stored outside the project. Interactive prompts accept pasted multiline values and ask before trimming surrounding whitespace; non-interactive commands read the full stdin stream. Set/remove commands only edit local drafts. An environment without a network keeps them as drafts until its first deploy or `secret sync` picks a network, records it, and publishes them; `--network` on set or remove binds the draft to that network instead, recording it when the environment has none. Deploy and `secret sync` pull published state, preserve local edits, and publish per-key changes for the selected environment. `secret sync` without `--env` syncs every environment that has a recorded network. Sync does not restart running apps; deploy to apply values. `secret list` reads local state only. For each environment it shows `[set] by <device>` with the device that published the current value, `[draft]` for a change in this worktree that is not published yet, or `[set]` when the environment has no network; `--json` adds the same per environment as `last_changed`. Network-bound secrets, provider credentials, and storage credentials are replicated as ciphertext between servers. Authorized clients cache them through HTTPS.

`secret clear` immediately deletes all workspace secrets and their bindings for an environment, including those used by other projects. Preview with `--dry-run`. Credentials and databases are unaffected.

To resolve a conflict, review the local value first. Run `tako secret sync --env production --discard-local API_KEY` to restore that one name and its bindings from the network. Other drafts stay local.

Secret state retains the current value per key and versioned deletions. Pending publication requests expire after seven days; `--retry-expired` explicitly replaces expired requests with the current local drafts as new changes. Review the drafts first, since they can overwrite remote changes to those keys.

`secret key import` can recover the original environment key before local drafts are merged with the cached network state. It accepts an exported key through a masked prompt or stdin; use `--passphrase --env <env>` to derive the original key from its passphrase instead. It rejects keys that cannot decrypt existing values. An invitation grants access to published values. Recover unpublished drafts with their original environment key.

Expiry accepts `YYYY-MM-DD` or `in N days`. Leave it blank for no expiry. Deploy fails on expired selected-environment secrets and warns when they expire within 30 days.

## Provider Credentials

```bash
tako credential set [name] [--env <env>] [--expires-on <when>]
tako creds set ...
tako credential rm <name> [--env <env>]
tako credential list
```

Running `tako credential` without a subcommand lists credentials. Set and remove prompt for an environment when `--env` is omitted; non-interactive use requires `--env`.

Provider credentials are Tako-owned runtime credentials, not app secrets. The supported name is `ssl.cloudflare`, which powers Let's Encrypt DNS-01 and Cloudflare Origin CA. Credentials are encrypted in the local state and the network state, never exposed to app code, and published by `tako secret sync` or deploy. Running processes receive the new bindings on deploy.

## Storage

```bash
tako storage add <binding> [--env <env>] [--resource <resource>] [--provider s3|local] [--bucket <bucket>] [--endpoint <https-url>] [--region <region>] [--access-key-id <value>] [--secret-access-key <value>] [--expires-on <when>] [--force-path-style] [--public-base-url <https-url>]
tako storage credentials <resource> [--env <env>] [--access-key-id <value>] [--secret-access-key <value>] [--expires-on <when>]
```

Storage commands default to `--env production` and `--provider s3`.

`storage add` writes the app binding to `tako.toml`. For S3 resources it also writes resource metadata and encrypted credentials. `storage credentials` rotates credentials for an existing top-level S3 resource without adding an app binding, which is useful for backup-only resources.

## Databases

```bash
tako db create <name> [--server <server>]
tako db list
tako db ls
tako db status [<name>]
tako db query <name> <sql>
tako db migration new <name> [--binding <binding>]
tako db migration list [<database>] [--local]
tako db migration apply [<database>] [--local]
tako db backup <name>
tako db backups <name>
tako db restore <name> [--server <server>] [-y|--yes]
tako db import <name> <file> [-y|--yes]
tako db export <name> <file>
tako db reset <name> [--local] [--force] [-y|--yes]
tako db delete <name> [--server <server>] [-y|--yes]
tako db rm ...
```

A database belongs to a network. Tako checks `--network` first, then the environment's network in the selected project file, then this machine's only network. If none applies, Tako prompts you in an interactive terminal. Pass `--network <alias-or-id>` when the environments configure several networks. A database's name identifies it within the network; `create` refuses a name the network already has. `list` and `migration` need permission to deploy some app; the others require network and server administrator permission.

`create` makes the database on `--server` (optional on a one-server network) and records its home. Bind it to app code with `[envs.<env>].db`. `list --json` shows its home. `status` asks the home for size, users and backup state for every database the project uses if no name is given. Backups require an environment `backup.storage` or `[db.<name>].backup`.

`migration new` creates `migrations/[<binding>/]<YYYYMMDDHHMMSS>_<slug>.sql` from the current UTC time (or the next number no migration in the folder uses) and the name, lowercased with other characters replaced by `_`; `--binding` is required when the project binds several names. `migration list` reports the [migrations](/databases/#migrations) each bound database has yet to apply, and `migration apply` applies them, as deploys do; both take an optional database name, and `--local` acts on the development databases. `reset` empties a database and reapplies the project's migrations. It requires `--force` if any project binds the database in production, including through a remote grant. Use `--local` to reset the development database.

`query` runs one PostgreSQL statement per session. Results stop at 1,000 rows and have an 8 MiB response budget.

`export` writes an unencrypted [PostgreSQL custom dump](/databases/#import-and-export) and refuses to overwrite an existing file. `import` stages a trusted dump before replacing the current database.

`delete` removes the database directory, its backups, its network records, its `tako.toml` entries, and copies an unfinished move left on other servers of the network. It refuses while apps on the database's server bind it, and revokes grants to app environments on other servers after naming them in a warning. `delete --server <server>` removes only the copy `restore --server` left on an old server, keeping the database, its record, and its backups. `restore`, `import`, `reset`, and `delete` ask for confirmation; non-interactive runs need `--yes`.

Global `--json` prints `{"ok":true,"command":"db",...}`: `databases` for `list` and `status`, `snapshots` for `backups` (empty or one confirmed revision), `migrations` for `migration list` and `apply`, `path` for `migration new`, and the created `database` for `create`. `query --json` prints the query result. See [Databases](/databases/).

## Broker

Each workspace has one [network](/networks/). One broker serves [KV namespaces](/kv/), [workflow runs](/workflows/#storage-and-multiple-servers) and [channel replay and Store invalidations](/channels/#deploy-replay-storage). Creating KV, deploying workflows or using durable replay starts the broker on demand. A full-access client can provision it in advance.

```bash
tako broker create
tako broker status --json
```

Running `create` again returns the existing broker. Create separate KV namespaces for independent data. `status` reports the private hostname (`broker.tako`), placement phase, generation, host IDs, control voters and learners, and whether the responding server is connected. Both commands accept the global `--network` option and require full access. On a cluster, `probe_replicas` counts current replicas of a dedicated health stream. A value below two signals a possible outage. Each stream has its own write quorum.

| Servers   | Broker placement                                    | Failure tolerance               |
| --------- | --------------------------------------------------- | ------------------------------- |
| 1         | One file-backed replica                             | Requires that host and its disk |
| 2         | One replica, second server learns the control state | Requires the original host      |
| 3 or more | Three replicas after the transition finishes        | One replica can go offline      |

Tako admits new servers automatically. When two learners catch up, the control group promotes them together. The original broker keeps serving until both new JetStream peers answer requests. Writes then pause while Tako snapshots the original broker, restores the streams and checks that both replicas have caught up. Keep the original server online and allow disk space for the snapshot and restored copy. Check for `phase: serving` and three entries in `hosts` before taking a host offline. Extra servers can run workloads without hosting replicas. Permanent replacement of a failed voter is currently a manual recovery operation.

There is no public broker endpoint. The server installer pins the NATS tools, and the servers communicate over WireGuard. Keep clocks synchronized across the network. Replication cannot recover a deleted namespace or a lost quorum. Configure [KV backups](/kv/#backups) separately. Workflow and replay history currently have no off-network backup.

## KV Stores

```bash
tako kv create <name>
tako kv list
tako kv ls
tako kv status [<name>]
tako kv get <name> <key>
tako kv put <name> <key> <json|-> [--ttl <duration>]
tako kv delete-key <name> <key>
tako kv backup <name>
tako kv backups <name>
tako kv restore <name> [--server <server>] [-y|--yes]
tako kv import <name> <file> [-y|--yes]
tako kv export <name> <file>
tako kv delete <name> [--server <server>] [-y|--yes]
tako kv rm ...
```

A KV store belongs to a network, which `tako kv` selects like `tako db`. Databases and KV stores share the network's records, so a name identifies one of either; `create` refuses a name a database or store already has. `list` needs permission to deploy some app; the others require network and server administrator permission.

`create` creates a namespace on the broker and selects a server for administration and backups. Bind it by adding `kv = { <binding> = "<name>" }` under `[envs.<env>]` in `tako.toml`. `list` reads the network's records; `status` asks each store's server for its size, backups, and the app environments using it, for every store the project binds when no name is given.

`get` prints a key's JSON value as stored, and exits with an error when the key is not set or has expired. `put` sets a key to a JSON value; text must be quoted as a JSON string (`'"hello"'`), and `-` reads the value from stdin. `--ttl` takes whole seconds or a number followed by `s`, `m`, `h`, or `d`; without it the key stays until deleted. `delete-key` removes one key, and succeeds when the key is not set.

`backup` updates the encrypted snapshot. `backups` shows the latest confirmed backup. `restore` recovers only that backup and discards later writes. Backups go to `[kv.<name>].backup` or the deploying environment's `backup.storage`. `export` saves live keys and their expiry times to a portable redb file. `import` accepts only a Tako KV export and replaces every key.

`delete` removes the store, every key in it, its backup, its network record, and its `tako.toml` bindings and `[kv.<name>]` table; it refuses while apps on the store's server bind it, revokes grants to app environments on other servers, and asks for confirmation unless `--yes` is passed. After the administrative server is revoked, a remaining server must confirm deletion of the broker namespace before the name is released. Remote backup files may remain in object storage. `delete --server` removes only the copy a `restore --server` move left on another server.

Global `--json` prints `{"ok":true,"command":"kv",...}`: `databases` for `list` and `status`, the created `database` for `create`, `snapshots` for `backups` (empty or one confirmed revision), `result` for `backup` and `restore`, `imported` for `import`, and `exported` for `export`. `get --json` prints `{"ok":true,"command":"kv get","key":...,"value":...}` with the value as JSON; `put` and `delete-key` print `{"ok":true,"command":"kv put"|"kv delete-key","key":...}`. See [KV stores](/kv/).

## Workflows

```bash
tako workflow list [--env <env>] [--server <server>] [--status <status>] [--name <workflow>] [--limit <n>]
tako workflow ls ...
tako workflow show <run-id> [--env <env>] [--server <server>]
tako workflow retry <run-id> [--env <env>] [--server <server>]
tako workflow cancel <run-id> [--env <env>] [--server <server>] [-y|--yes]
```

Workflow commands inspect and repair the durable runs of a deployed environment. They default to `production`, require project context, and target the deployment id `{app}/{env}`. Every server of the environment reads the same broker stream, so the CLI asks the mapped servers in order and uses the first that answers; `--server` asks only that one. They are not available for `development`; use the `tako dev` logs locally.

`list` shows the newest runs first: ID, workflow, status, attempts used of the retry budget, the next due time of a pending run or the finish time of a finished one, and the first line of the last error. `--status` accepts `pending`, `running`, `succeeded`, `cancelled`, or `dead`. `--name` selects one workflow. `--limit` accepts `1..200` and defaults to 50. `show` prints every run field, the payload and result, up to the 100 most recent saved steps oldest first, event waits, and the stored error. Servers cap large values; a capped value shows the start of its JSON text and its stored size.

`retry` accepts a `dead` or `cancelled` run. The run becomes `pending`, due now, with a fresh retry budget; saved steps are kept, so it resumes after its last checkpoint. `cancel` accepts a `pending` or `running` run and asks for confirmation in an interactive terminal unless `--yes` is passed. A running handler is not interrupted: it stops at its next checkpoint (the next step, sleep, or wait) and cannot complete the run; side effects already started are not undone. Retry does not prompt. Both read the run first and are sent once, to the server that answered.

A server that cannot be reached is skipped with a warning and the next one is asked. The command fails when no server answers or the run does not exist.

Global `--json` prints one object. Every object has `ok`, `command: "workflow"`, `app`, `environment`, and `errors`, an array of `{name, error}` for servers that did not answer before one did.

- `list` adds `runs` and `has_more`. Each run has `id`, `name`, `status`, `attempts`, `max_attempts`, `created_at_ms`, `run_at_ms` (null while waiting for a signal), `finished_at_ms`, `last_error` (capped at 1 KiB), and `last_error_truncated`.
- `show` adds `run`, which has the list fields plus `lease_until_ms`, `worker_id`, `payload`, `result` (null until the run succeeds), `steps` (`name`, `completed_at_ms`, `result`), `steps_total`, and `waits` (`step_name`, `event_name`, `expires_at_ms`). Each value is `{value, truncated, bytes, preview?}`; a truncated value has `value: null` and a `preview` of its JSON text.
- `retry` and `cancel` add `id`, `previous_status`, and `status`.

Failures print `{"ok": false, "error": {"message": ...}}`, as for every command.

## Local CLI Maintenance

```bash
tako completions [-y|--yes]
tako upgrade
tako uninstall [-y|--yes]
tako version
```

`completions` installs bash, zsh, and fish completion scripts for shells that are on `PATH`. zsh is installed only when a writable directory is already on `fpath`; otherwise Tako prints how to add one.

When `tako upgrade` installs a new release, it asks the local dev server to shut down across all environments. If the daemon acknowledges shutdown but needs more than a minute to finish, the upgrade succeeds and shutdown continues in the background. Let it finish before running `tako dev` again in each project (with the original `--file` and `--env`, if used). If the CLI is already current, running apps keep serving.

For Compose apps, the daemon logs Docker cleanup errors in `dev-server.log` in the Tako data directory. Containers can remain running after such an error; use `docker ps` to check.

On macOS, official CLI upgrades support Apple Silicon and Intel. Intel builds publish separately after each release. If an Intel download is temporarily unavailable, retry once that build finishes.

`uninstall` removes local Tako binaries, local data, completion scripts, and platform-specific dev services/config after confirmation.

## Usage stats

Official CLI installs send one anonymous event per command so we can count unique users and see which commands run (`deploy`, `dev`, `init`, and so on). The event includes CLI version, OS, architecture, and the command name. It does not include app names, paths, server hosts, environment names, or command arguments. Tako Server does not send usage stats.

Opt out:

```bash
export TAKO_TELEMETRY=0
```

Usage stats are always off during dry runs and in CI (`CI=true` or `--ci`), even with `TAKO_TELEMETRY=1`. Local Cargo builds are off by default; set `TAKO_TELEMETRY=1` to send from local builds outside CI.
