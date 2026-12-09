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

Copy its stable ID from `tako network list --json`:

```toml
[envs.production]
network = "0123456789abcdef0123456789abcdef"
route = "app.example.com"
```

The CLI resolves current trusted server members and uses per-device signed HTTPS. No local WireGuard interface or SSH agent is needed. A scoped deployment requires administrator-provisioned routes and server-level bindings. App secrets remain separate per-environment credentials. See [sandbox enrollment](/networks/#enroll-another-laptop-or-sandbox).

Set `servers = ["edge-a", "edge-b"]` alongside `network` to deploy this app to those two members. Omit `servers` to deploy to the entire network. Other applications can choose other members and communicate over the same private network. See [re-enrollment](/servers/#choose-the-vpn-provider) when replacing an external VPN installation.

## Deploy

```bash
tako deploy --env production
tako deploy --env staging
```

Use `tako --config release.toml deploy --env production` for an alternate config. Its parent directory supplies the project root and local secret drafts. Deploy loads cached secrets and resolves server inventory only for the selected environment and network; an expired membership in an unrelated staging network does not block a production deploy. Existing drafts cannot silently move to another app or network when you change configs. See [alternate configurations](/secrets/#use-an-alternate-configuration).

When `--env` is omitted, deploy targets `production`. In an interactive terminal, an implicit production deploy asks for confirmation — but only if `tako.toml` declares more than one deployable environment (`development` doesn't count). With a single environment, there's nothing the deploy could have implicitly missed, so it proceeds without asking. Passing `--env production`, `--yes`, or `-y` also skips the prompt by making the target explicit.

The CLI, server, and release artifact must use the same protocol version. Tako checks before parallel deployment starts and again on each server before artifact validation, release hooks, workflow synchronization, or app startup. A mismatch fails the deploy without starting those workloads. `--force` attempts the incompatible deploy but does not skip validation or readiness checks; unlike `--yes`, it does not control confirmation prompts.

Inspect a mismatch before choosing to force it. For automation, select the environment explicitly and use `--yes` only when the deployment is already authorized.

Deploy validates secrets, storage credentials, provider credentials, routes, server target metadata, workflow/channel storage requirements, and local-storage limitations before build work starts.

## Build And Artifact Rules

Build precedence:

1. `[[build_stages]]`
2. `[build]`
3. Runtime default
4. No-op

The builder copies the project and its workspace into a temporary directory under `.tako/`. For Bun it installs from the project lockfile, including build dependencies, generates SDK types, runs the selected build, and compiles its server entry. For Go it builds a Linux executable with CGO disabled by default. A custom build can provide an executable with `start = ["bin/app", "--serve"]`. Build commands receive the selected Linux target in `TAKO_BUILD_TARGET`.

A native archive contains `app.json`, the executable files for its configured roles, and declared runtime files. Use `assets = ["dist/client"]` to serve files from `public/` and keep them available at their original path. Use `[build] include = ["migrations/**"]` for files the executable opens by path. Ship regular files with their executable permissions. The archive excludes `.git/`, `.tako/`, `.env*`, and `node_modules/`.

Native network servers accept compressed artifacts up to 512 MiB. The upload deadline is five minutes plus six seconds per MiB, rounded up. A 102 MiB upload has 15 minutes and 12 seconds to finish. An upload that stops sending data for 30 seconds times out.

Release IDs retain the source revision or content hash and add a fingerprint for the native build. Tako builds one artifact per compatible target and reuses it across hosts with that target.

## Native Releases

Native releases run packaged executables directly. The production host needs Tako and the documented Linux system libraries. Bun 1.4.4 runs on the builder and travels inside its executable. Updating Bun for a deployed app requires rebuilding and redeploying it.

| Project | Native targets |
| --- | --- |
| Bun fetch app and SDK workflows | Linux x86-64 with SSE4.2, or Linux ARM64. Both require glibc 2.28 or later. |
| Go with CGO disabled | Linux x86-64 or ARM64 on supported Tako hosts. |
| Custom executable | Supply a matching Linux ELF executable and its required runtime libraries for each target. |

Use Docker or Compose for Node.js, including Next.js, and for apps whose native addons, external commands, or framework output need files or runtimes outside the Bun bundle. For generated framework output, set the server entry with `main` and verify HTTP and asset delivery from the resulting archive before using it in production.

Upgrade the CLI, server, and SDK together. Rebuild every native release when upgrading to the executable format. Rollback selects an earlier executable release built with the new format.

Native HTTP instances bind the assigned loopback interface and an OS-assigned port. They signal readiness through fd 4. Secrets, storage bindings, and the internal health token arrive through fd 3.

## Compose Releases

[Docker Compose](/docker-compose/) deployments prepare images and update only changed services. The selected stateless HTTP service uses readiness checks, traffic switching, and draining while unchanged dependencies keep running. Stateful services and workers default to stop-first updates. Compose supports one server and one HTTP ingress service with persistent named volumes; rollback restores containers and configuration, not database contents.

## Container Releases

The [Docker section](/docker/) covers image configuration, [Dockerfiles by language](/dockerfile/), and [container workflow workers](/docker-workflows/).

```toml
container = "Dockerfile"
```

Container releases upload source and let `tako-server` build the image with Podman. HTTP containers run from the image defaults and receive `HOST=0.0.0.0`, `PORT=3000`, app vars, `TAKO_BUILD`, and `TAKO_BOOTSTRAP_DATA`.

Use a Tako SDK inside the container so secrets, storage bindings, internal status, and health-probe authentication follow the same contract as native releases. Container HTTP instances receive a persistent data mount and `TAKO_DATA_DIR`. They do not receive fd 3, fd 4, or the internal workflow socket. Plain images may opt out of the SDK contract with `container_options.sdk = false`; see [Container releases](/docker/).

A configured workflow `run` starts a separate container process from the same image with an entrypoint override, args from `run[1..]`, a mounted internal socket, and `TAKO_BOOTSTRAP_DATA`. In v0, container releases support one configured workflow `run` command across the base workflow config and named groups.

## Release Commands

```toml
release = 'migrations/run.ts "release argument"'

[envs.staging]
release = ""
```

For a Bun app, a JavaScript hook module default-exports a function. The builder includes it in the same executable and passes the configured arguments to the function. Other native hooks use an artifact-relative executable, for example `release = "bin/migrate --apply"`. Shell quoting groups words into literal arguments. Shell expansion and pipelines belong in a custom build or inside the application.

The leader runs the packaged hook once per deployment after all target servers prepare their artifacts. A failed or timed-out hook aborts activation. Native hooks receive secrets and storage bindings on fd 3. The working directory follows the app root. The timeout is ten minutes and Tako retains the last 64 KiB of each output stream for diagnostics.

## Rolling Updates

For a native rolling update, each server starts the replacement instances while the previous release continues serving its routes and static assets. Once the replacements pass readiness and stability checks, the server saves the release, routes, and bindings in one transaction. It then publishes the new routes and assets, switches traffic, and drains the previous instances. If the save fails, deploy reports an error and the previous release stays active, including after a server restart. The `current` symlink moves after the rolling update succeeds.

Draining an old instance waits up to 30 seconds for its in-flight requests to finish, including streaming responses such as server-sent events, so a finite stream like a token-by-token answer completes before the instance stops. Upgraded WebSocket connections do not hold the drain: once the other requests finish, Tako sends the instance `SIGTERM` and stops it, which closes those sockets, so clients should reconnect; new connections reach the replacement instances. On `SIGTERM` the JavaScript SDK stops accepting connections and lets in-flight requests and streams finish for up to 8 seconds, then closes what remains abruptly, so clients see an error rather than a truncated response that looks complete. Plain fetch handlers cannot accept WebSocket upgrades. Go and Rust apps that serve WebSockets can close them with code `1012` (service restart) on `SIGTERM`; clients should treat it as a signal to reconnect. The process is killed if it has not exited after a grace period (15 seconds for native processes, 10 seconds for containers by default); connections still open then are reset. For long-lived subscriptions, use Tako [channels](/channels/) and [presence](/presence/): their connections terminate at `tako-server` rather than at an app instance, so app deploys do not close them.

After finalize, each server keeps the active release and prunes non-active releases older than 30 days or beyond 50 total releases. Release files still referenced by Compose containers are retained until those containers are replaced or removed.

If desired instances are `0`, deploy still starts one warm instance for the new build so traffic works immediately. It can later idle out.

Failures, including a new instance becoming unhealthy during the stability window, keep old instances running, clean partial release directories when needed, roll back release metadata, and report per-server results.

After rollout, inspect `tako status --json`, request the real route, and read finite app logs. Verify the changed behavior through the application; successful upload or rollout alone does not prove that a database migration or user flow works.

## Scaling

See [Operations](/operations/#scaling) for changing desired instance counts, scale-to-zero behavior, and post-change verification. Scaling is server-side state rather than a `tako.toml` instance-count field. For Compose, per-service scale overrides survive deployments and take precedence over `deploy.replicas`; `tako scale --reset` restores the selected service’s Compose default.

## Secrets And Credentials

Configure [app secrets and provider credentials](/secrets/) before deployment. App secrets feed your SDK; `ssl.cloudflare` and `postgres_url` configure Tako-owned runtime services. Deployment sends the relevant changed values.

## Storage And Backups

Use [Storage](/storage/) to bind app files and [Backups](/backups/) to protect the deployed data tree. Backup-only resources are not exposed as app storage bindings.

## TLS

See [Routing and TLS](/routing/) for domain routes, certificate providers, wildcard credentials, public ports, and client-IP policy.

## Server Maintenance

See [Servers](/servers/#server-maintenance) for reloads, protocol-checked upgrades, recovery, and uninstall behavior.

## Logs And Releases

Use [Operations](/operations/#logs-and-releases) to inspect release history, collect finite logs, and roll back code. Verify the deployed route after every release.

## Metrics

The Prometheus endpoint and metric names are documented in [Operations](/operations/#metrics).

## Network primitives

Deploy callers and recipients into the same environment and network for [network primitive calls](/network-primitives/). The caller uses `app.primitive` and inherits its environment. The recipient needs the JavaScript managed HTTP runtime. Share generated `tako-schema.json` files and list them under `schemas` in each consumer. Commit `tako-schema.lock` for remote sources; deployment reuses pinned schemas. Run `tako gen` before building native Go/Rust consumers. Types do not configure routing or grant access; signed cross-server invocations authenticate app callers separately from ordinary private HTTP.
