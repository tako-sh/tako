#!/usr/bin/env bun
/// Interleaved, warm-cache launches in a dedicated rootless namespace anchor.
import { randomBytes } from "node:crypto";
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import {
  closeSync,
  constants,
  existsSync,
  fstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  readSync,
  readdirSync,
  renameSync,
  rmdirSync,
  rmSync,
  statSync,
  unlinkSync,
  writeFileSync,
  writeSync,
} from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import * as launch from "../launch.ts";
import * as sdk from "./sdk.ts";
import {
  CLONE_NEWNET,
  fdClose,
  mount,
  MS_BIND,
  monotonicNs,
  pidfdOpen,
  pidfdSendSignal,
  pollOne,
  prctl,
  realtimeNs,
  setns,
  SystemError,
  umount,
  unshare,
  waitPid,
  waitStatusToExitcode,
  withTimeout,
} from "../linux.ts";
import { wait_for } from "../lifecycle.ts";

const HERE = dirname(fileURLToPath(import.meta.url));
export const RUNTIME = resolve(HERE, "../../../tako-run");
export const BINARY = join(RUNTIME, "target/release/tako-run");
const CGROUP = "/sys/fs/cgroup";
const MASKS = readFileSync(join(RUNTIME, "masked.txt"), "utf8")
  .split(/\r?\n/)
  .filter((line, index, all) => !(index === all.length - 1 && line === ""));
const now = monotonicNs;

export function require(ok: unknown, message: string): asserts ok {
  if (!ok) throw new Error(message);
}

export function config(
  task: string,
  group: string,
  profile: unknown,
  useSdk: boolean,
): any {
  const spec = launch.bundle(
    join(task, "rootfs"),
    join(task, "endpoint"),
    "app",
    basename(task),
  );
  const linux = spec.linux;
  delete linux.uidMappings;
  delete linux.gidMappings;
  linux.namespaces = [
    ...["pid", "mount", "uts", "ipc", "cgroup"].map((type) => ({ type })),
    { type: "network", path: join(task, "net") },
  ];
  linux.cgroupsPath = `/${relative(CGROUP, group)}`;
  linux.seccomp = profile;
  linux.maskedPaths = MASKS;
  linux.rootfsPropagation = "private";
  if (useSdk) {
    spec.process.env = sdk.ENV;
    spec.mounts.push({
      destination: sdk.BOOTSTRAP,
      type: "bind",
      source: join(task, "secret"),
      options: ["bind", "ro", "nosuid", "nodev", "noexec"],
    });
  }
  return spec;
}

export function write_plan(
  task: string,
  settings: Record<string, unknown> = {},
): void {
  const plan: Record<string, unknown> = {
    version: 0,
    args: ["/app"],
    env: ["PATH=/", `LISTEN_UNIX=${launch.SOCKET}`, "GOMAXPROCS=1"],
    hostname: "bench",
    cwd: "/",
    uid: 0,
    gid: 0,
    umask: 0o022,
    memory: launch.LIMIT,
    pids: 64,
    cpu_quota: 100000,
    readonly: true,
    mounts: ["endpoint"],
    ...settings,
  };
  const path = join(task, "launch.json");
  const fd = openSync(path, "wx", 0o600);
  closeSync(fd);
  writeFileSync(path, JSON.stringify(plan));
}

function status(proc: string): Record<string, string> {
  const result: Record<string, string> = {};
  for (const line of readFileSync(join(proc, "status"), "utf8").split(/\r?\n/)) {
    const index = line.indexOf(":");
    if (index < 0) continue;
    result[line.slice(0, index)] = line.slice(index + 1);
  }
  return result;
}

function sameFile(left: string, right: string): boolean {
  const a = statSync(left, { bigint: true });
  const b = statSync(right, { bigint: true });
  return a.dev === b.dev && a.ino === b.ino;
}

