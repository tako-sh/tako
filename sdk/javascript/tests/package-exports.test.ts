import { describe, expect, test } from "bun:test";
import { existsSync, lstatSync, readFileSync, readdirSync } from "node:fs";
import { resolve } from "node:path";

const sdkRoot = resolve(import.meta.dirname, "..");

function readPackageJson(): {
  exports: Record<string, unknown>;
  files?: string[];
  peerDependencies?: Record<string, string>;
  peerDependenciesMeta?: Record<string, Record<string, unknown>>;
} {
  return JSON.parse(readFileSync(resolve(sdkRoot, "package.json"), "utf8")) as {
    exports: Record<string, unknown>;
    files?: string[];
    peerDependencies?: Record<string, string>;
    peerDependenciesMeta?: Record<string, Record<string, unknown>>;
  };
}

describe("package exports", () => {
  test("declares the vite export from dist output", () => {
    const packageJson = readPackageJson();

    expect(packageJson.exports["./vite"]).toEqual({
      types: "./dist/vite.d.mts",
      import: "./dist/vite.mjs",
    });
  });

  test("exposes the Next.js adapter to ESM and the CommonJS loader for next.config.ts", () => {
    const packageJson = readPackageJson();

    expect(packageJson.exports["./nextjs"]).toEqual({
      types: "./dist/nextjs.d.mts",
      import: "./dist/nextjs.mjs",
      require: "./dist/nextjs.mjs",
    });
  });

  test("declares the browser-safe /client export", () => {
    const packageJson = readPackageJson();

    expect(packageJson.exports["./client"]).toEqual({
      types: "./dist/client.d.ts",
      import: "./dist/client.js",
    });
  });

  test("declares the browser-safe /runtime export", () => {
    const packageJson = readPackageJson();

    expect(packageJson.exports["./runtime"]).toEqual({
      types: "./dist/runtime.d.mts",
      import: "./dist/runtime.mjs",
    });
  });

  test("declares the server-only export", () => {
    const packageJson = readPackageJson();

    expect(packageJson.exports["./server"]).toEqual({
      types: "./dist/server.d.mts",
      import: "./dist/server.mjs",
    });
  });

  test("declares the /react export", () => {
    const packageJson = readPackageJson();

    expect(packageJson.exports["./react"]).toEqual({
      types: "./dist/react.d.ts",
      import: "./dist/react.js",
    });
  });

  test("declares react as an optional peer dependency", () => {
    const packageJson = readPackageJson();

    expect(packageJson.peerDependencies?.react).toBe(">=18");
    expect(packageJson.peerDependenciesMeta?.react?.optional).toBe(true);
  });

  test("publishes agent skills from the package root", () => {
    const packageJson = readPackageJson();
    const skillsDir = resolve(sdkRoot, "skills");
    const skillsStat = lstatSync(skillsDir);

    expect(packageJson.files).toContain("skills");
    expect(skillsStat.isDirectory()).toBe(true);
    expect(skillsStat.isSymbolicLink()).toBe(false);
    const expectedSkills = ["tako", "tako-sdk-go", "tako-sdk-js", "tako-sdk-rust"];
    expect(readdirSync(skillsDir).sort()).toEqual(expectedSkills);

    for (const slug of expectedSkills) {
      expect(existsSync(resolve(skillsDir, slug, "SKILL.md"))).toBe(true);
    }
  });

  test("publishes agent skills with unique install names", () => {
    const skillsDir = resolve(sdkRoot, "skills");
    const slugs = readdirSync(skillsDir).sort();
    const names = new Set<string>();

    for (const slug of slugs) {
      const skill = readFileSync(resolve(skillsDir, slug, "SKILL.md"), "utf8");
      const name = skill.match(/^name:\s*([a-z0-9-]+)\s*$/m)?.[1];

      expect(name).toBe(slug);
      if (!name) continue;
      expect(names.has(name)).toBe(false);
      names.add(name);
    }
  });
});
