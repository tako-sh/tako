# JavaScript Examples

JavaScript runtime examples for Tako.

## Available

- `demo/`: TanStack Start app using the `tako.sh` SDK with tenant-aware routing.
- `tanstack-start/`: TanStack Start app based on `TanStack/router` `start-basic`, with `tako.sh/vite` server-entry wrapping.
- [Next.js](nextjs/) uses the `nextjs` preset with Node.js 24. The Next.js adapter produces the standalone server and the SDK entrypoint.

## Run

From repository root:

```bash
mise run tako examples/javascript/demo dev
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

Run Next.js locally with Node.js 24 and the Tako CLI installed. The example has its own npm lockfile inside this Bun workspace, so pass `--prefix .` to npm.

```bash
cd examples/javascript/nextjs
npm ci --prefix .
npm run dev
```

Run `npm run preview` to check the generated production image with Docker and Buildx. For deployment instructions, see the [Next.js example](nextjs/README.md).
