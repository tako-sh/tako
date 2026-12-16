// Keep the workspace layout for frozen installs. All workspaces need their
// manifests, but only the service and its local dependencies need source.
const { cpSync, readdirSync, readFileSync, realpathSync, writeFileSync } = require("node:fs");
const { basename, dirname, join, relative, resolve } = require("node:path");
const [workspace, output, ...patchPaths] = process.argv.slice(1);
// The CLI path and the working directory may use different symlink aliases.
const root = realpathSync(workspace);
const service = realpathSync(process.cwd());
const skip = new Set([
  "node_modules",
  ".pnpm-store",
  ".npm",
  ".bun",
  ".git",
  ".tako",
  ".npmrc",
  "Tako.generated.Dockerfile",
]);
const allowed = (path) => !skip.has(basename(path)) && !basename(path).startsWith(".env");
const include = new Set([service]);
const packages = new Map();

function selected(path) {
  // A dependency on the root package doesn't select every sibling package.
  let rootSource = include.has(root);
  for (let dir = path; dir.startsWith(root + "/"); dir = dirname(dir)) {
    if (include.has(dir)) return true;
    if (packages.has(dir)) rootSource = false;
  }
  return rootSource;
}

if (service !== root) {
  for (const name of [
    "bun.lock",
    "bun.lockb",
    "bunfig.toml",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    ".pnpmfile.cjs",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "patches",
    "tsconfig.json",
  ]) {
    include.add(join(root, name));
  }
  // Only match regular files encountered in the filtered workspace. A patch
  // path cannot select an entire directory or bypass the cache exclusions.
  const patches = new Set(patchPaths.map((path) => resolve(root, path)));
  const jsonFiles = new Set();
  const byName = new Map();
  const directories = [root];
  for (const dir of directories) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name);
      if (!allowed(path)) continue;
      if (entry.isDirectory()) directories.push(path);
      if (!entry.isFile()) continue;
      if (patches.has(path)) include.add(path);
      if (!/\.jsonc?$/.test(entry.name)) continue;
      jsonFiles.add(path);
      if (entry.name !== "package.json") continue;
      const text = readFileSync(path, "utf8");
      let pkg;
      try {
        pkg = (globalThis.Bun?.JSONC ?? JSON).parse(text);
      } catch {
        // Test fixtures and generated outputs may contain arbitrary JSON.
        // The package manager validates the actual workspace manifests.
        include.add(path);
        continue;
      }
      if (!pkg || typeof pkg !== "object") continue;
      packages.set(dir, pkg);
      include.add(path);
      if (pkg.name) byName.set(pkg.name, dir);
    }
  }

  // Resolve transitive workspace dependencies once, including cycles. A
  // workspace root can also declare dependencies shared by the service.
  const queue = new Set([root, service]);
  for (const dir of queue) {
    const pkg = packages.get(dir);
    if (!pkg) continue;
    for (const [name, spec] of Object.entries({
      ...pkg.peerDependencies,
      ...pkg.optionalDependencies,
      ...pkg.dependencies,
    })) {
      if (typeof spec !== "string") continue;
      let dependency = byName.get(name);
      const local = spec.replace(/^(file|link|workspace):/, "");
      const isPath = /^(file|link):/.test(spec) || /^\.{1,2}(\/|$)/.test(local);
      if (isPath) {
        dependency = resolve(dir, local);
      } else if (spec.startsWith("workspace:")) {
        const alias = local.replace(/@[^@]+$/, "");
        dependency = byName.get(alias) ?? dependency;
      }
      if (dependency === root) {
        // A registry package can share the root's name. Only local references
        // from another package require the root's files and lifecycle scripts.
        if (dir !== root && (isPath || spec.startsWith("workspace:"))) include.add(root);
        continue;
      }
      if (!dependency?.startsWith(root + "/")) continue;
      include.add(dependency);
      queue.add(dependency);
    }
  }

  // Bun resolves path aliases at runtime. Follow local extends chains from
  // retained configs, using only regular files seen in the filtered tree.
  const configs = new Set();
  for (const path of jsonFiles) {
    if (basename(path) === "tsconfig.json" && selected(path)) configs.add(path);
  }
  for (const path of configs) {
    let config;
    try {
      config = (globalThis.Bun?.JSONC ?? JSON).parse(readFileSync(path, "utf8"));
    } catch {
      continue;
    }
    for (const ref of [config?.extends].flat()) {
      if (typeof ref !== "string" || !/^\.{1,2}\//.test(ref)) continue;
      const base = resolve(dirname(path), ref);
      const file = jsonFiles.has(base) ? base : base + ".json";
      if (jsonFiles.has(file)) {
        include.add(file);
        configs.add(file);
      }
    }
  }
}

const parents = new Set([root]);
for (const path of include) {
  for (let dir = dirname(path); dir.startsWith(root + "/"); dir = dirname(dir)) {
    parents.add(dir);
  }
}
cpSync(root, output, {
  recursive: true,
  verbatimSymlinks: true,
  filter(path) {
    if (!allowed(path)) return false;
    if (parents.has(path)) return true;
    return selected(path);
  },
});

// npm ci runs lifecycle scripts at the workspace root and in sibling
// packages. Keep scripts only where we also ship the package's source.
for (const [dir, pkg] of packages) {
  if (selected(dir) || !pkg.scripts) continue;
  delete pkg.scripts;
  writeFileSync(join(output, relative(root, dir), "package.json"), JSON.stringify(pkg));
}
