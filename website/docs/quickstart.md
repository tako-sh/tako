---
title: Quickstart
description: "Get started with Tako in minutes: install the CLI, run local HTTPS development, and deploy your first app to your own server."
---

Install Tako, run your app locally, and deploy it to your own server.

## Local setup

Install the CLI:

```bash
curl -fsSL https://tako.sh/install.sh | sh
```

The installer verifies RSA and ML-DSA-65 release signatures with OpenSSL 3.5 or newer. On macOS, the system `/usr/bin/openssl` is LibreSSL and cannot verify ML-DSA-65; install OpenSSL 3.5+ and put it first on `PATH`. Check support with `openssl list -signature-algorithms | grep -i ML-DSA-65`.

Verify installation:

```bash
tako --version
```

Tako generates production images for Bun, Node.js, Go and Rust.

Initialize the project from the app directory.

```bash
tako init
```

`tako init` detects the runtime and preset, records the [project’s runtime version](/cli/#project-setup) in the [Tako project file](/tako-toml/) (`tako.toml`), and updates `.gitignore` so `.tako/` stays local. It asks for a project name and production route, offers SSL credential setup for wildcard routes, and offers coding-agent setup. For Rust, use the [Rust SDK skill](https://tako.sh/.well-known/agent-skills/tako-sdk-rust/SKILL.md). Follow [Framework Integration](/framework-guides/) if your framework needs an adapter.

For a [Bun or Node.js fetch handler](/fetch-handler/), check `runtime` and `main` in `tako.toml`. A JavaScript package defaults to Node.js unless Tako detects a Bun lockfile or Bun scripts. For [Next.js](/nextjs/), use `runtime = "node"`, `preset = "nextjs"` and the `withTako()` helper.

Install the Tako SDK and other dependencies with your project toolchain before starting the app.

Start local HTTPS development in a terminal:

```bash
tako dev
```

On your first `tako dev` run, Tako asks for your `sudo` password to set up local no-port HTTPS and custom `*.test` URLs. This happens once and is reused for other apps.

Open the URL shown in the terminal header. By default, Tako uses `{app}.test`, where `{app}` is your app name. The longer `{app}.tako.test` form is always available as a fallback.

After first-time local setup, agents should inspect `tako dev list --json` before starting another session, then use `tako dev --background --json` or the `tako_dev` MCP tool for finite startup. Request the returned URL to verify the app. See [Local Development](/development/) for lifecycle details.

## Remote setup

Open a terminal on the Linux server and run the **On your server** command from the [landing page](https://tako.sh/).

![Workstation and server install commands with individual Copy buttons](/assets/install-commands.png)

```bash
curl -fsSL https://tako.sh/install-server.sh | sudo sh
```

When the installer shows **ONE-TIME SERVER PAIRING TOKEN**, copy the entire token. It expires in 10 minutes. On your workstation, create your network and add the server.

```bash
tako network create production
tako network server add --network production --name edge
```

Paste the token at the prompt. The CLI checks the server’s certificate pin, admits the server, and checks readiness. Verify the connection with a synchronization and a status request.

```bash
tako network sync production
tako status --network production --json
```

Allow inbound HTTPS (TCP 443 by default) and WireGuard (UDP 51820 by default) on your server and provider firewall. If the server is behind NAT, configure the reachable endpoints when running the installer. See [Server setup](/servers/#server-setup).

Connect a private [S3-compatible bucket](/storage/#network-storage) once per network. Substitute your endpoint, region and bucket name. A full client enters the access key ID and secret key at the prompts.

```bash
tako network storage set --network production --endpoint https://s3.us-east-1.amazonaws.com --region us-east-1 --bucket my-private-bucket
tako network storage show --network production
```

## First deployment

Run the following commands from your app directory.

Local setup created your project file (`tako.toml`). Check its production route and optional `servers` selection, and set the app's required [Secrets](/secrets/) and [Storage](/storage/) bindings before deploying.

Run `tako agents` anytime to set up or refresh agent support; see [Coding agents](/agents/).

`tako dev` uses `{app}.test` by default. Add `[envs.development]` only when you want custom local routes.

Deploy:

```bash
tako deploy --env production
git add tako.toml
```

The first deploy uses `[envs.production].network` when configured; otherwise it uses this machine's only network, or asks which one, and records its ID in `tako.toml`. Commit that file so every clone deploys to the same network. See [Deployment](/deployment/#configure-an-environment).

Inspect `tako status --json`, request the deployed hostname, and check finite app logs. See [Deployment](/deployment/) for build and rollout behavior and [Operations](/operations/) for status, logs, scaling, and rollback.
