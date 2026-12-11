# Compose service updates

Tako owns the deployment transaction and HTTP routing. Docker Compose continues
to validate the project and create regular containers, networks, and volumes.
Development continues to use ordinary `compose up`; production uses the service
update planner below.

## Invariants

- The project, networks, and named volumes belong to the app/environment, never
  to an HTTP instance or release. Retiring an HTTP instance cannot stop a stack.
- An immutable service generation is identified by the resolved container
  configuration, dependency conditions, and image runtime contents. Build paths,
  release tags, replica count, and update policy are not container configuration.
  Secrets participate in the fingerprint but are never written to generated files or deployment records.
- Each replica has a stable slot. An unchanged healthy container keeps its ID,
  endpoint, and data across deployment and server restart.
- Every service with `x-tako` is a Tako app; untagged services remain Docker services.
  Routes in any environment or `http: true` make an HTTP app with a backend pool;
  `sdk: true` alone makes an SDK worker or job. The project is an application
  group, and routes select the group plus app service.
- `sdk: true` services receive the group's SDK runtime after fingerprinting:
  identity, envelope, pinned socket mount and data mount. The envelope digest,
  build and mounts join their fingerprints, so only they are replaced on every
  deploy and secret change. The envelope reaches Docker on stdin; development
  overrides reference it through a client-only variable.
- A tagged stateless app defaults to start-first. Other services
  and services with writable persistent volumes default to stop-first.
  `deploy.update_config.order` may explicitly allow or prevent overlap.
- New containers must pass Docker readiness. Every HTTP app must also accept
  a connection on its private port and pass stability checks before routes change;
  SDK HTTP apps must answer the authenticated SDK `/status` check.
  Ports come from Compose expose/ports or image EXPOSE; no HTTP path is assumed.
- Read x-tako metadata from captured source before normalization: Docker removes
  service extensions from config output. Compare it with release metadata.
  Route-only changes do not participate in container fingerprints.
- The old HTTP instance drains only after the replacement is in routing.
- Rollback stops newly introduced containers and restarts stopped predecessors
  using their original dependency graph and readiness conditions;
  it never restores database contents. An unchanged dependency stays running.
- A durable pending marker precedes container changes. The active release,
  routes, replica overrides, and encrypted credentials commit in one server state transaction. Recovery
  reconciles the committed release, then removes abandoned generations.
- Cleanup uses exact owned container IDs and labels, never an interpolated
  failed Compose file. Referenced release files remain protected from pruning.

## Container creation

Image preparation uses temporary tags unique to each attempt, including when
the Compose file declares an image name for a build. It pins the inspected image
runtime contents before discarding those tags, so concurrent preparations cannot
exchange images. Creation pins the exact inspected image ID. The first successful
preparation of a release is published atomically and cannot be replaced by a
retry. Later preparations reuse it; changed sources or images require a new
release. The override contains only generated names and stays outside build
contexts, preserving identical-build caching and service identity.

Production renders a single resolved service under an internal generation name,
with its original network aliases and stable resource names. It passes this
model to `compose create` and `compose start` through stdin. Compose start also
injects environment-backed secrets and configs. This preserves normal Compose
restart/resource/health settings and allows the old and new generations to
coexist. Resolved models stay in memory; literal dollar signs must survive the second Compose parse.

Container labels record only app ownership, original service name, replica slot,
configuration fingerprint, dependency conditions, and source release directory.
They allow discovery after process termination without relying on an in-memory
process handle.

The planner evaluates dependency ordering and readiness conditions before
starting consumers. Jobs required to complete successfully are treated as jobs,
not long-running HTTP instances. Every HTTP replica gets its own loopback port,
logical instance, readiness checks, and routing entry. The HTTP service supports
1–128 replicas; other services support 0–128 subject to dependency checks.

Compose `deploy.replicas` is the default, with one when omitted. Per-service CLI
overrides live in app state and survive deploys, rollbacks, and restarts. Reset
removes an override and reconciles the current release default. A successful
release removes overrides for services it no longer defines. Override changes
use the same pending marker, readiness, durable commit, and draining boundary as
release changes; failures preserve previous desired counts. Scale counts never
participate in generation fingerprints, so retained slots keep their containers.

## Failure boundaries

| Interruption                                      | Recovery                                                   |
| ------------------------------------------------- | ---------------------------------------------------------- |
| Before pending marker                             | No containers changed                                      |
| After container creation, before readiness        | Reconcile committed release; remove candidates             |
| After stop-first predecessor stops                | Restart matching committed generation before cleanup       |
| After readiness, before durable commit            | Previous release remains authoritative                     |
| After durable commit, before route switch/cleanup | New release is authoritative; adopt its healthy containers |
| First deployment interrupted before commit        | Remove that pending project's containers; preserve volumes |

The availability contract covers Tako's HTTP ingress during compatible
start-first updates. Changes to dependencies, exclusive data access, incompatible
migrations, direct internal DNS clients, and connections exceeding the drain
deadline require separate application handling.

## Verification

Test planning independently from Docker: image/config identity, secret changes,
dependency cycles/conditions, replicas, update policy, and unsupported sharing.
Use real Docker tests for unchanged IDs, restart policies, aliases, volumes,
literal environment values, stop-first recovery, interrupted generations, and
per-container cleanup. Exercise the installed server with continuous HTTP
requests during successful and failed Bun updates, Redis identity/persistence,
secret rotation, rollback, and server restart. Run the required native deployment
and CLI regression suites after integrating the lifecycle changes.
