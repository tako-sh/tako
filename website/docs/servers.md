---
title: Servers
description: "Enroll Tako network servers, select deployment targets, and maintain the service."
---

A server is a Linux host running Tako Server. [Native networks](/networks/) enroll servers and devices with their own keys, resolve trusted membership, and manage apps over pinned HTTPS. Start there for the create, server-add, and environment-selection workflow.

## Server Setup

Install the server on a Linux host with glibc and systemd, using x86_64 or ARM64. Alpine/musl and OpenRC hosts are not supported.

Tako can be installed and run without Python on the server. For hosted downloads, the installer uses OpenSSL 3.5 or newer to verify both the RSA and ML-DSA-65 signatures. Check support with `openssl list -signature-algorithms | grep -i ML-DSA-65`.

Tako's rootless OCI service uses tako-run to launch containers. The deploy machine handles builds. The server uses Skopeo to fetch registry images and Netavark, Aardvark DNS and slirp4netns for rootless networking. Project containers, [PostgreSQL](/databases/#choose-a-postgresql-server) and NATS broker replicas share this runtime. They have independent lifetimes and private volumes. Only server peers on the WireGuard network can reach the broker ports.

On a fresh server that will only run uploaded images, set `TAKO_REGISTRY_PULLS=0` in the installer's environment to skip installing Skopeo. Refreshes preserve this choice. Registry references, including the built-in PostgreSQL image and Compose services that pull images, require an executable at `/usr/bin/skopeo`. To enable automatic installation again, rerun the installer with `TAKO_REGISTRY_PULLS=1`. The installer leaves existing packages in place.

The installer checks cgroup v2 and requires at least 65,536 subordinate UIDs and 65,536 subordinate GIDs for the service account. It enables lingering and delegates CPU, memory and process limits to the account's systemd user manager. Keep the user manager running when nobody is logged in.

The signed server archive includes the `tako-run` launcher. It needs delegated cgroup v2 controllers, `cgroup.kill`, rootless OverlayFS and Linux support for `clone3` into a cgroup, pidfds and `mount_setattr`. The service checks delegation and its compiled policy before startup.

Run `tako-runtime runtime-ctl check` as the service account to verify the `tako-run` runtime is ready for new tasks.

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

A full client selects the network by local alias or ID. With one local network, selection is automatic. With several, the CLI prompts or requires `--network` in automation. The token carries a reachable address and host certificate pin. The workstation verifies the TLS peer before sending the secret. The host generates its private keys locally and proves possession. For the first server the workstation supplies the network authority. Later additions also obtain approval through the active network. When expanding a network created with an older release, first upgrade the enrolled server that will approve the new member (`tako network server upgrade <selector>`). It needs a version that implements server pairing.

If pairing is interrupted, run `tako network server add --network production --name edge --resume` on the original workstation, using the original network and server name. Once a workstation claims the host, reinstall preserves that claim. If the CLI reports completed admission and pending readiness, check the configured HTTPS port and the host services with `systemctl status tako-pairing-complete tako-network-agent tako-server`, then run the sync and status commands again.

<a id="choose-the-vpn-provider"></a>

### Re-enroll after using an external VPN

Tako manages its own WireGuard network. A server upgrade cannot convert a Tailscale or NetBird installation. The installer stops if it finds an external provider in `/usr/local/libexec/tako/vpn-provider`.

