---
title: Deployment
description: "Build and deploy a Tako release: select an environment, package native or container artifacts, run release commands, and verify rolling updates."
---

Tako deploys locally built apps to servers you control. The CLI validates project state, builds and packages the release, uploads artifacts over signed, pinned HTTPS management, and asks `tako-server` to prepare and roll the release into traffic.

## Server Setup

Provision a supported Linux host and enroll private management access using [Servers](/servers/#server-setup). That page covers system requirements, isolation, installation, and recovery access.

## Add A Server

Use [Native networks](/networks/) to create a network and enroll a host.

## Configure An Environment

An environment in `tako.toml` needs routes and can specify its network:

```toml
[envs.production]
route = "app.example.com"
```

Set `[envs.production].network` to the stable ID from `tako network list --json`, or let the first `tako deploy --env production` choose and record it in `tako.toml`. Without a configured ID, deploy uses this machine's only network or asks which one in an interactive terminal. Commit the config so every clone and CI run deploys the environment to the same network. Later deploys use the configured network; pass `--network <alias-or-id>` to move the environment to another one, and confirm in a terminal. A move doesn't copy secrets; see [Move an environment to another network](/secrets/#move-an-environment-to-another-network). Without a terminal, a machine with several networks and no configured ID fails and asks for `--network`. See [Choose an environment's network](/networks/#choose-an-environments-network).

The CLI resolves current trusted server members and uses per-device signed HTTPS. No local WireGuard interface or SSH agent is needed. A deploy client sends no secrets and needs no local keys; servers apply the environment's values from the network state. A route already claimed by another app or environment is rejected. See [sandbox enrollment](/networks/#enroll-another-laptop-or-sandbox).

Set `servers = ["edge-a", "edge-b"]` to deploy this app to those two members of the environment's network. Omit `servers` to deploy to the entire network. When the network has no servers yet, an interactive deploy offers to add one. Other applications can choose other members and communicate over the same private network. See [re-enrollment](/servers/#choose-the-vpn-provider) when replacing an external VPN installation.

## Deploy

```bash
tako deploy --env production
tako deploy --env staging
```

Use `tako --config release.toml deploy --env production` for an alternate config. That file supplies and records environment networks; its parent directory supplies the project root and local secret drafts. Deploy loads cached secrets and resolves server inventory only for the selected environment and network; an expired membership in an unrelated staging network does not block a production deploy. Unpublished drafts cannot silently move to another app or network when you change configs. See [alternate configurations](/secrets/#use-an-alternate-configuration).

When `--env` is omitted, deploy targets `production`. In an interactive terminal, an implicit production deploy asks for confirmation — but only if `tako.toml` declares more than one deployable environment (`development` doesn't count). With a single environment, there's nothing the deploy could have implicitly missed, so it proceeds without asking. Passing `--env production`, `--yes`, or `-y` also skips the prompt by making the target explicit.

The CLI, server, and release artifact must use the same protocol version. Tako checks before parallel deployment starts and again on each server before artifact validation, release hooks, workflow synchronization, or app startup. A mismatch fails the deploy without starting those workloads. `--force` attempts the incompatible deploy but does not skip validation or readiness checks; unlike `--yes`, it does not control confirmation prompts.

Inspect a mismatch before choosing to force it. For automation, select the environment explicitly and use `--yes` only when the deployment is already authorized.

Deploy validates secrets, storage credentials, provider credentials, routes, server target metadata, workflow/channel storage requirements, and local-storage limitations before build work starts.

## Deploy From CI

Deploy from CI with a deploy client's identity: its keys and network profile in one string. Create it on a full client and pipe it straight into a secret:

```bash
tako network client add github-ci --network production --deploy shop/production --identity \
  | gh secret set TAKO_CLIENT_IDENTITY --env production
```

The identity is printed on stdout; other output goes to stderr. Store it as an **environment** secret, not a repository secret: anyone who can push a branch can run a workflow that prints repository secrets. In the repository's GitHub settings, give the `production` environment a deployment branch rule that allows only `main`, so only reviewed code reaches the job that holds the identity:

```yaml
# .github/workflows/deploy.yml
name: Deploy
on:
  push:
    branches: [main]
jobs:
  deploy:
    runs-on: ubuntu-latest
    environment: production
    steps:
      - uses: actions/checkout@v4
      # For a native Bun app, set up the project toolchain and install dependencies here.
      - run: curl -fsSL https://tako.sh/install.sh | sh
      - run: ~/.local/bin/tako deploy --env production --ci
        env:
          TAKO_CLIENT_IDENTITY: ${{ secrets.TAKO_CLIENT_IDENTITY }}
```

With `TAKO_CLIENT_IDENTITY` set, the command acts as that client and keeps its keys in a private temporary directory, never in the Tako home. The identity holds one network, so the deploy needs no `--network`. When `tako.toml` configures a network for the environment, it must be the identity's network. A deploy client only releases code: it reads no secrets or logs, and the servers apply the values full clients published. If the identity leaks, `tako network client revoke github-ci` stops it. Running `tako network client add github-ci --deploy shop/production --identity --yes` replaces it, revoking the old key first. See [Networks](/networks/#enroll-another-laptop-or-sandbox).

## Build And Artifact Rules

Build precedence:

1. `[[build_stages]]`
2. `[build]`
3. Runtime default
4. No-op

The builder runs native build commands in an isolated temporary workspace. It caches finished archives in `.tako/artifacts/`. For Bun, install your dependencies before deploying, using the same command you use locally or in CI. Tako uses the prepared workspace to generate SDK types, run the selected build, and compile the server entry. For Go it builds a Linux executable with CGO disabled by default. A custom build can provide an executable with `start = ["bin/app", "--serve"]`. Build commands receive the selected Linux target in `TAKO_BUILD_TARGET`.

The CLI uploads a native archive containing `app.json`, executables for the configured roles, public assets, and private files selected with `build.include`. Source files and build dependencies stay on the builder unless a source file is explicitly selected as a runtime file. Use `assets = ["dist/client"]` to serve files from `public/` and keep them available at their original path. Set `include = ["migrations/**"]` in `[build]` for private files the executable opens by path. An explicit include can select a Git-ignored file prepared before deployment. Build stages can replace that file, and the archive contains the final output. This also works with `[[build_stages]]`. Ship regular files with their executable permissions. The archive excludes `.git/`, `.tako/`, `.env*`, and `node_modules/`.

Native network servers accept compressed artifacts up to 512 MiB. The upload deadline is five minutes plus six seconds per MiB, rounded up. A 102 MiB upload has 15 minutes and 12 seconds to finish. An upload that stops sending data for 30 seconds times out.

Release IDs retain the source revision or content hash and add a fingerprint for the native build. Tako builds one artifact per compatible target and reuses it across hosts with that target.

## Native Releases

Native releases run packaged executables directly. The production host needs Tako and the documented Linux system libraries. The builder compiles with its installed Bun and records that version in the release. The executable includes the Bun runtime. Updating Bun for a deployed app requires rebuilding and redeploying it.

| Project                         | Native targets                                                                             |
| ------------------------------- | ------------------------------------------------------------------------------------------ |
| Bun fetch app and SDK workflows | Linux x86-64 with SSE4.2, or Linux ARM64. Both require glibc 2.28 or later.                |
| Go with CGO disabled            | Linux x86-64 or ARM64 on supported Tako hosts.                                             |
| Custom executable               | Supply a matching Linux ELF executable and its required runtime libraries for each target. |

Use Docker or Compose for Node.js, including Next.js, and for apps whose native addons, external commands, or framework output need files or runtimes outside the Bun bundle. For generated framework output, set the server entry with `main` and verify HTTP and asset delivery from the resulting archive before using it in production.

Upgrade the CLI, server, and SDK together. Rebuild every native release when upgrading to the executable format. Rollback selects an earlier executable release built with the new format.

Native HTTP instances bind the assigned loopback interface and an OS-assigned port. They signal readiness through fd 4. Secrets, storage bindings, and the internal health token arrive through fd 3.

## Compose Releases

[Docker Compose](/docker-compose/) deployments prepare images and update only changed services. Each stateless `x-tako` app uses readiness checks, traffic switching, and draining while unchanged dependencies keep running. Stateful services and workers default to stop-first updates. Compose supports one server, any number of `x-tako` apps with their own routes, and persistent named volumes; rollback restores containers and configuration, not database contents.

## Container Releases

The [Docker section](/docker/) covers image configuration, [Dockerfiles by language](/dockerfile/), and [container workflow workers](/docker-workflows/).

```toml
container = "Dockerfile"
```

Dockerfile releases upload one locally built image per target architecture. Registry-image releases carry the image reference. Compose releases carry a runtime service definition, locally built service images, and registry references. Use `build.include` for any extra runtime files. Rebuild container and Compose releases when upgrading to this format. HTTP containers run from the image defaults and receive `HOST=0.0.0.0`, `PORT=3000`, app vars, `TAKO_BUILD`, and `TAKO_BOOTSTRAP_DATA`.

Use a Tako SDK inside the container so secrets, storage bindings, internal status, and health-probe authentication follow the same contract as native releases. Container HTTP instances receive a persistent data mount and `TAKO_DATA_DIR`. They do not receive fd 3, fd 4, or the internal workflow socket. Plain images may opt out of the SDK contract with `container_options.sdk = false`; see [Container releases](/docker/).

A configured workflow `run` starts a separate container process from the same image with an entrypoint override, args from `run[1..]`, a mounted internal socket, and `TAKO_BOOTSTRAP_DATA`. In v0, container releases support one configured workflow `run` command across the base workflow config and named groups.

## Release Commands

```toml
release = 'migrations/run.ts "release argument"'

[envs.staging]
release = ""
```

For a Bun app, a JavaScript hook module default-exports a function. The builder accepts `.js`, `.jsx`, `.mjs`, `.cjs`, `.ts`, `.tsx`, `.mts`, and `.cts` hooks, includes the hook in the executable, and passes the configured arguments to the function. Other native hooks use an artifact-relative executable, for example `release = "bin/migrate --apply"`. Shell quoting groups words into literal arguments. Shell expansion and pipelines belong in a custom build or inside the application.

The leader runs the packaged hook once per deployment after all target servers prepare their artifacts. A failed or timed-out hook aborts activation. Native hooks receive secrets, storage bindings, and temporary [database](/databases/) and [KV](/kv/) bindings on fd 3. Tako revokes temporary bindings when the command finishes. Before running the hook, Tako records a restore point for databases with backups, snapshots changed KV stores with backups, and applies the project's [migrations](/databases/#migrations).

The working directory follows the app root. The timeout is ten minutes. Tako retains the last 64 KiB of each output stream for diagnostics and continues draining output through the end of the command.

## Rolling Updates

For a native rolling update, each server starts the replacement instances while the previous release continues serving its routes and static assets. Once the replacements pass readiness and stability checks, the server saves the release, routes, and bindings in one transaction. It then publishes the new routes and assets, switches traffic, and drains the previous instances. If the save fails, deploy reports an error and the previous release stays active, including after a server restart. The `current` symlink moves after the rolling update succeeds.

Draining an old instance waits up to 30 seconds for its in-flight requests to finish, including streaming responses such as server-sent events, so a finite stream like a token-by-token answer completes before the instance stops. Upgraded WebSocket connections do not hold the drain: once the other requests finish, Tako sends the instance `SIGTERM` and stops it, which closes those sockets, so clients should reconnect; new connections reach the replacement instances. On `SIGTERM` the JavaScript SDK stops accepting connections and lets in-flight requests and streams finish for up to 8 seconds, then closes what remains abruptly, so clients see an error rather than a truncated response that looks complete. Plain fetch handlers cannot accept WebSocket upgrades. Go and Rust apps that serve WebSockets can close them with code `1012` (service restart) on `SIGTERM`; clients should treat it as a signal to reconnect. The process is killed if it has not exited after a grace period (15 seconds for native processes, 10 seconds for containers by default); connections still open then are reset. For long-lived subscriptions, use Tako [channels](/channels/) and [presence](/presence/): their connections terminate at `tako-server` rather than at an app instance, so app deploys do not close them.

Each server retains the original uploaded archive byte-for-byte, alongside release metadata. For a native release, the active working directory holds the packaged executables and declared files. Deployment and rollback temporarily keep both the current and candidate working directories.

After finalize, inactive working directories are removed once no HTTP instances, draining workflow workers, or Compose containers reference them. Deferred cleanup runs every minute and waits while a standby or server upgrade may still use an older release. A candidate being prepared stays extracted until it is finalized or cleaned up. Container images have a separate lifecycle.

Cleanup moves a directory out of the reusable release path before deleting its contents, so an interruption cannot leave a partially deleted release that a later rollback reuses. Cold-start recovery sweeps abandoned extraction, upload, and deletion staging directories.

Non-active releases older than 30 days or beyond 50 total releases are pruned, including their archives. Referenced releases and pending candidates are protected; an abandoned preparation becomes eligible for pruning after 30 days. The periodic sweep also finds interrupted first deployments that never registered an app, so expiration does not require another deployment. Release history and rollback require a retained original archive. Directory-only releases are unsupported, and their inactive working directories are eligible for cleanup.

If desired instances are `0`, deploy still starts one warm instance for the new build so traffic works immediately. It can later idle out.

Failures, including a new instance becoming unhealthy during the stability window, keep old instances running, clean partial release directories when needed, roll back release metadata, and report per-server results.

After rollout, inspect `tako status --json`, request the real route, and read finite app logs. Verify the changed behavior through the application; successful upload or rollout alone does not prove that a database migration or user flow works.

## Scaling

See [Operations](/operations/#scaling) for changing desired instance counts, scale-to-zero behavior, and post-change verification. Scaling is server-side state rather than a `tako.toml` instance-count field. For Compose, per-service scale overrides survive deployments and take precedence over `deploy.replicas`; `tako scale --reset` restores the selected service’s Compose default.

## Secrets And Credentials

Configure [app secrets and provider credentials](/secrets/) before deployment. App secrets feed your SDK; the `ssl.cloudflare` provider credential configures certificate management. Deployment sends the relevant changed values.

## Storage And Backups

Use [Storage](/storage/) to bind app files and [Backups](/backups/) to protect hosted databases and KV stores. Backup-only resources are not exposed as app storage bindings.

## TLS

See [Routing and TLS](/routing/) for domain routes, certificate providers, wildcard credentials, public ports, and client-IP policy.

## Server Maintenance

See [Servers](/servers/#server-maintenance) for reloads, protocol-checked upgrades, recovery, and server removal.

## Logs And Releases

Use [Operations](/operations/#logs-and-releases) to inspect release history, collect finite logs, and roll back code. Verify the deployed route after every release.

## Metrics

The Prometheus endpoint and metric names are documented in [Operations](/operations/#metrics).

## Network primitives

Deploy callers and recipients into the same environment and network for [network primitive calls](/network-primitives/). The caller uses `app.primitive` and inherits its environment. Recipients need a managed SDK runtime: JavaScript for all primitive kinds, or the Rust SDK with `#[tako::handler]` for direct handlers. Share generated `tako-schema.json` files and list them under `schemas` in each consumer. Commit `tako-schema.lock` for remote sources; deployment reuses pinned schemas. Run `tako gen` before building native Go/Rust consumers. Types do not configure routing or grant access; signed cross-server invocations authenticate app callers separately from ordinary private HTTP.
