// With the full context present, Nub can follow an enclosing workspace
// past the selected lockfile. Hide only its workspace markers during this
// image step. Keep the source at its original path for lifecycle scripts.
const { existsSync, mkdtempSync, renameSync, rmdirSync } = require("node:fs");
const { dirname, join } = require("node:path");
const { spawnSync } = require("node:child_process");
const [context, root] = process.argv.slice(1);
const saved = mkdtempSync(join(context, ".tako-outer-"));
const moved = [];
try {
  for (let dir = dirname(root); dir === context || dir.startsWith(context + "/"); dir = dirname(dir)) {
    for (const name of ["package.json", "pnpm-workspace.yaml"]) {
      const path = join(dir, name);
      if (!existsSync(path)) continue;
      const backup = join(saved, String(moved.length));
      renameSync(path, backup);
      moved.push([path, backup]);
    }
  }
  const result = spawnSync("nub", ["ci"], { cwd: root, stdio: "inherit" });
  if (result.error) throw result.error;
  process.exitCode = result.status ?? 1;
} finally {
  for (const [path, backup] of moved) renameSync(backup, path);
  rmdirSync(saved);
}
