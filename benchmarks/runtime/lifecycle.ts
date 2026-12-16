#!/usr/bin/env bun
/// Exercise the fixed Go workload through independent systemd user services.
import { randomBytes } from "node:crypto";
import {
  closeSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { request as httpRequest } from "node:http";
import { constants as osConstants, homedir } from "node:os";
import { createConnection } from "node:net";
import { join, resolve } from "node:path";
import * as launch from "./launch.ts";
import {
  fdClose,
  monotonicNs,
  pidfdOpen,
  pidfdSendSignal,
  SystemError,
} from "./linux.ts";

const now = monotonicNs;

function isRetryable(error: unknown): boolean {
  if (error instanceof SystemError) {
    return [2, 111, 104].includes(error.errno);
  }
  const code = (error as NodeJS.ErrnoException | undefined)?.code;
  return code === "ENOENT" || code === "ECONNREFUSED" || code === "ECONNRESET";
}

export async function wait_for(
  check: () => unknown | Promise<unknown>,
  seconds = 30,
): Promise<any> {
  let lastError: unknown = null;
  const deadline = now() + BigInt(Math.trunc(seconds * 1_000_000_000));
  while (now() < deadline) {
    try {
      const result = await check();
      if (result) return result;
    } catch (error) {
      if (!isRetryable(error)) throw error;
      lastError = error;
    }
    await Bun.sleep(5);
  }
  throw new Error(`Timeout: ${String(check)}${lastError ? ` (${lastError})` : ""}`);
}

export async function setup(
  work: string,
  layout: string,
  runtime: string,
): Promise<string> {
  const start = now();
  const name = "tb" + randomBytes(5).toString("hex");
  writeFileSync(join(work, "name"), name);
  for (const part of ["states", "endpoint"]) mkdirSync(join(work, part));
  // Bootstrap from our own trusted build. Production must get this digest
  // from the signed release, never from an untrusted index alone.
  const manifest = JSON.parse(
    readFileSync(join(layout, "index.json"), "utf8"),
  ).manifests[0].digest;
  await launch.run(
    [resolve(runtime), "prepare", resolve(layout), manifest],
    { cwd: work },
  );
  const spec = launch.bundle(
    join(work, "rootfs"),
    join(work, "endpoint"),
    "go-http",
    name,
  );
  writeFileSync(join(work, "config.json"), JSON.stringify(spec));
  console.log(
    JSON.stringify({
      manifest,
      prepare_ms: Number(now() - start) / 1e6,
    }),
  );
  return name;
}

function errnoName(code: number): string {
  for (const [name, value] of Object.entries(osConstants.errno)) {
    if (value === code) return name;
  }
  return "waitable";
}

function sameIdentity(
  a: [number, string],
  b: [number, string],
): boolean {
  return a[0] === b[0] && a[1] === b[1];
}

function unixControl(path: string, command: string): Promise<number> {
  return new Promise((resolvePromise, reject) => {
    const socket = createConnection(path);
    let settled = false;
    let data = "";
    const finish = (error?: Error, value?: number) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      if (error) reject(error);
      else resolvePromise(value!);
    };
    socket.setTimeout(20_000, () => finish(new Error("control socket timeout")));
    socket.on("connect", () => socket.write(command));
    socket.on("data", (chunk) => {
      data += chunk.toString();
      const newline = data.indexOf("\n");
      if (newline >= 0) {
        finish(undefined, Number(data.slice(0, newline)));
      }
    });
    socket.on("error", (error) => finish(error));
    socket.on("close", () => {
      if (!settled) finish(new Error("control socket closed"));
    });
  });
}

function httpRequestOnce(
  port: number,
  options: { method?: string; path?: string; headers?: Record<string, string> } = {},
): Promise<{ status: number; body: Buffer }> {
  return new Promise((resolvePromise, reject) => {
    const req = httpRequest(
      {
        host: "127.0.0.1",
        port,
        path: options.path ?? "/",
        method: options.method ?? "GET",
        headers: options.headers ?? { Host: "bench.localhost", Connection: "close" },
        timeout: 30_000,
      },
      (response) => {
        const chunks: Buffer[] = [];
        response.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
        response.on("end", () =>
          resolvePromise({
            status: response.statusCode ?? 0,
            body: Buffer.concat(chunks),
          }),
        );
        response.on("error", reject);
      },
    );
    req.on("timeout", () => req.destroy(new Error("HTTP timeout")));
    req.on("error", reject);
    req.end();
  });
}

function canConnect(port: number): Promise<boolean> {
  return new Promise((resolvePromise) => {
    const socket = createConnection({ host: "127.0.0.1", port });
    const finish = (ok: boolean) => {
      socket.destroy();
      resolvePromise(ok);
    };
    socket.setTimeout(1000, () => finish(false));
    socket.once("connect", () => finish(true));
    socket.once("error", () => finish(false));
  });
}

