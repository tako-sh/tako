/**
 * Tests for --dry-run flag behavior.
 *
 * Verifies that --dry-run shows what would happen without performing
 * side effects, and that the output formatting (environment warning,
 * skip markers, colors) is correct.
 */

import { describe, test, expect, beforeEach, afterEach } from "bun:test";
import { networkFixture } from "../helpers/network";
import { TakoTerminal, run } from "../helpers/terminal";
import { appendFile, mkdtemp, readFile, realpath, writeFile, rm, mkdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const TAKO_BIN =
  process.env.TAKO_BIN ?? resolve(import.meta.dirname, "..", "..", "..", "target", "debug", "tako");

let tempDir: string;
let takoHome: string;

beforeEach(async () => {
  // Network persistence rejects symlink ancestors, including macOS /var.
  tempDir = await realpath(await mkdtemp(join(tmpdir(), "tako-cli-test-")));
  takoHome = join(tempDir, ".tako");
});

afterEach(async () => {
  await rm(tempDir, { recursive: true, force: true });
});

async function setupProject(
  opts: {
    servers?: Record<string, { host: string; port?: number }>;
    env?: string;
    runtime?: "bun" | "node";
  } = {},
) {
  await writeFile(join(tempDir, "package.json"), JSON.stringify({ name: "dry-run-app" }));

  const envName = opts.env ?? "production";
  const runtime = opts.runtime ?? "bun";
  const serverEntries = opts.servers ?? {};
  const serverNames = Object.keys(serverEntries);

  let takoToml = `name = "dry-run-app"\nruntime = "${runtime}"\nmain = "index.ts"\n\n[envs.${envName}]\nroute = "dry-run-app.example.com"\n`;
  if (serverNames.length > 0) {
    const network = networkFixture(takoHome, serverEntries);
    takoToml += `servers = [${serverNames.map((n) => `"${n}"`).join(", ")}]\n`;
    takoToml += `network = "${network}"\n`;
  }
  await writeFile(join(tempDir, "tako.toml"), takoToml);
}

describe("--dry-run appears in help", () => {
  test("shows --dry-run in global options", async () => {
    const { term } = await run(["--help"], { rows: 40 });
    expect(term.fullText()).toContain("--dry-run");
  });

  test("shows --dry-run in subcommand help", async () => {
    const { term } = await run(["deploy", "--help"], { rows: 30 });
    expect(term.fullText()).toContain("--dry-run");
  });
});

describe("application lifecycle", () => {
  for (const action of ["start", "stop"]) {
    test(`${action} previews the selected Compose app without contacting its server`, async () => {
      await setupProject({ servers: { prod: { host: "10.0.0.1" } } });
      const { term, exitCode } = await run(
        ["--dry-run", action, "--service", "api", "--env", "production"],
        {
          cwd: tempDir,
          env: { HOME: tempDir, TAKO_HOME: takoHome },
        },
      );
      expect(exitCode).toBe(0);
      expect(term.fullText()).toContain("dry-run-app/production / api");
      expect(term.fullText()).toContain("prod");

      const preview = Bun.spawnSync(
        [TAKO_BIN, "--json", "--dry-run", action, "--service", "api", "--env", "production"],
        { cwd: tempDir, env: { ...process.env, HOME: tempDir, TAKO_HOME: takoHome } },
      );
      expect(preview.exitCode).toBe(0);
      const result = JSON.parse(preview.stdout.toString());
      expect(result).toMatchObject({ command: action, dry_run: true, ok: true });
      expect(result.actions).toHaveLength(1);
      expect(result.actions[0]).toContain("dry-run-app/production / api");
      expect(result.actions[0]).toContain("prod");
    });
  }

  test("delete rejects --service during argument parsing even with --yes", async () => {
    const { term, exitCode } = await run(["delete", "--service", "api", "--yes"], {
      cwd: tempDir,
      cols: 240,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });
    expect(exitCode).toBe(2);
    expect(term.fullText()).toContain("unexpected argument '--service'");
  });
});

describe("deploy --dry-run", () => {
  test("returns a structured validation error when the production route is missing", async () => {
    await setupProject({ servers: { solo: { host: "10.0.0.1" } } });
    const path = join(tempDir, "tako.toml");
    await writeFile(path, (await readFile(path, "utf8")).replace(/^route = .*$/m, ""));
    const child = Bun.spawnSync([TAKO_BIN, "--json", "--dry-run", "deploy"], {
      cwd: tempDir,
      env: { ...process.env, HOME: tempDir, TAKO_HOME: takoHome },
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(child.exitCode).not.toBe(0);
    const result = JSON.parse(child.stdout.toString());
    expect(result.ok).toBe(false);
    expect(result.error.message).toContain("Environment 'production' must define");
    expect(result.error.message).toContain("route");
  });

  test("previews broker use and SQL database creation without editing the config", async () => {
    await setupProject({ servers: { solo: { host: "10.0.0.1" } } });
    const configPath = join(tempDir, "tako.toml");
    await appendFile(configPath, 'db = { main = "orders" }\n');
    const config = await readFile(configPath, "utf8");
    await mkdir(join(tempDir, "src/channels"), { recursive: true });
    await writeFile(join(tempDir, "src/channels/chat.ts"), 'export default defineChannel("chat");');
    await mkdir(join(tempDir, "src/workflows"), { recursive: true });
    await writeFile(
      join(tempDir, "src/workflows/run.ts"),
      'export default defineWorkflow("run", { handler: async () => null });',
    );
    // A terminal merges stderr into stdout; --json reserves stdout for the result.
    const child = Bun.spawn([TAKO_BIN, "--json", "--dry-run", "deploy"], {
      cwd: tempDir,
      env: { ...process.env, HOME: tempDir, TAKO_HOME: takoHome },
      stdout: "pipe",
      stderr: "pipe",
    });
    const [exitCode, stdout, stderr] = await Promise.all([
      child.exited,
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
    ]);
    if (exitCode !== 0) throw new Error(`deploy --dry-run exited ${exitCode}\n${stderr}`);
    const result = JSON.parse(stdout);
    expect(result.channel_broker).toBe(true);
    expect(result.channel_database).toBeUndefined();
    expect(result.workflow_broker).toBe(true);
    expect(result.create_databases).toEqual([{ name: "orders", server: "solo" }]);
    expect(await readFile(configPath, "utf8")).toBe(config);
  });

  test("requires database placement even when only one of two network servers is a deploy target", async () => {
    await setupProject({ servers: { east: { host: "10.0.0.1" }, west: { host: "10.0.0.2" } } });
    const path = join(tempDir, "tako.toml");
    const config = (await readFile(path, "utf8")).replace('["east", "west"]', '["east"]');
    await writeFile(path, config + 'db = { chat = "chat-data" }\n');
    const { term, exitCode } = await run(["--dry-run", "deploy"], {
      cwd: tempDir,
      cols: 400,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });
    expect(exitCode).toBe(1);
    expect(term.fullText()).toContain("tako db create chat-data --server west --network");
    expect(term.fullText()).toContain("tako db create chat-data --server east --network");
  });

  test("shows app summary when env is auto-resolved", async () => {
    await setupProject({ servers: { prod: { host: "10.0.0.1" } } });

    // Without --env, the CLI auto-resolves to production
    const { screen, exitCode } = await run(["--dry-run", "deploy"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(exitCode).toBe(0);
    expect(screen).toContain("dry-run-app");
  });

  test("shows skip markers with ⏭ icon", async () => {
    await setupProject({ servers: { prod: { host: "10.0.0.1" } } });

    const { screen, exitCode } = await run(["--dry-run", "deploy", "--env", "production"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(exitCode).toBe(0);
    expect(screen).toContain("⏭");
    expect(screen).toContain("dry run");
  });

  test("shows what would be skipped", async () => {
    await setupProject({ servers: { prod: { host: "10.0.0.1" } } });

    const { screen } = await run(["--dry-run", "deploy", "--env", "production"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).toContain("Server checks");
    expect(screen).toContain("Build");
    expect(screen).toContain("Deploy to");
    expect(screen).toContain("prod");
  });

  test("registry planning works offline and Platform never falls back to local targets", async () => {
    await setupProject({ servers: { east: { host: "192.0.2.11" }, west: { host: "192.0.2.12" } } });
    const options = { cwd: tempDir, env: { HOME: tempDir, TAKO_HOME: takoHome } };
    const registry = await run(
      ["--dry-run", "deploy", "--registry", "images.example.com/org/store"],
      options,
    );
    expect(registry.exitCode).toBe(0);
    expect(registry.screen).toContain("Build and publish to images.example.com/org/store");
    expect(registry.screen).toContain("east");
    expect(registry.screen).toContain("west");

    const platform = await run(["--dry-run", "deploy", "--platform", "--artifact", "v1"], options);
    expect(platform.exitCode).not.toBe(0);
    expect(platform.screen).toContain("tako auth login --workspace");
    expect(platform.screen).not.toContain("Deploy to");
  }, 15000);

  test("shows app name and URL summary", async () => {
    await setupProject({ servers: { prod: { host: "10.0.0.1" } } });

    const { screen } = await run(["--dry-run", "deploy", "--env", "production"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).toContain("dry-run-app");
    expect(screen).toContain("https://dry-run-app.example.com");
  });

  test("skip markers are dimmed (muted)", async () => {
    await setupProject({ servers: { prod: { host: "10.0.0.1" } } });

    const { term } = await run(["--dry-run", "deploy", "--env", "production"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    // Find the ⏭ character — it should be dim (brand_muted)
    const skipRow = findRowContaining(term, "⏭");
    expect(skipRow).not.toBeNull();

    if (skipRow !== null) {
      const skipCol = findCharInRow(term, skipRow, "⏭");
      if (skipCol !== null) {
        const cell = term.cell(skipRow, skipCol);
        expect(cell).not.toBeNull();
        expect(cell!.isDim).toBe(true);
      }
    }
  });

  test("shows validation errors even in dry-run", async () => {
    await setupProject(); // no servers configured

    const { screen, exitCode } = await run(["--dry-run", "deploy", "--env", "production"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    // Should still fail validation — no servers
    expect(exitCode).toBe(1);
    expect(screen).toContain("✘");
  });

  test("accepts Node apps without a Dockerfile", async () => {
    await setupProject({ runtime: "node", servers: { prod: { host: "10.0.0.1" } } });

    const { screen, exitCode } = await run(["--ci", "--dry-run", "deploy"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
      cols: 160,
    });

    expect(exitCode).toBe(0);
    expect(screen).toContain("Build (dry-run)");
    expect(screen).toContain("Deploy to fleet/prod (dry-run)");
  });

  test("skip markers are colored in dry-run", async () => {
    await setupProject({ servers: { prod: { host: "10.0.0.1" } } });

    const { screen } = await run(["--dry-run", "deploy", "--env", "production"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    // Dry-run shows skip markers and the deploy summary
    expect(screen).toContain("⏭");
    expect(screen).toContain("dry-run-app");
  });

  test("multi-server deploy shows each server in skip output", async () => {
    await setupProject({
      servers: {
        "us-east": { host: "10.0.0.1" },
        "eu-west": { host: "10.0.0.2" },
      },
    });

    const { screen } = await run(["--dry-run", "deploy", "--env", "production"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });

    expect(screen).toContain("us-east");
    expect(screen).toContain("eu-west");
  });
});

describe("servers add --dry-run", () => {
  test("shows skip message without writing config", async () => {
    expect(
      (
        await run(["network", "create", "fleet"], {
          cwd: tempDir,
          env: { HOME: tempDir, TAKO_HOME: takoHome },
        })
      ).exitCode,
    ).toBe(0);
    const { screen, exitCode } = await run(
      ["--dry-run", "network", "server", "add", "--name", "test-srv"],
      {
        cwd: tempDir,
        env: { HOME: tempDir, TAKO_HOME: takoHome },
      },
    );

    expect(exitCode).toBe(0);
    expect(screen).toContain("⏭");
    expect(screen).toContain("test-srv");
    expect(screen).toContain("dry run");
    expect(screen).toContain("fleet");
  });
});

describe("--dry-run --ci", () => {
  test("produces plain dry-run output without colors", async () => {
    expect(
      (
        await run(["network", "create", "fleet"], {
          cwd: tempDir,
          env: { HOME: tempDir, TAKO_HOME: takoHome },
        })
      ).exitCode,
    ).toBe(0);
    const { term, exitCode } = await run(
      ["--dry-run", "--ci", "network", "server", "add", "--name", "test-srv"],
      {
        cwd: tempDir,
        env: { HOME: tempDir, TAKO_HOME: takoHome },
      },
    );

    expect(exitCode).toBe(0);
    const raw = term.rawOutput();
    // No RGB color codes
    // eslint-disable-next-line no-control-regex
    expect(raw).not.toMatch(/\x1b\[38;2;\d+;\d+;\d+m/);
    // But should still mention dry-run
    expect(raw).toContain("dry-run");
  });
});

// ── Helpers ─────────────────────────────────────────────────────────

function findRowContaining(term: TakoTerminal, text: string): number | null {
  for (let y = 0; y < 24; y++) {
    if (term.row(y).includes(text)) return y;
  }
  return null;
}

function findCharInRow(term: TakoTerminal, row: number, char: string): number | null {
  for (let x = 0; x < 80; x++) {
    const c = term.cell(row, x);
    if (c && c.char === char) return x;
  }
  return null;
}

describe("container and Compose deployment plans", () => {
  test("plans the whole Compose stack on both targets", async () => {
    await setupProject({ servers: { east: { host: "10.0.0.1" }, west: { host: "10.0.0.2" } } });
    await writeFile(
      join(tempDir, "tako.toml"),
      `name = "compose-app"
[compose]
file = "compose.yaml"
[envs.production]
servers = ["east", "west"]
`,
    );
    await writeFile(
      join(tempDir, "compose.yaml"),
      "services:\n  web:\n    image: nginx:alpine\n    x-tako:\n      envs:\n        production:\n          route: compose.example.com\n",
    );
    const { exitCode, screen } = await run(["--dry-run", "deploy"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });
    expect(exitCode).toBe(0);
    expect(screen).toContain("compose-app");
    expect(screen).toContain("east");
    expect(screen).toContain("west");
  });

  for (const [label, settings] of [
    ["Compose", '[compose]\nfile = "compose.yaml"'],
    [
      "an image",
      'image = "redis:7"\n[container_options]\nsdk = false\nport = 6379\ntcp_port = 6379',
    ],
  ] as const) {
    test(`plans a private TCP deployment from ${label} without an HTTP route`, async () => {
      await setupProject({ servers: { prod: { host: "10.0.0.1" } } });
      await writeFile(
        join(tempDir, "tako.toml"),
        `name = "data"
${settings}
[envs.production]
servers = ["prod"]
`,
      );
      await writeFile(
        join(tempDir, "compose.yaml"),
        `services:
  postgres:
    image: postgres:17
    x-tako: { tcp_port: 5432 }
  redis:
    image: redis:7
    x-tako: { tcp_port: 6379 }
`,
      );
      const { exitCode, screen } = await run(["--dry-run", "deploy"], {
        cwd: tempDir,
        env: { HOME: tempDir, TAKO_HOME: takoHome },
      });
      expect(exitCode).toBe(0);
      expect(screen).toContain("data");
    });
  }

  test("plans an existing image with ordinary HTTP health", async () => {
    await setupProject({ servers: { prod: { host: "10.0.0.1" } } });
    await writeFile(
      join(tempDir, "tako.toml"),
      `name = "image-app"
image = "nginx:alpine"
[container_options]
sdk = false
port = 80
health_path = "/"
[envs.production]
route = "image.example.com"
servers = ["prod"]
`,
    );
    const { exitCode, screen } = await run(["--dry-run", "deploy"], {
      cwd: tempDir,
      env: { HOME: tempDir, TAKO_HOME: takoHome },
    });
    expect(exitCode).toBe(0);
    expect(screen).toContain("image-app");
  });
});
