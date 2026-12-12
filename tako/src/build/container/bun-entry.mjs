// Executed in the builder after project commands. Literal dynamic imports let
// Bun bundle every module while deferring evaluation until SDK bootstrap.
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const { root, main, hook, workerOnly, entry } = JSON.parse(process.argv[1]);
const loader = (path) => `() => import(${JSON.stringify("./" + path)})`;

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
    items.push(`{ file: ${JSON.stringify(name)}, load: ${loader(join(dir, name))} }`);
  }
  return `[${items.sort().join(", ")}]`;
}

const workflows = modules("workflows");
const fallback = !main || (workerOnly && !existsSync(main) && workflows !== "[]");
const app = fallback
  ? "async () => ({ default: () => new Response(null, {status: 404}) })"
  : loader(main);
writeFileSync(
  entry,
  `import { startBunRelease } from "tako.sh/bun-release";
await startBunRelease({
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