function parseArgs(argv: string[]): {
  layout: string;
  runtime: string;
  proxy: string | null;
  samples: number;
} {
  let layout: string | null = null;
  let runtime: string | null = null;
  let proxy: string | null = null;
  let samples = 5;
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]!;
    if (arg === "--proxy") {
      proxy = argv[++index] ?? null;
      if (proxy === null) throw new Error("--proxy requires a path");
    } else if (arg === "--samples") {
      const value = argv[++index];
      if (value === undefined || !/^[+-]?\d+$/.test(value)) {
        throw new Error("invalid --samples");
      }
      samples = Number(value);
    } else if (arg.startsWith("-")) {
      throw new Error(`unrecognized arguments: ${arg}`);
    } else if (layout === null) {
      layout = arg;
    } else if (runtime === null) {
      runtime = arg;
    } else {
      throw new Error(`unrecognized arguments: ${arg}`);
    }
  }
  if (layout === null || runtime === null) {
    throw new Error("layout and runtime are required");
  }
  return { layout, runtime, proxy, samples };
}

async function main(args: ReturnType<typeof parseArgs>): Promise<void> {
  if (process.geteuid() === 0) throw new Error("run as a rootless user");
  process.on("SIGTERM", () => process.exit(143));
  const work = mkdtempSync(join(homedir(), "tako-lab-"));
  process.stderr.write(`working directory: ${work}\n`);
  let name: string;
  try {
    name = await setup(work, args.layout, args.runtime);
  } catch (error) {
    rmSync(work, { recursive: true, force: true });
    throw error;
  }
  const ctl = ["systemctl", "--user"];
  const service = `${name}-runtime`;
  const proxy = `${name}-proxy`;
  const run = launch.run;
  const start = async (
    unit: string,
    program: string,
    ...argv: string[]
  ): Promise<void> => {
    await run([
      "systemd-run",
      "--quiet",
      "--user",
      "--collect",
      "--service-type=exec",
      "--unit",
      unit,
      "--working-directory",
      work,
      `--setenv=TAKO_BENCH_BACKEND_PORT=${
        unit === service && args.proxy ? "0" : "18081"
      }`,
      "--setenv=TAKO_BENCH_PROXY_PORT=18080",
      `--setenv=PATH=${process.env.PATH ?? ""}`,
      resolve(program),
      ...argv,
    ]);
  };
  const control = async (cmd = "?"): Promise<number> => {
    return await unixControl(join(work, "control"), cmd);
  };
  const request = async (): Promise<number> => {
    const started = now();
    const response = await httpRequestOnce(args.proxy ? 18080 : 18081, {
      headers: { Host: "bench.localhost", Connection: "close" },
    });
    if (response.status !== 200 || !response.body.equals(Buffer.from("ok"))) {
      throw new Error(`HTTP response ${response.status}`);
    }
    return Number(now() - started) / 1e6;
  };
  const listen = async (): Promise<boolean> => {
    return await canConnect(18080);
  };
  const startProxy = async (): Promise<void> => {
    await start(
      proxy,
      args.proxy!,
      "--ignored",
      "--exact",
      "proxy::server::runtime_benchmark::serve",
      "--nocapture",
    );
    await wait_for(listen);
  };
  const identity = (pid: number): [number, string] => {
    if (pid < 2) throw new Error("missing workload");
    const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
    const close = stat.lastIndexOf(")");
    const fields = stat.slice(close + 2).trim().split(/\s+/);
    return [pid, fields[19]!];
  };
  const pss = async (): Promise<number | null> => {
    const pid = Number(
      await run([...ctl, "show", service, "--property=MainPID", "--value"]),
    );
    return launch.memory(pid).app_pss_kib;
  };
  const verify = (condition: unknown, reason: string): void => {
    if (!condition) throw new Error(reason);
  };

  try {
    await start(service, args.runtime);
    await wait_for(async () => (await control()) === 0);
    if (args.proxy) await startProxy();
    console.log(
      JSON.stringify({
        sleeping_supervisor_pss_kib: await pss(),
        proxy: Boolean(args.proxy),
      }),
    );
    for (let n = 0; n < args.samples; n += 1) {
      const first = await request();
      const pid = await control();
      const row: Record<string, any> = {
        sample: n,
        first_http_ms: first,
        warm_http_ms: await request(),
        running_supervisor_pss_kib: await pss(),
        ...launch.memory(pid),
      };
      const startStop = now();
      verify(
        (await control("S")) === 0 && !existsSync(`/proc/${pid}`),
        "scale to zero failed",
      );
      row.stop_cleanup_ms = Number(now() - startStop) / 1e6;
      console.log(JSON.stringify(row));
    }
    const together = await Promise.all(
      Array.from({ length: 8 }, () => request()),
    );
    const pid = await control();
    const before = identity(pid);
    const starts = readFileSync(join(work, "app.log"), "utf8")
      .split("\n")
      .filter((line) => line.includes('"ready_ns"')).length;
    verify(starts === args.samples + 1, "overlapping requests launched duplicate tasks");
    console.log(JSON.stringify({ concurrent_ms: together, identity: before }));
    if (args.proxy) {
      await run([...ctl, "stop", proxy]);
      await startProxy();
      await request();
      verify(sameIdentity(identity(await control()), before), "proxy restart replaced workload");
    }
    await run([...ctl, "stop", service]);
    verify(
      sameIdentity(identity(pid), before),
      "stopping supervisor stopped application",
    );
    let ts = now();
    await start(service, args.runtime);
    await wait_for(async () => (await control()) === pid);
    const adoption = Number(now() - ts) / 1e6;
    await request();
    verify(
      sameIdentity(identity(await control()), before),
      "runtime restart replaced workload",
    );
    console.log(
      JSON.stringify({
        adoption_ms: adoption,
        identity: before,
        adopted_waitid: errnoName(await control("W")),
      }),
    );

    // Also exercise ungraceful loss. Wait for systemd to collect the old
    // unit before reusing its name. Neither path signals the application.
    await run([
      ...ctl,
      "kill",
      "--signal=KILL",
      "--kill-whom=main",
      service,
    ]);
    await wait_for(
      async () =>
        (await run([...ctl, "show", service, "--property=LoadState", "--value"])) ===
        "not-found",
    );
    verify(
      sameIdentity(identity(pid), before),
      "supervisor crash stopped application",
    );
    ts = now();
    await start(service, args.runtime);
    await wait_for(async () => (await control()) === pid);
    const crashAdoption = Number(now() - ts) / 1e6;
    await request();
    verify(
      sameIdentity(identity(await control()), before),
      "supervisor crash replaced workload",
    );
    console.log(
      JSON.stringify({
        crash_adoption_ms: crashAdoption,
        identity: before,
        adopted_waitid: errnoName(await control("W")),
      }),
    );
    const pidfd = pidfdOpen(pid);
    try {
      verify(
        sameIdentity(identity(await control()), before) &&
          sameIdentity(identity(pid), before),
        "task changed before crash test",
      );
      pidfdSendSignal(pidfd, 9);
      await wait_for(async () => (await control()) === 0);
    } finally {
      fdClose(pidfd);
    }
    await request();
    verify(
      !sameIdentity(identity(await control()), before),
      "dead application was not replaced",
    );
    const replacement = await control();
    const group = readFileSync(`/proc/${replacement}/cgroup`, "utf8")
      .split("::")[1]!
      .trim();
    const cg = join("/sys/fs/cgroup", group.replace(/^\/+/, ""));
    verify((await control("S")) === 0, "scale to zero failed after crash");
    await wait_for(() => !existsSync(cg), 10);
    // crun keeps runtime-wide caches outside its per-task directories.
    const leftover = readdirSync(join(work, "states")).filter(
      (entry) => !['.cache', '.empty-directory'].includes(entry),
    );
    verify(
      leftover.length === 0 &&
        !existsSync(join(work, "endpoint", "http.sock")),
      "leaked task state",
    );
    process.stderr.write(
      "PASS scale to zero, concurrent activation, service restart, adoption and crash recovery\n",
    );
  } catch (error) {
    const journal = Bun.spawnSync([
      "journalctl",
      "--user",
      "-u",
      service,
      "-u",
      proxy,
      "-n",
      "20",
      "--no-pager",
    ]);
    process.stderr.write(journal.stdout.toString());
    throw error;
  } finally {
    // Do not discard OCI state on an incomplete stop. It may be needed
    // to inspect the task. Still attempt cleanup of every other resource.
    const errors: unknown[] = [];
    for (const unit of [proxy, service]) {
      try {
        if (
          (await run([...ctl, "show", unit, "--property=LoadState", "--value"])) !==
          "not-found"
        ) {
          await run([...ctl, "stop", unit]);
        }
      } catch (error) {
        errors.push(error);
      }
    }
    if (existsSync(join(work, "states", name))) {
      try {
        await run([
          "crun",
          "--root",
          join(work, "states"),
          "--systemd-cgroup",
          "delete",
          "--force",
          name,
        ]);
      } catch (error) {
        errors.push(error);
      }
    }
    if (errors.length > 0) {
      throw new Error(`cleanup incomplete, inspect ${work}`);
    }
    rmSync(work, { recursive: true, force: true });
  }
}

if (import.meta.main) {
  await main(parseArgs(process.argv.slice(2)));
}
