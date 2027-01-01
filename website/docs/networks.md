---
title: Native networks
description: "Create a Tako network, enroll servers and devices, deploy over pinned HTTPS from a sandbox, and understand private routing and revocation."
---

A native network identifies trusted devices and servers without an external account. Each device generates its own keys. Every network has a stable 32-character hexadecimal ID and a name shared by every member. The name is set when the network is created, can't change, and may repeat across networks. Each machine also gives every network it belongs to a local [alias](#name-networks-on-this-machine), unique on that machine. Commands take a network by alias or ID, never by its shared name.

A project stores each environment's network ID in `[envs.<env>].network` in `tako.toml`, which you commit to Git. Inside a project, pass `--env` and Tako finds the network; see [Choose an environment's network](#choose-an-environments-network).

Network commands such as `network status`, `network client add`, `network server add`, `connect`, and `ssh` act on the network passed as an argument or with the global `--network` flag. Without one, they use this machine's only network. With several, an interactive terminal asks which one; without a terminal the command fails and lists this machine's aliases. There is no default network. [Server maintenance selectors](/servers/#server-maintenance) name their network by alias, such as `production/edge-a`.

## Cryptography coverage

Native management HTTPS requires TLS 1.3 with hybrid X25519/ML-KEM-768 key exchange, ML-DSA-65 certificates, and 256-bit traffic encryption. Enrollment, management requests, service leases, channel challenges, and native invocation proofs require both Ed25519 and ML-DSA-65 signatures. Network secret envelopes use hybrid X-Wing HPKE; their content remains encrypted with AES-256-GCM.

Tako SSH connections require `mlkem768x25519-sha256`. SSH maintenance needs a server supporting this exchange. Interactive SSH also requires OpenSSH 9.9 or newer on the workstation. SSH host/user keys remain conventional; native SSH additionally requires the post-quantum authenticated outer tunnel.

The server mesh, `tako connect`, and rootless `tako ssh` require an independent 256-bit WireGuard preshared key for each peer pair. Tako distributes it over pinned, authenticated post-quantum HTTPS, renews it every 60 seconds, checks for restart recovery every 10 seconds, and stops peer traffic if it expires after 180 seconds. The server enforces that deadline even if its agent stops. Release archives require both RSA and ML-DSA-65 signatures before installation. Public/browser TLS, public development tunnels, first server bootstrap, and third-party connections retain their own trust boundaries.

## Create a network and enroll a server

Install on the Linux host and copy the one-time pairing token.

```bash
curl -fsSL https://tako.sh/install-server.sh | sudo sh
```

On your workstation, paste it at the server-add prompt.

```bash
tako network create production
tako network list --json
tako network server add --network production --name edge-a
tako network status production --json
```

The installer’s token includes its host address and certificate pin. The client verifies the pin before sending the token. Native servers require Linux with glibc on a supported architecture. Installation generates the server's keys on that server and records its endpoint and HTTPS certificate pins in network membership. The administrator's private keys stay on the client.

Allow the configured HTTPS TCP port (default `443`) for management and the configured WireGuard UDP port (default `51820`) for private network traffic. The advertised endpoint must be reachable by peers. There is no hosted relay or automatic NAT traversal service; HTTPS management reachability alone does not establish WireGuard connectivity.

Stopping the native network agent withdraws its WireGuard peers and SSH grants. On startup the agent reapplies current membership before restoring access. If a previous failed enrollment reports `foreign interface`, inspect the existing WireGuard interface before retrying. Rebooting clears a transient interface left by an earlier installation.

A public listener configured with mandatory `trusted_proxy.proxy_protocol` cannot also accept direct native pinned HTTPS. Remove that mandatory listener setting before native enrollment; the server refuses to start with both enabled. Ordinary Cloudflare HTTP forwarding headers remain supported without PROXY protocol. Review the listener configuration before bootstrap so enrollment does not leave a server awaiting an incompatible restart.

Connect [network storage](/storage/#network-storage) before creating a database, KV store or deployment. A full client configures the private bucket once. Each server receives the sealed credentials. Deploy-only clients can deploy without bucket access.

Set the network ID from `tako network list --json` in `tako.toml`. If omitted, the first `tako deploy --env production` uses this machine's only network, or asks which one, and records its ID in the same table:

```toml
[envs.production]
network = "0123456789abcdef0123456789abcdef"
route = "app.example.com"
```

Omitting `servers` deploys to every trusted server in the environment's network. To place an app on specific hosts, list their enrolled names or device IDs in that app’s project:

```toml
[envs.production]
servers = ["edge-a", "edge-b"]
route = "shop.example.com"
```

A billing app on the same network can set `servers = ["billing-c"]` in its own project. Both apps can still reach each other through their private service names. The CLI resolves the entire list against trusted membership before deploying. An empty list, an unknown server, or an ambiguous name stops the deploy. Use the server’s device ID from `tako network status` to distinguish duplicate names. Removing a host from the list changes future deploys. Use `tako delete` on that host to remove an existing release.

```bash
tako deploy --env production
tako status --json
tako logs --env production --days 1 --json
```

Check the command exit status, membership, and application response separately. A successful dry run or upload does not verify a deployed application. Each target server runs the full Compose stack with its own volumes. With several networks, `tako status` in an interactive terminal (without `--json`) asks for all networks or one; `--network` narrows it to one, and without a terminal it shows every network. When it shows every network, one whose membership cannot be refreshed is reported as a warning and skipped instead of failing the command.

Deploy resolves membership and cached secret values for the selected environment's network. An expired membership in an unrelated network does not block that deploy. Invalid membership in the selected network remains an error.

## Choose an environment's network

`tako.toml` stores the network each environment deploys to, by ID:

```toml
[envs.production]
network = "0123456789abcdef0123456789abcdef"
route = "app.example.com"
```

Set the ID yourself or let Tako record it on first deploy. Commit the config so every clone deploys each environment to the same network. Recording preserves comments and formatting and honors `--file`; alternate project files have their own environment networks. `.tako/`, including `state.local.json`, stays local and ignored.

A project command picks the environment's network in this order:

1. The global `--network <alias-or-id>`.
2. `[envs.<env>].network` in the selected project file.
3. This machine's only network.
4. In an interactive terminal, a `Network for <env>` question. Without a terminal, the command fails, lists this machine's aliases, and asks for `--network`.

`tako deploy` puts an environment on a network, so it records the network it used and prints a hint to commit the config. When `--network` names a different network than the configured one, it asks to move the environment (the default answer is no) and then updates `network`; without a terminal it fails. A move is refused before anything is recorded while this checkout has unpublished secret drafts for the old network. `tako secret set`, `rm`, and `sync` record the network only when the environment has none yet; with a different `--network` they act on that network for that run, which publishes drafts written for another network. Other commands, such as `logs`, `release list`, `release rollback`, `start`, `stop`, `scale`, `delete`, `workflow`, and `secret clear`, use `--network` for that run only and leave the config unchanged.

A recorded network that this machine hasn't joined fails the command with a hint to run `tako network join` or pass `--network`. The `development` environment runs locally with `tako dev` and never has a network. In CI, `TAKO_CLIENT_IDENTITY` holds exactly one network, so commands use it without flags; a network recorded for the environment must be that one.

Moving an environment does not copy its secrets. See [Secrets](/secrets/#move-an-environment-to-another-network) before moving one.

## Name networks on this machine

Each machine names every network it belongs to by its own alias. Commands accept the alias or the stable ID wherever they take a network. Aliases follow the network-name rules: they start with a lowercase letter, use only lowercase letters, digits, and `-`, are at most 63 characters, and can't look like a network ID. An alias is unique on its machine; other machines can call the same network something else.

```bash
tako network create production --alias prod-eu
tako network join --alias acme-prod
tako network rename prod-eu europe
tako network list --json
```

- `network create <name>` uses the name as the alias. When this machine already has a network with that alias, an interactive terminal asks for another, suggesting `<name>-2`; without a terminal the command fails and asks for `--alias`.
- `network join` asks for the alias in a terminal, suggesting the network's name, or `<name>-2` when that alias is taken here. `--alias` skips the question. Without a terminal, join uses the name when it is free and otherwise fails and asks for `--alias`. It never picks `<name>-2` on its own, so a script's next `--network <name>` can't reach an older network. Joining a network this machine already has keeps its alias.
- `network rename <alias-or-id> <new-alias>` changes only this machine's alias. Other members keep theirs, and the shared name stays the same.
- `network list` prints each alias, with the shared name in parentheses when the two differ, such as `prod-eu (production)`. `--json` returns `{"networks": [{"alias", "name", "id", "device"}]}`.

`tako.toml` records networks by ID, so aliases never reach committed files.

## Enroll another laptop or sandbox

Create a short-lived, single-use invitation on an authorized machine:

```bash
tako network client add laptop-b --network production
# Or restrict a client to deploying a specific app/environment:
tako network client add shop-ci --network production --deploy shop/production
```

Transfer the invitation privately. On the new machine, clone the app repository and run:

```bash
tako network join
tako network sync production
tako deploy --env production --ci
```

The clone brings `tako.toml`, so `tako deploy --env production` uses the network configured for production, whatever this machine calls it. `join` prompts for the invitation and this machine's [alias](#name-networks-on-this-machine) for the network; automation can supply the invitation on stdin with `--invitation-stdin` and the alias with `--alias`. Each joining device generates its own signing, WireGuard, and encryption keys. An invitation is a one-use enrollment credential, not a reusable device key. It expires after one hour by default; `client add --expires-in` accepts 60–86400 seconds. The issuing server must be reachable to redeem it. Retrying the same join on the same machine can recover a lost response; another machine cannot reuse the invitation.

Native invitations offer two access levels. A **full** client, the default, can do everything in the network: decrypt shared app secrets, provider credentials, storage credentials, and database keys, deploy any app, invite and revoke clients, add servers, open the `tako` shell, and join the private network with `tako connect`. A **deploy** client, created with one or more `--deploy app/env` scopes, can only release code to those environments: deploy, run the release command, roll back, and read status and releases. It cannot read or change secrets or credentials, read logs, scale, stop, delete, or manage databases, backups, and workflows. It manages over pinned HTTPS and never becomes a WireGuard peer, so `tako connect` and `tako ssh` refuse it. Treat a network as the trust boundary: put people or environments you do not fully trust on a separate network. Network access does not replace application authentication.

Native clients contact servers directly. [Platform devices](#delegate-cli-access-with-tako-platform) also contact Console to renew delegated access. Each server persists membership, revocations, and shared records such as encrypted secrets and database locations in its local redb state. Servers pull updates with signed requests over pinned HTTPS, so a server that was down can catch up from a reachable peer. A join and membership changes refresh the local client cache. `network sync` pulls the network state without publishing worktree drafts. `deploy` and `secret sync` also publish that worktree's changes for the selected environment. No background client connection is required.

Servers share their release history directly, even before you create a broker. Each server reports up to ten recent releases per project and environment, plus the active release if it is older. Reports update on change and refresh every 15 seconds. Use `tako release list --env production` to distinguish live results from cached reports. An offline server's history can be unavailable if its peers have restarted or its report exceeded 4 MiB. Only the live server can confirm a rollback.

For a machine that keeps no state between runs, such as a CI runner, create a client identity instead of an invitation:

```bash
tako network client add shop-ci --network production --deploy shop/production --identity
```

The identity is the new client's keys and network profile in one string, printed on stdout so it can go straight into a secret store. Set it as `TAKO_CLIENT_IDENTITY` and `tako deploy` acts as that client; the keys stay in a private temporary directory for the command and never reach the Tako home. `tako network join` also accepts an identity and stores it like a joined device. Anyone holding the identity is that client until you run `tako network client revoke shop-ci`, so keep it in a protected secret and give it `--deploy` scopes. Without `--deploy`, the identity has full access and `client add` warns about it.

A deploy client needs no local secrets or keys. It sends no secret values: servers apply the environment's values that full clients published. It can make the first deploy of its app/environment and change its routes, SSL provider, and storage settings in `tako.toml`; the servers fill in credentials. Database bindings need a full client, which grants database access. Every server rejects a route that another app or environment already claims, for every client. A deploy client also can't add a route that overlaps another environment's route, such as `shop.example.com` under production's `*.example.com` or `example.com/api/*` under production's `example.com`, since the more specific route would take those requests; routes its environment already has may stay. Split a domain between environments with a full client. The sandbox needs outbound access to the servers' HTTPS endpoints and its usual build dependencies, but no local VPN setup.

Give CI its scoped identity after a full client provisions the app SQL and KV bindings on the deployment targets. A directory record alone does not grant access. When a database home or app target changes, deploy with full access to update grants; CI can then deploy normally without receiving a database token.

If a join loses its successful response, run the join again on the same machine. After the invitation expires, Tako can recover membership that the server already admitted. The device must still have valid membership. Expired approvals cannot enroll new devices.

## Keep network identity and app secrets separate

```bash
tako network export production --output production.public.json
```

Network export contains public membership and server trust information. It contains neither private device keys nor app secrets, and it cannot enroll a different device by itself. Use an invitation to enroll a new device.

### Import existing infrastructure into Console

You can connect an existing **Tako Open Source** network to **Tako Platform** without moving workloads or exporting keys. Run the following on a full client, replacing `production` with the network alias or ID. Omit `--network` to use the only local network or choose one interactively.

```bash
tako auth login --network production
tako auth status --json
```

1. Match the code in your terminal with **Tako Console**, check the account and approve the sign-in. A code lasts ten minutes.
2. Confirm the recipient in the terminal before sharing. The CLI refreshes membership and database and KV placements, asks reachable servers for project, environment and service names, service types, instance counts and CPU and memory usage, samples broker health and placement, then sends a preview to that browser through Console. It lists each project once across replicas. Declining leaves you signed in without sharing any inventory.
3. Select a workspace you own or administer, or create one. Check the network ID and any matches with manually added servers. Confirm the import. Check **Servers**, **Services**, **Databases**, **Broker** and **KV**.

Owners and admins see **Tako services** under **Services**. Each row explains the service’s role, its host and its last imported resource usage. The optional PostgreSQL HA profile also reports the etcd voter and HAProxy router with their runtime health checks. The environment filter applies only to project services. Open a system row to inspect **Databases**, **Broker** or **Servers**. **Images** shows workers present at import. Workers start on demand and scale to zero after five idle minutes. The broker stays up when its image, configuration and placement are unchanged. Before replacing a replica, Tako pulls the new image, validates the configuration and allows 90 seconds for graceful shutdown. Compose service details show dependencies and dependents from the selected environment.

**Broker** shows the last imported snapshot of `broker.tako`. The JetStream health stream measures current replicas. The Raft leader, voters and learners describe the control group. A server can follow the control log without hosting a replica. To refresh just the broker, run `tako broker status --network production --json` and use **Import status** in Console. To create a broker, run `tako broker create --network production --json` on a full client. You can import that result too. Console receives no broker credentials.

Each workspace stays linked to one network even if you remove every server record. Running the flow again adds missing devices, projects and data records. It refreshes service snapshots on matching projects and environments. It skips existing resource names and leaves new environments on existing projects for you to add. CPU is sampled over half a second (100% is one core). RAM includes file cache. Both are summed across running replicas. Reimport to refresh the snapshot. It leaves permissions, stored data and deployments alone. Host metrics require a [separate connection](/servers/#connect-to-tako-console).

Use `tako auth login --no-import` to sign in only. If native servers are unreachable, `tako auth login --cached` offers saved server and data records without live project discovery. Use `tako auth logout` to revoke the Console session on this device. Native credentials remain usable.

#### Import a file

For an offline handoff, refresh the network while online and export its cached inventory to a new file. Choose a new filename for subsequent exports.

```bash
tako network sync production
tako network export production --inventory --output tako-inventory.json
```

In the matching workspace, open **Servers → Import → Import from a file instead** and review the network ID, servers, databases and KV stores before confirming. A workspace tracks one network. The export reads the local cache and works offline. Without a recent sync the list may be stale.

The inventory includes the network ID, active server device IDs and names, and database and KV names with their home server IDs. It excludes client identities, addresses, trust pins, keys, secret values and stored application data. Only share the file with the intended workspace. It grants no network access and cannot prove ownership of a host. To see live metrics, [connect the host separately](/servers/#connect-to-tako-console).

Network membership grants access according to the device's access level; published secrets are encrypted to authorized device keys. Keep `tako.toml`, including each environment's network ID, in Git. Keep `.tako/` local and ignored. An invitation restores access to the network state, but cannot recover another machine's unpublished drafts. Back up server state and the keys of at least one full client.

See [Secrets](/secrets/) for worktree isolation, publication, and key recovery for local drafts.

### Delegate CLI access with Tako Platform

A workspace owner with a full client can set a maximum set of permissions for one network. Import the network first and keep a separate full client for recovery. Upgrade every server and CLI before enabling this experimental protocol. The Console operator must configure a dedicated Platform signing key.

In **Services → Project → Access → Configure**, choose permissions for the project and copy the command. For example, to allow deployment and secret reads for staging only, run the following from a full client. Replace the example slug and network alias.

```bash
tako auth enable studio-OAaEq --network fleet --deploy website/staging --read-secrets website/staging
```

Match the browser code and check the workspace, public signing key, enrollment endpoint and permissions before confirming. The CLI shares a server’s public identity and contacts each current server directly. Each server stores the signing public key, workspace and allowed scopes locally. Setup **replaces the whole network policy**. Include every desired scope, including other apps. Repeat flags as needed. Changing an environment’s policy clears saved CLI grants for it. Repeat setup after adding a server, changing enrollment endpoints or rotating the signing key. If only some servers accepted the change, retry with every server reachable.

Invite a teammate as a workspace **Member**. An owner or admin can assign the **Contributor** role in **Services → Project → Access** or **People**. Select environments and explicitly grant CLI permissions. Selecting all future environments never grants them CLI access automatically.

- `--deploy` allows the [scoped deployment operations](#enroll-another-laptop-or-sandbox), including release listing and rollback. Deploying a new version and rolling back to a retained version use the same permission for that app and environment. **Deployed code can read the environment’s secrets.** Only grant deployment to people trusted with those values.
- `--read-secrets` lets a teammate sync published application secrets to their own device. `--write-secrets` includes reads and permits publishing changes with `tako secret sync --env staging`. Deployments use server-side values and skip local secret drafts. Browser drafts, provider credentials, storage keys and database backup keys stay separate.
- Platform grants give no shell, WireGuard membership, server administration or permission to invite devices. Teammates need HTTPS connectivity to the enrolled servers. A Console role alone never grants runtime permissions.

On their own machine, the teammate runs the following commands.

```bash
tako auth login --workspace studio-OAaEq
tako auth status
tako network sync fleet
```

The browser asks for explicit approval for this workspace. The CLI creates its own key locally, enrolls with a pinned server and signs native requests. No private key passes through Console. A login replaces the current Console session for that origin. Use a separate `TAKO_HOME` if the machine already has a full or deployment identity for that network.

In **Releases**, select the application and environment. Run the commands in the corresponding project directory. For example, use `tako deploy --env staging` to release the current checkout. To roll back, find the retained ID with `tako release list --env staging` and run `tako release rollback <release-id> --env staging`. The server checks the client’s deployment scope for each operation.

A device renews its signed grant on demand. The approval lasts up to seven days. Removing a grant, removing a member or revoking a device session stops renewal. Each issued grant lasts up to **15 minutes**, including during Console outages. Rotate secrets the device may already have copied. Running workloads, native full clients and ordinary deploy clients remain independent of Console.

For a workspace-wide cutoff, use **Settings → Network access → Revoke all CLI access** to clear saved grants and stop issuance. To reject outstanding grants immediately, run the following from a full client, even if Console is down.

```bash
tako auth disable --network fleet
```

This removes trust on the servers you can reach. Retry for any unavailable hosts. It leaves Console records intact, so use both controls before enabling access again.

## Recover access

If the only full client's laptop is lost, open a surviving server through the provider's web console or the server's SSH and run:

```bash
sudo /usr/local/libexec/tako/tako-agent client invite
```

On the replacement machine, run `tako network join` and paste the invitation at the prompt. The string includes the issuing server's IP and ports, certificate trust information, network name and ID, a single-use token, and its expiry. The replacement generates its own private keys. The issuing server must remain reachable until the join completes.

The invitation creates a full client. It defaults to one hour; `--expires-in` accepts 60–86400 seconds, and `--json` prints structured output. The token is sensitive: give it only to the intended person. Only root on the server can issue recovery invitations; this command is unavailable through the public management API or the unprivileged `tako` account.

Verify access with `tako network sync NETWORK`, list the clients, then revoke the lost device's client with `tako network client revoke CLIENT --network NETWORK`, where `NETWORK` is the alias you chose at join. The recovered client has no inviter, so nothing about the lost device affects it.

Recovery requires an active server with its network state, private keys, and network agent intact. A server whose membership is revoked cannot issue recovery invitations. This restores access to surviving published state; it cannot reconstruct unpublished laptop drafts or a network whose every copy and key has been lost. Database backups do not include the network registry or device keys.

## Revoke a device

Inspect clients before revoking:

```bash
tako network status production --json
tako network client list --network production
tako network client revoke CLIENT --network production
tako network status production --json
```

Revocation affects only the revoked device. Clients it invited keep their access, because an invitation stays valid once the inviter approved it while still valid; an approval recorded after the inviter's revocation grants nothing. Someone holding a stolen full device can invite a client before you revoke the device, and that client survives the revocation. To cut off everything a device invited, directly or through the clients it invited, add `--include-invited`: `tako network client revoke CLIENT --include-invited --network production`. A device cannot revoke itself, and the last full client cannot be revoked; use [host recovery](#recover-access) when no full client remains.

Revocations merge monotonically: importing or refreshing an older snapshot cannot restore a revoked identity. Offline servers still need to receive the updated state before they enforce it. Revocation prevents access to future secret values after enforcement; it cannot erase plaintext or keys the device already copied. `tako network status` refreshes membership from a reachable server. Enforcement acknowledgments are local to each server. If the response is lost, repeat the same revoke command on the same device. Tako keeps the original request ID and issuer so the retry cannot become a different revocation. An unreachable issuer leaves the attempt pending.

## SSH without a public port

```bash
tako ssh edge-a --network production
tako ssh edge-a --network production -- uname -a
```

Full clients have SSH access to the `tako` account; deploy clients have none. Tako uses the device's SSH identity and the server's pinned host key. Public TCP port 22 can stay closed; the server's WireGuard UDP endpoint must be reachable and its private SSH listener must be running.

Tako embeds BoringTun and a userspace TCP stack. `tako ssh` needs OpenSSH but no WireGuard executable, sudo, TUN device, system routes, or DNS changes. Concurrent sessions to the same server share an SSH transport. If `tako connect` is already active, SSH uses that system connection.

If the server never answers the WireGuard handshake, `tako ssh` stops after 10 seconds with `UDP 51820 to 203.0.113.10 isn't getting through` instead of waiting on OpenSSH. A firewall that drops UDP and a server that does not yet know this device look the same from outside, so check the server's firewall and provider security group first, then membership. A refused port means nothing is listening there or a firewall is rejecting it. If the handshake succeeds but SSH does not answer, the error says so. `tako doctor` runs the same handshake check against every server in every local network.

### Use scp, rsync, and editors

```bash
tako connect production
scp backup.tar edge-a:
rsync -a ./data/ edge-a:data/
ssh -N -L 8080:127.0.0.1:8080 edge-a
```

While [connected](#connect-local-applications), the SSH aliases `edge-a` and `edge-a.tako` work with any OpenSSH-based tool, including scp, rsync, sftp, local port forwarding, and VS Code Remote-SSH, without public port 22. Without a connection, use `tako ssh` for a shell or a single command.

Network SSH keys allow local forwarding (`ssh -L`, `ssh -D`) only to the server's own loopback addresses, such as a database bound to `127.0.0.1`. That is no more than the granted shell can already reach. Remote forwarding (`-R`), agent forwarding, and X11 stay disabled. Servers on earlier releases refuse all forwarding until upgraded. Servers running OpenSSH older than 7.8, and servers whose sshd sets `AllowTcpForwarding no`, keep refusing it.

## Connect local applications

```bash
tako connect production
ssh edge-a
curl http://shop.production.tako/
tako disconnect
```

`connect` runs the embedded BoringTun engine in a background Tako process and configures private routes, server names, and private service DNS. It supports macOS and Linux. Network setup requires administrator access; Tako explains the reason before asking for the local sudo password. Linux also needs `/dev/net/tun`, `iproute2`, and an active systemd-resolved resolver with `resolvectl`. macOS uses its native tunnel interface and scoped resolver files. Neither platform needs `wg-quick`, `wg`, or `wireguard-go` installed.

While connected, ordinary applications can resolve server names such as `edge-a` and `edge-a.tako`. Tako adds managed entries to `/etc/hosts` and, for devices with SSH permission, a managed block in `~/.ssh/config` with the approved identity, username, and host-key pin. Conflicting existing aliases produce an error instead of being overwritten. A database must listen on its private address and allow the connection; network membership does not replace database authentication or expose a container-only port.

After connecting, Tako waits a few seconds for a WireGuard handshake with each server and names any server that did not answer, with the UDP endpoint to check. Management keeps working over HTTPS even when that UDP port is blocked.

One network owns `.tako` names on a workstation at a time, so `connect` disconnects any other connected network first. `disconnect` removes Tako's routes, resolver settings, host entries, and SSH aliases while preserving unrelated settings. Without a network argument it disconnects whichever network is connected. Server peers, names, and SSH settings are refreshed by each `connect`; rerun it after membership changes. Finish active `tako ssh` sessions before changing the system connection.

## Use private service addresses

Within a deployment, use `http://shop.internal`, `postgres.internal:5432` or `redis.internal:6379`. These names use the caller's environment. No SDK or environment variable is required. Check `service_urls` in `tako status --json`.

Standalone apps use the app name. [Compose services](/docker-compose/#connect-bun-to-postgres-and-redis) use the service name. When two groups export the same service, use `postgres.data.internal` to select the `data` group. An app owns its own short name. A missing service never falls back to another environment.

The rootless runtime gives each environment a separate bridge and resolver. Production always gets subnet 1. Other environments start at 2. Each subnet reserves 126 task addresses and 127 stable service addresses. Withdrawn addresses stay reserved so cached IPs cannot select a different database. When all 127 addresses are allocated, new services in that environment cannot get a private address. Existing allocations and network membership remain available. The resolver handles the whole `.internal` suffix inside deployments, including names that would otherwise belong to cloud DNS. Keep database authentication enabled. Public routes remain public.

Each workspace can create one [network broker](/cli/#broker). Once it is serving, native DNS resolves `broker.tako` to the private IPv6 addresses of the assigned servers. This is placement information. A server can be unreachable during failover. Use `tako broker status --json` to check replica health. Only server peers can connect to NATS.

Tako reserves `broker` as a project and server name. Server names starting with `broker-` are also reserved for future broker addresses such as `broker-foo.tako`. A project named `broker-api` can still use `broker-api.production.tako`.

A connected workstation has no deployment environment. It uses the following `.tako` names.

```text
shop.production.tako    # app "shop", environment "production"
edge-a.tako             # server "edge-a"
```

App names have two labels: app and environment. Server names have one label, the lowercased server name. Active servers in a network must have unique names; enrollment rejects a duplicate. Names that are not a single DNS label, such as names containing dots, are not published. Native service discovery uses current authenticated placement information. Missing, expired, revoked, or drained placements are unavailable; a private name must not fall through to a public wildcard route. Placements are short-lived and signed by the server that runs the app, so keep server clocks synchronized: peers accept a placement signed up to five seconds ahead of their own clock and ignore one further ahead until their clock catches up.

Automatic private DNS for native processes on the server requires an active systemd-resolved service. If it is absent, the WireGuard helper can still configure the link but reports `dns_supported = false` with a DNS error; do not treat link setup as successful DNS setup. Compose uses its managed gateway DNS independently of host systemd-resolved.

While `tako connect` is active, the workstation sends `.tako` queries to the connected network's servers over WireGuard. Each server belongs to one network, so its `.tako` names are unambiguous. Browsers treat bare `.tako` names as searches; type `http://` or a trailing `/` the first time. Public DNS and the default route stay unchanged. Applications using their own DNS resolver instead of the operating system may need separate configuration. A scoped HTTPS deployment does not need a local connection. Ordinary HTTP clients still need a reachable URL. [Network primitive calls](/network-primitives/) use `app.primitive` addresses and resolve placement through Tako, without a user-configured base URL.

Public application DNS, certificates, and ingress routes remain separate. A native network does not move your public hostname between servers or configure an external load balancer.

## Inspect changes on a server

Each agent compares its local state with the latest committed network state on startup, when it changes and on a timer. If the agent misses a notification during a restart, it can still finish work from the current state. A server that temporarily loses its membership view pauses broker access and keeps its stored data.

To see what one server did, run this on that server.

```bash
journalctl -u tako-agent.service -o cat --since today | grep '"audit":'
```

The default log includes broker actions and retries, database reservations and rolling update turns. Use `raft_index` to match entries to the state that server had applied. Repeated identical broker retries are quiet until the outcome changes. Journal retention follows the host's settings. Recovery works with an empty journal.

## Understand replay and maintenance limits

All servers running a project environment share its [durable channel replay](/channels/#deploy-replay-storage) and Store invalidations through JetStream. Native peers exchange live notifications and expiring presence leases. Ephemeral messages reach connected subscribers only.

Check [broker placement](/cli/#broker) before draining a server that hosts replay, [workflows](/workflows/#storage-and-multiple-servers) or KV. [Compose volumes](/docker-compose/) remain separate.

```bash
tako network server drain edge-a --network production --timeout 120 --json
tako network server resume edge-a --network production --json
```

Server drain records maintenance intent and rejects new app traffic while retaining management and network control. `status = "draining"` means cleanup is still pending. `completed = true` requires every proxy process on that server to be quiescent. Inspect `timed_out`, remaining work, forced work, and errors; request counts describe the process handling the command and can overlap instance counts. Forced or incomplete cleanup is not graceful completion. Resume restores persisted apps before reopening traffic. Drain does not move local volumes, migrate workflows to another server, or redirect global ingress; plan those operations separately. See [Operations](/operations/) for maintenance guidance.

### Broker storage limits

KV, workflows and channel replay use separate JetStream accounts. Their file storage budgets are 6 GiB, 8 GiB and 2 GiB respectively. Stream reservations count against the relevant account. The workflow budget includes 8 MiB for broker health checks from the first server. A full KV account rejects writes and keeps previously acknowledged values. It cannot consume the workflow reservation. All three accounts still share a process, CPU and disk. Monitor free space on each host and leave room for the operating system, backups and stream migration.
