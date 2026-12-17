---
title: Next.js
description: "Run Next.js with Tako's adapter, standalone build, local HTTPS, and image optimizer, then verify the generated server entry before deployment."
---

Use the `nextjs` preset with Node.js and `withTako()` from the JavaScript SDK. The [example app](https://github.com/tako-sh/tako/tree/master/examples/javascript/nextjs) uses Next.js 16 with top-level [`adapterPath`](https://nextjs.org/docs/app/api-reference/config/next-config-js/adapterPath) support.

## Configure the adapter

Install `tako.sh` as a production dependency. On Node.js 24, use `next.config.mts` so Next.js loads the TypeScript configuration as an ES module and can import `tako.sh/nextjs`.

```ts next.config.mts
import { withTako } from "tako.sh/nextjs";

export default withTako({
  reactStrictMode: true,
});
```

`withTako()` enables standalone output, the Tako adapter, local development origins, and Tako's `next/image` loader. Keep routes, React components and Server Actions in Next.js. Access [secrets](/secrets/) only on the server. The loader uses Tako's default [image widths](/images/).

Select the preset in `tako.toml`. If you previously used a custom Dockerfile, remove `container` and the custom `dev` command to use these defaults.

```toml tako.toml
name = "next-app"
runtime = "node"
preset = "nextjs"

[envs.production]
route = "next.example.com"
servers = ["prod"]
```

### Use Tako inside server routes

Next.js runs in a separate process. To enqueue workflows, publish channel events or invalidate a Store from a server route, initialize the SDK inside that process.

```ts instrumentation.ts
export async function register() {
  if (process.env.NEXT_RUNTIME === "nodejs") {
    const { initServerRuntime } = await import("tako.sh/internal");
    initServerRuntime();
  }
}
```

## Build the production image

Commit the package manager lockfile and keep a `build` script that runs `next build` with your bundler settings. The example uses `next build --webpack`.

The builder installs dependencies, runs the build, and packages `.next/tako-entry.mjs`, the standalone server, its traced dependencies and the SDK. Next.js needs the traced files in `.next/standalone/node_modules`. Keep that directory when customizing the build. The standalone tree also contains `.next/static` and the app’s `public` files.

If you set `distDir: "build"` in Next.js, set `main = "build/tako-entry.mjs"` beside `preset = "nextjs"` in `tako.toml`. Tako looks for the standalone server and static assets in the same build directory as the adapter.

The SDK loads the adapter’s wrapper, starts the standalone server and handles authenticated health requests. This image skips [production installation](/deployment/#installing-production-dependencies) by default. If the build fails, check that `withTako()` runs and that the standalone directory contains `server.js`. In a monorepo, look under the app’s relative path.

## Develop and verify

Install dependencies locally first. The preset starts `next dev --webpack` through the SDK and reports readiness to the local Tako proxy.

```bash
tako dev --background --json
```

Request the returned HTTPS URL. Test a server-rendered route, client navigation, a static asset and an image. Run [`tako preview`](/deployment/#preview-locally) to check the production image, then follow [Deployment](/deployment/) to roll it out. Repeat the checks on the public hostname.
