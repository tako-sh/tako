import { expect, test } from "bun:test";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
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
    const workspace = { name: "shared-root", private: true, workspaces: ["apps/*", "packages/*"] };
    write("package.json", { ...workspace, scripts: { postinstall: "node scripts/setup.js" } });
    write("scripts/setup.js");
    write("bun.lock");
    write("secret.txt");
    write("node_modules/host.js");
    const service = {
      name: "web",
      dependencies: { ui: "workspace:*", "shared-root": "^1.0.0" },
      scripts: { postinstall: "node setup.js" },
    };
    write("apps/web/package.json", service);
    write("apps/web/setup.js");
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
    write("packages/ui/tsconfig.json", {
      extends: ["../../config/ui", "../../node_modules/hidden.json"],
    });
    write("config/ui.json", { extends: "./cycle" });
    write("config/cycle.json", { extends: "./ui" });
    write("node_modules/hidden.json", {});
    write("apps/admin/tsconfig.json", { extends: "../../config/private.json" });
    write("config/private.json", {});
    write("packages/util/package.json", { name: "util", dependencies: { ui: "workspace:*" } });
    write("packages/util/index.js");

    // macOS temporary directories can be reached through a symlink.
    const alias = join(directory, "linked-root");
    symlinkSync("root", alias, "dir");
    const result = Bun.spawnSync([process.execPath, "-e", collect, alias, output], {
      cwd: join(alias, "apps/web"),
    });
    expect(result.exitCode, result.stderr.toString()).toBe(0);
    for (const file of [
      "bun.lock",
      "package.json",
      "apps/web/server.ts",
      "apps/web/setup.js",
      "packages/ui/index.js",
      "config/ui.json",
      "config/cycle.json",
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
      "scripts/setup.js",
      "apps/admin/private.js",
      "config/private.json",
    ]) {
      expect(existsSync(join(output, file)), file).toBe(false);
    }
    expect(JSON.parse(readFileSync(join(output, "package.json"), "utf8"))).toEqual(workspace);
    expect(JSON.parse(readFileSync(join(output, "apps/web/package.json"), "utf8"))).toEqual(
      service,
    );
    expect(JSON.parse(readFileSync(join(output, "apps/admin/package.json"), "utf8"))).toEqual({
      name: "admin",
    });
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test("a nested service can load the workspace root as a local runtime dependency", () => {
  const directory = mkdtempSync(join(tmpdir(), "tako-root-package-"));
  try {
    const root = join(directory, "root");
    const output = join(directory, "out");
    const service = join(root, "apps/web");
    mkdirSync(service, { recursive: true });
    mkdirSync(join(root, "apps/admin"));
    const manifest = {
      name: "shared-root",
      workspaces: ["apps/*"],
      exports: "./lib.js",
      scripts: { postinstall: "node setup.js" },
    };
    writeFileSync(join(root, "package.json"), JSON.stringify(manifest));
    writeFileSync(join(root, "lib.js"), 'module.exports = "shared";');
    writeFileSync(join(root, "setup.js"), "");
    writeFileSync(join(root, ".env"), "private");
    writeFileSync(join(root, "apps/admin/package.json"), '{"name":"admin"}');
    writeFileSync(join(root, "apps/admin/private.js"), "");
    writeFileSync(
      join(service, "package.json"),
      '{"name":"web","dependencies":{"shared-root":"file:../.."}}',
    );
    writeFileSync(join(service, "server.cjs"), 'console.log(require("shared-root"));');
    const run = (workspace: string) => {
      // Recreate the package manager's local dependency link.
      mkdirSync(join(workspace, "node_modules"));
      symlinkSync("..", join(workspace, "node_modules/shared-root"), "dir");
      const result = Bun.spawnSync([process.execPath, "--no-install", "server.cjs"], {
        cwd: join(workspace, "apps/web"),
      });
      expect(result.exitCode, result.stderr.toString()).toBe(0);
      expect(result.stdout.toString().trim()).toBe("shared");
    };
    run(root);
    const staged = Bun.spawnSync([process.execPath, "-e", collect, root, output], { cwd: service });
    expect(staged.exitCode, staged.stderr.toString()).toBe(0);
    run(output);
    expect(JSON.parse(readFileSync(join(output, "package.json"), "utf8"))).toEqual(manifest);
    expect(existsSync(join(output, "setup.js"))).toBe(true);
    expect(existsSync(join(output, "apps/admin/private.js"))).toBe(false);
    expect(existsSync(join(output, ".env"))).toBe(false);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test("a staged Bun service can resolve aliases from transitive workspace tsconfigs", () => {
  const directory = mkdtempSync(join(tmpdir(), "tako-tsconfig-"));
  try {
    const root = join(directory, "root");
    const output = join(directory, "out");
    const service = join(root, "apps/web");
    mkdirSync(service, { recursive: true });
    writeFileSync(join(root, "tsconfig.json"), '{ "extends": "./tsconfig.base.json" }');
    writeFileSync(
      join(root, "tsconfig.base.json"),
      `{
        // Shared runtime imports
        "compilerOptions": { "baseUrl": ".", "paths": { "@app/*": ["apps/web/*"] } },
      }`,
    );
    writeFileSync(join(root, "tsconfig.other.json"), "{}");
    writeFileSync(join(service, "tsconfig.json"), '{ "extends": "../../tsconfig.json" }');
    writeFileSync(join(service, "value.ts"), 'export const value = "resolved";');
    writeFileSync(
      join(service, "main.ts"),
      'import { value } from "@app/value"; console.log(value);',
    );
    const run = (cwd: string) => {
      const result = Bun.spawnSync([process.execPath, "--no-install", "main.ts"], { cwd });
      expect(result.exitCode, result.stderr.toString()).toBe(0);
      expect(result.stdout.toString().trim()).toBe("resolved");
    };
    run(service);
    const staged = Bun.spawnSync([process.execPath, "-e", collect, root, output], { cwd: service });
    expect(staged.exitCode, staged.stderr.toString()).toBe(0);
    expect(existsSync(join(output, "tsconfig.other.json"))).toBe(false);
    run(join(output, "apps/web"));
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});
