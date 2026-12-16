/**
 * Tests for `tako doctor` output formatting.
 *
 * Doctor produces rich structured output with sections, labels,
 * status values, and hints — exercising heading(), row(), hint(),
 * brand_success(), brand_warning(), brand_muted().
 */

import { describe, test, expect, beforeEach, afterEach } from "bun:test";
import { run } from "../helpers/terminal";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

let tempDir: string;
let takoHome: string;

beforeEach(async () => {
  tempDir = await mkdtemp(join(tmpdir(), "tako-cli-test-"));
  takoHome = join(tempDir, ".tako");
});

afterEach(async () => {
  await rm(tempDir, { recursive: true, force: true });
});

describe("tako doctor", () => {
  test("shows Paths section with Config and Data labels", async () => {
    const { screen, exitCode } = await run(["doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(exitCode).toBe(0);
    expect(screen).toContain("Paths");
    expect(screen).toContain("Config");
    expect(screen).toContain("Data");
    // Path may wrap across lines in 80-col terminal, so check for .tako suffix
    expect(screen).toContain(".tako");
  });

  test("shows Local CA section with status", async () => {
    const { screen } = await run(["doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).toContain("Local CA");
    expect(screen).toContain("Status");
    expect(screen).toContain("not created");
  });

  test("shows Development server section", async () => {
    const { screen } = await run(["doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).toContain("Development server");
    expect(screen).toContain("not running");
  });

  test("styles headings, hints and warning statuses", async () => {
    const { term } = await run(["doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(term.cell(...term.locate("Paths"))?.isBold).toBe(true);
    expect(term.cell(...term.locate("Directory where Tako stores"))?.isDim).toBe(true);
    for (const status of ["not created", "not running"]) {
      const rgb = term.fgRgb(...term.locate(status));
      expect(rgb).not.toBeNull();
      expect(rgb![0]).toBeGreaterThan(200);
      expect(rgb![1]).toBeGreaterThan(180);
      expect(rgb![2]).toBeGreaterThan(120);
    }
  });
});

// Platform-specific sections
const isLinux = process.platform === "linux";
const isMacOS = process.platform === "darwin";

describe.if(isLinux)("tako doctor (Linux)", () => {
  test("shows Port Redirect section", async () => {
    const { screen } = await run(["doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).toContain("Port Redirect");
    expect(screen).toContain("Alias");
    expect(screen).toContain("Persistence");
  });

  test("does not show Dev Proxy section", async () => {
    const { screen } = await run(["doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).not.toContain("Dev Proxy");
    expect(screen).not.toContain("Launchd");
  });
});

describe.if(isMacOS)("tako doctor (macOS)", () => {
  test("shows Dev Proxy section", async () => {
    const { screen } = await run(["doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).toContain("Dev Proxy");
  });

  test("does not show Port Redirect section", async () => {
    const { screen } = await run(["doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).not.toContain("Port Redirect");
  });
});

describe("tako doctor --ci", () => {
  test("produces no ANSI RGB color codes", async () => {
    const { term, exitCode } = await run(["--ci", "doctor"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(exitCode).toBe(0);
    const raw = term.rawOutput();
    // eslint-disable-next-line no-control-regex
    expect(raw).not.toMatch(/\x1b\[38;2;\d+;\d+;\d+m/);
  });
});
