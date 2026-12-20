# E2E Bun Fixture

Run from the repository root.

```bash
mise run e2e e2e/fixtures/javascript/bun
```

The generated image compiles HTTP and release-hook code into `/usr/local/bin/tako-app.aot` and ships the matching Bun runtime in a separate layer. The hook receives an argument containing spaces, reads `migrations/input.txt` from `build.include` and writes to the app's persistent data directory.

The runner verifies the live process on Debian Bookworm, checks that the image excludes the source tree, JS tools and `node_modules`, and exercises deployment failure, restart, cold start and rollback.
