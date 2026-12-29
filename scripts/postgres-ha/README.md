# PostgreSQL HA for Tako

This opt-in profile creates a fresh PostgreSQL 19 cluster across three Linux hosts. Each host runs separate PostgreSQL/Patroni, etcd and HAProxy containers. Patroni requires a synchronous standby. With only one surviving database node, writes wait. The local router sends new connections to the primary using verified TLS. Clients must reconnect after failover.

Use three Tako hosts with distinct WireGuard IPv6 addresses, synchronized clocks and encrypted persistent storage. The runtime publishes peer ports 9854–9857 on WireGuard and the local writer router on loopback port 15432. Reserve space for WAL during S3 outages. This profile uses the rootless Tako runtime and pinned upstream images.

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
python3 scripts/postgres-ha/prepare.py /secure/cluster fd00::11 fd00::12 fd00::13 --s3 /secure/s3.conf
```

Keep the authority directory offline. Back up the generated bundles, including the repository cipher key, separately from S3. Certificates last one year. Renew them before expiry. Copy only the matching node directory to `/etc/tako/postgres-ha` on each host. Set ownership of the bundle and contents to `tako:tako` with directory mode 0700 and file mode 0600. Keep the parent directory root-owned.

Run the following from the bundle as the `tako` service user.

1. Run `sh manage.sh init` once on each host to start three etcd voters.
2. Run `sh manage.sh seed` once on **node 1 only**. It creates the database and backup stanza and then restarts without bootstrap authority.
3. Run `sh manage.sh start` on nodes 2 and 3. Confirm two streaming replicas with `sh manage.sh check` and run `sh manage.sh full` on the writer.

On each host, run `sh scripts/postgres-ha/install-units.sh` as root from a trusted checkout. It installs a boot service, an agent drop-in for the local writer URL, and systemd backup timers. Install PostgreSQL 19 client tools for logical backups. Restart `tako-agent` on all three nodes before creating databases and test a fresh connection.

Keep both entries in `server.env` private. The agent publishes encrypted, environment-specific grants to the synchronous writer. Proxies use the read-only `tako_sql_gateway` login and need the matching grant key to open a database. A deploy records the other two verified server IDs with each remote SQL binding. Only an administrator can change those destinations.

To test the data path, deploy a client to a different server from its database home. Stop the home and open a fresh connection from the client. Verify a committed write and a new insert. Restore the home before testing the next failure. Existing sessions through the failed host must reconnect. Database administration and logical backup jobs still require the home. Cluster WAL archiving and physical backups use the writer.

The writer backs up at 02:05 UTC, full on Sundays and incremental otherwise. WAL archiving runs continuously. Three full backups and dependent increments are retained. Monitor timer failures, backup age, replication lag and WAL disk space. Run a missed backup on the current writer. The runtime reports health and resource usage for each component.

An existing single writer requires a separate cutover. Rehearse restoration into a new cluster, fence writes, capture the final databases and roles, verify grants and data, then switch the administrator URL. Keep the old writer fenced until verification completes.

## Recovery and replacement

For a time-based restore, use a separate host with a fresh copy of the matching bundle and an empty recovery volume. Use the backup label from `pgbackrest --stanza=tako info` and a timestamp with an explicit zone. The restored instance accepts local sockets only and cannot archive into the live repository.

```sh
id=$(sh manage.sh recover 20261201-020500F '2026-12-01 04:00:00+00')
tako-runtime runtime-ctl exec "$id" psql -XAtqc 'select pg_is_in_recovery()'
```

Wait for recovery to finish and check application data before exporting it. Never seed a replacement into an existing DCS. For a patch upgrade, replace one standby at a time. Use `tako-runtime runtime-ctl list` to identify the task, `stop ID` and `remove ID` to retire that task while keeping its volume, then `sh manage.sh start` to apply the pinned version. Verify streaming catch-up before continuing. Switch the leader with `patronictl switchover` before replacing the former primary. Plan major upgrades separately. Never delete a volume to fix a startup failure.

Run `TAKO_TEST_SQL_GATEWAY=1 python3 scripts/postgres-ha/drill.py` on a disposable Linux Docker host with Bun and Cargo to test full and incremental backups, replica replacement, writer-host loss and routed writes. The gateway test commits through the app protocol, waits for the failed connection to close, then reconnects through an alternate gateway, checks the write and verifies revocation. The drill restores the increment through the promotion to a timestamp between two commits, verifies both sides of the cutoff and checks that the live database is unaffected. It uses loopback addresses on one machine. The [image integration suite](https://github.com/tako-sh/postgres/blob/master/integration.py) also exercises recovery across a promotion.
