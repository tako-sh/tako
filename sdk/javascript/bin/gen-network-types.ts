#!/usr/bin/env bun

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { generateNetworkTypes } from "../src/network/generate";

export { generateNetworkTypes };

if (import.meta.main) {
  const [root, declarationDir, app] = process.argv.slice(2);
  if (!root || !declarationDir || !app) {
    throw new Error("usage: tako-gen-network-types <app-root> <declaration-dir> <app-name>");
  }
  process.stdout.write(
    JSON.stringify(
      await generateNetworkTypes(
        resolve(root),
        resolve(declarationDir),
        app,
        JSON.parse(readFileSync(0, "utf8")).imports,
      ),
    ),
  );
}