export function verify(
  pid: number,
  task: string,
  group: string,
  useSdk = false,
): void {
  const proc = `/proc/${pid}`;
  const driver = "/proc/self";
  for (const namespace of ["mnt", "ipc", "pid", "uts", "cgroup", "net", "user"]) {
    const path = `ns/${namespace}`;
    require(
      sameFile(join(proc, path), join(driver, path)) === (namespace === "user"),
      `wrong ${namespace} namespace`,
    );
  }
  require(sameFile(join(proc, "ns/net"), join(task, "net")), "wrong endpoint network");
  require(
    readFileSync(join(proc, "cgroup"), "utf8").trim() ===
      `0::/${relative(CGROUP, group)}`,
    "wrong cgroup",
  );
  for (const [key, expected] of [
    ["cpu.max", "100000 100000"],
    ["memory.max", "134217728"],
    ["pids.max", "64"],
  ] as const) {
    require(readFileSync(join(group, key), "utf8").trim() === expected, key);
  }
  const fields = status(proc);
  require(
    fields.NoNewPrivs!.trim() === "1" &&
      fields.Seccomp!.trim() === "2" &&
      Number(fields.Seccomp_filters) > Number(status(driver).Seccomp_filters),
    "missing NNP or seccomp",
  );
  require(!fields.Groups!.trim(), "supplementary groups");
  for (const name of ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"]) {
    require(parseInt(fields[name]!, 16) === 0, name);
  }
  const mounts = new Map<string, Set<string>>();
  for (const row of readFileSync(join(proc, "mountinfo"), "utf8").split(/\r?\n/)) {
    const fieldsRow = row.split(/\s+/);
    if (fieldsRow.length < 6) continue;
    mounts.set(
      fieldsRow[4]!,
      new Set(fieldsRow[5]!.split(",").filter(Boolean)),
    );
  }
  const locked = ["nosuid", "nodev", "noexec"];
  const has = (point: string, options: string[]) => {
    const actual = mounts.get(point);
    return actual !== undefined && options.every((option) => actual.has(option));
  };
  require(has("/", ["ro", "nosuid", "nodev"]), "unsafe root");
  require(has("/proc", [...locked, "ro"]), "unsafe proc");
  require(has("/run/bench", [...locked, "rw"]), "unsafe socket mount");
  require(has("/dev", ["nosuid", "noexec"]), "unsafe dev");
  if (useSdk) {
    require(
      has(sdk.BOOTSTRAP, [...locked, "ro"]),
      "unsafe SDK bootstrap",
    );
  }
  for (const path of MASKS) {
    if (existsSync(path)) require(mounts.has(path), `unmasked ${path}`);
  }
}

export async function cleanup(
  engine: string,
  group: string,
  crun: string[] | null,
  name: string,
): Promise<void> {
  if (existsSync(group)) {
    writeFileSync(join(group, "cgroup.kill"), "1");
  }
  // Reap any adopted crun launchers. The resident process remains alive.
  const deadline = now() + 5_000_000_000n;
  while (true) {
    const result = waitPid(-1, 1);
    if (result === null) break;
    if (result.pid === 0) {
      if (
        !existsSync(group) ||
        readFileSync(join(group, "cgroup.procs"), "utf8").trim() === ""
      ) {
        break;
      }
      require(now() < deadline, "unreaped task");
      await Bun.sleep(1);
    }
  }
  if (engine === "crun") {
    await launch.run([...crun!, "delete", "--force", name]);
  } else if (existsSync(group)) {
    while (true) {
      try {
        rmdirSync(group);
        break;
      } catch (error) {
        const code = (error as NodeJS.ErrnoException).code;
        const errno = (error as any).errno;
        if ((code !== "EBUSY" && errno !== 16) || now() >= deadline) {
          throw error;
        }
        await Bun.sleep(1);
      }
    }
  }
  require(!existsSync(group), "leaked cgroup");
}

export async function invoke(
  command: string[],
  work: string,
  log: "pipe" | number,
  errors?: number | null,
): Promise<number | null> {
  // Use a pidfd instead of polling a wait timeout.
  const child = Bun.spawn(command, {
    cwd: work,
    stdin: "ignore",
    stdout: log === "pipe" ? "pipe" : log,
    stderr: errors === null || errors === undefined ? "inherit" : errors,
    timeout: 10_000,
    killSignal: "SIGKILL",
  });
  const stdoutPromise =
    log === "pipe"
      ? new Response(child.stdout as ReadableStream).text()
      : Promise.resolve("");
  require((await child.exited) === 0, "launch failed");
  if (log === "pipe") {
    const line = (await stdoutPromise).split(/\r?\n/)[0] ?? "";
    return Number(line);
  }
  return null;
}

