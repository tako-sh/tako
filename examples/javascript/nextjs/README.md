# Next.js on Tako

This example uses Node.js 24 and the Tako CLI. The [Next.js config](next.config.mts) wraps the app with `withTako()` from `tako.sh/nextjs`. The [Tako config](tako.toml) selects the generated image and dev server.

The SDK release pinned in this example exposes the adapter only through `import`. The `.mts` extension tells Next.js to load it as an ES module.

```toml
name = "nextjs-example"
runtime = "node@24.24.0"
preset = "nextjs"
```

## Run locally

From this directory, install the dependencies and start the dev server. The prefix keeps npm on this example’s lockfile inside the repository’s Bun workspace.

```sh
npm ci --prefix .
npm run dev
```

Open the URL printed by Tako. The home page uses `next/image` to render a photo from `public/images`.

## Preview and deploy

With Docker and Buildx running, use `npm run preview` to build and start the production image. Check the home page and its image at the preview URL.

The builder runs `npm ci` and `npm run build`. Tako packages the standalone server, the dependencies Next.js traced, the SDK entrypoint, and the public and static files. Deployment and rollback skip installation on the server.

To deploy, add a target to `tako.toml`. Replace both values with your route and an enrolled server.

```toml
[envs.production]
route = "next.example.com"
servers = ["prod"]
```

Run `tako deploy --env production` from this directory.
