---
title: Docker Compose
description: "Deploy an existing Compose stack to one or more servers with persistent named volumes, Tako HTTPS, service logs, status, and application rollback."
---

A Compose project is an **application group**. Tako deploys and rolls back its services together. Add `x-tako` to an HTTP service to give it routes, replicas and its own readiness checks. Set `sdk: true` on services that need the [Tako SDK](#use-the-tako-sdk-in-compose-services), including workflow workers. Ordinary services such as databases and caches share project networks and volumes.

If you switch a running standalone project to Compose under the same name, plan a maintenance window. An agent crash during that first cutover can interrupt traffic. Keep the previous release available for rollback.

## Configure a stack

Point `[compose].file` at your service definition. Package application files and static configuration in the image. For example, to provide an nginx configuration, put `COPY config/nginx.conf /etc/nginx/nginx.conf` in the service's Dockerfile.

```toml tako.toml
name = "my-stack"

[compose]
file = "compose.yaml"

[envs.production]
servers = ["prod"]
```

Put each app's route beside its Compose service:

```yaml compose.yaml
services:
  web:
    image: ghcr.io/example/web:1
    x-tako:
      envs:
        production:
          route: example.com
  api:
    image: ghcr.io/example/api:1
    x-tako:
      envs:
        production:
          routes: [api.example.com, example.com/api/*]
  redis:
    image: docker.io/library/redis:7-alpine
    volumes: [redis-data:/data]
volumes:
  redis-data:
```

The web and API images must declare their listening port with `EXPOSE`, or the services must declare it with standard Compose `expose` or `ports`. Tako selects a single TCP port from `expose`, then `ports` targets, then image metadata. It never guesses between multiple candidates: use one `expose` entry to select the HTTP port. Host publications are replaced with private loopback ports. There is no `x-tako.port` or Tako health-path setting.

Tako waits for the container's health check when present, then checks the private port. It sends `HEAD /` with `Host: localhost` to plain HTTP apps and accepts any valid HTTP status, including 404 or 405. SDK apps answer an authenticated check. Use `healthcheck` for stricter readiness checks and `depends_on` for startup ordering.

`x-tako` accepts `envs`, `http`, `tcp_port` and `sdk`. `x-tako.envs.<environment>` accepts `route` or `routes` and optional `source_ip`, which inherits the group setting when omitted. Routes use the same host/path syntax as standalone apps, must be literal, and cannot be assigned to two apps in the same group. Unknown `x-tako` fields fail validation. Removing the mapping returns a service to ordinary Compose management.

| `x-tako` contains                                                    | Kind                                                |
| -------------------------------------------------------------------- | --------------------------------------------------- |
| Routes in any environment (including `development`), or `http: true` | HTTP app                                            |
| `sdk: true`, without routes or `http`                                | SDK worker or job                                   |
| `tcp_port: 5432`                                                     | Private TCP service on container port 5432          |
| Nothing (`x-tako: {}` or a bare `x-tako:`)                           | Add routes, `http: true`, `tcp_port` or `sdk: true` |

`http: true` makes an HTTP app without routes: a private backend. Workers have no backend pool, readiness port or development hostname; their containers report their state. An SDK HTTP app with no declared port uses 3000.

Group settings in `tako.toml` include identity, environment/server selection, variables and secrets, certificate provider/credentials, storage bindings and backups. Compose remains authoritative for builds, commands, container environment, health checks, resource limits and replica defaults. The SDK runtime requires `sdk: true`. Automatic scale-to-zero is unavailable for Compose.

A complete runnable [web/API/Redis example](https://github.com/tako-sh/tako/tree/master/examples/compose/web-api-redis) includes the frontend, API, Dockerfile, local routes and persistence verification.

Existing configurations must move their routes from `[envs.*]` into the selected service's `x-tako.envs.*`, remove `[compose].service`, `port`, `health_path` and `health_host`, and declare exposure/readiness through Compose or the image. Deploy with the matching CLI and server versions; protocol v0 does not keep the previous schema.

Tako translates the supported Compose settings into one OCI task per replica. Roka launches each task and manages health checks and restart policies. Tako manages the dependencies between services. The server needs no Docker Engine, Podman or Compose provider. Local development and preview use Docker Compose.

For services with a `build` section, the deploy machine uses the native builder on capable Linux hosts; otherwise it needs Docker Engine with platform-specific image export (API 1.48 or newer) and the Compose plugin. The CLI builds for the target server and ships each distinct built image once. Services with a registry `image` are pulled on the server. A registry-only stack can be packaged without a local Docker daemon.

```bash
tako secret set DATABASE_PASSWORD --env production
tako deploy --env production
tako status --json
tako logs --env production --days 1 --json
```

Use `tako secret set PAYMENT_KEY --env production --service api` to give only `api` the value. Use `tako secret bind PAYMENT_KEY --env production --service worker` to add a second service. Project-wide bindings go to every service, including dependencies. Service bindings are applied after interpolation, so read the variable directly from the target process.

Reference variables and project-wide secrets in service `environment` values, for example `SERVICE_TOKEN: ${SERVICE_TOKEN:?Set SERVICE_TOKEN}`. Production resolves `$NAME`, `${NAME}`, default values, alternatives and required-value expressions using Tako variables and secrets. Interpolation also works in inline config and secret `content`. Nested substitutions are unsupported. Use literal image references, command arguments and health checks. To let a shell inside the container expand a variable, escape the dollar sign as `$$`.

Client controls are reserved: `DOCKER_*`, `COMPOSE_*`, `BUILDX_*`, `BUILDKIT_*`, `EXPERIMENTAL_BUILDKIT_SOURCE_POLICY`, loader variables, `PATH`, `HOME`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, and proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY` and their lowercase forms). The deploy client uses its own builder cache and credentials. For private registry images, configure credentials readable by Skopeo under the server's service account. To configure a container's proxy or CA settings, use explicit service `environment` entries, optionally referencing app variables with different names.

Production skips implicit `.env` files. Declare runtime variables in `environment` and use Tako variables and secrets for interpolation.

The release keeps the service definition and image identities. Move runtime files into the image. Bind mounts, `env_file`, and file-backed runtime configs and secrets are rejected. Use named volumes or tmpfs for writable paths, and environment-backed secrets or inline configs for runtime configuration.

If the runtime cache loses a built service image, Tako restores it from retained image files. Tako can also recover a missing registry image from a pinned digest. It refuses to resolve a mutable tag again during rollback. To use a prebuilt service, set `image` on that service in the Compose file and omit `build`. Use a full `repository@sha256:digest` reference for repeatable pulls. Other services can still build from source in the same deployment.

Tako keeps the unexpanded service template in private release storage. The runtime receives environment values, secrets and configs through a private socket. Restrict access to the service account and its runtime files. Mounted files travel separately from environment variables. Rotating an environment-backed Compose secret or config replaces its consuming services so their mounted files receive the new value.

Local build contexts and additional `service:` contexts are builder inputs. Build-only secrets stay on the client.

### HTTP health checks for JavaScript services

If the runtime image includes `tako.sh` as an installed production dependency,
use its local health check command. For a Bun service:

```yaml
healthcheck:
  test: ["CMD", "bun", "./node_modules/.bin/tako.sh", "healthcheck"]
  interval: 5s
  timeout: 3s
  retries: 10
```

For Node.js 20+, use
`test: ["CMD", "./node_modules/.bin/tako.sh", "healthcheck"]`.
Install the package during the image build and retain it in the runtime image;
these commands run locally without fetching packages. A bundled app without
`node_modules` must include the package separately to use this command.

Pass a URL after `healthcheck` or set `TAKO_HEALTHCHECK_URL` in the service's
`environment`. The default is `http://127.0.0.1:${PORT:-3000}/health`.
`--timeout <ms>` overrides `TAKO_HEALTHCHECK_TIMEOUT_MS`, which defaults to
2000 milliseconds. The command makes one GET request, accepts only HTTP 2xx,
does not follow redirects or read the body, and exits 1 with a short error on
failure. The container engine controls retries and intervals. For an ad hoc check, run
`npx tako.sh healthcheck <url>`.

## Use the Tako SDK in Compose services

A Compose service whose image runs a Tako SDK can use the same app-level features as a standalone [container](/docker/), including secrets, object storage, `tako.dataDir`, channels and workflows. Enable these features with `sdk: true`.

```yaml compose.yaml
services:
  web: # SDK HTTP app
    build: .
    x-tako:
      sdk: true
      envs:
        production:
          route: example.com
  worker: # SDK workflow worker
    build: .
    command: [bun, node_modules/tako.sh/dist/entrypoints/bun-worker.mjs]
    x-tako:
      sdk: true
  grafana: # plain HTTP app
    image: docker.io/grafana/grafana:11
    volumes: [grafana-data:/var/lib/grafana]
    environment:
      GF_SECURITY_ADMIN_PASSWORD: ${GRAFANA_PASSWORD}
    x-tako:
      envs:
        production:
          route: grafana.example.com
  redis: # ordinary service
    image: docker.io/library/redis:7-alpine
    volumes: [redis-data:/data]
volumes:
  redis-data:
  grafana-data:
```

Compose stays in charge of images, commands, environment, replicas and health checks. Tako adds its runtime only to services with `sdk: true`:

| Variable or mount      | Value                                                                                                              |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `TAKO_APP_NAME`        | The group's deployment ID (`<name>/<env>`); in `tako dev`, the dev app name                                        |
| `TAKO_INTERNAL_SOCKET` | `/run/tako/internal.sock`. The group's socket directory is mounted read-only at `/run/tako`.                       |
| `TAKO_BOOTSTRAP_DATA`  | SDK bootstrap data or a reference to its read-only file. The SDK loads the group token, secret names and bindings. |
| `TAKO_DATA_DIR`        | `/tako/data`. The group's app data directory is mounted read-write. The runtime preserves group access.            |
| `TAKO_BUILD`, `ENV`    | Release version and environment                                                                                    |
| `HOST`, `PORT`         | HTTP apps only: `0.0.0.0` and the selected port                                                                    |

Every `x-tako` service, plain ones included, also gets `TAKO_COMPOSE_SERVICE=<service>`. When a service without `sdk: true` uses secrets, channels or workflows, the JavaScript, Go and Rust SDKs fail on first use with an error that names the missing setting. Importing the SDK for utilities still works. `NODE_ENV` is not set; Compose and the image decide it.

A group is one Tako app. All its SDK services share one app name, token, channel store, workflow queue and data directory. An SDK HTTP app with no declared port uses 3000, the SDK default. Its readiness check is the SDK's authenticated `GET /status` on `Host: <app>.tako`, plus any container health check. A service that doesn't answer fails the deploy with `service 'web' is marked sdk: true but didn't answer Tako's SDK health check`.

A deploy fails when an `sdk: true` service sets `TAKO_APP_NAME`, `TAKO_INTERNAL_SOCKET`, `TAKO_BOOTSTRAP_DATA`, `TAKO_DATA_DIR`, `TAKO_BUILD` or `TAKO_COMPOSE_SERVICE` in its own environment, when an SDK HTTP app sets `HOST` or `PORT`, or when a mount overlaps `/run/tako`, `/run/tako-bootstrap.json` or `/tako/data`.

For bootstrap data larger than 60 KiB, Tako mounts a read-only file at `/run/tako-bootstrap.json`. Use a current Tako SDK in the image to read the file.

A new build replaces SDK services so `TAKO_BUILD` stays the same across the group. Rotating a secret replaces each service bound to it, including plain services. To keep a database or cache running during rotation, bind the secret only to the services that use it.

### Channels and workflows

Publish and close channels from any SDK service. Subscribers connect through the route of an SDK HTTP app, which authorizes them; a `/_tako/channels` request on a plain service's route returns 404 with an explanation. Presence and stores build on channels and follow the same rule.

Workflow workers are always-on Compose services running the JavaScript Bun or Node worker, or a Go program that calls `RunWorker`. Tako never spawns workers for a Compose group, so it rejects `run`, `workers`, `concurrency` and worker groups under `[workflows]`. It still honors `[workflows].retention`. Any SDK service can enqueue work before a worker starts because the queue is durable.

Scale workers with `deploy.replicas` or `tako scale --service worker`. In the worker service's Compose `environment`, set `TAKO_WORKFLOW_WORKER` to select a group and `TAKO_WORKER_CONCURRENCY` to a positive integer to override the default of 10 concurrent runs per process. To keep the previous SDK default, set `TAKO_WORKER_CONCURRENCY: "500"` explicitly.

Tako installs the new release's workflow runtime before it starts the release's SDK containers, and stops old workers before their replacements start. The first worker of the current build registers the group's schedules; registrations from other builds are ignored. After a server restart, stored schedules stay current. A group's workflows come from one codebase: with two different codebases, the first registration wins. `tako workflow` commands work against the group.

### Limits

- In production, the SDK uses the group’s private sockets for [hosted databases](/databases/) and [KV stores](/kv/). Every SDK service shares these bindings. Plain services receive neither the credentials nor the sockets.
- Use an object storage binding for deployed services. The development loopback endpoint is only reachable on the host.
- No scale-to-zero or cold starts.
- In `tako dev`, SDK services reach the dev server through a mounted Unix socket. This works with Docker Engine on Linux; Docker Desktop on macOS and Windows may not forward host Unix sockets into its VM.
- Inbound network calls from other apps into a Compose group are unavailable. SDK services can call other apps.
- Backups do not include Compose named volumes.
- `tako.d.ts` is generated for the project, not per service.
- Processes in the container and operators with access to the service account can read bootstrap data. Services receive their bound secrets as environment variables, overriding service variables with the same name. Only mark trusted services with `sdk: true`.

### Migrate an empty `x-tako`

A bare `x-tako: {}` or `x-tako:` is now an error. For a private backend without routes, add `http: true`:

```yaml
services:
  internal-api:
    x-tako:
      http: true
```

## Networking and persistence

Tako replaces Compose port publications. Each HTTP replica gets a private loopback port. Tako handles public HTTPS and routes. Databases, caches, and workers communicate through Compose networks and service names.

Use named volumes for persistent data. The project identity is stable for one app/environment on one server, so new releases reuse the same volumes. Anonymous volumes are rejected in production. If an image declares a volume, mount a named volume there, or explicitly use tmpfs for disposable data. Package read-only files in the image or use inline and environment-backed resources.

Networks, volumes, configs, and secrets are scoped to the app/environment. Tako isolates project bridges from other managed projects. External resources and custom resource names are rejected in production. The runtime creates project-scoped bridges and local named volumes. Driver options and custom IPAM settings are unsupported. Use service names and aliases for discovery.

Named volumes survive deployment, stop/start, rollback, and app deletion. Back them up separately. The runtime has a separate volume store from Docker. When moving a volume, pause writes, export data with the service’s backup tools and verify ownership and data after restoring it.

## Updates and recovery

Tako prepares and pins all images before changing running containers. It compares each service's image configuration and filesystem, plus its resolved Compose configuration, dependency conditions and referenced configuration and secrets. Build attestations and release directory names do not trigger replacements. Unchanged services keep their container IDs, network endpoints, and volumes. Updating a Bun web app therefore leaves unchanged Redis running.

| Service                                      | Default update order                                                     |
| -------------------------------------------- | ------------------------------------------------------------------------ |
| Tako app without writable persistent volumes | Start replacement, verify readiness, switch traffic, drain old container |
| Tako app with writable persistent volumes    | Stop old container before starting its replacement                       |
| Workers and other services                   | Stop old container before starting its replacement                       |

SDK services are replaced on every deploy and every secret change; other services only when they change.

Override the order for a service using standard Compose settings:

```yaml
services:
  worker:
    image: ghcr.io/example/worker:1
    deploy:
      replicas: 2
      update_config:
        order: start-first
        monitor: 5s
```

Use `start-first` only when old and new containers can safely overlap, including access to shared data or job queues. Allocate enough memory for both generations. `monitor` defaults to 5 seconds and supports 0 seconds through 2 minutes. New containers must remain running and pass any container health check for this window; unchanged healthy containers skip it. Tako also checks each app's private connection and stability window before routing to it. Dependencies follow `service_started`, `service_healthy`, and `service_completed_successfully`; unchanged completed jobs are not rerun.

If readiness fails, Tako removes the new containers and restarts any predecessors it stopped. Healthy unchanged containers remain running. Failed recovery is reported as an application error. The active release, routes, replica overrides, stopped state, and encrypted credentials commit together. Tako saves route and source-IP settings with each successful release, so rollback can restore an earlier release's routes. Scoped deployers can only activate the currently provisioned routes and source-IP policies; changing them requires a server administrator. On a server restart, Tako reconciles that committed release, adopts matching containers, and removes abandoned generations. A normal Tako server shutdown leaves production Compose containers running for adoption on startup.

Start-first updates protect traffic through Tako's HTTP ingress. Updates to databases or other dependencies can still cause downtime, and migrations must remain compatible with the versions that overlap. Internal clients using service DNS can see a candidate before Tako admits it to public HTTP routing. Existing requests and server-sent event streams drain for up to 30 seconds; upgraded WebSocket connections do not hold the drain and are closed when the old container stops, so clients need reconnect handling.

## Scale individual services

```bash
# With exactly one HTTP app, --service can be omitted.
tako scale 5 --env production

# Scale a named service without duplicating its dependencies.
tako scale 5 --service api --env production
tako scale 3 --service worker --env production

# Clear that service's override and use its Compose default.
tako scale --service api --reset --env production
```

With multiple HTTP apps, `tako scale` requires `--service`; Tako never chooses an arbitrary app. SDK workers are always scaled with `--service`. `deploy.replicas` supplies each service's default (one when omitted). A successful `tako scale` stores an override for that app, environment, server, and service. Overrides survive deployments, release rollbacks, secret rotation, and server restarts. Changing `deploy.replicas` takes effect for services without an override; use `--reset` to follow the current release's default again. A failed scale restores the previous count and leaves the previous override intact. Removing a service in a successful deployment removes its override; deleting the app clears all overrides.

Scaling or resetting a stopped app or group changes the count used on its next start. It does not resume the app.

Every HTTP replica has an independent health check and routing entry. Tako balances traffic across healthy replicas and drains requests before removing replicas. Scaling `api` to five creates five API containers in the same project; Redis stays at its own count and keeps its existing container and data. Replicas share the service's networks and named volumes. Scale only services whose processes can safely share those resources; a replica count does not configure database replication.

Each target runs its own copy of the entire Compose group. Each Tako app has a configured count of 1–128 replicas; ordinary services support 0–128, and required dependencies must have at least one configured replica. An explicitly stopped app or group runs zero replicas without changing those counts. HTTP scale-to-zero and automatic cold starts are unsupported for Compose.

`tako status --json` identifies the deployment as `kind: "application_group"`. Its `applications` list contains each tagged service's identity (`<group>/<environment>/<service>`), `kind` (`http` or `worker`), `sdk`, state, routes and instances. The `services` field reports runtime containers and `replica_overrides` records overrides. Stopped apps remain in `applications` with `state: "stopped"` and no instances. Human output distinguishes HTTP apps, SDK HTTP apps, SDK workers and ordinary services. Log prefixes include the service name and generation.

Production rejects all user-supplied bind mounts, outside build contexts, `container_name`, `network_mode`, profiles, links, `volumes_from`, shared service namespaces, Compose lifecycle hooks, optional dependencies, and `depends_on.restart`. `update_config` supports `order` and `monitor`; `rollback_config` is unsupported. These restrictions keep replacement and recovery behavior explicit.

Tako rejects `privileged`, added capabilities, devices, host namespaces, custom runtimes, engine socket injection and providers. Production enables `no-new-privileges`. Detached tasks reject `tty: true`, `stdin_open: true`, `init: true` and `mem_swappiness`. Include an init program in your image if your process requires one.

Tako keeps up to 10 MiB per stream by default for stdout and stderr. A log subscription starts with up to the latest 64 KiB from each stream. The supported logging choices are `json-file` and `local` with optional `max-size` capped at 64 MiB per stream, or `none` to disable capture. Health checks support `test`, `disable`, `interval`, `timeout`, `start_period` and `retries`. Builds reject SSH forwarding, entitlements, host networking and cache import/export settings. Compose `include` and `extends` are unsupported.

## Start and stop apps

```bash
# Stop only the API; the frontend and database keep running.
tako stop --service api --env production
tako status --json

# Set the next start's count without resuming the API.
tako scale 3 --service api --env production
tako start --service api --env production

# Stop or start the whole group, including ordinary services.
tako stop --env production
tako start --env production
```

Only services with `x-tako` support individual start and stop. Routes remain configured while an app is stopped, but requests have no backend and do not wake it. Named volumes and configured replica counts are preserved. Stop intent is separate from scaling and survives deployments, rollbacks, and server restarts.

Starting the group resumes its ordinary services and apps, except apps that were individually stopped. Start the group before resuming one of those apps. Explicit stops take precedence over `depends_on`: starting or redeploying a consumer does not resume a stopped dependency or wait for it to become healthy. Consumers must handle that dependency being unavailable.

Deployment, rollback, and deletion apply to the whole group. To remove one service, edit the Compose file and redeploy. To remove the whole deployment, use `tako delete --env production`. Named volumes remain in either case.

## Verify and develop locally

Request the deployed hostname, write a record or upload through the app, deploy again, and confirm that the data remains. Also test a service failure and restore a backup into a separate environment.

Run `tako dev` from the app directory. Tako builds and starts the whole group and waits for Docker health and app HTTP checks. Each HTTP app gets `<service>.<group>.test` (or `<service>.<group>.tako.test`), including apps without public production routes. `sdk: true` services receive the same runtime as in production, with the dev app name and token and a socket under the dev data directory mounted with Docker on Linux; the generated override file references secrets through variables and contains none. Override these names with `x-tako.envs.development.route` or `routes`; development variants keep their own hostnames. Docker Engine and Compose must be available locally; Docker Desktop and the current Docker context are supported. Development runs one replica of each tagged app on its own assigned local port, regardless of production `deploy.replicas` or server-side overrides; other services retain their Compose counts.

Press `r` in the dev session or run `tako dev --restart` after changing the image or Compose configuration. Restart reloads tagged apps and their routes, including development variant hostnames. For live source updates, use a project-local bind mount and a watch command in your Compose service. Development permits writable bind mounts inside the project. Remove these mounts from the production definition. Published ports are replaced with private ingress in both modes.

Stopping the app or shutting down the dev daemon stops its containers and preserves named volumes. Each checkout and dev variant has its own Compose project and default named volumes. Reopening the same checkout and variant reuses that data. A daemon crash can leave containers running; starting the same app again reconciles them. Standalone `docker compose up --build --wait` remains available and uses a separate project and its original port mappings.

## Native private networking

Use `servers = ["east", "west"]` under `[envs.production]` to run the entire group on both servers. Each server rolls out its own replicas and keeps its own named volumes. Check both results with `tako status --json`. A failure on one target can leave its previous version running while another target succeeds.

**Database copies have independent data.** To share one database, put the data stack on one server and deploy the clients to any servers on the same native network in the same environment. Keep separate backups for named volumes.

### Connect Bun to Postgres and Redis

For a Compose group named `data`, set `servers = ["data-a"]` and declare the two private listeners in `compose.yaml`.

```yaml
services:
  postgres:
    image: postgres:17-alpine
    x-tako: { tcp_port: 5432 }
    environment:
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:?}
    healthcheck:
      test: ["CMD", "pg_isready", "-U", "postgres", "-h", "127.0.0.1"]
    volumes: ["pgdata:/var/lib/postgresql/data"]
  redis:
    image: redis:7-alpine
    x-tako: { tcp_port: 6379 }
    command: ["redis-server", "--requirepass", "${REDIS_PASSWORD:?}"]
    volumes: ["redisdata:/data"]
volumes:
  pgdata: {}
  redisdata: {}
```

Bind `POSTGRES_PASSWORD` and `REDIS_PASSWORD` to the projects or services that use them. For a [standalone Bun image](/docker/), list both in `container_options.secret_env` and deploy to `app-b` in the same environment. Use the same connection settings in staging and production.

```ts
import { RedisClient, SQL } from "bun";

const db = new SQL({
  adapter: "postgres",
  hostname: "postgres.internal",
  username: "postgres",
  password: process.env.POSTGRES_PASSWORD!,
  database: "postgres",
});
const url = new URL("redis://redis.internal:6379");
url.password = process.env.REDIS_PASSWORD!;
const redis = new RedisClient(url.href);
const [row] = await db`select 42 as answer`;
await redis.set("answer", String(row.answer));
console.log(await redis.get("answer")); // 42
await db.close();
redis.close();
```

`tcp_port` selects the private and container port (1–65535). It excludes HTTP routes, `http: true` and SDK mode. Use a lowercase service name of up to 63 letters, digits, hyphens and underscores starting with a letter or digit. Add a Compose health check for protocol readiness. Tako checks the private TCP connection and any configured health check.

Use `x-tako: { http: true }` for private HTTP. Check `service_urls` in `tako status --json` for credential-free addresses. Untagged services stay in the project. See [private service addresses](/networks/#use-private-service-addresses) for naming and isolation.

Dependency logs belong to the group and remain available through `tako logs` when individual apps are stopped or the group has no tagged apps. Secret updates refresh running services even when all HTTP apps are paused.
