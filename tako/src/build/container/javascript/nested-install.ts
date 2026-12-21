// Bound Nub's workspace discovery at the chosen lockfile. A local empty
// workspace keeps ancestor manifests available to lifecycle scripts.
const { existsSync, readFileSync, writeFileSync } = require("node:fs");
const { join } = require("node:path");
const { spawnSync } = require("node:child_process");
const root = process.argv[1];
const path = join(root, "package.json");
const original = existsSync(path) ? readFileSync(path, "utf8") : null;
const manifest = original && JSON.parse(original);
const isolate = manifest && !Object.hasOwn(manifest, "workspaces");
if (isolate) writeFileSync(path, JSON.stringify({ ...manifest, workspaces: [] }));
try {
  const result = spawnSync("nub", ["ci"], { cwd: root, stdio: "inherit" });
  if (result.error) throw result.error;
  process.exitCode = result.status ?? 1;
} finally {
  if (isolate) writeFileSync(path, original);
}
