// PostgreSQL through tako run, the native Bun driver, Drizzle and pgx.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { existsSync, statSync } from "node:fs";
import { mkdtemp, rename, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const TAKO_BIN =
  process.env["TAKO_BIN"] ??
  resolve(import.meta.dirname, "..", "..", "..", "target", "debug", "tako");
const HELPERS = resolve(import.meta.dirname, "..", "helpers");
const CLIENTS = join(HELPERS, "database-clients.ts");
const HAS_GO = Bun.which("go") !== null;
// The project stands in for HOME, so keep Go's caches (whose module files
// are read-only) where they already are rather than under the project.
const GO_CACHES: Record<string, string> = HAS_GO
  ? Object.fromEntries(
      ["GOMODCACHE", "GOCACHE", "GOPATH"].map((name) => [
        name,
        Bun.spawnSync(["go", "env", name]).stdout.toString().trim(),
      ]),
    )
  : {};

let project: string;

beforeAll(async () => {
  project = await mkdtemp(join(tmpdir(), "tako-databases-"));
  await writeFile(
    join(project, "tako.toml"),
    [
      'name = "db-app"',
      'runtime = "bun"',
      "",
      "[envs.development]",
      'db = { main = "app-db", drizzle = "drizzle-db" }',
      "",
      "[envs.production]",
      'route = "db.example.com"',
      'db = { main = "prod-db" }',
      "",
    ].join("\n"),
  );
});

// Each test home is private. Keep the developer's PostgreSQL cluster intact
// even when they configure a shared root or an external server.
async function removeTestHome(home: string) {
  const path = join(home, ".tako", "postgres", "cluster.json");
  if (!process.env.TAKO_POSTGRES_ROOT && !process.env.TAKO_POSTGRES_URL && existsSync(path)) {
    const { runtime, container } = await Bun.file(path).json();
    if (["docker", "podman"].includes(runtime) && /^tako-pg-[a-f0-9]{20}$/.test(container)) {
      for (const args of [["rm", "-f", container], ["volume", "rm", container]]) {
        const result = Bun.spawnSync([runtime, ...args], { timeout: 15000 });
        if (!result.success) throw new Error(result.stderr.toString());
      }
    }
  }
  await rm(home, { recursive: true, force: true });
}

afterAll(() => removeTestHome(project));

async function runClients(command: string[] = ["bun", CLIENTS]): Promise<Record<string, unknown>> {
  const child = Bun.spawn([TAKO_BIN, "run", "--", ...command], {
    cwd: project,
    env: {
      ...process.env,
      ...GO_CACHES,
      HOME: project,
      TAKO_HOME: join(project, ".tako-home"),
      NO_COLOR: "1",
    },
    stdout: "pipe",
    stderr: "pipe",
  });
  const [code, out, err] = await Promise.all([
    child.exited,
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
  ]);
  if (code !== 0) throw new Error(`tako run exited ${code}\n${out}\n${err}`);
  return JSON.parse(out.trim().split("\n").at(-1)!) as Record<string, unknown>;
}

describe("tako run with a database binding", () => {
  test("serves native PostgreSQL and persists committed rows across runs", async () => {
    const report = await runClients();

    expect(report["protocol"]).toBe("postgresql:");
    const database = join(project, ".tako", "data", "databases", "app-db.pg");
    expect(statSync(database).isDirectory()).toBe(true);
    expect(report["previousRows"]).toBe(0);

    expect(report).toMatchObject({
      insert: true,
      blob: [1, 2, 3],
      score: 1.5,
      bigint: "9007199254740993",
      rollback: true,
      rolledBack: 0,
      syntax: true,
      privilege: true,
      file: true,
      many: 5000,
      badToken: true,
    });

    // A second CLI process must see the insert and the committed transaction.
    const reopened = await runClients();
    expect(reopened["previousRows"]).toBe(2);
  }, 30_000);

  test("other environments get no databases", async () => {
    const child = Bun.spawn(
      [
        TAKO_BIN,
        "run",
        "--env",
        "production",
        "--",
        "bun",
        "-e",
        "console.log(JSON.stringify(JSON.parse(process.env.TAKO_BOOTSTRAP_DATA).databases ?? {}))",
      ],
      {
        cwd: project,
        env: {
          ...process.env,
          HOME: project,
          TAKO_HOME: join(project, ".tako-home"),
          NO_COLOR: "1",
        },
        stdout: "pipe",
        stderr: "pipe",
      },
    );
    const [code, out, err] = await Promise.all([
      child.exited,
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
    ]);
    expect(code).toBe(0);
    expect(JSON.parse(out.trim())).toEqual({});
    expect(err).toContain("reachable only from deployed apps");
    expect(existsSync(join(project, ".tako", "data", "databases", "prod-db.pg"))).toBe(false);
  });

  test("Drizzle migrations and queries run over Bun SQL", async () => {
    const report = await runClients(["bun", join(HELPERS, "drizzle", "run.ts")]);
    expect(report).toEqual({
      published: ["Engines"],
      migrations: 2,
      total: 2,
      afterCascade: 0,
    });
  });

  test.skipIf(!HAS_GO)(
    "the Go SDK and pgx use the binding",
    async () => {
      const report = await runClients(["go", "-C", join(HELPERS, "go-database"), "run", "."]);
      expect(report).toEqual({
        name: "gopher",
        data: "AQID",
        rolledBack: 0,
        duplicate: true,
        redacted: true,
      });
      // Go's read-only module cache stays outside the removable project.
      expect(existsSync(join(project, "go"))).toBe(false);
    },
    180_000,
  );
});

test("hosted SQL requires a statement", () => {
  const cli = (...args: string[]) => Bun.spawnSync([TAKO_BIN, "db", ...args], { cwd: project });
  const help = cli("query", "--help");
  expect(help.exitCode).toBe(0);
  expect(help.stdout.toString()).toContain("<NAME> <SQL>");
  expect(cli("query", "app-db").stderr.toString()).toContain("<SQL>");
  expect(cli("shell", "app-db").stderr.toString()).toContain("unrecognized subcommand");
});

test("hosted SQL transfers use PostgreSQL custom dumps", () => {
  for (const command of ["import", "export"]) {
    const help = Bun.spawnSync([TAKO_BIN, "db", command, "--help"], { cwd: project });
    expect(help.exitCode).toBe(0);
    const text = help.stdout.toString();
    expect(text).toContain("unencrypted PostgreSQL");
    expect(text).toContain(".dump");
    if (command === "export") expect(text).toContain("private");
  }
});

for (const command of ["db", "kv"]) {
  test(`tako ${command} restore uses only the latest backup`, () => {
    const cli = (...args: string[]) =>
      Bun.spawnSync([TAKO_BIN, command, ...args], { cwd: project });
    const backups = cli("backups", "--help");
    expect(backups.exitCode).toBe(0);
    expect(backups.stdout.toString()).toContain("Show the latest uploaded backup");
    const restore = cli("restore", "--help");
    expect(restore.exitCode).toBe(0);
    expect(restore.stdout.toString()).toContain(`tako ${command} restore [OPTIONS] <NAME>`);
    expect(restore.stdout.toString()).toContain("--server");
    expect(restore.stdout.toString()).toContain("latest backup");
    for (const flag of ["--at", "--snapshot", "--latest"]) {
      const rejected = cli("restore", "app-db", flag);
      expect(rejected.exitCode).not.toBe(0);
      expect(rejected.stderr.toString()).toContain(`unexpected argument '${flag}'`);
    }
  });
}

describe("migrations", () => {
  let dir: string;
  const env = () => ({
    ...process.env,
    HOME: dir,
    TAKO_HOME: join(dir, ".tako-home"),
    NO_COLOR: "1",
  });
  const tako = async (...args: string[]) => {
    const child = Bun.spawn([TAKO_BIN, ...args], {
      cwd: dir,
      env: env(),
      stdout: "pipe",
      stderr: "pipe",
    });
    const [code, out, err] = await Promise.all([
      child.exited,
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
    ]);
    return { code, out, err };
  };
  const rows = async ({ migrate = false, insertScratch = false } = {}) => {
    // Hide migrations during inspection so `tako run` can't apply them on
    // behalf of the list, apply or reset command we're checking.
    const migrations = join(dir, "migrations");
    const hidden = join(dir, "migrations-hidden");
    if (!migrate) await rename(migrations, hidden);
    try {
      const script = `
        import { SQL } from "bun";
        import { loadDb } from ${JSON.stringify(join(HELPERS, "../../../sdk/javascript/src/db.ts"))};
        const db = new SQL(loadDb().main.url);
        if (${insertScratch}) await db.unsafe("INSERT INTO items VALUES ('scratch')");
        const result = await db.unsafe("SELECT name FROM items ORDER BY name");
        await db.close();
        console.log(JSON.stringify(result.map(row => row.name)));
      `;
      const { code, out, err } = await tako("run", "--", "bun", "-e", script);
      if (code !== 0) throw new Error(`tako run exited ${code}\n${out}\n${err}`);
      return JSON.parse(out.trim()) as string[];
    } finally {
      if (!migrate) await rename(hidden, migrations);
    }
  };

  beforeAll(async () => {
    dir = await mkdtemp(join(tmpdir(), "tako-migrations-"));
    await writeFile(
      join(dir, "tako.toml"),
      [
        'name = "migrating"',
        'runtime = "bun"',
        "",
        "[envs.development]",
        'db = { main = "app-db" }',
        "",
      ].join("\n"),
    );
    await Bun.write(
      join(dir, "migrations", "0001_items.sql"),
      "CREATE TABLE items (name TEXT);\nINSERT INTO items VALUES ('seed');\n",
    );
  });

  afterAll(() => removeTestHome(dir));

  test("tako run applies pending migrations once", async () => {
    expect(await rows({ migrate: true })).toEqual(["seed"]);
    expect(await rows({ migrate: true })).toEqual(["seed"]);

    await Bun.write(
      join(dir, "migrations", "0002_more.sql"),
      "INSERT INTO items VALUES ('more');\n",
    );
    const pending = await tako("db", "migration", "list", "--local");
    expect(pending.code).toBe(0);
    expect(pending.err).toContain("0002_more.sql");
    expect(await rows()).toEqual(["seed"]);
    const migrated = await tako("db", "migration", "apply", "--local");
    expect(migrated.code).toBe(0);
    expect(migrated.err).toContain("0002_more.sql");
    expect(await rows()).toEqual(["more", "seed"]);
  }, 30_000);

  test("reset empties the local database and migrates it again", async () => {
    expect(await rows({ insertScratch: true })).toEqual(["more", "scratch", "seed"]);
    const reset = await tako("db", "reset", "app-db", "--local", "--yes");
    expect(reset.code).toBe(0);
    expect(await rows()).toEqual(["more", "seed"]);
  }, 30_000);

  test("an applied migration that changed stops the run", async () => {
    await Bun.write(
      join(dir, "migrations", "0001_items.sql"),
      "CREATE TABLE items (name TEXT, extra INTEGER);\n",
    );
    const run = await tako("run", "--", "true");
    expect(run.code).not.toBe(0);
    expect(run.err).toContain("changed after it was applied");
  }, 30_000);
});