class LineReader {
  private buffer = "";
  private lines: string[] = [];
  private waiters: Array<{
    resolve: (line: string | null) => void;
    timer?: ReturnType<typeof setTimeout>;
  }> = [];
  private closed = false;
  constructor(stream: NodeJS.ReadableStream) {
    stream.on("data", (chunk: Buffer | string) => {
      this.buffer += chunk.toString();
      let newline: number;
      while ((newline = this.buffer.indexOf("\n")) >= 0) {
        const line = this.buffer.slice(0, newline);
        this.buffer = this.buffer.slice(newline + 1);
        const waiter = this.waiters.shift();
        if (waiter) {
          if (waiter.timer !== undefined) clearTimeout(waiter.timer);
          waiter.resolve(line);
        } else this.lines.push(line);
      }
    });
    stream.on("end", () => {
      this.closed = true;
      for (const waiter of this.waiters.splice(0)) {
        if (waiter.timer !== undefined) clearTimeout(waiter.timer);
        waiter.resolve(null);
      }
    });
  }
  next(timeoutMs?: number): Promise<string | null> {
    if (this.lines.length > 0) return Promise.resolve(this.lines.shift()!);
    if (this.closed) return Promise.resolve(null);
    return new Promise((resolvePromise) => {
      const waiter: { resolve: (line: string | null) => void; timer?: ReturnType<typeof setTimeout> } = {
        resolve: (line) => resolvePromise(line),
      };
      if (timeoutMs !== undefined) {
        waiter.timer = setTimeout(() => {
          const index = this.waiters.indexOf(waiter);
          if (index >= 0) {
            this.waiters.splice(index, 1);
            resolvePromise(null);
          }
        }, timeoutMs);
      }
      this.waiters.push(waiter);
    });
  }
}

export class Resident {
  readonly proc: ChildProcessWithoutNullStreams;
  readonly reader: LineReader;
  readonly exit: Promise<number>;
  constructor(work: string, mode: string) {
    this.proc = spawn(BINARY, [mode], {
      cwd: work,
      stdio: ["pipe", "pipe", "inherit"],
    });
    this.reader = new LineReader(this.proc.stdout);
    this.exit = new Promise((resolvePromise) => {
      this.proc.once("exit", (code) => resolvePromise(code ?? -1));
    });
  }
  async launch(name: string): Promise<number> {
    this.proc.stdin.write(`${name}\n`);
    const response = await this.reader.next(10_000);
    require(
      response !== null && /^\d+$/.test(response.trim()),
      "resident launch failed",
    );
    return Number(response);
  }
  async stop(): Promise<void> {
    this.proc.stdin.end();
    const code = await withTimeout(this.exit, 5000, () => null);
    if (code === null) {
      this.proc.kill("SIGKILL");
      await this.exit;
      throw new Error("resident launcher timeout");
    }
    require(code === 0, "resident launcher failed");
  }
}

function openReaderFds(task: string): { stdout: number; stderr: number } {
  const flags =
    constants.O_RDWR | constants.O_NONBLOCK | constants.O_NOFOLLOW;
  const stdout = openSync(join(task, "stdout.pipe"), flags);
  try {
    const stderr = openSync(join(task, "stderr.pipe"), flags);
    return { stdout, stderr };
  } catch (error) {
    closeSync(stdout);
    throw error;
  }
}

export async function withReaders<T>(
  task: string,
  body: (stdoutFd: number) => Promise<T> | T,
): Promise<T> {
  const fds = openReaderFds(task);
  try {
    return await body(fds.stdout);
  } catch (error) {
    // An empty nonblocking FIFO returns no data. Preserve the launch
    // failure whether or not the application wrote diagnostics.
    try {
      const buffer = Buffer.alloc(4096);
      const count = readSync(fds.stderr, buffer, 0, buffer.length, null);
      if (count > 0) {
        process.stderr.write(
          `task stderr: ${buffer.subarray(0, count).toString()}\n`,
        );
      }
    } catch {
      // No diagnostics available.
    }
    throw error;
  } finally {
    closeSync(fds.stdout);
    try {
      closeSync(fds.stderr);
    } catch {}
  }
}

