---
title: Servers
description: "Enroll Tako network servers, select deployment targets, and maintain the service."
---

A server is a Linux host running Tako Server. [Native networks](/networks/) enroll servers and devices with their own keys, resolve trusted membership, and manage apps over pinned HTTPS. Start there for the create, server-add, and environment-selection workflow.

## Server Setup

Install the server on a Linux host with glibc and systemd, using x86_64 or ARM64. Alpine/musl and OpenRC hosts are not supported.

Tako can be installed and run without Python on the server. For hosted downloads, the installer uses OpenSSL 3.5 or newer to verify both the RSA and ML-DSA-65 signatures. Check support with `openssl list -signature-algorithms | grep -i ML-DSA-65`.

Tako uses Roka to launch rootless containers. The deploy machine handles builds. The server uses Skopeo to fetch registry images and Netavark, Aardvark DNS and slirp4netns for rootless networking. The runtime launches [PostgreSQL](/databases/#choose-a-postgresql-server), NATS broker replicas and [image workers](/images/#on-demand-workers-and-cache) on demand. PostgreSQL and NATS keep data in private volumes. Image workers start on cache misses, run without network access and stop after five idle minutes. Only server peers on the WireGuard network can reach the broker ports.

On a fresh server that will only run uploaded images, set `TAKO_REGISTRY_PULLS=0` in the installer's environment to skip installing Skopeo. Refreshes preserve this choice. Keep `/usr/bin/skopeo` available for registry pulls, including PostgreSQL, NATS, image workers and Compose services. To enable automatic installation again, rerun the installer with `TAKO_REGISTRY_PULLS=1`. The installer leaves existing packages in place.

The installer checks cgroup v2 and requires at least 65,536 subordinate UIDs and 65,536 subordinate GIDs for the service account. It enables lingering and delegates CPU, memory and process limits to the account's systemd user manager. Keep the user manager running when nobody is logged in.

The signed server archive includes Roka v0.1.1. It needs delegated cgroup v2 controllers, `cgroup.kill`, rootless OverlayFS and Linux support for `clone3` into a cgroup, pidfds and `mount_setattr`. The service checks delegation and its compiled policy before startup.

Run `roka-runtime runtime-ctl check` as the service account to check that Roka is ready for new tasks.

Use a fresh host when moving from Tako's previous OCI runtime to Roka. Preserve your workload data before replacing a server.

Run the installer on the server.

```bash
curl -fsSL https://tako.sh/install-server.sh | sudo sh
```

It creates the service user, installs verified binaries and native network components, and starts a pairing listener on the configured HTTPS port. Copy the one-time token from the host terminal. An unclaimed token expires after 10 minutes. Rerun the same installer to rotate it. Reinstalling within the current enrollment format preserves the host's keys, membership, apps, and data.

The default endpoint uses the IP address selected by the host's route to the internet. For a server behind NAT, set the reachable HTTPS hostname and port and the WireGuard peer IP and UDP port. Configure the provider and guest firewalls and port forwarding accordingly. This example listens on TCP 8080 and 8443, advertises external HTTPS on TCP 443, and uses UDP 51821 for WireGuard.

```bash
curl -fsSL https://tako.sh/install-server.sh | sudo env \
  TAKO_PAIRING_ENDPOINT=edge.example.com:443 \
  TAKO_ADVERTISED_HTTPS_PORT=443 \
  TAKO_WIREGUARD_ENDPOINT=203.0.113.10:51821 \
  sh -s -- --http-port 8080 --https-port 8443
```

Replace the example addresses with your own. Once enrolled, peers contact the advertised IP for WireGuard and signed HTTPS management. Use brackets around IPv6 addresses with a port. Set `TAKO_SSH_PORT` if your server’s SSH listener uses a port other than 22.

The service account owns the runtime and its private control socket. Each app and environment has its own persistent data directory. The server keeps release metadata outside the containers and mounts a private socket directory into SDK-enabled containers. The socket identifies the app and environment for requests. Image decoding runs under a separate unprivileged account with bounded resources.

Production isolation requires cgroup v2 with CPU, memory, and process controllers. Each standalone HTTP, worker or release hook container is limited to 2 GiB of memory, two CPUs, and 512 processes. Compose services use the limits in their service definitions. An existing workload keeps the limits it started with. Verify the replacement containers after changing limits.

## Add A Server

On your workstation, create a network once, then paste the installer token at the prompt.

```bash
tako network create production
tako network server add --network production --name edge
tako network sync production
tako status --network production --json
```

A full client selects the network by local alias or ID. With one local network, selection is automatic. With several, the CLI prompts or requires `--network` in automation. The token carries a reachable address and host certificate pin. The workstation verifies the TLS peer before sending the secret. The host generates its private keys locally and proves possession. For the first server the workstation supplies the network authority. Later additions also obtain approval through the active network.

If pairing is interrupted, run `tako network server add --network production --name edge --resume` on the original workstation, using the original network and server name. Once a workstation claims the host, reinstall preserves that claim. If the CLI reports completed admission and pending readiness, check the configured HTTPS port and the host services with `systemctl status tako-pairing-complete tako-network-agent tako-agent tako-proxy`, then run the sync and status commands again.

### Install directly on the server

For an image build or a stopped bootstrap installation:

```bash
curl -fsSL https://tako.sh/install-server.sh | sudo env TAKO_RESTART_SERVICE=0 sh
```

Run the live installer on each deployed machine so it creates its own pairing identity and token. The stopped installer removes default SSH host keys created by its own package installation on an offline image and preserves pre-existing administrator keys. When building from an image that already contains SSH host keys, use your distribution’s image finalization step so clones generate independent host keys. For unattended live provisioning, set `TAKO_PAIRING_TOKEN_FILE` to a new file in a root-owned directory. The installer creates it with mode 0600. Transfer its contents through your secret handoff mechanism, supply the token on stdin, and discard the file after pairing.

```bash
# Server
curl -fsSL https://tako.sh/install-server.sh | sudo env TAKO_PAIRING_TOKEN_FILE=/run/tako-pairing.token sh
# Workstation, using its protected copy
tako network server add --network production --name edge --token-stdin < pairing.token
```

### Connect to Tako Console

In **Servers**, add a server or select **Connect server**. Run the command shown once on that Linux host. The installer needs root access. The `-s --` passes the following arguments to the script.

```bash
curl -fsSL https://tako.sh/install | sudo sh -s -- --token 'tako_enroll_…'
```

The token identifies a single server record and expires after ten minutes. Keep the command private. Shell history, process listings and sudo logs may record arguments. For automation, inject `TAKO_ENROLL_TOKEN` into the root installer's environment from a secret manager and omit `--token`. Use **Regenerate** to invalidate a lost or expired command. For a private Console deployment, set `TAKO_CONSOLE_URL` to its HTTPS origin (default `https://app.tako.sh`).

The host generates a local signing key in `/etc/tako-console` and registers its public key with Console. An isolated systemd timer sends signed CPU, RAM and disk readings over outbound HTTPS once a minute. Check **Servers** for the first reading and `sudo journalctl -u tako-console-report.service -n 10` for errors. This reporting connection requires no inbound management port.

Console registration gives no native network access. For a fresh installation, [pair the server separately](/networks/) by running the server installer again without the Console token and using the native pairing command. Workloads and native access continue independently if Console is unavailable.

To stop reporting, disconnect the server in Console, then run `sudo systemctl disable --now tako-console-report.timer` on the host. Disconnecting rejects further reports immediately. It leaves the server and its apps running.

## Recover a lost client

Use the provider’s web console or root SSH to run `sudo /usr/local/libexec/tako/tako-agent client invite` on an active server. Join from the replacement machine with `tako network join`. This creates an independent full client. The server’s state, keys, and network agent must still be available. See [Recover access](/networks/#recover-access) for the full handoff and limits.

## Server Maintenance

```bash
tako network server reload production/edge
tako network server reload production/edge --force
tako network server upgrade production/edge
tako network server reload edge --network production
tako network server upgrade --network production
```

Drain and resume use the enrolled full client's signed HTTPS access. For reload and upgrade, configure maintenance SSH access to the `tako` service account. [Removal](#remove-a-server) requires an administrator. Use `--ssh-host`, `--ssh-port`, and `--ssh-key` at maintenance time if the advertised host, port, and your ordinary SSH credentials do not apply. Previously saved local profiles are honored. Give the account the intended operator public key, for example by setting `TAKO_SSH_PUBKEY` explicitly on the installer. The embedded SSH client supports Ed25519 and NIST ECDSA file and agent keys, including encrypted key files. An enrolled host has a pinned Ed25519 host key. The SSH server must support the hybrid `mlkem768x25519-sha256` key exchange.

Use the exact selector shown by `tako network server list --json`, or a bare server name. The selector has the form `<alias>/<server>`, where the alias is this machine's name for the network. Aliases are unique on a machine, so networks that share a name still get distinct selectors. Duplicate server names within a network also append `/<device-id>`. A bare name resolves in `--network`, or in the only network; with several networks, pass `--network`. Interactive server pickers list every `<alias>/<server>`. `tako network server upgrade` without a name upgrades every server in that network. Ambiguous short names are rejected. App placement in `[envs.<env>].servers` uses enrolled server names or device IDs within that environment's network; do not put maintenance selectors there.

Tako uses fixed TCP ports 9847 for SQL and 9848 for KV on the private WireGuard network. Keep both ports closed to the public internet.

`reload` starts a replacement HTTP proxy with the same listening sockets. The old proxy drains after the replacement is ready. If startup fails, the old process continues to serve. Use `--force` to restart the management agent.

### Signed updates

`tako network server upgrade` requires maintenance SSH access to every member. The CLI locks the network, checks each member and upgrades one server at a time. A missing or unhealthy member stops the rollout. The dedicated `tako-updater` account verifies the official release manifest and archive, switches releases atomically and activates only the changed components. A failed activation restores the previous release. A restart after an interrupted update uses the saved recovery journal.

Use `--allow-breaking` to approve a breaking Tako Server release. Database major upgrades and privileged host helpers require separate administrator action. Routine updates use narrowly scoped Polkit rules and work independently of Tako Platform.

#### Automatic rolling updates

Install a stable Tako Server release with rollout support on every server first. On each server you want to update automatically, create `/etc/tako/updates.json` as root. This example allows safe patch releases from 02:00 until 05:00 UTC. The hourly timer checks at a randomized time within the first 15 minutes of the hour.

```json
{"automatic":true,"window_utc":[2,5]}
```

Each server checks both release signatures, its archive digest and the local policy. Only a newer patch explicitly marked safe for the installed major and minor version qualifies. A server on `1.2.3` can update to `1.2.4` even after a development build replaces `latest`. Moving to `1.3.0` requires a manual upgrade. Set `pin` to an exact version to hold that release. Development builds, breaking changes and database major upgrades require operator action.

The network's Raft group gives one server at a time permission to switch releases. All enrolled servers, including learners and hosts with automatic updates disabled, must report healthy against the same membership. If a member is offline, membership is changing or quorum is lost, the next server waits. The timer retries on its next run. The server rechecks its maintenance window and pin before switching. Each host has its own schedule.

Before and after the switch, Tako checks that the proxy has applied a fresh routing snapshot, the network agent is active, the OCI runtime responds, and running system services are healthy. A failed check after activation rolls the server back and suspends that release across the network. Other servers keep running. Check `journalctl -u 'tako-updater*'` on the affected server. Recover the failed server first. For a supervised upgrade, check the current `latest` release before running `tako network server upgrade`. Otherwise, wait for a newer eligible patch.

If the server holding the update stops responding, restore that server so its updater can finish or roll back. Other servers cannot take its turn on a timeout. A mismatch between the network and the Raft membership also pauses updates.

Automatic updates work with one server or many, including networks without a NATS broker or a Tako Platform account.

### What happens to running apps

The `roka-runtime-anchor.service` user unit holds the rootless user, mount and network namespaces open. The `roka-runtime-network.service` unit manages networking, and `roka-runtime.service` manages workload lifecycle. The proxy and management agent run as independent system services. During a graceful upgrade the new proxy takes over traffic and reconnects to healthy HTTP containers, workflow workers, and Compose services. They keep their container IDs, processes, and start times. While the agent is down the proxy keeps its last routing table. Management requests and cold starts need the agent back online.

Stopping `tako-agent` leaves the workloads running. Use **drain** for planned maintenance that requires applications to stop. After a host reboot the server restores the desired workloads from retained releases. Expect new processes and start times. Keep persistent data on volumes or in storage bindings.

To check a handover, run the following as the service account before and after a reload. Compare the IDs, PIDs and start times for the same active replicas and make a request to each public route.

```bash
systemctl --user is-active roka-runtime-anchor.service roka-runtime-network.service roka-runtime.service
roka-runtime runtime-ctl check
roka-runtime runtime-ctl backend
roka-runtime runtime-ctl list | jq '.[] | select(.running) | {name, id, runtime, pid, started_at}'
```

### Remove a server

**By default, removing a server permanently deletes its local apps, releases, volumes, databases, backups and network identity. It also uninstalls Tako Server and its runtime.** To pause traffic temporarily, use `tako network server drain`.

Move workloads and verify their data on the replacement first. The remaining servers must confirm quorum. The network accepts one removal at a time. If the connection drops, retry the same server. After removing a voter, wait for its replacement to join the voting group and for the surviving JetStream replicas to catch up before the next removal. Finish any rolling update first. You cannot remove the last server because the network needs a server to [recover client access](/networks/#recover-access).

```bash
tako network server remove production/edge --dry-run
tako network server remove production/edge
```

Removal connects over SSH as `root` by default. Use `--ssh-user <user>` for an administrator who can run the removal helper with non-interactive sudo. The CLI checks the installed device ID and quorum, records the membership revocation, then checks the ID again before wiping the installation over the same SSH connection. This requires the current Tako Server removal helper. If SSH fails before revocation, membership stays intact. Offline peers apply the revocation when they reconnect.

If the connection drops after revocation, retry the same command. The CLI can find the revoked identity even when it no longer appears in the active server list. If a replacement has the same name, use the exact `network/server/device-id` selector printed by the CLI.

### Permanently lost server

First power off or isolate the old machine so it cannot serve traffic or write data. If you can no longer reach it over SSH, remove its membership with `tako network server remove production/edge --force`. Quorum and last-server checks still apply.

**The forced operation leaves Tako and all local data on the host.** Its apps may keep running. Keep it isolated and wipe it before reuse.

The network keeps the old server's [remote image references](/storage/#network-storage) for at least 30 days from the signed revocation. Deploying to a replacement gives it its own references. This grace period does not preserve local data.

## Map an app to servers

An environment deploys to every trusted server in its network unless `servers` lists some of them by enrolled name or device ID:

```toml
[envs.production]
route = "app.example.com"
servers = ["edge"]
```

Set the network with `[envs.<env>].network` or let the first deploy record it. See [Deployment](/deployment/#configure-an-environment). [Channel replay](/channels/#deploy-replay-storage), [workflows](/workflows/#storage-and-multiple-servers) and [KV](/kv/) use automatic [broker placement](/cli/#broker).

## Verify access

```bash
tako network server list --json
tako status --json
```

Check the selected host, network membership, and management reachability before deploying. After a service upgrade, inspect status and request an existing app route. See [Troubleshooting](/troubleshooting/#server-commands-fail) for repair paths.
