---
title: Container Releases
description: "Deploy Dockerfile-based applications with Tako's routing, TLS, secrets, health checks, and rolling updates using locally built images and Podman on the server."
---

For multiple services, see [Docker Compose](/docker-compose/).

Set `container = "Dockerfile"` to deploy an app as an image. The deploy client uses Docker Buildx to build one Linux image per target architecture and uploads it directly to the servers that use it. The machine running `tako deploy` needs Docker Buildx and Docker API 1.48 or newer on both the client and engine for platform-specific image export.

## Configure a container release

```toml tako.toml
name = "container-app"
container = "Dockerfile"

[envs.production]
route = "container.example.com"
servers = ["prod"]
```

Choose an existing [server](/servers/), configure [Secrets](/secrets/) and bindings, and use a [Dockerfile](/dockerfile/) for your application's language. The image owns the production build and command. Use `[build].include` for files that Tako needs outside the image, such as `public/**` for proxy-served assets. Place files the container itself reads in the image.

```bash
tako deploy --env production
tako status --json
tako logs --env production --days 1 --json
```

Rootless Podman needs non-overlapping subordinate UID and GID ranges for the `tako` service account. The installer allocates ranges for a newly created account when the host supports it. On a host with an existing account, verify its ranges with `getsubids tako` and `getsubids -g tako`.

The server verifies the bundled image, imports it into Podman, starts its default command, and probes the app before routing traffic. If the image is pruned while the app is stopped or scaled to zero, the next start restores it from the retained release archive. The server publishes a private loopback port to container port `3000`; Tako's proxy handles public TLS and routing. See [Deployment](/deployment/#rolling-updates) for rollout behavior.

## Runtime contract

| Surface                       | HTTP container                                                   |
| ----------------------------- | ---------------------------------------------------------------- |
| Listener                      | `HOST=0.0.0.0`, `PORT=3000`; use the language SDK.               |
| Secrets and storage bootstrap | `TAKO_BOOTSTRAP_DATA`, read by the SDK.                          |
| Health checks                 | SDK-authenticated internal `/status`.                            |
| Variables and logs            | App environment variables, `TAKO_BUILD`, captured stdout/stderr. |
| Native fd 3 / fd 4            | Not passed into HTTP containers.                                 |
| `TAKO_SHARED_DATA_DIR`        | Shared data mounted at `/tako/shared-data` on this server.       |
| `TAKO_DATA_DIR`               | Persistent app directory mounted at `/tako/data` by default.     |
| Internal workflow socket      | Not mounted into HTTP containers in v0.                          |

Using an SDK preserves the runtime contract; binding port 3000 alone is insufficient. Rust/Axum and Go apps use their SDK servers. JavaScript fetch apps start through the packaged SDK entrypoint shown in [Dockerfiles](/dockerfile/).

HTTP containers receive the app data directory, including across replacement and rollback. Tako does not back this directory up. Container and Compose releases cannot bind [hosted databases](/databases/) or [KV stores](/kv/) yet. Each server has its own data, and instances on that server share the app directory. App deletion removes this data. Workflow RPC calls from the HTTP process need the internal socket and therefore cannot be assumed to work in this v0 container path. Separate [container workflow workers](/docker-workflows/) receive the socket and the same data mount.

## Existing images and runtime options

Use `image` instead of `container` to pull an existing image. For an application without a Tako SDK:

```toml tako.toml
name = "existing-app"
image = "ghcr.io/your-org/your-app:1.0"

[container_options]
sdk = false
port = 8080
health_path = "/health"
data_dir = "/data"
secret_env = ["DATABASE_URL"]
# For an image running as a non-root numeric user:
user = { uid = 1000, gid = 1000 }

[envs.production]
route = "app.example.com"
servers = ["prod"]
```

For a registry image the CLI sends the release manifest and files selected with `build.include`. The server pulls the configured image. Use a digest to pin the same registry content across hosts.

The image must listen on `0.0.0.0` at the configured port. SDK mode defaults to `true`, port to `3000`, health path to `/status`, and data path to `/tako/data`. Plain mode accepts HTTP 2xx or 3xx from the configured path without an internal token. Set `health_host = "app.example.com"` for applications that restrict allowed Host headers. Only names listed in `secret_env` receive secret environment values; SDK mode continues to read secrets through the bootstrap envelope.

`user` uses Podman's `keep-id` mapping so the container UID/GID can write the service-owned data directory without changing its host ownership. Omitting it preserves the image's default user; images with a non-root USER may need the explicit mapping. `command = ["argument", "..."]` overrides the image command, and `entrypoint = "/path/to/program"` overrides its entrypoint.

Pulled images receive a release-specific local tag so rollback uses the prepared image even when the upstream tag changes. Stop and replacement explicitly stop/remove the old container. Persistent files remain in the app data directory.

## Development and verification

`tako dev` runs the local dev command or supported runtime/preset defaults; it does not build or run the Dockerfile. For an image smoke test, build/run it with Docker or Podman as described in [Dockerfiles](/dockerfile/#verify-the-image). A local image smoke test does not simulate Tako's full bootstrap or shared services.

After a deployment, request the real hostname, test an application route, and inspect finite logs. Confirm that the image's SDK handles health checks and private values, and check persistence separately from container lifetime. See [container troubleshooting](/troubleshooting/#container-release-does-not-start).

Shared files use `/tako/shared-data` and `TAKO_SHARED_DATA_DIR`. Tako does not back up this directory. Standalone Podman containers retain the service user's supplementary groups with `keep-groups` (requires crun). Compose adds the shared directory's group to each service. Files must grant group write access when other app identities need to write them.
