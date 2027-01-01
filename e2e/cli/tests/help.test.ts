import { describe, test, expect } from "bun:test";
import { run } from "../helpers/terminal";

describe("tako --help", () => {
  test("prints usage and command list", async () => {
    const { screen, exitCode } = await run(["--help"]);

    expect(exitCode).toBe(0);
    expect(screen).toContain("Usage: tako");
    expect(screen).toContain("Commands:");
    expect(screen).toContain("deploy");
    expect(screen).toContain("init");
    expect(screen).toContain("dev");
    expect(screen).toContain("servers");
    expect(screen).toContain("secret");
    expect(screen).toContain("gen");
    expect(screen).toContain("Options:");
    expect(screen).toContain("-f, --file <FILE>");
    expect(screen).toContain("Select the Tako project file");
    expect(screen).toContain("--verbose");
    expect(screen).toContain("--ci");
  });

  test("deploy help documents release descriptions", async () => {
    const { screen, exitCode } = await run(["deploy", "--help"]);
    expect(exitCode).toBe(0);
    expect(screen).toContain("--description <DESCRIPTION>");
  });

  test("only KV restore offers offline broker recovery", async () => {
    const kv = await run(["kv", "restore", "--help"]);
    const db = await run(["db", "restore", "--help"]);
    expect(kv.exitCode).toBe(0);
    expect(db.exitCode).toBe(0);
    expect(kv.screen).toContain("--after-broker-loss");
    expect(db.screen).not.toContain("--after-broker-loss");
  });

  test("subcommand help works", async () => {
    const { screen, exitCode } = await run(["init", "--help"]);

    expect(exitCode).toBe(0);
    expect(screen).toContain("Create a Tako project file (tako.toml by default)");
    expect(screen).toContain("Usage: tako init");
  });
});

describe("tako --version", () => {
  test("prints version number", async () => {
    const { screen, exitCode } = await run(["--version"]);

    expect(exitCode).toBe(0);
    // Version is semver-like (e.g. "0.0.0") optionally followed by -<sha7>
    expect(screen).toMatch(/\d+\.\d+\.\d+/);
  });
});

describe("tako (no args)", () => {
  test("prints help when invoked with no arguments", async () => {
    const { screen, exitCode } = await run([]);

    expect(exitCode).toBe(0);
    expect(screen).toContain("Usage: tako");
    expect(screen).toContain("Commands:");
  });
});
