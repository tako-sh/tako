---
title: Next.js
description: "Run Next.js with Tako's adapter, standalone build, local HTTPS, and image optimizer, then verify the generated server entry before deployment."
---

Build Next.js in your own Node.js Dockerfile and use `withTako()` from the JavaScript SDK. The [example app](https://github.com/tako-sh/tako/tree/master/examples/javascript/nextjs) uses Next.js 16.3 with top-level [`adapterPath`](https://nextjs.org/docs/app/api-reference/config/next-config-js/adapterPath) support.

## Configure the adapter

Install `tako.sh` as a production dependency and wrap the existing Next.js configuration.

```ts next.config.ts
import { withTako } from "tako.sh/nextjs";

export default withTako({
  reactStrictMode: true,
});
```

`withTako()` enables standalone output, the Tako adapter, local development origins, and Tako's `next/image` loader. Keep routes, React components and Server Actions in Next.js. Access [secrets](/secrets/) only on the server. The loader uses Tako's default [image widths](/images/).

Set the Dockerfile and a local development command in `tako.toml`. Remove any previous `runtime` and `preset` entries.

```toml tako.toml
name = "next-app"
container = "Dockerfile"
dev = ["node", "node_modules/tako.sh/dist/entrypoints/node-dev.mjs", "dev.mjs"]

[envs.production]
route = "next.example.com"
servers = ["prod"]
```

## Build the production image

Keep a `build` script that runs `next build` with your project's bundler settings. This Dockerfile assumes a single npm project with a committed `package-lock.json`, a `public` directory and the default `.next` output. Omit the last `COPY` if the app has no `public` directory. Exclude `node_modules`, `.next` and local environment files from the [build context](/dockerfile/#control-build-inputs).

```dockerfile Dockerfile
FROM node:24-bookworm-slim AS build
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci
COPY . .
RUN npm run build

FROM node:24-bookworm-slim
WORKDIR /app
ENV NODE_ENV=production
COPY package.json package-lock.json ./
RUN npm ci --omit=dev
COPY --from=build /app/.next/tako-entry.mjs ./.next/tako-entry.mjs
COPY --from=build /app/.next/standalone ./.next/standalone
COPY --from=build /app/.next/static ./.next/standalone/.next/static
COPY --from=build /app/public ./.next/standalone/public
CMD ["node", "node_modules/tako.sh/dist/entrypoints/node-server.mjs", ".next/tako-entry.mjs"]
```

The adapter generates `.next/tako-entry.mjs`. The SDK loads this wrapper, starts the standalone server and handles authenticated health requests. The static and public files belong under `.next/standalone` so the server can find them.

## Develop and verify

Create `dev.mjs` beside `tako.toml`. The SDK starts `next dev` and reports readiness to the local Tako proxy. This example uses webpack.

```js dev.mjs
import { createNextjsFetchHandler } from "tako.sh/nextjs";

export default createNextjsFetchHandler(new URL(import.meta.resolve("next/dist/bin/next")), {
  argv: ["dev", "--webpack", "--hostname", "127.0.0.1"],
  cwd: new URL(".", import.meta.url),
});
```

```bash
tako dev --background --json
```

Request the returned HTTPS URL. Test a server-rendered route, client navigation, a static asset and an image. Run [`tako preview`](/deployment/#preview-locally) to check the production image, then follow [Container Releases](/docker/) to deploy. Repeat the checks on the public hostname.