1. Keep an independent administrator login open. [Back up](/backups/) your application data and preserve any legacy secret keys.
2. Remove `TAKO_VPN` and `TAKO_VPN_PROVIDER` from provisioning scripts. [Install Tako](/servers/#server-setup) on a fresh host and [enroll it](/servers/#add-a-server) in the native network.
3. Restore your data and set each environment's network ID in `tako.toml`. To select placement, set `servers` to the enrolled server names. Verify the apps and administrator access before retiring the old VPN.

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
tako network server remove production/edge
tako network server remove production/edge --uninstall --yes
tako network server reload edge --network production
tako network server upgrade --network production
```

Drain and resume use the enrolled full client's signed HTTPS access. For reload, upgrade, and removal, configure maintenance SSH access to the `tako` service account. Use `--ssh-host`, `--ssh-port`, and `--ssh-key` at maintenance time if the advertised host, port, and your ordinary SSH credentials do not apply. Previously saved local profiles are honored. Give the account the intended operator public key, for example by setting `TAKO_SSH_PUBKEY` explicitly on the installer. The embedded SSH client supports Ed25519 and NIST ECDSA file and agent keys, including encrypted key files. An enrolled host has a pinned Ed25519 host key. The SSH server must support the hybrid `mlkem768x25519-sha256` key exchange.

Use the exact selector shown by `tako network server list --json`, or a bare server name. The selector has the form `<alias>/<server>`, where the alias is this machine's name for the network. Aliases are unique on a machine, so networks that share a name still get distinct selectors. Duplicate server names within a network also append `/<device-id>`. A bare name resolves in `--network`, or in the only network; with several networks, pass `--network`. Interactive server pickers list every `<alias>/<server>`. `tako network server upgrade` without a name upgrades every server in that network. Ambiguous short names are rejected. App placement in `[envs.<env>].servers` uses enrolled server names or device IDs within that environment's network; do not put maintenance selectors there.

Tako uses fixed TCP ports 9847 for SQL and 9848 for KV on the private WireGuard network. Keep both ports closed to the public internet. If you previously configured custom peer ports, remove `TAKO_DATABASE_PEER_PORT` and `TAKO_KV_PEER_PORT` from service settings on every server and restart the affected services before upgrading. Plan a maintenance window because servers using different peer ports cannot reach each other’s databases.

`reload` starts a replacement HTTP proxy with the same listening sockets. The old proxy drains after the replacement is ready. If startup fails, the old process continues to serve. Use `--force` to restart the management agent.

### Signed updates

`tako network server upgrade` requires maintenance SSH access to every member. The CLI locks the network, checks each member and upgrades one server at a time. A missing or unhealthy member stops the rollout. The dedicated `tako-updater` account verifies the official release manifest and archive, switches releases atomically and activates only the changed components. A failed activation restores the previous release. A restart after an interrupted update uses the saved recovery journal.

Use `--allow-breaking` to approve a breaking Tako Server release. Database major upgrades and privileged host helpers require separate administrator action. Routine updates use narrowly scoped Polkit rules and work independently of Tako Platform.

To opt in to automatic updates on a single-server network, create `/etc/tako/updates.json` as root. This example allows stable releases marked as safe patches between 02:00 and 05:00 UTC.

```json
{"automatic":true,"window_utc":[2,5]}
```

Set `pin` to an exact version to hold that release. The timer skips development builds and multi-server networks. Use the coordinated CLI rollout for those networks.

`network server revoke <selector>` revokes the server's network membership after confirmation. Enforcement on offline peers remains pending until they reconnect. It does not uninstall the service or delete app data.

### What happens to running apps

The `tako-runtime-anchor.service` user unit holds the rootless user, mount and network namespaces open. The `tako-runtime-network.service` unit manages networking, and `tako-runtime.service` manages workload lifecycle. The proxy and management agent run as independent system services. During a graceful upgrade the new proxy takes over traffic and reconnects to healthy HTTP containers, workflow workers, and Compose services. They keep their container IDs, processes, and start times. While the agent is down the proxy keeps its last routing table. Management requests and cold starts need the agent back online.

Stopping `tako-agent` leaves the workloads running. Use **drain** for planned maintenance that requires applications to stop. After a host reboot the server restores the desired workloads from retained releases. Expect new processes and start times. Keep persistent data on volumes or in storage bindings.

To check a handover, run the following as the service account before and after a reload. Compare the IDs, PIDs and start times for the same active replicas and make a request to each public route.

```bash
systemctl --user is-active tako-runtime-anchor.service tako-runtime-network.service tako-runtime.service
tako-runtime runtime-ctl check
tako-runtime runtime-ctl backend
tako-runtime runtime-ctl list | jq '.[] | select(.running) | {name, id, runtime, pid, started_at}'
```

### Remove a server

`network server remove <selector>` takes a server out of its network and wipes it, to retire it or move it to another network. Using the maintenance SSH connection, it lists the server's apps, publishes a revocation of its membership, then deletes every app with its releases, volumes, databases, and backups, and the server's network identity and state. Stopping the network agent withdraws its peers and network SSH keys. Tako stays installed, so rerunning the installer produces a fresh token for another enrollment. `--uninstall` also removes the service, binaries, and service files. If revocation cannot be confirmed, removal fails and leaves the server intact. Offline peers enforce the revocation when they reconnect. If cleanup fails after revocation, removal reports it as incomplete and names the helper to finish it over SSH. The network's last server cannot be removed or revoked: without a server, the network has nowhere to deploy and no server to [recover client access](/networks/#recover-access) from. Add another server first.

Final cleanup requires administrator access. If the service account cannot finish removal, run the exact command printed by the CLI from an administrator session. Install custom builds as administrator. The updater uses the official release channel only.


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
