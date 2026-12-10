---
title: "How to Deploy Next.js to a VPS Without Docker"
date: "2026-04-29T13:00"
description: "Deploy Next.js to your own VPS with Tako: Linux and Tailscale prerequisites, standalone adapter setup, HTTPS, and checks for your first deployment."
image: e67599ab52d4
---

> **Update, November 14, 2026:** This article describes an earlier Tako release. Server commands now use `tako network server`, with inventory supplied by native network membership. See the [current enrollment instructions](/docs/networks/). Published encrypted secrets now live on network servers, with ignored drafts in each worktree; see [secret storage and migration](/docs/secrets/). The Tailscale and NetBird integrations described below have been retired; follow [current native network setup](/docs/networks/). Read [the new network and secrets workflow](/blog/sync-deployment-secrets-with-tako-networks/).

This guide takes an existing Next.js app to a Linux VPS with [Tako](/docs/), using a native Node process and automatic HTTPS. If you are still choosing a host, start with [Vercel versus Tako for Next.js](/blog/open-source-vercel-alternative-nextjs-vps/).

## What you need

- A Linux VPS with glibc, systemd, and cgroup v2 resource controllers. See the [server requirements](/docs/deployment/#server-setup); not every Linux distribution is supported.
- Tailscale installed on your workstation and VPS, connected to the same tailnet, plus admin SSH access for server setup.
- A domain with an A record pointing to the VPS public IP. For this direct HTTPS setup, allow inbound traffic on ports 80 and 443.
- A working Next.js project with Node.js and its package manager installed locally. Builds run on your workstation.

You operate the VPS, including updates, capacity, and data recovery. Choose its size for your application's memory needs and leave room for old and new instances to overlap during a rolling deploy.

## Step 1 — Install the CLI and register the server

On your workstation:

```bash
curl -fsSL https://tako.sh/install.sh | sh
tako --version
```

With both machines connected to Tailscale, register the VPS using its MagicDNS name. This example assumes the host is named `prod` and its admin SSH user is `ubuntu`:

```bash
tako servers add ubuntu@prod
tako status
```

Replace `ubuntu` and `prod` with your actual admin user and Tailscale host. The admin-user form can install or repair `tako-server`; the saved server name defaults to the host's first DNS label. Use that saved name in the configuration below.

The installer sets up the service, runtime dependencies, app isolation, and private management. The [remote setup guide](/docs/quickstart/#remote-setup) also covers installing from the host itself.

## Step 2 — Wire up Next.js

From your Next.js project directory, install the SDK using your project's package manager:

```bash
npm install tako.sh
```

Wrap your existing configuration in `next.config.ts`, preserving the options your app needs:

```ts
import { withTako } from "tako.sh/nextjs";

export default withTako({});
```

`withTako()` switches Next.js to standalone output, installs the Tako adapter, and lets `next dev` accept Tako's local HTTPS hostnames (`*.test`). It also configures `next/image` to use Tako's image optimizer; review [image handling and remote sources](/blog/self-hosted-nextjs-image-optimization-vps/) if your app uses images. On build it emits `.next/tako-entry.mjs` — the small file Tako launches in production. The [framework guide](/docs/framework-guides/#nextjs) has the full breakdown.

## Step 3 — `tako init`

In the project directory:

```bash
tako init
```

Init reads your `package.json`, sees `next`, and offers the `nextjs` preset. Use your production domain and the saved server name. The relevant parts of `tako.toml` are:

```toml
name = "my-app"
runtime = "node"
preset = "nextjs"

[envs.production]
route = "my-app.example.com"
servers = ["prod"]
```

Init updates `.gitignore` to keep local state out of version control. Install the SDK with your project toolchain and follow the [Next.js guide](/docs/nextjs/) to deploy the generated entry in a Node.js container.

Change `route` to your domain and `servers` to the registered server name. Check the app locally before deploying:

```bash
tako dev
```

Open the `.test` URL shown by Tako and check a page that renders on the server, a static asset, and an image if your app uses `next/image`.

## Step 4 — `tako deploy`

```bash
tako deploy
```

Follow any deployment prompts, then open `https://my-app.example.com/` using your configured domain. Verify a server-rendered page, static assets, images, and any authenticated flow your app needs. If startup or routing fails, use the [troubleshooting guide](/docs/troubleshooting/).

Subsequent deploys use [health-checked rolling updates](/blog/zero-downtime-deploys-without-a-container-in-sight/). A successful deploy checks application readiness; it does not prove every application route works.

## What just happened

```d2
direction: right

local: Your laptop {
  build: "next build\n+ tako-entry.mjs"
}

artifact: ".tar.zst\nartifact" {
  style.fill: "#FFF9F4"
  style.stroke: "#2F2A44"
}

server: VPS {
  proxy: "Pingora\n(:443, TLS)" {
    style.fill: "#E88783"
  }
  node: "Node process\n(.next standalone)" {
    style.fill: "#9BC4B6"
  }
  proxy -> node: "fetch()"
}

local.build -> artifact: "package"
artifact -> server: "signed HTTP\nover Tailscale"
```

`tako deploy` ran `next build` locally, packaged the result (excluding `.git`, `.tako`, `.env*`, and `node_modules`) into a `.tar.zst` artifact, and uploaded it over signed private HTTP through Tailscale. `tako-server` unpacked it under `/opt/tako/apps/my-app/production/`, ran a production install, and started the Next.js standalone server as a regular Node process. [Pingora](/blog/pingora-vs-caddy-vs-traefik/) terminates TLS on `:443` and routes to it.

## What you didn't write

- A `Dockerfile`
- A `docker-compose.yml`
- An `nginx.conf` and a `certbot` cron
- A `.env` file copied into a container at build time
- A GitHub Actions workflow that builds, tags, and pushes an image

That's the difference. Next.js doesn't need to be containerized to run; it's a Node program that listens on a port. Tako treats it like one. The proxy, the TLS, the secrets store, and the rolling-restart coordinator all live in a single Rust binary on the box. Your Next.js app is a process, not a container image.

When you're ready for more — [secrets that don't sit in env files](/blog/secrets-without-env-files/), [multiple environments on the same box](/blog/one-config-many-servers/), or [durable workflows from inside your routes](/blog/tako-workflows-in-nextjs-via-instrumentation/) — it's all the same `tako deploy`. Continue with the [deployment guide](/docs/deployment/) for production operations and the [backup guide](/docs/backups/) before relying on a hosted database.
