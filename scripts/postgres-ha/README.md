# PostgreSQL HA for Tako

This opt-in profile creates a fresh PostgreSQL 19 cluster across three Linux hosts. Each host runs separate PostgreSQL/Patroni, etcd and HAProxy containers. Patroni requires a synchronous standby. With only one surviving database node, writes wait. The local router sends new connections to the primary using verified TLS. Clients must reconnect after failover.

Use three private IPv4 addresses on a trusted, firewalled network. Allow TCP 2379, 2380, 5432 and 8008 only between these hosts. Keep the local TCP 15432 listener private. Use encrypted persistent storage, synchronized clocks, Docker Compose v2 and cron. Reserve space for WAL during S3 outages. This profile uses host networking and pinned images.

## Start a new cluster

From a secure machine with Python 3.10+ and OpenSSL, write a private mode 0600 file with the pgBackRest S3 options. Use a dedicated bucket or restricted credentials. Require normal HTTPS certificate verification.

```ini
repo1-s3-region=us-east-1
repo1-s3-endpoint=s3.us-east-1.amazonaws.com
repo1-s3-bucket=my-private-bucket
repo1-s3-key=...
repo1-s3-key-secret=...
```

```sh
python3 scripts/postgres-ha/prepare.py /secure/cluster 10.1.0.11 10.1.0.12 10.1.0.13 --s3 /secure/s3.conf
```

Keep the authority directory offline. Back up the generated bundles, including the repository cipher key, separately from S3. Certificates last one year. Renew them before expiry. Copy only the matching node directory to each host, including its hidden `.env`. Keep the bundle root-owned, mode 0700, outside the repository. Use a simple path such as `/etc/tako/postgres-ha`.

From that directory as root, run these steps in order.

1. Run `sh manage.sh init` once on **each** host. This prepares private keys for container UID 999 and starts three etcd voters.
2. Run `sh manage.sh seed` on **node 1 only**. It creates the database and backup stanza, then restarts without bootstrap authority.
3. Run `sh manage.sh start` on nodes 2 and 3. Run `sh manage.sh check` to confirm two streaming replicas and a working archive. Issue `sh manage.sh full` on the current primary.
4. Run `sh manage.sh schedule` on all three hosts. This writes `/etc/cron.d/tako-postgres`. The current primary backs up at 02:05 local time, full on Sundays and incremental otherwise. WAL archiving runs continuously. Three full backups and their dependent increments are retained. Monitor cron errors, backup age, replication lag and WAL disk space.
5. On a co-located Tako host, add `EnvironmentFile=/etc/tako/postgres-ha/server.env` under `[Service]` in systemd drop-ins for both Tako server units. Install PostgreSQL 19 client tools for logical backups. Reload systemd and restart Tako before creating databases. Test a fresh connection. Keep `server.env` private.

The scheduled inventory refresh shares service names, container IDs and PIDs locally through `/run/tako-postgres/containers`. Tako checks cgroup membership before reading counters. No Docker socket is mounted in the database or exposed to Tako.

An existing single writer requires a separate cutover. Rehearse restoration into a new cluster, fence writes, capture the final databases and roles, verify grants and data, then switch the administrator URL. Keep the old writer fenced until verification completes.

## Recovery and replacement

For a time-based restore, use a separate host with a fresh copy of the matching bundle and an empty recovery volume. Use the backup label from `pgbackrest --stanza=tako info` and a timestamp with an explicit zone. The restored instance accepts local sockets only and cannot archive into the live repository.

```sh
BACKUP=20261201-020500F TARGET="2026-12-01 04:00:00+00" docker compose up -d recovery
docker compose exec -T recovery psql -XAtqc 'select pg_is_in_recovery()'
```

Wait for recovery to finish and check application data before exporting it. Never seed a replacement into an existing DCS. For a patch upgrade, update the pinned image in each bundle, replace one standby at a time with `sh manage.sh start`, and verify streaming catch-up before continuing. Switch the leader with `patronictl switchover` before replacing the former primary. Plan major upgrades separately. Never delete a volume to fix a startup failure.

Run `python3 scripts/postgres-ha/drill.py` on a disposable Linux Docker host with Bun to test the generated bundles, backups, replica replacement, full writer-host loss and routed writes. The drill uses loopback addresses on one machine. The [image integration suite](https://github.com/tako-sh/postgres/blob/master/integration.py) also exercises recovery across a promotion.
