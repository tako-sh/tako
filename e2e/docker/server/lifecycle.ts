/// Observe the Tako runtime as the service account. Fault injection is Docker-fixture-only.
import {
  chmodSync,
  existsSync,
  openSync,
  readFileSync,
  writeSync,
  closeSync,
} from "node:fs";
import { hostname } from "node:os";
import { createConnection } from "node:net";

const UNIT = "tako-server.service";
const OWNER = "e2e-upgrade";
const MARKER = "/opt/tako/.upgrade-reload";

async function run(
  args: string[],
  options: { timeout?: number } = {},
): Promise<string> {
  const proc = Bun.spawn(args, {
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
    timeout: options.timeout ?? 15_000,
    killSignal: "SIGKILL",
  });
  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout as ReadableStream).text(),
    new Response(proc.stderr as ReadableStream).text(),
    proc.exited,
  ]);
  if (code !== 0) {
    throw new Error(`${args.join(" ")} exited ${code}: ${stderr}`);
  }
  return stdout.trim();
}

function control(
  command: string,
  params: Record<string, unknown> = {},
): Promise<any> {
  return new Promise((resolve, reject) => {
    const socket = createConnection("/run/tako/tako.sock");
    let settled = false;
    let buffer = "";
    const finish = (error?: Error, value?: any) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      if (error) reject(error);
      else resolve(value);
    };
    socket.setTimeout(4000, () => finish(new Error("control socket timeout")));
    socket.on("connect", () => {
      socket.write(`${JSON.stringify({ command, ...params })}\n`);
    });
    socket.on("data", (chunk) => {
      buffer += chunk.toString();
      const newline = buffer.indexOf("\n");
      if (newline < 0) return;
      try {
        const response = JSON.parse(buffer.slice(0, newline));
        if (response.status !== "ok") {
          finish(new Error(String(response.message)));
        } else {
          finish(undefined, response.data);
        }
      } catch (error) {
        finish(error as Error);
      }
    });
    socket.on("error", (error) => finish(error));
    socket.on("close", () => {
      if (!settled) finish(new Error("control socket closed before response"));
    });
  });
}

async function primary(): Promise<number> {
  const info = await control("server_info");
  const pid = Number(
    await run(["systemctl", "show", "-p", "MainPID", "--value", UNIT]),
  );
  if (pid <= 1 || info.pid !== pid || info.standby) {
    throw new Error(`systemd PID ${pid} disagrees with primary ${info.pid}`);
  }
  return pid;
}

async function inside(cid: string, ...args: string[]): Promise<string> {
  return await run(["/usr/local/bin/tako-server", "runtime-ctl", "exec", cid, ...args]);
}

async function writerState(cid: string): Promise<{ owner: string; starts: string[] }> {
  if ((await inside(cid, "redis-cli", "ping")) !== "PONG") {
    throw new Error("Redis did not answer PING");
  }
  const lines = (
    await inside(
      cid,
      "sh",
      "-ec",
      "stat -c '%u:%g' /data/starts && cat /data/starts",
    )
  ).split(/\r?\n/);
  const owner = lines[0] ?? "";
  const starts = lines.slice(1);
  if (
    starts.length === 0 ||
    !starts.every((entry) => /^[A-Za-z0-9+/]{22}==$/.test(entry))
  ) {
    throw new Error("Missing or corrupt Redis writer history");
  }
  return { owner, starts };
}

