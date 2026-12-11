---
title: Next.js
description: "Run Next.js with Tako's adapter, standalone build, local HTTPS, and image optimizer, then verify the generated server entry before deployment."
---

Use the `nextjs` preset with the `withTako()` SDK adapter. The repository's example uses Next.js 16.3; the adapter expects the top-level `adapterPath` configuration supported by current Next.js. Keep the app's framework and SDK versions compatible.

## Configure the adapter

Install `tako.sh` with your package manager, then wrap the existing configuration:

```ts next.config.ts
import { withTako } from "tako.sh/nextjs";

export default withTako({
  reactStrictMode: true,
});
```

```toml tako.toml
name = "next-app"
runtime = "node"
preset = "nextjs"
container = "Dockerfile"

[envs.production]
route = "next.example.com"
servers = ["prod"]
```

Keep a `build` script that runs `next build`. `withTako()` configures standalone output, the Tako adapter, local development origins, and Tako's `next/image` loader. Deploy Next.js in a Node.js image. Build the app in the Dockerfile and use `CMD ["node", "node_modules/tako.sh/dist/entrypoints/node-server.mjs", ".next/tako-entry.mjs"]` so the image uses the Tako adapter.

The adapter writes the Tako entrypoint. In the Dockerfile, copy the compiled static assets and public directory after Next builds the standalone server. For an app built from its own directory with the default `.next` output, use this build step.

```dockerfile
RUN npm run build \
  && mkdir -p .next/standalone/.next/static \
  && cp -R .next/static/. .next/standalone/.next/static/ \
  && if [ -d public ]; then \
       mkdir -p .next/standalone/public && cp -R public/. .next/standalone/public/; \
     fi
```

Existing application routes, React components, and Server Actions stay in Next.js. Use `tako.secrets` only in server-side code. The image loader uses the default Tako widths. [Secrets](/secrets/) · [Images](/images/)

## Develop and verify

```bash
tako dev --background --json
```

Request the returned HTTPS URL. Test a server-rendered route, a client navigation, a static asset, and an image. Preserve the project's selected bundler settings; the repository example uses `next build --webpack` and `tako dev next dev --webpack`.

Before deploying, run the build script and confirm `.next/tako-entry.mjs` exists. Deploy the image through [Container releases](/docker/) and check the same routes on the public hostname. Local development example: [examples/javascript/nextjs](https://github.com/tako-sh/tako/tree/master/examples/javascript/nextjs). Upstream: [Next.js adapterPath](https://nextjs.org/docs/app/api-reference/config/next-config-js/adapterPath).
