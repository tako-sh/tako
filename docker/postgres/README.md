# Tako PostgreSQL

PostgreSQL 19 for Linux amd64 and arm64, with Patroni 5 for automatic failover, pgBackRest for S3 backups and point-in-time recovery, and pg_stat_statements for query statistics.

```sh
docker pull ghcr.io/tako-sh/postgres:19
```

Use `:19` to try the latest release. For production, [verify and pin the image digest](#release-and-upgrade). Start with the [three-member Compose example](example/compose.yml) or follow the [deployment guide](#deploy) for independent hosts.

The image uses upstream PGDG packages on Ubuntu 26.04 LTS. Patroni runs as `postgres` under tini and manages the database lifecycle. Supply configuration at runtime and run etcd, routing and connection pooling separately. The Docker Official Image's `POSTGRES_*` variables and `docker-entrypoint-initdb.d` scripts have no effect.

## Try it locally

Use Linux, Docker Engine 28+, Compose 2.40+ and Python 3.10+. From `docker/postgres`, test the published image.

```sh
export IMAGE=ghcr.io/tako-sh/postgres:19
python3 integration.py
```

To test local changes, set `export IMAGE=tako-postgres:test` and run `docker build --pull -t "$IMAGE" .` before starting the test.

The test creates a disposable project with three database members, three etcd voters and a TLS S3 emulator. It tests restart, loss of a standby and then the writer with their respective voters, synchronous commit blocking, former writer rejoin and recovery across promotion. The 60-second deadline ends when a retrying multi-host client confirms a write. See `results/results.json` for timings, image size and cgroup memory including cache, and `results/packages.tsv` for the package inventory.

The [Compose example](example/compose.yml) is the test fixture. The image contains only the database stack. To keep a lab running, use a fresh Compose project. It generates seven-day certificates and random credentials once. No ports are published.

```sh
export COMPOSE_PROJECT_NAME=tako-pg-lab COMPOSE_FILE=example/compose.yml
docker compose run --rm --no-deps prepare
TAKO_PG_CONFIG=bootstrap.yml docker compose up --wait --wait-timeout 75 store etcd1 etcd2 etcd3 pg1
docker compose exec pg1 pgbackrest --stanza=tako stanza-create
docker compose up -d pg1 pg2 pg3    # recreate pg1 without bootstrap
docker compose exec pg2 patronictl -c /etc/patroni/patroni.yml list
# Wait for one leader and two streaming quorum standbys.
docker compose exec pg2 psql 'host=pg1,pg2,pg3 user=postgres dbname=postgres target_session_attrs=read-write sslmode=verify-full sslrootcert=/etc/patroni/ca.crt passfile=/etc/patroni/client.pgpass connect_timeout=2'
```

Run `CREATE EXTENSION IF NOT EXISTS pg_stat_statements;` in each database that needs statistics. Restrict access to query text. To destroy **only this lab**, run `docker compose --profile tools down -v` in the same shell.

## Deploy

- Place one always-on member and one **separate** etcd voter per independent host. Give each its own durable disk and stable private DNS. Secure etcd clients and peers with mutual TLS, restrict access to the cluster's keyspace and back up etcd separately. Keep pools and routers external.
- Adapt [patroni.yml](example/patroni.yml) and [pgbackrest.conf](example/pgbackrest.conf). Render placeholders with your secret manager. Use distinct trust roots for management, etcd and object storage, and certificates valid for each advertised name. Mount configuration and keys read-only, owned by UID/GID 999 with mode 0600. Restrict SQL 5432, management 8008 and etcd 2379/2380 to authorized private paths. The lab shares a temporary CA.
- Bind a dedicated filesystem at `/var/lib/postgresql` with Docker's `--mount type=bind`. Check the mount, member identity, PG_VERSION and system identifier before restarting. Stop on missing or mismatched storage. Keep PGDATA at `/var/lib/postgresql/19/docker`. Allow writes to `/run/postgresql`, `/tmp`, and pgBackRest log and spool paths. Use at least 256 MiB of shared memory and allow 90 seconds after SIGTERM.
- For a **new** cluster only, append [bootstrap.yml](example/bootstrap.yml) to the first member's configuration once. Remove the bootstrap block after initialization. Use `patronictl edit-config` for later cluster-wide changes. The example starts with 512 MiB shared buffers, 4 MiB per sort or hash and 80 connections on a shared 4–8 GiB host. Budget for concurrent operations, backups and filesystem cache.
- Require tested watchdog or infrastructure fencing before enabling automatic promotion in production. Verify power loss, network partitions, clock skew, volume mapping, client routing, real S3 and restores on three independent hosts and Tako's runtime. A single Docker host only simulates process loss.

## Failover and writes

With strict quorum replication a normal synchronous commit waits for a durable flush on one standby. Writes wait when both standbys disappear. Leave `synchronous_standby_names` to Patroni. Sessions can weaken this guarantee by changing `synchronous_commit`. Keep it on and audit application settings.

Use a dedicated application role with the multi-host connection pattern above. For a proxy, check Patroni's authenticated HTTPS `/primary` with a client certificate. Only HTTP 200 identifies the writer. `pg_isready` checks local availability. Reconnect after errors and reconcile ambiguous commits by operation ID before retrying. Fence the old writer, let Patroni rewind it, and verify it has rejoined as a streaming standby before returning it to service.

## Back up and recover

Use an independent S3 bucket, verified TLS, a unique prefix per cluster and credentials scoped to that prefix. Protect the repository cipher key separately. For AWS, replace the lab endpoint, region, port and CA settings. Initialize the stanza once. Run a single external scheduler that checks `/primary` before each job. For example, take a full backup on Sunday and incrementals on other days. The example retains three full chains.

```sh
# Run as postgres on the current primary.
pgbackrest --stanza=tako check
pgbackrest --stanza=tako --type=full backup
pgbackrest --stanza=tako --type=incr backup
pgbackrest --stanza=tako verify
pgbackrest --stanza=tako info
```

WAL ships continuously. A 60-second archive timeout trades additional segments on quiet clusters for shorter waits. Monitor actual archive lag, failed uploads, backup age, disk space, replication lag and slot growth. The timeout cannot guarantee an S3 recovery point.

For a lab restore, choose a backup completed before the target and include its timezone. Always use a fresh volume. [restore.sh](example/restore.sh) restores the **whole cluster**, follows the latest timeline, disables archiving and listens on a local socket only.

```sh
export BACKUP='replace-with-incremental-label' TARGET='2026-12-28 15:00:00+00'
docker compose up -d restore
docker compose exec restore psql -c 'SELECT pg_is_in_recovery()'
```

For production, isolate the target from live members and etcd, mount read-only repository credentials and verify the recovered rows before cutover. Use a new scope, repository prefix and credentials for a new writable cluster.

## Release and upgrade

The [workflow](../../.github/workflows/postgres.yml) tests both native architectures on PRs, weekly and before release. Review Renovate PRs and the full Trivy reports. Fixable high or critical findings block checks. Any remaining critical finding blocks publication. After review, tag a commit on master with the matching PostgreSQL version and a new revision, for example `postgres-19.0-r2`. The release stages the tested images, attests their SPDX SBOMs and the multi-platform manifest, then publishes the immutable `19.0-r2` tag on GHCR. Pin the digest from the job summary.

The `19` alias advances only to a higher PostgreSQL minor version or a higher revision of the same minor. A late release keeps its own tag. If the registry lookup fails or the platform labels disagree, the workflow stops before updating the release tags.

```sh
image=ghcr.io/tako-sh/postgres
docker pull "$image@$DIGEST"
gh attestation verify "oci://$image@$DIGEST" --repo tako-sh/tako
gh attestation verify "oci://$image@$PLATFORM_DIGEST" --repo tako-sh/tako --predicate-type https://spdx.dev/Document/v2.3
```

Back up first. Update one replica at a time, verify streaming and catch-up, run `patronictl -c /etc/patroni/patroni.yml switchover tako`, then update the former writer. To roll back a compatible patch, repeat with the previous digest. For incompatible changes restore to a new cluster. PostgreSQL major upgrades require an explicit migration.

The base digest and direct package versions are pinned. Builds apply signed Ubuntu updates to the base packages. See `results/packages.tsv` for exact versions and the [Ubuntu image notices](https://hub.docker.com/_/ubuntu) and `/usr/share/doc/<package>/copyright` for licenses.