async function checkIsolation(): Promise<void> {
  const projects = new Map<string, Record<string, any>>();
  for (const record of JSON.parse(
    await run(["/usr/local/bin/tako-server", "runtime-ctl", "list"]),
  )) {
    const labels = record.labels ?? {};
    const role = labels["sh.tako.compose.service"];
    if (!record.running || (role !== "redis" && role !== "web")) continue;
    const projectName = labels["sh.tako.compose.project"];
    let services = projects.get(projectName);
    if (!services) {
      services = {};
      projects.set(projectName, services);
    }
    if (services[role]) {
      throw new Error(`Duplicate ${role} in isolation fixture`);
    }
    services[role] = record.id;
  }
  const [first, second] = [...projects.values()];
  if (!first || !second || projects.size !== 2) {
    throw new Error("Expected two isolation projects");
  }
  for (const project of [first, second]) {
    const redis = project.redis;
    project.starts = (await writerState(redis)).starts;
    const addresses = await inside(
      redis,
      "ip",
      "-o",
      "-4",
      "addr",
      "show",
      "scope",
      "global",
    );
    // A native service bridge can coexist with the private project
    // bridge. Only the latter permits direct connections within an app.
    project.ips = [...addresses.matchAll(/inet ([0-9.]+)\//g)].map(
      (match) => match[1],
    );
    const privateIps = project.ips.filter((ip: string) => {
      const parts = ip.split(".").map(Number);
      if (
        parts.length !== 4 ||
        !parts.every(
          (part: number) => Number.isInteger(part) && part >= 0 && part <= 255,
        )
      ) {
        return false;
      }
      const address =
        ((parts[0]! << 24) |
          (parts[1]! << 16) |
          (parts[2]! << 8) |
          parts[3]!) >>>
        0;
      return ((address & 0xff800000) >>> 0) === 0x0a800000;
    });
    if (privateIps.length !== 1) {
      throw new Error("Expected one private project address");
    }
    project.private = privateIps[0];
  }
  const firstIps = new Set(first.ips);
  const secondIps = new Set(second.ips);
  const firstStarts = new Set(first.starts);
  const secondStarts = new Set(second.starts);
  if (
    [...firstIps].some((ip) => secondIps.has(ip)) ||
    [...firstStarts].some((entry) => secondStarts.has(entry))
  ) {
    throw new Error("Independent apps shared a private address or Redis data");
  }
  for (const [own, other] of [
    [first, second],
    [second, first],
  ] as const) {
    await inside(
      own.web,
      "bun",
      "/app/isolation.ts",
      own.private,
      ...other.ips,
    );
  }
}

async function workload(kind: string): Promise<Record<string, any>> {
  // Avoid writing inspect data containing application secrets to the runner.
  const label = kind === "compose" ? "sh.tako.compose.service" : "sh.tako.kind";
  const expected = new Set(
    kind === "compose"
      ? ["web", "worker", "nginx", "redis"]
      : ["http", "worker"],
  );
  const rows: Record<string, any> = {};
  for (const record of JSON.parse(
    await run(["/usr/local/bin/tako-server", "runtime-ctl", "list"]),
  )) {
    const role = (record.labels ?? {})[label];
    if (!record.running || !role) continue;
    if (record.runtime !== "tako-run") {
      throw new Error(`Expected the installed tako-run backend for ${role}`);
    }
    const cid = record.id;
    if (
      rows[role] ||
      !expected.has(role) ||
      typeof cid !== "string" ||
      !/^[A-Za-z0-9][A-Za-z0-9_-]*$/.test(cid)
    ) {
      throw new Error(`Unexpected or duplicate ${kind} container ${role} (${cid})`);
    }
    const pid = Number(record.pid);
    const start = record.started_at;
    if (pid <= 1 || !existsSync(`/proc/${pid}`) || !start) {
      throw new Error(`Missing process or start timestamp for ${role}`);
    }
    const ports = (record.ports ?? [])
      .map((binding: { host: string | number }) => Number(binding.host))
      .sort((a: number, b: number) => a - b);
    if (
      ["web", "http", "nginx"].includes(role) &&
      ports.length !== 1
    ) {
      throw new Error(`Missing or ambiguous loopback port for ${role}: ${ports}`);
    }
    rows[role] = { id: cid, pid, started: start, ports };
  }
  if (
    Object.keys(rows).length !== expected.size ||
    !Object.keys(rows).every((key) => expected.has(key))
  ) {
    throw new Error(
      `Expected ${JSON.stringify([...expected])}, got ${JSON.stringify(Object.keys(rows))}`,
    );
  }
  if (kind === "compose") {
    rows.redis!.volume = await writerState(rows.redis!.id);
  }
  return rows;
}

function sortKeys(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sortKeys);
  if (value && typeof value === "object") {
    const result: Record<string, unknown> = {};
    for (const key of Object.keys(value as Record<string, unknown>).sort()) {
      result[key] = sortKeys((value as Record<string, unknown>)[key]);
    }
    return result;
  }
  return value;
}

async function waitForSuccessor(old: number, timeout = 75): Promise<number> {
  const deadline = performance.now() + timeout * 1000;
  let error = "old primary still running";
  while (performance.now() < deadline) {
    try {
      const pid = await primary();
      if (pid !== old && !existsSync(`/proc/${old}`)) return pid;
    } catch (caught) {
      error = caught instanceof Error ? caught.message : String(caught);
    }
    await Bun.sleep(250);
  }
  throw new Error(`No successor for ${old}: ${error}`);
}

async function reloadProxy(old: number): Promise<void> {
  if (
    (await primary()) !== old ||
    (await control("server_info")).mode !== "upgrading"
  ) {
    throw new Error("Installer restarted the proxy or cleared the upgrade lock");
  }
  // An automatic systemd restart can also change MainPID. Verify that the
  // successor took over the original systemd service invocation.
  const invocation = async () =>
    await run(["systemctl", "show", "-p", "InvocationID", "--value", UNIT]);
  const before = await invocation();
  if (existsSync(MARKER)) {
    throw new Error("Upgrade marker already exists");
  }
  const fd = openSync(MARKER, "wx", 0o644);
  try {
    writeSync(fd, `${OWNER}\n`);
  } finally {
    closeSync(fd);
  }
  chmodSync(MARKER, 0o644);
  await run(["sudo", "-n", "/usr/local/bin/tako-server-service", "reload"], {
    timeout: 20_000,
  });
  const successor = await waitForSuccessor(old);
  if (!before || (await invocation()) !== before || existsSync(MARKER)) {
    throw new Error("Upgrade lost its systemd invocation or missed the handoff marker");
  }
  if ((await control("server_info")).mode !== "upgrading") {
    throw new Error("Upgrade lock did not survive handover");
  }
  await run(
    ["sudo", "-n", "/usr/local/bin/tako-server-service", "upgrade-companions"],
    { timeout: 45_000 },
  );
  await control("exit_upgrading", { owner: OWNER });
  if ((await primary()) !== successor || (await control("server_info")).mode !== "normal") {
    throw new Error("Successor did not exit upgrade mode");
  }
  console.log(`Upgrade completed inside invocation ${before}: ${old} -> ${successor}`);
}