export function openWriters(task: string): {
  stdout: number;
  stderr: number;
  close: () => void;
} {
  const stdout = openSync(join(task, "stdout.pipe"), constants.O_WRONLY);
  try {
    const stderr = openSync(join(task, "stderr.pipe"), constants.O_WRONLY);
    return {
      stdout,
      stderr,
      close() {
        closeSync(stdout);
        try {
          closeSync(stderr);
        } catch {}
      },
    };
  } catch (error) {
    closeSync(stdout);
    throw error;
  }
}

export async function withWriters<T>(
  task: string,
  body: (stdout: number, stderr: number) => Promise<T> | T,
): Promise<T> {
  const fds = openWriters(task);
  try {
    return await body(fds.stdout, fds.stderr);
  } finally {
    fds.close();
  }
}

export async function withBundle<T>(
  work: string,
  useSdk: boolean,
  body: (task: string, stdoutFd: number) => Promise<T>,
): Promise<T> {
  // Match Tako's native namespace and overlay setup without timing
  // mount(8) or unshare(1) startup. This controller is single-threaded.
  require(!/[:,\\\n]/.test(work), "unsafe overlay path");
  const task = join(work, "task-" + randomBytes(16).toString("hex"));
  mkdirSync(task, { mode: 0o700 });
  for (const name of ["upper", "work", "rootfs", "endpoint"]) {
    mkdirSync(join(task, name));
  }
  for (const name of ["stdout", "stderr"]) {
    const fifo = Bun.spawnSync([
      "mkfifo",
      "-m",
      "600",
      join(task, `${name}.pipe`),
    ]);
    require(fifo.exitCode === 0, "mkfifo failed");
  }
  const net = join(task, "net");
  writeFileSync(net, "");
  const target = join(task, "rootfs");
  let boundNet = false;
  let mountedRoot = false;
  let succeeded = false;
  try {
    const old = openSync("/proc/self/ns/net", constants.O_RDONLY);
    try {
      unshare(CLONE_NEWNET);
      try {
        if (useSdk) sdk.loopback();
        mount("/proc/self/ns/net", net, null, MS_BIND, null);
        boundNet = true;
      } finally {
        setns(old, CLONE_NEWNET);
      }
    } finally {
      closeSync(old);
    }
    const options = `lowerdir=${work}/lower,upperdir=${task}/upper,workdir=${task}/work,userxattr`;
    mount("overlay", target, "overlay", 6, options);
    mountedRoot = true;
    const result = await withReaders(task, async (stdoutFd) =>
      await body(task, stdoutFd),
    );
    succeeded = true;
    return result;
  } finally {
    if (mountedRoot) umount(target);
    if (boundNet) umount(net);
    // Never walk a merged image or remove recovery state after a failure.
    if (succeeded) rmSync(task, { recursive: true, force: true });
  }
}

async function readAvailableLines(
  fd: number,
  count: number,
  timeoutMs: number,
): Promise<string[]> {
  let data = "";
  const deadline = performance.now() + timeoutMs;
  while (performance.now() < deadline) {
    let lines = data.split(/\r?\n/).filter((line) => line.length > 0);
    if (lines.length >= count) return lines;
    if (!pollOne(fd, Math.max(0, Math.ceil(deadline - performance.now())))) {
      break;
    }
    const buffer = Buffer.alloc(8192);
    try {
      const read = readSync(fd, buffer, 0, buffer.length, null);
      if (read > 0) data += buffer.subarray(0, read).toString();
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (code === "EAGAIN") {
        await Bun.sleep(1);
        continue;
      }
      throw error;
    }
  }
  return data.split(/\r?\n/).filter((line) => line.length > 0);
}

function matchBigInt(
  line: string,
  key: string,
): bigint | null {
  const match = line.match(new RegExp(`"${key}"\\s*:\\s*(\\d+)`));
  return match ? BigInt(match[1]!) : null;
}

