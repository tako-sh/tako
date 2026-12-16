import { expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

const collect = readFileSync(
  resolve(import.meta.dirname, "../../../tako/src/build/container/workspace.mjs"),
  "utf8",
);

test("the source image keeps workspace resolution without unrelated apps or installed dependencies", () => {
  const directory = mkdtempSync(join(tmpdir(), "tako-workspace-"));
  try {
    const root = join(directory, "root");
    const output = join(directory, "out");
    const write = (path: string, content: unknown = "") => {
      const file = join(root, path);
      mkdirSync(dirname(file), { recursive: true });
      writeFileSync(file, JSON.stringify(content));
    };
    write("package.json", { private: true, workspaces: ["apps/*", "packages/*"] });
    write("bun.lock");
    write("secret.txt");
    write("node_modules/host.js");
    write("apps/web/package.json", { name: "web", dependencies: { ui: "workspace:*" } });
    write("apps/web/server.ts");
    write("apps/web/node_modules/host.js");
    write("apps/admin/package.json", {
      name: "admin",
      scripts: { postinstall: "node private.js" },
    });
    write("apps/admin/private.js");
    write("packages/ui/package.json", { name: "ui", dependencies: { util: "workspace:*" } });
    write("packages/ui/node_modules/host.js");
    write("packages/ui/.npmrc", "private");
    write("packages/ui/index.js");
    write("packages/util/package.json", { name: "util", dependencies: { ui: "workspace:*" } });
    write("packages/util/index.js");

    const result = Bun.spawnSync([process.execPath, "-e", collect, root, output], {
      cwd: join(root, "apps/web"),
    });
    expect(result.exitCode, result.stderr.toString()).toBe(0);
    for (const file of [
      "bun.lock",
      "package.json",
      "apps/web/server.ts",
      "packages/ui/index.js",
      "packages/util/index.js",
    ]) {
      expect(existsSync(join(output, file)), file).toBe(true);
    }
    for (const file of [
      "node_modules",
      "apps/web/node_modules",
      "packages/ui/node_modules",
      "packages/ui/.npmrc",
      "secret.txt",
      "apps/admin/private.js",
    ]) {
      expect(existsSync(join(output, file)), file).toBe(false);
    }
    expect(JSON.parse(readFileSync(join(output, "apps/admin/package.json"), "utf8"))).toEqual({
      name: "admin",
    });
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});
