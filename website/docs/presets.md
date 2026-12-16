---
title: Presets
description: "Learn how Tako presets provide framework-specific defaults for entrypoints, static assets, and dev commands across supported frameworks."
---

Presets are framework manifests. They provide default runtime entrypoints, static asset roots, and development commands so most projects do not need to spell those out in `tako.toml`.

Configure routes, servers, build commands, and release hooks in `tako.toml`.

## Resolution

Use a runtime-local alias:

```toml
runtime = "bun"
preset = "tanstack-start"
```

Only Bun and Node.js support the preset catalog. Go and Rust use their built-in runtime defaults and reject `preset`. The JavaScript presets provide these defaults.

| Preset           | Defaults                                                                                    |
| ---------------- | ------------------------------------------------------------------------------------------- |
| `vite`           | `dev = ["vite", "dev"]`                                                                     |
| `tanstack-start` | `main = "dist/server/tako-entry.mjs"`, `assets = ["dist/client"]`, `dev = ["vite", "dev"]`  |
| `nextjs`         | Node.js only. `main = ".next/tako-entry.mjs"`, standalone image and SDK-managed `next dev`. |

Select `runtime = "node"` for [Next.js](/nextjs/) and wrap the Next.js config with `withTako()`. Plain Bun and Node.js [fetch handlers](/fetch-handler/), Go apps and Rust apps need no framework preset; Go and Rust always use their runtime defaults.

Do not use namespaced aliases such as `js/tanstack-start` in `tako.toml`. Choose the runtime with the top-level `runtime` field and keep `preset` runtime-local. `github:` preset references are not supported in project config.

## Runtime Overrides

Preset manifests can declare runtime-local dev-command overrides:

```toml
[tanstack-start]
main = "dist/server/tako-entry.mjs"
assets = ["dist/client"]
dev = ["vite", "dev"]

[tanstack-start.bun]
dev = ["bun", "--bun", "./node_modules/.bin/vite", "dev"]
```

Only `dev` can be overridden in nested runtime sections. `name`, `main`, and `assets` always come from the base preset section. Tako uses Bun-specific Vite overrides because `bunx` drops file descriptors above 2, which would break Tako's fd-4 readiness handshake.

## Fetching And Cache

Official preset manifests live in the `tako-sh/presets` GitHub repository and are also embedded in the CLI. Unpinned aliases resolve from the `master` branch on deploy, falling back to cached content when fetching fails. `tako dev` prefers cached or embedded preset data and fetches only when nothing local is available.

Pinned aliases such as `tanstack-start@<commit-hash>` resolve to that commit.

GitHub preset fetches use `GH_TOKEN` when set, falling back to `GITHUB_TOKEN`.

## How Presets Affect Deploy

Preset `main` is used only when `tako.toml main` and the runtime manifest main field are missing. For JavaScript presets whose `main` is an index-style path, Tako checks existing root and `src/` index files before falling back to the preset path.

Tako merges preset `assets` and top-level `assets` into the image under `/tako-public` after the build. Later asset roots overwrite earlier ones.

Preset `dev` is used by `tako dev` unless a command is passed on the CLI or top-level `dev` overrides it. Set production build commands in `[build]` or `[[build_stages]]`. Bun and Node.js run the project’s build script when present. Go builds the executable by default.

## Creating Presets

This is the runtime family's manifest format, not a table to paste into an app's `tako.toml`. App configuration selects a supported alias and may override `main`, `assets`, or `dev`. It does not load arbitrary `github:` preset manifests.

A family manifest is a TOML file with one top-level section per alias:

```toml
[my-framework]
main = "dist/server/entry.mjs"
assets = ["dist/client"]
dev = ["vite", "dev"]

[my-framework.bun]
dev = ["bun", "--bun", "./node_modules/.bin/vite", "dev"]
```

Fields are optional. Use `main` only when the framework emits a stable server entrypoint. Use `assets` for directories that should be merged into the public asset directory. Use `dev` when the framework needs a specific development server command.
