---
title: Container Releases
description: "Deploy Dockerfile-based applications with Tako's routing, TLS, secrets, health checks, and rolling updates using locally built images and Tako's rootless OCI service."
---

For multiple services, see [Docker Compose](/docker-compose/).

Set `container = "Dockerfile"` to deploy an app as an image. The deploy client uses the native daemonless builder on capable Linux hosts, with Docker Buildx as the fallback, to build one Linux image per target architecture and upload it directly to the servers that use it. On the Docker fallback, the machine running `tako deploy` needs Docker Buildx and Docker API 1.48 or newer on both the client and engine for platform-specific image export. `TAKO_BUILDER=docker` forces the fallback and `TAKO_BUILDER=native` forces the native path.

A standalone image is one service on a native network. Other apps in the same environment can reach it at `http://<app>.internal`. The image can also [connect to Postgres and Redis in a Compose project](/docker-compose/#connect-bun-to-postgres-and-redis) on another server.

## Configure a container release

```toml tako.toml
name = "container-app"
container = "Dockerfile"

[envs.production]
route = "container.example.com"
servers = ["prod"]
```

Choose a [server](/servers/), configure [secrets](/secrets/) and bindings, and place all runtime files in the image. Use a [Dockerfile](/dockerfile/) for custom builds. Tako can [generate an image](/deployment/#generated-images) for Bun, [Node.js](/fetch-handler/), [Next.js](/nextjs/), Go or Rust.

```bash
tako deploy --env production
tako status --json
tako logs --env production --days 1 --json
```

The rootless runtime needs at least 65,536 subordinate UIDs and 65,536 subordinate GIDs in non-overlapping ranges for the `tako` service account. The installer allocates ranges for a newly created account when the host supports it. On a host with an existing account, verify its ranges with `getsubids tako` and `getsubids -g tako`.

The server verifies the bundled image and imports it into its private image store. Tako uses tako-run to start the default command and probes the app before routing traffic. If the image is pruned while the app is stopped or scaled to zero, the next start restores it from the [retained image layers](/deployment/#retained-image-layers). The server publishes a private loopback port to container port `3000`; Tako's proxy handles public TLS and routing. See [Deployment](/deployment/#rolling-updates) for rollout behavior.

## Runtime contract

| Surface                       | HTTP container                                                     |
| ----------------------------- | ------------------------------------------------------------------ |
| Listener                      | `HOST=0.0.0.0`, `PORT=3000`; use the language SDK.                 |
| Secrets and storage bootstrap | `TAKO_BOOTSTRAP_DATA`, read by the SDK.                            |
| Health checks                 | SDK-authenticated internal `/status`.                              |
| Variables and logs            | App environment variables, `TAKO_BUILD`, captured stdout/stderr.   |
| Native fd 3 / fd 4            | Not passed into HTTP containers.                                   |
| `TAKO_SHARED_DATA_DIR`        | Shared data mounted at `/tako/shared-data` on this server.         |
| `TAKO_DATA_DIR`               | Persistent app directory mounted at `/tako/data` by default.       |
| Internal workflow socket      | Available at `/run/tako/internal.sock` for SDK-enabled containers. |

Using an SDK preserves the runtime contract; binding port 3000 alone is insufficient. Rust/Axum and Go apps use their SDK servers. JavaScript fetch apps start through the packaged SDK entrypoint shown in [Dockerfiles](/dockerfile/).

HTTP containers receive the app data directory, including across replacement and rollback. Tako does not back this directory up. Each server has its own data, and instances on that server share the app directory. App deletion removes this data. SDK-enabled HTTP containers and [workflow workers](/docker-workflows/) share a read-only mount at `/run/tako` for workflow calls, [hosted databases](/databases/) and [KV stores](/kv/).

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

The server pulls the configured registry image. Use a digest to pin the same content across hosts. Registry-only deploys send launch metadata without a build context.

The image must listen on `0.0.0.0` at the configured port. SDK mode defaults to `true`, port to `3000`, health path to `/status`, and data path to `/tako/data`. Plain mode accepts HTTP 2xx or 3xx from the configured path without an internal token. Set `health_host = "app.example.com"` for applications that restrict allowed Host headers. Only names listed in `secret_env` receive secret environment values; SDK mode continues to read secrets through the bootstrap envelope.

To run a private TCP service from a single image, set `sdk = false`, `port = 6379` and `tcp_port = 6379` under `[container_options]`. Omit HTTP routes, `health_host` and `health_path`. The container listens on `port` and clients connect on `tcp_port`. For an app named `redis`, use `redis.internal:6379` in the same [network and environment](/networks/#use-private-service-addresses). Tako checks that a TCP connection opens. Use the database's authentication and check readiness before issuing queries.

`user` sets the numeric UID and GID of the process inside the container. Omitting it preserves the image's default user. The service account's subordinate ID ranges control host ownership. Verify that the configured user can write to mounted directories after migrating data. `command = ["argument", "..."]` overrides the image command, and `entrypoint = "/path/to/program"` overrides its entrypoint.

Pulled images receive a release-specific local tag so rollback uses the prepared image even when the upstream tag changes. Stop and replacement explicitly stop/remove the old container. Persistent files remain in the app data directory.

## Development and verification

`tako dev` runs the local dev command or supported runtime/preset defaults; it does not build or run the Dockerfile. For an image smoke test, build/run it with Docker or Podman as described in [Dockerfiles](/dockerfile/#verify-the-image). A local image smoke test does not simulate Tako's full bootstrap or shared services.

After a deployment, request the real hostname, test an application route, and inspect finite logs. Confirm that the image's SDK handles health checks and private values, and check persistence separately from container lifetime. See [container troubleshooting](/troubleshooting/#container-release-does-not-start).

Shared files use `/tako/shared-data` and `TAKO_SHARED_DATA_DIR`. Tako does not back up this directory. For managed data mounts, tako-run preserves the service account's supplementary groups. Files must grant group write access when other app identities need to write them.
