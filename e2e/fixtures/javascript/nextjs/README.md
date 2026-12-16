# E2E Next.js Fixture

Run from the repository root.

```bash
mise run test:e2e e2e/fixtures/javascript/nextjs
```

The runner stages the built SDK under `tako-sdk/`. The generated Next.js image runs `npm ci --install-links` and `next build` with Node.js 24. The `withTako` adapter generates `.next/tako-entry.mjs` and configures the image loader. No server install is needed.

The runtime image places `public` and `.next/static` beside the standalone server. The runner checks server-rendered HTML, a public marker and a hashed framework asset through the deployed route.
