<a href="https://tako.sh" target="_blank" rel="noopener"><img src="assets/readme-banner.webp" alt="Tako: your app belongs on your servers" width="100%" /></a>

[![npm: tako.sh](https://img.shields.io/npm/v/tako.sh?label=npm%3A%20tako.sh&color=9BC4B6)](https://www.npmjs.com/package/tako.sh)
[![cargo: tako](https://img.shields.io/crates/v/tako?label=cargo%3A%20tako&color=9BC4B6)](https://crates.io/crates/tako)
[![skills.sh](https://skills.sh/b/tako-sh/tako)](https://skills.sh/tako-sh/tako)

> [!NOTE]
> **Tako is in early beta.** APIs, configuration, and deployment formats are still evolving, and breaking changes — including server reinstalls and app redeploys — are likely until v1. Please back up your data, keep your CLI, server, and SDK versions matched, and let us know what breaks: issues are very welcome as we get to v1.

## What is Tako?

Tako is an open-source application platform for deploying and running applications on infrastructure you control.

Develop locally over HTTPS with `tako dev`. Run `tako deploy` to roll out a release across your servers. Each server checks the new instances before switching traffic. Use `tako release list` to compare versions across servers and `tako release rollback` to roll back a build.

Build Linux images locally or in CI. On your servers, Tako’s rootless OCI service launches containers with [tako-run](tako-run/README.md). Tako generates images for [Bun and Node.js](https://tako.sh/docs/fetch-handler/), Go, and Rust. Use `compile = true` to ship compiled Bun programs or the [Next.js preset](https://tako.sh/docs/nextjs/) for a standalone Node.js server. You can also deploy Dockerfiles, registry images, or Compose projects.

Tako handles routing, TLS, logs, and encrypted secrets. Its SDKs give your application access to durable workflows, realtime channels, and storage.

## Open Source and Platform

**Tako Open Source** runs on your servers. Deploy from the CLI, add machines and invite collaborators without a Tako account.

**Tako Platform** adds shared workspaces, access controls and server monitoring in **Tako Console**. Your apps, data and deployment keys stay on your infrastructure. [Connect an existing network](https://tako.sh/docs/networks/#import-existing-infrastructure-into-console) with `tako auth login`.

## Install

Install the CLI:

```bash
curl -fsSL https://tako.sh/install.sh | sh
```

The installer verifies RSA and ML-DSA-65 release signatures with OpenSSL 3.5 or newer. On macOS, the system `/usr/bin/openssl` is LibreSSL; install OpenSSL 3.5+ and put it first on `PATH`.

Verify:

```bash
tako --version
```

Start local development from a Bun app directory.

```bash
bun add tako.sh
tako dev
# optional temporary public URL:
tako dev --tunnel
```

On the Linux server, install Tako and copy the one-time pairing token from the terminal.

```bash
curl -fsSL https://tako.sh/install-server.sh | sudo sh
```

On your workstation, create the network, paste the token at the server-add prompt, and check readiness.

```bash
tako network create production
tako network server add --network production --name edge
tako network status production --json
```

Connect a private S3-compatible bucket for release layers and encrypted database and KV backups. Supply the keys at the prompts.

```bash
tako network storage set --network production --endpoint https://s3.us-east-1.amazonaws.com --region us-east-1 --bucket my-private-bucket
```

Deploy from the app directory.

```bash
tako init    # creates the Tako project file (tako.toml) and offers wildcard HTTPS setup
# Optional: Let’s Encrypt wildcard certificates via Cloudflare DNS-01; traffic can stay DNS-only/direct.
# Use a user or account API token with Zone Read and DNS Write for the matching Cloudflare zone.
tako credential set ssl.cloudflare --env production --expires-on "in 90 days"
# Optional: Cloudflare Origin CA certificates for Cloudflare-proxied apps.
# Set ssl = "cloudflare" in tako.toml, then store a token with Zone / SSL and Certificates / Edit:
tako credential set ssl.cloudflare --env production --expires-on "in 90 days"
tako deploy
# The first deploy records the network in tako.toml; commit it.
```

## Quick links

- [Quickstart](https://tako.sh/docs/quickstart) — install to live in minutes
- [How Tako Works](https://tako.sh/docs/how-tako-works) — architecture and mental model
- [Channels](https://tako.sh/docs/channels) — durable SSE and WebSocket streams
- [Presence](https://tako.sh/docs/presence) — authenticated live membership and React hooks
- [Stores](https://tako.sh/docs/stores) — live backend data with optional cached offline reads
- [Workflows](https://tako.sh/docs/workflows) — durable jobs, retries, schedules, and signals
- [Network Primitives](https://tako.sh/docs/network-primitives) — call another app's workflows and channels with shared types
- [Tako project file (`tako.toml`)](https://tako.sh/docs/tako-toml) — fields and examples
- [CLI Reference](https://tako.sh/docs/cli) — all commands and flags
- [Framework Guides](https://tako.sh/docs/framework-guides) — adapter examples
- [Local Development](https://tako.sh/docs/development) — HTTPS, DNS, environment variables
- [Deployment](https://tako.sh/docs/deployment) — deploy flow, rolling updates, rollbacks
- [Troubleshooting](https://tako.sh/docs/troubleshooting) — common issues and fixes
- [Examples](https://github.com/tako-sh/tako/tree/master/examples)
- [SDK](https://www.npmjs.com/package/tako.sh)
- [Benchmarks](BENCHMARKS.md) — current TLDR and raw-data links
- [Runtime Protocol](PROTOCOL.md) — contracts shared by the CLI, server, and SDKs

## Agent Skills

Install Tako skills for Codex, Claude Code, Cursor, and other skills.sh-compatible agents:

```bash
npx skills add tako-sh/tako
```

Install a specific skill with `--skill tako`, `--skill tako-sdk-js`, `--skill tako-sdk-go`, or `--skill tako-sdk-rust`.

## Coding agents

Run `tako agents` to configure your coding agents with Tako workflow skills and
MCP tools for development, logs, diagnostics, and deployment. Interactive
`tako init` offers the same setup. Skills and documentation ship with the CLI;
skills are also installable with `npx skills add tako-sh/tako`.

See the [coding agent guide](https://tako.sh/docs/agents/) for supported clients,
manual MCP setup, and automation options.

## License

MIT — see [LICENSE](LICENSE).
