# E2E Node Fixture

Run from the repository root.

```bash
just e2e e2e/fixtures/javascript/node
```

The runner stages the built SDK under `tako-sdk/`. The Dockerfile uses `npm ci --install-links` and Node.js 24 to load `index.ts` through the SDK server entrypoint. The checks cover HTTP, signed storage URLs and a cold start after pruning the server's image cache.