export async function sample(
  engine: string,
  work: string,
  parent: string,
  profile: unknown,
  server: Resident,
  useSdk: boolean,
): Promise<Record<string, any>> {
  const wake = now();
  return await withBundle(work, useSdk, async (task, stdoutFd) => {
    let writerFds: ReturnType<typeof openWriters> | null = null;
    let cleanupRegistered = false;
    const group = join(parent, basename(task));
    const crun = [
      launch.crunOverride() || "crun",
      "--root",
      join(work, "state"),
      "--cgroup-manager=cgroupfs",
    ];
    try {
      let token: string | null = null;
      if (useSdk) {
        token = randomBytes(32).toString("hex");
        const secret = join(task, "secret");
        const fd = openSync(secret, "wx", 0o600);
        closeSync(fd);
        writeFileSync(secret, JSON.stringify({ token }));
      }
      require(!existsSync(group), "task name already used");
      let command: string[];
      if (engine === "crun") {
        writeFileSync(
          join(task, "config.json"),
          JSON.stringify(config(task, group, profile, useSdk)),
        );
        writerFds = openWriters(task);
        command = [
          ...crun,
          "run",
          "-d",
          "--pid-file",
          join(task, "pid"),
          "-b",
          task,
          basename(task),
        ];
      } else {
        if (useSdk) {
          write_plan(task, {
            env: sdk.ENV,
            mounts: ["endpoint", "secret"],
          });
        } else {
          write_plan(task);
        }
        command = [BINARY, "run", basename(task)];
      }
      cleanupRegistered = true;
      const start = now();
      const wall = realtimeNs();
      let pid: number;
      if (engine === "crun") {
        await invoke(command, work, writerFds!.stdout, writerFds!.stderr);
        pid = Number(readFileSync(join(task, "pid"), "utf8").trim());
      } else if (engine === "tako-launch") {
        pid = (await invoke(command, work, "pipe"))!;
      } else {
        pid = await server.launch(basename(task));
      }
      const launched = now();
      const pidfd = pidfdOpen(pid);
      try {
        let first: bigint;
        let elapsed: bigint;
        if (useSdk) {
          [elapsed, first] = await sdk.probe(
            task,
            pidfd,
            token!,
            start,
          );
        } else {
          while (true) {
            try {
              launch.request(join(task, "endpoint", "http.sock"), pid);
              break;
            } catch (error) {
              if (
                error instanceof SystemError &&
                (error.errno === 2 || error.errno === 111)
              ) {
                require(now() - start < 5_000_000_000n, "HTTP timeout");
                require(!pollOne(pidfd, 0), "premature exit");
                continue;
              }
              throw error;
            }
          }
          first = now();
          const lines = await readAvailableLines(stdoutFd, 2, 2000);
          require(lines.length >= 2, "missing application events");
          const readyLine = lines[0]!;
          const requestLine = lines[1]!;
          const readyNs = matchBigInt(readyLine, "ready_ns");
          const requestNs = matchBigInt(requestLine, "first_request_ns");
          const pidMatch = readyLine.match(/"pid"\s*:\s*(\d+)/);
          require(
            readyNs !== null &&
              requestNs !== null &&
              pidMatch !== null &&
              Number(pidMatch[1]) === 1,
            "invalid application timestamps",
          );
          elapsed = readyNs! - wall;
          require(
            elapsed > 0n &&
              elapsed <= requestNs! - wall &&
              requestNs! - wall <= first - start,
            "invalid application timestamps",
          );
        }
        verify(pid, task, group, useSdk);
        const stop = now();
        pidfdSendSignal(pidfd, 15);
        require(pollOne(pidfd, 5000), "stop timeout");
        const waited = waitPid(pid, 0);
        require(
          waited !== null && waitStatusToExitcode(waited.status) === 0,
          "unclean exit",
        );
        return {
          engine,
          launch_ms: Number(launched - start) / 1e6,
          wake_http_ms: Number(first - wake) / 1e6,
          wake_ready_ms: Number(start - wake + elapsed!) / 1e6,
          stop_ms: Number(now() - stop) / 1e6,
          prepare_ms: Number(start - wake) / 1e6,
          app_ready_ms: Number(elapsed!) / 1e6,
          first_http_ms: Number(first - start) / 1e6,
        };
      } finally {
        fdClose(pidfd);
      }
    } finally {
      try {
        if (cleanupRegistered) {
          await cleanup(engine, group, crun, basename(task));
        }
      } finally {
        if (writerFds) writerFds.close();
      }
    }
  });
}

