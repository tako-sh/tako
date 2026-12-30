---
title: Deployment
description: "Build production images locally or in CI, deploy with tako-run, run release commands, and roll back."
---

Tako deploys Linux container images to servers you control. The CLI builds on your machine or CI runner and uploads images over signed, pinned HTTPS. Each server uses Tako's rootless OCI service to start the release with tako-run. The same runtime manages HTTP apps, release hooks, workflow workers and Compose services.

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

Set `servers = ["edge-a", "edge-b"]` to deploy this app to those two members of the environment's network. Omit `servers` to deploy to the entire network. When the network has no servers yet, an interactive deploy offers to add one. Other applications can choose other members and communicate over the same private network.

## Deploy

```bash
tako deploy --env production
tako deploy --env staging
```

Use `tako --file release.toml deploy --env production` to deploy with a different Tako project file. That file supplies and records environment networks; its parent directory supplies the project root and local secret drafts. Deploy loads cached secrets and resolves server inventory only for the selected environment and network; an expired membership in an unrelated staging network does not block a production deploy. Unpublished drafts cannot silently move to another app or network when you switch project files. See [alternate configurations](/secrets/#use-an-alternate-configuration).

When `--env` is omitted, deploy targets `production`. In an interactive terminal, an implicit production deploy asks for confirmation — but only if `tako.toml` declares more than one deployable environment (`development` doesn't count). With a single environment, there's nothing the deploy could have implicitly missed, so it proceeds without asking. Passing `--env production`, `--yes`, or `-y` also skips the prompt by making the target explicit.

The CLI, server, and release manifest must use the same protocol version. Tako checks before parallel deployment starts and again on each server before image validation, release hooks, workflow synchronization, or app startup. A mismatch fails the deploy without starting those workloads. For automation, select the environment explicitly and use `--yes` only when the deployment is already authorized.

Deploy validates secrets, storage credentials, provider credentials, routes, live server platforms, workflow/channel storage requirements, and local-storage limitations before build work starts.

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
      - uses: docker/setup-buildx-action@v3
      - run: curl -fsSL https://tako.sh/install.sh | sh
      - run: ~/.local/bin/tako deploy --env production --ci
        env:
          TAKO_CLIENT_IDENTITY: ${{ secrets.TAKO_CLIENT_IDENTITY }}
```

With `TAKO_CLIENT_IDENTITY` set, the command acts as that client and keeps its keys in a private temporary directory, never in the Tako home. The identity holds one network, so the deploy needs no `--network`. When `tako.toml` configures a network for the environment, it must be the identity's network. A deploy client only releases code: it reads no secrets or logs, and the servers apply the values full clients published. If the identity leaks, `tako network client revoke github-ci` stops it. Running `tako network client add github-ci --deploy shop/production --identity --yes` replaces it, revoking the old key first. See [Networks](/networks/#enroll-another-laptop-or-sandbox).

## Build images

Run `tako deploy --env production` on your build machine or CI runner. Leave `TAKO_BUILDER` unset for automatic selection. Tako uses its native daemonless builder on Linux when it can create user and mount namespaces with `unshare` and run the target architecture. Other hosts use Docker Buildx. If a build needs an unsupported feature such as `COPY --link` or Compose `build.shm_size`, Tako retries with Docker before publishing. A failed `RUN` command, missing input, or registry error stops the build.

To require a specific builder, set `TAKO_BUILDER=native` or `TAKO_BUILDER=docker`. Forced native builds fail if the host or build needs Docker. Other values are rejected.

For Docker builds, install the Docker CLI, Buildx and an engine that supports platform-specific image export (client and server API 1.48 or newer). Compose builds with Docker also need the Docker Compose plugin.

- **Apple Silicon, macOS 15 or later** — The native builder does not yet run on macOS, so Tako uses the Docker fallback. Install [Lighter](https://github.com/fieldwork-ai/lighter#install) and the Docker CLI plugins. Run `lighter start`, then check that `docker context show` prints `lighter`. Tako uses that context for builds and local previews. Run `lighter doctor` to check Rosetta if you target x86-64.
- **Linux** — The native builder is the default and needs no VM or Docker daemon. On hosts without user namespaces, Docker Engine is the fallback. To avoid local builds, deploy a prebuilt registry image.

For the Docker fallback, check both API versions with `docker version` and the available target platforms with `docker buildx inspect --bootstrap`. Cross-platform builds need a native builder or emulation for the target architecture, including QEMU binfmt for native builds of a foreign architecture; without it Tako uses the Docker fallback for that platform. For fallback Compose builds, also check `docker compose version`.

| Project                                     | How Tako builds the release                                                                                                |
| ------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- |
| `runtime = "bun"` or `"node"`               | Runs [JavaScript or TypeScript](/fetch-handler/) from source. Each server installs production dependencies before rollout. |
| `runtime = "bun"` with `compile = true`     | Compiles the app and SDK during the build.                                                                                 |
| `runtime = "node"` with `preset = "nextjs"` | Packages the [Next.js](/nextjs/) standalone server, traced dependencies, SDK and assets.                                   |
| `runtime = "go"`                            | Compiles the app in a Linux build stage. Put a worker in `cmd/worker` when needed.                                         |
| `runtime = "rust"`                          | Builds a Cargo binary with the committed `Cargo.lock`. Set `main` to the binary name when needed.                          |
| `container = "Dockerfile"`                  | Builds your Dockerfile. You supply the runtime and startup command.                                                        |
| `image = "ghcr.io/org/app@sha256:…"`        | Sends the reference. The server pulls the image using its registry access.                                                 |
| `[compose]`                                 | Builds services with a build context and preserves registry references for the others.                                     |

Tako asks each server for its current architecture and groups builds by Linux platform. An x86-64 server needs `linux/amd64` and an ARM64 server needs `linux/arm64`. The host C library does not select the image. The server needs no language compiler, Docker Engine, or Compose provider.

Builds use a temporary context. Keep credentials out of the build tree. The CLI filters symlinks, local environment files, common credential files, and generated dependency directories. Only image layers and launch metadata travel to your servers.

For each server, `tako deploy` checks for matching layers in retained releases of the same app and environment. Each image layer uses Zstandard level 3. The CLI sends missing layers and retries once with a full upload if a cached layer disappears. The server verifies every layer before accepting the release. Both the upload and the reconstructed release must fit the 512 MiB limit.

The CLI counts release metadata and the compressed archives of all distinct images. A shared layer can transfer once and still count toward each image’s archive. If a small update exceeds the limit, remove unnecessary files from the final images or use registry references for prebuilt services. The server pulls those images directly when registry pulls are enabled.

### Retained image layers

Each server stores identical layer bytes once in a private, content-addressed store. Different apps can share those bytes on disk. Uploads can only reuse layers from the authorized app and environment. A new app still uploads its layers even when another app has the same base image.

Each retained release keeps its own image index and hard links to its layers. Rollback can reconstruct an uploaded image after the runtime cache is cleared. Removing an old release frees a layer for garbage collection only after the last release using it is gone. Keep the image store and app archives on the same filesystem with hard link support.

### Generated images

For a reproducible runtime version, commit the value that `tako init` writes, such as `runtime = "bun@1.5.0"`. The builder uses the selected Linux toolchain for each target architecture. Bun and Node.js source images and Next.js standalone images also include that runtime in production. Go and Rust use the toolchain only during the build. You can change the [base images](/tako-toml/#build) independently.

For JavaScript SDK apps, commit the lockfile for your package manager and put `tako.sh` in `dependencies`. A Bun or Node.js source image contains the filtered workspace, including build output, without the workspace’s `node_modules` directories. When the lockfile is above the app, Tako keeps workspace package manifests, package manager files, patches, and source for the app and its local runtime dependencies.

Keep runtime files and production install scripts inside the app or a local dependency. If a nested app depends on the workspace root through a local reference such as `"shared-root": "file:../.."`, Tako includes the root package’s files and scripts. Otherwise, Tako omits the root’s source and strips its scripts from the manifest. Unrelated sibling packages keep their manifests without scripts or source.

Use `assets` for public files, which Tako collects under `/tako-public`.

By default, a source app installs build dependencies only if it has a build to run. Compiled Bun and Next.js standalone apps install dependencies during the build. See the [build settings](/tako-toml/#build) for package managers, install commands, and custom base images.

Compiling requires Bun 1.5 or later. Both stages default to the same version of `oven/bun`. Tako runs `bun compile --no-compile-runtime` in the builder and copies the AOT program into the final image. A later deployment of the same app and environment can reuse the Bun base layers when only the program changes.

Bun’s experimental AOT compiler checks application types and resolves bundled imports at build time. The default launcher runs `bun --aot-program-file /usr/local/bin/tako-app.aot` using the Bun installed in the image. See [Bun’s AOT compatibility notes](https://bun.com/docs/compiler/compatibility).

Custom runtime base images need `/bin/sh` for the launcher and libraries compatible with the selected Bun binary. The final image omits the source tree and `node_modules`. Use `[build].include` for files the app opens at runtime. For example, `include = ["migrations/**"]` preserves files under `/app/migrations`. Tako sets `TAKO_RELEASE_ROLE` to `http`, `worker` or `hook` to select the code to run.

The default final image for Go and Rust uses `debian:bookworm-slim` and the CA certificate bundle from the build stage. Tako installs `libssl3` when a Go or Rust executable links to `libssl.so.3` or `libcrypto.so.3`. Tako caches Cargo registry and Git downloads on the builder, excluding the compiled `target/` directory.

### Build cache

Local builds, previews and deploys can share the native builder cache across Git worktrees. For automatic JavaScript build installs, Tako uses the nearest lockfile. Generated Node.js images use [Nub for npm and pnpm lockfiles](/tako-toml/#build), including the project’s dependency script approvals. In a workspace, Tako copies the root manifest, lockfile, pnpm workspace configuration when applicable, and member manifests at their original paths before installing dependencies. The full source follows the install.

For example, editing `packages/ui/src/button.ts` can reuse the install for `apps/web`. Changing the lockfile or any workspace member’s `package.json` invalidates it. A frozen install can check sibling manifests even when the app never imports them.

Tako copies the full source first when the install needs it or the workspace layout is uncertain. Examples include install scripts, workspace executables (`bin`), local file dependencies, patches and injected pnpm packages. Custom build install commands also get the full source. For a project with special installation inputs, use a [Dockerfile](/dockerfile/).

The native cache budget defaults to 5 GiB. Set `TAKO_BUILDER_CACHE_MAX_BYTES` in the build client's environment to change it. Tako measures allocated disk space. Collection starts at 80% of the budget and aims for 60%. Each finished build or export can release unused layers while other worktrees keep building. Active builds protect the layers and directories they use. Exports protect only the final image layers. Active work can temporarily exceed the budget. When space is tight, Tako evicts entries in the following order, oldest use first within each group.

| Native cache entry             | Idle lifetime |
| ------------------------------ | ------------- |
| Ordinary build step            | 1 hour        |
| Compilation cache              | 6 hours       |
| Dependency install step        | 12 hours      |
| Package downloads              | 48 hours      |
| Extracted runtime base         | 12 hours      |
| Extracted builder base         | 24 hours      |
| Compressed runtime base layers | 7 days        |
| Compressed builder base layers | 14 days       |

Both forms of the base image share the same disk budget. When the extracted files expire, Tako can unpack the original layers again without a download. A base used for both building and running gets builder priority. Each concurrent build gets its own writable filesystem. Linux uses OverlayFS where available and otherwise creates a private disk copy or unpacks the layers directly.

An unchanged build can reuse cached steps without preparing a writable base. To check this, run the same build twice with `TAKO_BUILDER_TRACE=1` and compare the extraction, copy and command timings.

On Docker's default driver, generated recipes with standard base images use a dedicated Tako Buildx worker when available. BuildKit manages this worker's cache with a 4 GiB collection threshold, 3 GiB reservation and 1 GiB free-space target. Custom Dockerfiles, custom bases, Compose previews, explicit builders and daemons with a registry proxy use the selected Docker builder's own policy. Run `docker buildx ls` to see the workers and `docker buildx du --builder NAME` to check usage.

### Installing production dependencies

On each target server, Tako runs the install command once inside the release image before starting the new version. The host needs no Bun, Node.js or package manager. The installer has no app secrets, SDK bindings or persistent app data. Keep database migrations in the leader-only [release command](/deployment/#release-commands).

HTTP replicas, workers and the release command start from the installed filesystem. Starting another replica or waking an idle app reuses that installation. Each server keeps its own package downloads for each app and environment and mounts them only during installation. Server cleanup retires idle downloads after 48 hours and evicts older caches under a separate 5 GiB budget. Active installs and retained release files stay protected. Tako never mounts a shared `node_modules` directory. Local `tako dev` uses your local dependencies and package manager cache.

Rollback selects a retained image and runs its install step again. For both deploys and rollbacks, the CLI waits for every target server to finish installation before any server switches traffic. If an install fails, the current release keeps serving. The previous installation can be removed after its processes drain.

Allow registry access on each server for cache misses, even on rollback. Keep credentials out of install and setup commands because image metadata can expose them. For private packages the installer cannot access, build a self-contained image.

### Preview locally

Run `tako preview` to test the production start command before deploying. Use a local Docker engine. In automatic mode, generated previews with standard bases use the native builder when available and load the result into Docker. Previews with custom Dockerfiles, custom base images or an explicitly selected Buildx builder default to Docker. This lets Docker resolve local image tags. Tako can also run the registry image configured in `image`. It uses the same filtered build inputs and production install command as a release. Docker keeps the package download cache in a local volume for the next preview. Preview skips the runtime dev command, release hooks, standalone workers, registry pushes and server connections.

```bash
tako preview --port 8080
# In a second terminal, once the app starts
curl http://127.0.0.1:8080/
```

The standalone container receives the selected environment's variables, `HOST=0.0.0.0`, its configured `PORT` and a temporary data volume. The default environment is `production`. Use `--env staging` to select staging variables. Check URLs in your variables before starting, because the app can contact external services. Preview does not load Tako secrets, provide hosted bindings or run the local development proxy. Apps that require `container_options.secret_env` need a separate preview config with non-secret test values.

For a Compose group, install Docker Compose and declare the HTTP port with `expose` or `ports` (SDK HTTP services default to 3000). Tako starts the group in a separate project and publishes only the selected HTTP service on loopback. Use `tako preview --service web` when several services handle HTTP. Compose uses the selected variables for interpolation. Specify each service's environment in the Compose file. Preview uses the production restrictions on bind mounts and external resources.

Press Ctrl+C to stop the containers and remove temporary data volumes and locally built preview tags. Worktrees of the same app share a Docker package volume for the same daemon, architecture and container user. Switching Docker contexts keeps each daemon’s cleanup records separate. Preview installs serialize access to that volume. At most once every five minutes, they check for volumes idle for 48 hours. If Docker reports at least 4 GiB of tracked package downloads, Tako removes the oldest idle volumes until usage falls to 3 GiB. Run the command again to include source changes. For live reload, local SDK bindings and managed HTTPS routes, use `tako dev`.

### Move an application to a new server

Use matching CLI, server and SDK versions. Plan a maintenance window for stateful services.

1. Record the deployed image digests, source revisions and configuration. Back up databases, app files and [Compose volumes](/docker-compose/#networking-and-persistence) separately. Keep the previous server and its release history available for rollback.
2. [Enroll a fresh server](/servers/) and select it for the target environment. Pause writes and background jobs on the old deployment before the final backup. Keep scheduled work paused during the cutover.
3. Redeploy from source or an immutable registry reference. Restore data, verify ownership and exercise an application read and write on the new server. Check the new routes and logs before directing users to the server.
4. Switch traffic after verification. Run `tako status --json` and check requests, workflow processing and persistence. The new server can roll back to releases deployed there.

Bun apps run from source by default. To compile the app and install its dependencies during the build, add `compile = true` beside `runtime = "bun"` before rebuilding. To switch an existing [Node.js](/fetch-handler/) or [Next.js](/nextjs/) Dockerfile project to a generated image, replace `container` and the custom `dev` command with the settings in its guide. Test either change with `tako preview`.

### Share a build across servers

By default, `tako deploy` sends images directly to the selected servers. You can deploy without a registry, an S3 bucket or a Platform account.

To publish during deployment, give Tako a repository without a tag. Configure push access on the build machine and pull access on each server. Tako builds for the selected servers' architectures, pushes under a unique tag, and sends each server the immutable digest. Save the `images` map from the JSON result to reuse these images later. Manage retention in the registry and keep the digests you need for recovery.

```bash
tako deploy --registry ghcr.io/example/store --env production --json
```

For Compose, each built service gets a repository such as `ghcr.io/example/store-api`. Pin every external service image by digest so a later pull gets the same dependency.

### Deploy to a Platform assignment

With [delegated deploy access](/networks/#delegate-cli-access-with-tako-platform), use `--platform` to look up the registry and server assignments for the environment. The Console operator configures a registry. Under **Servers**, assign linked servers to the environment. Preview the targets from your project checkout.

```bash
tako deploy --platform --env production --dry-run --json
tako deploy --platform --env production --json
```

The second command records the published image references in Console before rollout. Console keeps the ten most recent publications per environment. A publication alone does not confirm a successful rollout. Check `tako release list --platform --env production` for server status.

To deploy the same images to a newly assigned server, use `artifact_version` from the deploy result or choose a version from `artifact_versions` in `tako release list --platform --json`. The registry must still have images for every target architecture.

```bash
tako deploy --platform --env production --artifact <version>
```

This skips the build and uses the current checkout's launch configuration, external Compose dependencies and environment bindings. Use the original project revision for a repeatable deployment. The resulting release ID (`version`) can change while the published `artifact_version` stays the same. For a rollback to a locally retained release, use `tako release rollback <release-id> --platform --env production`. Changing a server assignment alone never starts or removes workloads.

### Deploy an image built in CI

A build job can publish images without access to production servers. `tako build --push` uses the native builder on capable Linux hosts and the Docker Buildx fallback elsewhere, and publishes OCI images with Zstandard-compressed layers. Configure destination registry credentials and, for the Docker fallback, a Buildx builder with registry output support. Check that your registry supports this format. For a standalone app, capture the reference in the CI job output. For Compose, capture the `images` map instead.

```bash
tako build --env production --push "ghcr.io/org/app:$GIT_SHA" --json
```

The default target is a multi-platform index for Linux AMD64 and ARM64. Use `--platform linux/amd64` to select one platform. Standalone output has an `image` field. Compose appends the service name to the repository, for example `ghcr.io/org/app-api`, and publishes only services with a build context. Use the same environment and project file in both jobs.

Pass a digest to promote a published image without rebuilding it. Use `tako deploy --env production --image "$IMAGE_REF"` for a standalone deployment. Generated JavaScript images carry the selected hook and the install command in effect at build time. Use the same `--env` and hook path in both jobs. Rebuild the image if the hook, install command or dependency inputs change. Promoting the digest keeps the install command and working directory from the build.

For a Compose group, use `--service-image "api=$API_REF"` and repeat the flag for each service you want to replace. Each reference must contain the repository name and a full `@sha256:` digest. Unspecified services keep their Compose settings. These flags apply to one deploy.

## Compose Releases

[Docker Compose](/docker-compose/) deployments prepare images and update only changed services. Each stateless `x-tako` app uses readiness checks, traffic switching, and draining while unchanged dependencies keep running. Stateful services and workers default to stop-first updates. Every target runs the full Compose project with independent named volumes. Rollback restores containers and configuration. Database recovery requires separate backups.

## Container Releases

The [Docker section](/docker/) covers image configuration, [Dockerfiles by language](/dockerfile/), and [container workflow workers](/docker-workflows/).

```toml
container = "Dockerfile"
```

Dockerfile releases upload one locally built image per target architecture. Registry-image releases carry the image reference. Compose releases carry a runtime service definition, locally built service images, and registry references. Place runtime files in the image. Rebuild container and Compose releases when upgrading to this format. HTTP containers run from the image defaults and receive `HOST=0.0.0.0`, `PORT=3000`, app variables and `TAKO_BUILD`. SDK containers also receive app secrets and `TAKO_BOOTSTRAP_DATA`.

Use a Tako SDK inside the image for authenticated health checks, storage, database bindings, and secrets. For plain HTTP apps, set `container_options.sdk = false` and configure the port and health path.

A single app can run multiple services. Its HTTP replicas and any configured workflow workers use the same release image. A workflow `run` starts a separate container. Tako uses `run[0]` as the entrypoint and passes the remaining arguments literally. SDK-enabled HTTP and worker containers receive app secrets as environment variables, the internal socket and `TAKO_BOOTSTRAP_DATA`. They run independently of the server process. See [server maintenance](/servers/#what-happens-to-running-apps) for reload and recovery behavior.

## Release Commands

```toml
release = 'migrations/run.ts "release argument"'

[envs.staging]
release = ""
```

For a generated Bun or Node.js source image, point `release` directly at a JavaScript or TypeScript module that default-exports a function. With `compile = true`, Bun compiles it into the app. At release time, the SDK initializes bindings before loading the module and passes the arguments to the function. For other commands, specify the program and arguments available inside the image. Use a shell explicitly if the command needs shell syntax.

The leader runs the hook once in the release image after every server prepares its images and completes any install step. A failure or timeout aborts activation. The hook can use temporary [database](/databases/) and [KV](/kv/) bindings with an updated SDK. Tako revokes temporary bindings when it finishes.

The working directory follows the app root. The timeout is ten minutes. Tako retains the last 64 KiB of each output stream for diagnostics and continues draining output through the end of the command.

## Rolling Updates

For a rolling update, each server starts the replacement instances while the previous release continues serving its routes and static assets. Once the replacements pass readiness and stability checks, the server saves the release, routes, and bindings in one transaction. It then publishes the new routes and assets, switches traffic, and drains the previous instances. If the save fails, deploy reports an error and the previous release stays active, including after a server restart. The `current` symlink moves after the rolling update succeeds.

Draining an old instance waits up to 30 seconds for its in-flight requests to finish, including streaming responses such as server-sent events, so a finite stream like a token-by-token answer completes before the instance stops. Upgraded WebSocket connections do not hold the drain: once the other requests finish, Tako sends the instance `SIGTERM` and stops it, which closes those sockets, so clients should reconnect; new connections reach the replacement instances. On `SIGTERM` the JavaScript SDK stops accepting connections and lets in-flight requests and streams finish for up to 8 seconds, then closes what remains abruptly, so clients see an error rather than a truncated response that looks complete. Plain fetch handlers cannot accept WebSocket upgrades. Go and Rust apps that serve WebSockets can close them with code `1012` (service restart) on `SIGTERM`; clients should treat it as a signal to reconnect. The process is killed if it has not exited after a grace period (10 seconds by default); connections still open then are reset. For long-lived subscriptions, use Tako [channels](/channels/) and [presence](/presence/): their connections terminate at `tako-proxy` rather than at an app instance, so app deploys do not close them.

Each server retains the original uploaded images, release manifest, and optional Compose model together. After image pruning, Tako can reimport those files on a cold start or rollback. A registry release needs the prepared local image or an accessible registry digest. Pin a digest for reproducible recovery.

After finalize, inactive working directories are removed once no HTTP instances, draining workflow workers, or Compose containers reference them. Deferred cleanup runs every minute and waits while a server upgrade may still use an older release. A candidate being prepared stays available until it is finalized or cleaned up. Container images have a separate lifecycle.

Cleanup moves a directory out of the reusable release path before deleting its contents, so an interruption cannot leave a partially deleted release that a later rollback reuses. Cold-start recovery sweeps abandoned extraction, upload, and deletion staging directories.

Tako normally keeps up to 10 finalized releases per app and environment, including the active release. Inactive releases expire after 30 days. Active releases and releases still in use stay protected. Pending preparations do not count toward the limit. An abandoned preparation becomes eligible for cleanup after 30 days, even if the first deployment never registered the app.

When the filesystem holding the server data directory falls below 15% available space, Tako prunes the oldest eligible release across all apps and environments. Each minute it removes at most one extra release, collects unused layers and checks space again on the next sweep. It stops at 20% available space or when no eligible releases remain. This extra cleanup preserves the three newest finalized releases per app and environment. The usual 30-day expiration still applies.

Run `tako release list --env production` to check which versions remain available for rollback. Rollback requires retained image metadata. Directory-only releases are unsupported, and their inactive working directories are eligible for cleanup.

Rollback starts the earlier code with the app secrets from the last successful deployment on that server. If you rotated a credential since that release, check that the older code can use the new value. A failed deployment leaves the active app’s secrets unchanged even if the CLI already published new values to the network.

If desired instances are `0`, deploy still starts one warm instance for the new build so traffic works immediately. It can later idle out.

Failures, including a new instance becoming unhealthy during the stability window, keep old instances running, clean partial release directories when needed, roll back release metadata, and report per-server results.

After rollout, inspect `tako status --json`, request the real route, and read finite app logs. Verify the changed behavior through the application; successful upload or rollout alone does not prove that a database migration or user flow works.

## Scaling

See [Operations](/operations/#scaling) for changing desired instance counts, scale-to-zero behavior, and post-change verification. Scaling is server-side state rather than a `tako.toml` instance-count field. For Compose, per-service scale overrides survive deployments and take precedence over `deploy.replicas`; `tako scale --reset` restores the selected service’s Compose default.

## Secrets And Credentials

Configure [app secrets and provider credentials](/secrets/) before deployment. App secrets become runtime environment variables. The `ssl.cloudflare` provider credential configures certificate management. Deployment sends the relevant changed values.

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