async function restartRuntime(service: string, crash: boolean): Promise<void> {
  const pid = async () =>
    Number(
      await run([
        "systemctl",
        "--user",
        "show",
        "-p",
        "MainPID",
        "--value",
        service,
      ]),
    );
  const old = await pid();
  if (old <= 1) throw new Error("Expected an active runtime");
  if (crash) {
    await run([
      "systemctl",
      "--user",
      "kill",
      "--signal=KILL",
      "--kill-whom=main",
      service,
    ]);
  } else {
    await run(["systemctl", "--user", "restart", service]);
  }
  const deadline = performance.now() + 60_000;
  while (performance.now() < deadline) {
    const current = await pid();
    if (
      current > 1 &&
      current !== old &&
      (await run([
        "systemctl",
        "--user",
        "show",
        "-p",
        "SubState",
        "--value",
        service,
      ])) === "running"
    ) {
      try {
        await run(["/usr/local/bin/tako-server", "runtime-ctl", "check"]);
        console.log(`Recovered ${service} ${old} -> ${current}`);
        return;
      } catch {
        // Retry until the runtime check succeeds within the deadline.
      }
    }
    await Bun.sleep(250);
  }
  throw new Error(`${service} failed to recover`);
}

function takoUid(): number {
  for (const line of readFileSync("/etc/passwd", "utf8").split("\n")) {
    const fields = line.split(":");
    if (fields[0] === "tako") return Number(fields[2]);
  }
  throw new Error("missing tako account");
}

async function main(action: string, ...args: string[]): Promise<void> {
  if (action === "warm") {
    const status = await control("status", { app: args[0] });
    if (status.state !== "running" || status.instances.length !== 1) {
      throw new Error(
        `Expected one warm instance for ${args[0]} immediately after deploy`,
      );
    }
    return;
  }
  if (action === "snapshot") {
    console.log(JSON.stringify(sortKeys(await workload(args[0]!))));
    return;
  }
  if (
    !existsSync("/.dockerenv") ||
    !["server-ubuntu", "server-alma"].includes(hostname()) ||
    process.getuid() !== takoUid()
  ) {
    throw new Error("Proxy fault injection requires the disposable Tako Docker fixture");
  }
  if (action === "isolation") {
    await checkIsolation();
  } else if (action === "enter") {
    const pid = await primary();
    await control("enter_upgrading", { owner: OWNER });
    console.log(pid);
  } else if (action === "upgrade") {
    await reloadProxy(Number(args[0]));
  } else if (action === "exit-upgrade") {
    await control("exit_upgrading", { owner: OWNER });
    if ((await control("server_info")).mode !== "normal") {
      throw new Error("Rollback left the server in upgrade mode");
    }
  } else if (action === "restart") {
    const old = await primary();
    await run(["sudo", "-n", "/usr/local/bin/tako-server-service", "restart"], {
      timeout: 90_000,
    });
    console.log(`Restarted primary ${old} -> ${await waitForSuccessor(old)}`);
  } else if (action === "crash" || action === "interrupt-rollout") {
    const old = await primary();
    process.kill(old, "SIGKILL");
    if (action === "interrupt-rollout") {
      await restartRuntime("tako-runtime.service", false);
    }
    console.log(`systemd recovered primary ${old} -> ${await waitForSuccessor(old)}`);
  } else if (action === "runtime-restart" || action === "runtime-crash") {
    await restartRuntime("tako-runtime.service", action === "runtime-crash");
  } else if (action === "broker-crash") {
    await restartRuntime("tako-runtime-network.service", true);
  } else if (action === "cold") {
    if (
      (await run(["systemctl", "show", "-p", "ActiveState", "--value", UNIT])) !==
      "inactive"
    ) {
      throw new Error("Expected an inactive proxy before stopping containers");
    }
    const ids = Object.values(await workload(args[0]!)).map((row: any) => row.id);
    for (const id of ids) {
      await run(["/usr/local/bin/tako-server", "runtime-ctl", "stop", id]);
    }
    const records = JSON.parse(
      await run(["/usr/local/bin/tako-server", "runtime-ctl", "list"]),
    );
    if (records.some((record: any) => record.running && ids.includes(record.id))) {
      throw new Error("Expected all fixture containers stopped");
    }
  } else {
    throw new Error(action);
  }
}

const argv = process.argv.slice(2);
await main(argv[0]!, ...argv.slice(1));
