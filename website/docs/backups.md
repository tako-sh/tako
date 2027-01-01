---
title: "Backups"
description: "Recover hosted PostgreSQL databases and KV stores from their latest confirmed backups."
---

Hosted databases and KV stores use [network storage](/storage/#network-storage) by default. Application file bindings and separately operated broker snapshots have their own access settings.

| Data                                                   | Protection                                         | Configure                                             |
| ------------------------------------------------------ | -------------------------------------------------- | ----------------------------------------------------- |
| [Hosted databases](/databases/) | Latest confirmed encrypted PostgreSQL dump | Network bucket or `[db.<name>].backup` |
| [KV stores](/kv/)                                      | Latest confirmed encrypted snapshot         | Network bucket or `[kv.<name>].backup` |
| [Workflow history](/workflows/#storage-and-multiple-servers) | Replication and optional encrypted snapshots | [Broker recovery](#recover-broker-history) |
| Files in `TAKO_DATA_DIR` and `TAKO_SHARED_DATA_DIR`    | Copy them yourself or use S3 [storage](/storage/). | —                                                     |
| Compose named volumes, external databases, S3 contents | Protect separately                                 | —                                                     |
| Network membership, shared secrets, device keys        | Protect separately                                 | —                                                     |

Use [release rollback](/operations/#logs-and-releases) to recover code and a backup to recover data.

## Back up hosted databases

To choose a different bucket for an environment, set `backup.storage` and deploy. The following override assumes a resource called `private_backups`.

```toml
[envs.production]
db = { main = "main" }
backup = { storage = "private_backups" }
```

```bash
tako db backup main
tako db backups main --json
```

`backup` saves a full encrypted PostgreSQL dump. `backups` reports the latest confirmed snapshot. Configure pgBackRest separately for cluster-level timestamp recovery.

For an independent copy use [`tako db export`](/databases/#import-and-export). Protect the unencrypted PostgreSQL dump. [Channel replay and Store invalidations](/channels/#deploy-replay-storage) live in JetStream and are outside the PostgreSQL backup and restore scope.

## Configure the destination

Skip this section to use the network bucket.

```toml
[envs.production]
backup = { storage = "private_backups" }

[storages.private_backups]
provider = "s3"
bucket = "app-backups"
endpoint = "https://s3.example.com"
region = "auto"
```

```bash
tako storage credentials private_backups --env production
tako deploy --env production
```

The environment's `backup.storage` is the default destination of every hosted database and KV store it binds; `[db.<name>].backup` and `[kv.<name>].backup` override it for one. The destination must be private S3-compatible storage without `public_base_url`. A backup-only storage resource is not exposed through `tako.storages` unless separately bound to the app. Keep the storage credentials: the server cannot reach its backups without them.

## Files in the data directories

`TAKO_DATA_DIR` is private to an app/environment. `TAKO_SHARED_DATA_DIR` is shared by apps on one server, including different environments on that server. Both are local disk, not network filesystems. Tako does not back up, discover, or capture anything in them: files there, including database files, are lost with the server. Copy them yourself if they must survive, or keep them in a hosted database or an object storage bucket.

Apps retain separate Unix users. Tako grants shared-directory access through their common group; apps must create shared files and directories writable by that group. Never put app-private secrets in the shared directory.

## Recover on a fresh server

If the entire broker was lost, [recover broker history](#recover-broker-history) before deploying apps and follow the [KV recovery procedure for total broker loss](/kv/#recover-after-total-broker-loss).

Before moving a database or KV store, check that every environment that binds it uses the same backup destination. An environment without an override uses network storage. If the original server cannot confirm the destination and the buckets differ, restore stops. Verify which bucket holds the latest backup and set the store’s `backup` override accordingly.

1. Enroll the replacement server in the network. Restore access to the app's backup configuration and storage credentials.
2. Recover each hosted database with `tako db restore <name> --server <new-server>`, and each KV store with `tako kv restore <name> --server <new-server>`. Each keeps its name and points its network record at the new server. Restore requires a confirmed backup. If the broker still has quorum, deployed apps with valid grants may still have access to the namespace. Avoid deleting the record while recovering the administrative server.
3. Deploy the app to the replacement server.
4. Verify known records and app behavior before sending traffic to the replacement.

## Know the limits

Databases and KV stores have independent backup histories. Coordinate writes when a consistent application snapshot spans multiple stores.

## Verify recovery

Inspect `tako db status --json`, `tako kv status --json`, and app logs, request the app, and check known records. Test recovery before depending on it. See [backup troubleshooting](/troubleshooting/#backups-fail) for setup and credential failures.

## Container data

Standalone container releases mount private app data at `/tako/data` by default and shared data at `/tako/shared-data`. Compose services receive the managed shared mount and `TAKO_SHARED_DATA_DIR`. Neither these mounts nor named volumes are backed up by Tako. Hosted [databases](/databases/) and [KV stores](/kv/) use their own backup settings, including when bound to SDK-enabled containers.

## Recover broker history

Use [scripts/broker-recovery.py](https://github.com/tako-sh/tako/blob/next/scripts/broker-recovery.py) on one broker host. It snapshots each workflow and durable channel stream and the project catalog that maps each deployment to its history. It validates every NATS archive before publishing one encrypted restic snapshot. The tool excludes KV stores and grants, Raft membership, device credentials, live presence and ephemeral events.

Run as the service account with Python 3, restic and the installed NATS client. Put the restic password file and repository credentials outside the data directory. Keep a separate copy of the password. Use a private, encrypted temporary filesystem with space for the uncompressed history. Set `config` to the current generation’s private `server.conf` under the network directory, and `network` to its 32-character network ID.

```bash
export RESTIC_REPOSITORY=s3:s3.amazonaws.com/my-private-bucket/broker
export RESTIC_PASSWORD_FILE=/run/secrets/restic-password
export PATH="/usr/local/libexec/tako:$PATH"
restic init  # only for a new repository
python3 scripts/broker-recovery.py backup --network "$network" --config "$config"
restic snapshots --tag "tako-broker-$network"
```

Schedule backup on one replica. Retry if the project catalog or stream list changes during backup. Take a new backup if your previous snapshots lack the project catalog. Restore rejects those snapshots because it cannot reconnect the streams to their deployments.

Monitor exits and test a restore before relying on it. Streams have independent snapshot times. A disaster can lose changes after each snapshot. Reconcile external effects with idempotency keys before restarting workers.

For total data loss, first fence the original cluster and stop all writers, workers and channel clients. Recover workspace membership separately. Bring up an empty broker for the same network with fresh credentials. Keep applications offline throughout recovery. Use the **destination** configuration and an explicit snapshot ID.

```bash
python3 scripts/broker-recovery.py restore --offline --network "$network" \
  --config "$destination_config" --snapshot "$snapshot_id"
```

The restore verifies the repository data, checks each stream’s message count and sequence range, and waits for the new replicas. It restores the project catalog last. Old channel cursors expire so clients reload authoritative state. If a restore stops partway through, keep applications offline and retry against a fresh empty broker. Restore databases separately and [rebuild missing KV stores](/kv/#recover-after-total-broker-loss) with `tako kv restore <name> --after-broker-loss`. Verify a known workflow run through its project and check application state before resuming traffic.
