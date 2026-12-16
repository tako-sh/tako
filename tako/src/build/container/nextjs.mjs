// Next traces the standalone server. Use its tracer for Tako's outer HTTP
// adapter and JS roles too, so their dependencies work without a second
// install or a second copy of the framework.
import { cpSync, existsSync, mkdirSync, readFileSync, symlinkSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, isAbsolute, join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const [entry, base, output, adapter] = process.argv.slice(1);
const project = relative(base, process.cwd());
const dist = dirname(adapter);
const standalone = join(dist, "standalone");
if (!existsSync(adapter) || !existsSync(standalone)) {
  throw new Error("Next.js must produce standalone output with withTako() from tako.sh/nextjs");
}

// Next resolves paths relative to outputFileTracingRoot. The Docker
// context can contain that whole workspace in a nested directory.
const manifest = join(dist, "required-server-files.json");
const traced = existsSync(manifest)
  ? JSON.parse(readFileSync(manifest, "utf8")).relativeAppDir
  : undefined;
const app = traced ?? (existsSync(join(standalone, "server.js")) ? "" : project);
if (
  typeof app !== "string" ||
  isAbsolute(app) ||
  app.split("/").includes("..") ||
  (app && app !== project && !project.endsWith("/" + app))
) {
  throw new Error("Invalid Next.js relativeAppDir");
}
const serverRoot = join(standalone, app);
if (!existsSync(join(serverRoot, "server.js"))) {
  throw new Error("Could not locate server.js in the Next.js standalone output");
}
if (app) symlinkSync(join(app, "server.js"), join(standalone, "server.js"));
// Some Next versions finish materializing standalone after the adapter's
// onBuildComplete hook. Ensure static files reached the final output.
for (const directory of ["public", join(dist, "static")]) {
  if (existsSync(directory)) {
    cpSync(directory, join(serverRoot, directory), { recursive: true });
  }
}

const { nodeFileTrace } = createRequire(import.meta.url)("next/dist/compiled/@vercel/nft");
const sdk = import.meta.resolve("tako.sh");
const { fileList } = await nodeFileTrace(
  [
    adapter,
    entry,
    fileURLToPath(new URL("./entrypoints/node-server.mjs", sdk)),
    fileURLToPath(new URL("./entrypoints/node-worker.mjs", sdk)),
  ],
  { base, ignore: [`**/${standalone}/**`, "**/node_modules/next/**"] },
);
const copy = { recursive: true, verbatimSymlinks: true };
for (const file of fileList) {
  if (file.startsWith("../")) throw new Error("Dependency outside build context");
  const target = join(output, file);
  mkdirSync(dirname(target), { recursive: true });
  cpSync(join(base, file), target, copy);
}
cpSync(standalone, join(output, project, standalone), copy);
