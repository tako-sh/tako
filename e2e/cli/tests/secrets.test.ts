import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { TakoTerminal } from "../helpers/terminal";

let tempDir: string;
let takoHome: string;

beforeEach(async () => {
  tempDir = await mkdtemp(join(tmpdir(), "tako-cli-test-"));
  takoHome = join(tempDir, ".tako-home");
  await writeFile(
    join(tempDir, "tako.toml"),
    'name = "test-app"\nruntime = "bun"\n\n[envs.production]\nroute = "prod.example.com"\n',
  );
});

afterEach(async () => {
  await rm(tempDir, { recursive: true, force: true });
});

describe("secret expiry prompt", () => {
  test("accepts blank input as no expiration", async () => {
    const term = TakoTerminal.spawn({
      args: ["secret", "set", "API_KEY", "--env", "production"],
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    await term.waitForText("Enter value for API_KEY", { timeout: 5000 });
    const value = "test".repeat(10);
    term.write(value + "\r");

    await term.waitForText("Expires on", { timeout: 5000 });
    await term.waitForText("No expiration if left blank", { timeout: 5000 });
    term.press("\r");

    if (process.platform === "darwin") {
      await term.waitForText("Use iCloud Keychain?", { timeout: 5000 });
      term.press("\r");
    }

    await term.waitForText("Set API_KEY in production", { timeout: 5000 });
    expect(await term.waitForExit({ timeout: 5000 })).toBe(0);
    const summary = "(40 chars)";
    const mask = "•".repeat(24) + "…";
    for (const marker of ["•", "…"]) {
      const cell = term.cell(...term.locate(mask, marker));
      expect(cell?.isFgDefault).toBe(true);
      expect(cell?.isDim).toBe(false);
    }
    expect(term.cell(...term.locate(mask, summary))?.isDim).toBe(true);
    expect(term.rawOutput()).not.toContain(value);

    const secrets = JSON.parse(
      await readFile(join(tempDir, ".tako", "state.local.json"), "utf8"),
    ).values;
    expect(secrets.production.app.API_KEY.expires_on).toBeUndefined();
  }, 15_000);
});

test("workspace secrets keep their bindings on rotation and revoke every binding on rm", async () => {
  const run = async (args: string[], value?: string) => {
    const child = Bun.spawn([process.env.TAKO_BIN ?? "tako", "secret", ...args], {
      cwd: tempDir,
      env: { ...process.env, HOME: tempDir, TAKO_HOME: takoHome },
      stdin: value ? new Blob([value]) : "ignore",
      stdout: "pipe",
      stderr: "pipe",
    });
    const [out, error, exit] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    expect(exit, error).toBe(0);
    if (value) expect(out + error).not.toContain(value);
    return out;
  };
  const list = async () => JSON.parse(await run(["list", "--json"])).secrets;
  const target = ["api_key", "--env", "production"];
  await run(["set", ...target, "--no-bind"], "value-0");
  expect((await list())[0].bindings.production).toEqual({});
  await run(["bind", ...target, "--service", "web"]);
  await run(["bind", ...target, "--project", "jobs"]);
  await run(["set", ...target], "value-1");
  const [key] = await list();
  expect(key.name).toBe("API_KEY");
  expect(key.bindings.production).toEqual({ "test-app": ["web"], jobs: [] });
  await run(["unbind", ...target, "--service", "web"]);
  expect((await list())[0].bindings.production).toEqual({ jobs: [] });
  await run(["bind", ...target]);
  await run(["rm", ...target, "-y"]);
  expect(await list()).toEqual([]);
  await run(["set", ...target], "value-2");
  expect((await list())[0].bindings.production).toEqual({ "test-app": [] });
}, 30000);