export function setup(): string {
  process.umask(0o022);
  require(
    process.geteuid() === 0 &&
      Number(
        readFileSync("/proc/self/uid_map", "utf8").trim().split(/\s+/)[1],
      ) > 0,
    "run inside the rootless anchor",
  );
  const current = readFileSync("/proc/self/cgroup", "utf8")
    .trim()
    .replace(/^0::\//, "");
  require(
    basename(current) === "driver" && !current.split("/").includes(".."),
    "need dedicated driver cgroup",
  );
  const parent = join(CGROUP, dirname(current));
  require(prctl(36, 1) === 0, "PR_SET_CHILD_SUBREAPER");
  process.on("SIGTERM", () => process.exit(143));
  return parent;
}

function parseArgs(argv: string[]): {
  layout: string;
  workload: string;
  samples: number;
  warmups: number;
} {
  let layout: string | null = null;
  let workload: string | null = null;
  let samples = 1000;
  let warmups = 16;
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]!;
    if (arg === "--workload") {
      workload = argv[++index] ?? null;
      if (workload !== "rust" && workload !== "go" && workload !== "sdk") {
        throw new Error("invalid workload");
      }
    } else if (arg === "--samples") {
      const value = argv[++index];
      if (value === undefined || !/^[+-]?\d+$/.test(value)) {
        throw new Error("invalid samples");
      }
      samples = Number(value);
    } else if (arg === "--warmups") {
      const value = argv[++index];
      if (value === undefined || !/^[+-]?\d+$/.test(value)) {
        throw new Error("invalid warmups");
      }
      warmups = Number(value);
    } else if (arg.startsWith("-")) {
      throw new Error(`unrecognized arguments: ${arg}`);
    } else if (layout === null) {
      layout = arg;
    } else {
      throw new Error(`unrecognized arguments: ${arg}`);
    }
  }
  if (layout === null || workload === null) {
    throw new Error("layout and --workload are required");
  }
  return { layout, workload, samples, warmups };
}

async function main(): Promise<void> {
  const args = parseArgs(process.argv.slice(2));
  require(args.samples > 0 && args.warmups >= 0, "invalid count");
  const parent = setup();
  const profile = JSON.parse(await launch.run([BINARY, "profile"]));
  await launch.privateWork("tl-", async (work) => {
    const server = new Resident(work, "serve");
    try {
      const root = join(work, "lower");
      for (const name of ["proc", "dev", "run/bench"]) {
        mkdirSync(join(root, name), { recursive: true });
      }
      const useSdk = args.workload === "sdk";
      if (useSdk) {
        writeFileSync(join(root, sdk.BOOTSTRAP.replace(/^\/+/, "")), "");
      }
      const program = `${args.workload}-http`;
      const [manifest] = launch.prepare(args.layout, root, program);
      renameSync(join(root, program), join(root, "app"));
      const engines = ["crun", "tako-launch", "tako-resident", "tako-original"];
      console.log(
        JSON.stringify({
          manifest,
          workload: args.workload,
          samples: args.samples,
          warmups: args.warmups,
          engines,
        }),
      );
      const original = new Resident(work, "serve-original");
      try {
        for (let i = -args.warmups; i < args.samples; i += 1) {
          const offset = ((Math.floor(i / 2) % engines.length) + engines.length) % engines.length;
          const rotated = [...engines.slice(offset), ...engines.slice(0, offset)];
          const order = i % 2 !== 0 ? rotated.reverse() : rotated;
          for (const engine of order) {
            const launcher = engine === "tako-original" ? original : server;
            const row = await sample(
              engine,
              work,
              parent,
              profile,
              launcher,
              useSdk,
            );
            if (i >= 0) {
              console.log(JSON.stringify({ ...row, sample: i }));
            }
          }
        }
      } finally {
        await original.stop();
      }
      require(
        readdirSync(parent).filter((name) => name.startsWith("task-")).length === 0,
        "task cgroups after scale to zero",
      );
      require(
        !readFileSync("/proc/self/mountinfo", "utf8").includes(work),
        "leaked generation mount",
      );
      console.log(
        JSON.stringify({
          idle_launcher_pss_kib: launch.memory(server.proc.pid!).app_pss_kib,
        }),
      );
    } finally {
      await server.stop();
    }
  });
}

if (import.meta.main) {
  await main();
}
