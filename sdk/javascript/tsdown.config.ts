import { defineConfig } from "tsdown";

const shared = {
  format: "esm" as const,
  dts: true,
  outDir: "dist",
  target: "esnext",
  deps: {
    onlyBundle: false as const,
    neverBundle: ["vite", "react", "react-dom", "tako.sh"],
  },
};

export default defineConfig([
  {
    ...shared,
    platform: "node",
    clean: true,
    minify: false,
    entry: {
      cli: "bin/cli.ts",
      index: "src/index.ts",
      runtime: "src/runtime.ts",
      server: "src/server.ts",
      vite: "src/vite.ts",
      internal: "src/internal.ts",
      nextjs: "src/nextjs/index.ts",
      "nextjs/image-loader": "src/nextjs/image-loader.ts",
      "gen-channel-types": "bin/gen-channel-types.ts",
      "gen-network-types": "bin/gen-network-types.ts",
      "gen-store-types": "bin/gen-store-types.ts",
      "entrypoints/bun-release": "src/tako/entrypoints/bun-release.ts",
      "entrypoints/bun-server": "src/tako/entrypoints/bun-server.ts",
      "entrypoints/node-server": "src/tako/entrypoints/node-server.ts",
      "entrypoints/bun-worker": "src/tako/entrypoints/bun-worker.ts",
      "entrypoints/node-worker": "src/tako/entrypoints/node-worker.ts",
      "entrypoints/bun-dev": "src/tako/entrypoints/bun-dev.ts",
      "entrypoints/node-dev": "src/tako/entrypoints/node-dev.ts",
    },
  },
  {
    ...shared,
    platform: "browser",
    minify: true,
    entry: {
      client: "src/client.ts",
      react: "src/react.ts",
    },
  },
]);
