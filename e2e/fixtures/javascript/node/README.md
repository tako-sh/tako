# E2E Node Fixture

Run from the repository root.

```bash
mise run test:e2e e2e/fixtures/javascript/node
```

The runner stages the built SDK under `tako-sdk/`. Tako installs the pinned Node.js runtime and npm into a Debian base. The setup command checks the version before the app is copied. The lockfile uses `--install-links` for that local SDK. Every target runs `npm ci` in the image before starting `index.ts`. The checks cover HTTP, signed storage URLs and reuse of the same installation after pruning the server's base image.
