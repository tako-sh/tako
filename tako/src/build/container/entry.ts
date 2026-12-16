// Executed in the builder after project commands. Literal dynamic imports let
// Bun bundle every module while deferring evaluation until SDK bootstrap.
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const { root, main, hook, workerOnly, entry, node } = JSON.parse(process.argv[1]);
// Keep module specifiers literal for the bundler. JSON handles quotes and
// backslashes but leaves JS line separators and markup delimiters intact.
function literal(value) {
  return JSON.stringify(value).replace(
    /[<>\u2028\u2029]/g,
    (char) => "\\u" + char.charCodeAt(0).toString(16).padStart(4, "0"),
  );
}

const loader = (path) => `() => import(${literal("./" + path)})`;

function modules(kind) {
  const dir = join(root, kind);
  if (!existsSync(dir)) return "[]";
  const items = [];
  for (const file of readdirSync(dir, { withFileTypes: true })) {
    const name = file.name;
    if (file.isDirectory() && kind !== "workflows" && kind !== "network-handlers") {
      throw new Error(`Nested ${kind} directory '${name}' is not supported`);
    }
    if (
      !file.isFile() ||
      /^[._]/.test(name) ||
      /\.d\.m?ts$/.test(name) ||
      !/\.(js|ts|tsx|mjs|mts)$/.test(name)
    )
      continue;
    items.push(`{ file: ${literal(name)}, load: ${loader(join(dir, name))} }`);
  }
  return `[${items.sort().join(", ")}]`;
}

const workflows = modules("workflows");
const fallback = !main || (workerOnly && !existsSync(main) && workflows !== "[]");
const app = fallback
  ? "async () => ({ default: () => new Response(null, {status: 404}) })"
  : loader(main);
// Node's server and worker entrypoints discover app modules on disk.
// Resolve the SDK from this project, including hoisted workspace installs.
let http = main;
if (node && fallback) {
  http = ".tako-empty.generated.mjs";
  writeFileSync(http, "export default () => new Response(null, { status: 404 });", { flag: "wx" });
}
const dispatch = node
  ? `if (process.env.TAKO_RELEASE_ROLE === "http" || process.env.TAKO_RELEASE_ROLE === "worker") {
  const worker = process.env.TAKO_RELEASE_ROLE === "worker";
  if (!worker) process.argv[2] = ${literal(http)};
  const role = worker ? "node-worker.mjs" : "node-server.mjs";
  await import(new URL("./entrypoints/" + role, import.meta.resolve("tako.sh")));
} else `
  : "";
writeFileSync(
  entry,
  `import { startBunRelease } from "tako.sh/bun-release";
${dispatch}await startBunRelease({
  app: ${app},
  hook: ${hook ? loader(hook) : "undefined"},
  modules: {
    channels: ${modules("channels")},
    presence: ${modules("presence")},
    stores: ${modules("stores")},
  },
  workflows: ${workflows},
  networkHandlers: ${modules("network-handlers")},
});
`,
  { flag: "wx" },
);
