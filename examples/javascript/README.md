# JavaScript Examples

JavaScript runtime examples for Tako.

## Available

- `demo/`: TanStack Start app using the `tako.sh` SDK with tenant-aware routing.
- `tanstack-start/`: TanStack Start app based on `TanStack/router` `start-basic`, with `tako.sh/vite` server-entry wrapping.
- `nextjs/` builds a Node.js 24 image from an explicit Dockerfile. The Next.js adapter produces the standalone server and the SDK entrypoint.

## Run

From repository root:

```bash
just tako examples/javascript/demo dev
```

Build demo for deploy:

```bash
cd examples/javascript/demo
bun run build
```

Run TanStack Start directly from the example directory:

```bash
cd examples/javascript/tanstack-start
bun install
bun run dev
```

Run Next.js locally with Node.js 24 and the Tako CLI installed.

```bash
cd examples/javascript/nextjs
npm ci
npm run dev
```

The example's `dev.mjs` starts Next.js through the SDK so Tako receives the listening port. For production, set the destination and route in `tako.toml` and run `tako deploy`. The Dockerfile installs the locked dependencies, builds Next.js and copies the standalone server, SDK, public files and static assets into the release image.
