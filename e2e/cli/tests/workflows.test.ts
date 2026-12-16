import { describe, expect, test } from "bun:test";
import { run } from "../helpers/terminal";

describe("tako workflow", () => {
  test("help lists the run commands", async () => {
    const { screen, exitCode } = await run(["workflow", "--help"], { cols: 200 });
    expect(exitCode).toBe(0);
    expect(screen).toContain("Inspect, retry, and cancel workflow runs of a deployed environment");
    for (const command of ["list", "show", "retry", "cancel"]) {
      expect(screen).toContain(command);
    }
  });

  test("list help documents filters", async () => {
    const { screen, exitCode } = await run(["workflow", "list", "--help"], { cols: 200 });
    expect(exitCode).toBe(0);
    expect(screen).toContain("--status <STATUS>");
    expect(screen).toContain("pending, running, succeeded, cancelled, dead");
    expect(screen).toContain("--name <NAME>");
    expect(screen).toContain("1-200 (default 50)");
    expect(screen).toContain("--server <SERVER>");
  });

  test("cancel help offers --yes", async () => {
    const { screen, exitCode } = await run(["workflow", "cancel", "--help"], { cols: 200 });
    expect(exitCode).toBe(0);
    expect(screen).toContain("<RUN_ID>");
    expect(screen).toContain("--yes");
  });

  test("rejects an unknown status and an out-of-range limit", async () => {
    const status = await run(["workflow", "list", "--status", "failed"], { cols: 200 });
    expect(status.exitCode).toBe(2);
    expect(status.screen).toContain("invalid value 'failed'");
    expect(status.screen).toContain("pending, running, succeeded, cancelled, dead");

    const limit = await run(["workflow", "list", "--limit", "500"], { cols: 200 });
    expect(limit.exitCode).toBe(2);
    expect(limit.screen).toContain("1..=200");
  });

  test("run commands require a run id", async () => {
    const { screen, exitCode } = await run(["workflow", "retry"], { cols: 200 });
    expect(exitCode).toBe(2);
    expect(screen).toContain("<RUN_ID>");
  });
});
