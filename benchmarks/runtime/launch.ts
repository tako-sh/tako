#!/usr/bin/env bun
/// Rootless launch comparator for the trusted, single-file scratch fixtures only.
import { randomBytes } from "node:crypto";
import {
  accessSync,
  chmodSync,
  closeSync,
  constants,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { homedir, machine, release as kernelRelease, tmpdir } from "node:os";
import { isAbsolute, join } from "node:path";
import {
  childrenCpuMs,
  connectUnix,
  fdClose,
  monotonicNs,
  peerCreds,
  pidfdOpen,
  pidfdSendSignal,
  pollOne,
  readAll,
  realtimeNs,
  runChecked,
  SystemError,
  withTimeout,
  writeAll,
} from "./linux.ts";
import { parseTar, sha256Hex } from "./archive.ts";

export const now = monotonicNs;
export const wallNow = realtimeNs;

export async function run(
  args: string[],
  options: {
    input?: string | Uint8Array;
    timeout?: number;
    cwd?: string;
    env?: Record<string, string>;
  } = {},
): Promise<string> {
  return await runChecked(args, { ...options, timeout: options.timeout ?? 60_000 });
}

function readDescriptor(
  layout: string,
  desc: { digest: string; size: number },
): Buffer {
  const [algo, digest] = desc.digest.split(":");
  if (
    algo !== "sha256" ||
    !digest ||
    digest.length !== 64 ||
    !/^[0-9a-f]+$/.test(digest)
  ) {
    throw new Error("unexpected fixture digest");
  }
  const data = readFileSync(join(layout, "blobs", algo, digest));
  if (data.length !== desc.size || sha256Hex(data) !== digest) {
    throw new Error("corrupt fixture");
  }
  return data;
}

export function prepare(
  layout: string,
  root: string,
  program: string,
): [string, string] {
  const index = JSON.parse(readFileSync(join(layout, "index.json"), "utf8"));
  if (!Array.isArray(index.manifests) || index.manifests.length !== 1) {
    throw new Error("expected one manifest");
  }
  const entry = index.manifests[0];
  const manifest = JSON.parse(readDescriptor(layout, entry).toString());
  const config = JSON.parse(readDescriptor(layout, manifest.config).toString());
  const layer = manifest.layers?.[0];
  if (!layer || manifest.layers.length !== 1) {
    throw new Error("expected one layer");
  }
  const hostMachine = machine();
  const archMap: Record<string, string> = {
    x86_64: "amd64",
    aarch64: "arm64",
    arm64: "arm64",
  };
  const arch = archMap[hostMachine];
  if (
    !arch ||
    config.os !== "linux" ||
    config.architecture !== arch ||
    JSON.stringify(config.config?.Entrypoint) !== JSON.stringify([`/${program}`]) ||
    JSON.stringify(config.rootfs?.diff_ids) !== JSON.stringify([layer.digest])
  ) {
    throw new Error("wrong benchmark image");
  }
  const members = parseTar(readDescriptor(layout, layer));
  if (members.length !== 1) {
    throw new Error("expected one benchmark executable");
  }
  const member = members[0]!;
  if (
    !["0", "\0"].includes(member.type) ||
    member.name !== program
  ) {
    throw new Error("expected one benchmark executable");
  }
  const binary = join(root, program);
  writeFileSync(binary, member.content);
  chmodSync(binary, 0o555);
  return [entry.digest, manifest.config.digest.replace(/^sha256:/, "")];
}

export const PROFILE = {
  defaultAction: "SCMP_ACT_ERRNO",
  defaultErrnoRet: 38,
  syscalls: [
    {
      action: "SCMP_ACT_ALLOW",
      names: `access faccessat faccessat2 stat lstat accept accept4 arch_prctl bind brk chdir clock_gettime clock_nanosleep
    clone close connect dup dup2 dup3 epoll_create1 epoll_ctl epoll_pwait epoll_wait
    eventfd2 execve exit exit_group fcntl fstat futex getcwd getdents64 getegid geteuid
    getgid getpeername getpid getppid getrandom getsockname getsockopt gettid getuid
    ioctl listen lseek madvise mmap mprotect munmap nanosleep newfstatat openat
    pipe2 poll ppoll prctl pread64 prlimit64 read readlink readlinkat recvfrom recvmsg
    restart_syscall rseq rt_sigaction rt_sigprocmask rt_sigreturn sched_getaffinity
    sched_yield sendmsg sendto set_robust_list set_tid_address setsockopt shutdown
    sigaltstack socket socketpair statx tgkill umask uname unlink unlinkat write writev`.split(
        /\s+/,
      ),
    },
  ],
};
export const LIMIT = 128 * 1024 ** 2;
export const SOCKET = "/run/bench/http.sock";

export function bundle(
  root: string,
  endpoint: string,
  program: string,
  name: string,
): any {
  const mapping = (ident: number) => [
    { hostID: ident, containerID: 0, size: 1 },
  ];
  return {
    ociVersion: "1.0.2",
    hostname: "bench",
    root: { path: root, readonly: true },
    process: {
      user: { uid: 0, gid: 0 },
      args: [`/${program}`],
      cwd: "/",
      env: ["PATH=/", `LISTEN_UNIX=${SOCKET}`, "GOMAXPROCS=1"],
      noNewPrivileges: true,
      capabilities: {
        bounding: [],
        permitted: [],
        inheritable: [],
        effective: [],
        ambient: [],
      },
    },
    mounts: [
      {
        destination: "/proc",
        type: "proc",
        source: "proc",
        options: ["ro", "nosuid", "nodev", "noexec"],
      },
      {
        destination: "/dev",
        type: "tmpfs",
        source: "tmpfs",
        options: ["nosuid", "noexec", "mode=755", "size=1048576"],
      },
      {
        destination: "/run/bench",
        type: "bind",
        source: endpoint,
        options: ["bind", "nosuid", "nodev", "noexec"],
      },
    ],
    linux: {
      namespaces: ["pid", "network", "ipc", "uts", "mount", "user", "cgroup"].map(
        (type) => ({ type }),
      ),
      uidMappings: mapping(process.getuid()),
      gidMappings: mapping(process.getgid()),
      seccomp: PROFILE,
      cgroupsPath: `user.slice:takobench:${name}`,
      resources: {
        memory: { limit: LIMIT },
        pids: { limit: 64 },
        cpu: { quota: 100000, period: 100000 },
      },
    },
  };
}

export function request(path: string, pid: number): void {
  const fd = connectUnix(path);
  try {
    const credentials = peerCreds(fd);
    if (
      pid <= 1 ||
      credentials.pid !== pid ||
      credentials.uid !== process.geteuid()
    ) {
      throw new Error("fixture socket does not belong to the tracked workload");
    }
    writeAll(fd, Buffer.from("GET / HTTP/1.0\r\nHost: localhost\r\n\r\n"));
    const data = readAll(fd, 2000);
    if (!data.includes(Buffer.from(" 200 ")) || !data.subarray(-2).equals(Buffer.from("ok"))) {
      throw new Error(data.subarray(0, 200).toString());
    }
  } finally {
    fdClose(fd);
  }
}

function readOptional(path: string): string | null {
  try {
    return readFileSync(path, "utf8").trim();
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === "ENOENT") return null;
    if ((error as any).errno === 2) return null;
    throw error;
  }
}

export function memory(pid: number): {
  app_pss_kib: number | null;
  cgroup_bytes: number;
  memory_limit: string | null;
  cpu_limit: string | null;
  pids_limit: string | null;
} {
  const proc = `/proc/${pid}`;
  let pss: number | null = null;
  try {
    for (const line of readFileSync(`${proc}/smaps_rollup`, "utf8").split("\n")) {
      if (line.startsWith("Pss:")) {
        pss = Number(line.split(/\s+/)[1]);
        break;
      }
    }
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code !== "EACCES" && code !== "EPERM" && code !== "ENOENT") throw error;
  }
  const relative = readFileSync(`${proc}/cgroup`, "utf8")
    .trim()
    .split("::")[1]!
    .replace(/^\/+/, "");
  const cg = join("/sys/fs/cgroup", relative);
  return {
    app_pss_kib: pss,
    cgroup_bytes: Number(readFileSync(join(cg, "memory.current"), "utf8").trim()),
    memory_limit: readOptional(join(cg, "memory.max")),
    cpu_limit: readOptional(join(cg, "cpu.max")),
    pids_limit: readOptional(join(cg, "pids.max")),
  };
}

export function childrenCpu(): number {
  return childrenCpuMs();
}

export function crunOverride(): string | null {
  const path = process.env.TAKO_BENCH_CRUN;
  if (!path) return path ?? null;
  let valid = false;
  try {
    valid =
      isAbsolute(path) &&
      statSync(path).isFile() &&
      (accessSync(path, constants.X_OK), true);
  } catch {
    valid = false;
  }
  if (!valid) {
    throw new Error("TAKO_BENCH_CRUN must name an absolute executable path");
  }
  return path;
}

export function ociCommand(engine: string, work: string): string[] {
  let program = engine.endsWith("-split")
    ? engine.slice(0, -"-split".length)
    : engine;
  if (program === "crun") program = crunOverride() || "crun";
  return [program, "--root", join(work, "states"), "--systemd-cgroup"];
}

export function podmanCommand(): string[] {
  const runtime = crunOverride();
  return runtime ? ["podman", `--runtime=${runtime}`] : ["podman"];
}

export async function removePodman(
  cidfiles: Map<string, string | null>,
): Promise<void> {
  const ids: string[] = [];
  for (const [path, cid] of cidfiles) {
    if (cid || existsSync(path)) {
      ids.push(cid || readFileSync(path, "utf8").trim());
    }
  }
  const valid = ids.filter((cid) => /^[0-9a-f]{64}$/.test(cid));
  if (valid.length > 0) {
    await run(["podman", "rm", "--ignore", "-f", "-t", "3", "--", ...valid]);
  }
  if (valid.length !== ids.length) {
    throw new Error("invalid benchmark container ID");
  }
}

export async function reap(child: Bun.Subprocess): Promise<void> {
  if (child.exitCode === null) {
    // The runtime may not have observed an already-exited child yet.
    const exited = await withTimeout(
      child.exited.then(() => true),
      10,
      () => false,
    );
    if (!exited) {
      child.kill("SIGKILL");
      const stopped = await withTimeout(
        child.exited.then(() => true),
        5000,
        () => false,
      );
      if (!stopped) throw new Error("process wait timeout");
    }
    return;
  }
  await child.exited;
}

export async function privateWork<T>(
  prefix: string,
  body: (work: string) => Promise<T>,
): Promise<T> {
  // A failed OCI delete can leave live mounts and the only handles for
  // recovery here. Never recursively remove a directory on that path.
  const work = mkdtempSync(join(homedir(), prefix));
  let succeeded = false;
  try {
    const result = await body(work);
    succeeded = true;
    return result;
  } catch (error) {
    console.error(`retained failed benchmark state at ${work}`);
    throw error;
  } finally {
    if (succeeded) rmSync(work, { recursive: true, force: true });
  }
}

export function terminate(signum: number): never {
  // Unwind both cleanup stacks if a benchmark job is canceled.
  process.exitCode = 128 + signum;
  throw new Error(`terminated by signal ${signum}`);
}

export async function podmanArgs(
  name: string,
  work: string,
  endpoint: string,
  tag: string,
): Promise<string[]> {
  return [
    "--pull=never",
    "--name",
    name,
    "--read-only",
    "--cap-drop=all",
    "--security-opt=no-new-privileges",
    `--security-opt=seccomp=${join(work, "profile.json")}`,
    "--log-driver=k8s-file",
    "--memory=128m",
    "--pids-limit=64",
    "--cpus=1",
    "--network=none",
    "-v",
    `${endpoint}:/run/bench:rw,nosuid,nodev,noexec`,
    "-e",
    `LISTEN_UNIX=${SOCKET}`,
    "-e",
    "GOMAXPROCS=1",
    tag,
  ];
}

function randomName(bytes: number): string {
  return randomBytes(bytes).toString("hex");
}
export async function sample(
  engine: string,
  work: string,
  root: string,
  program: string,
  tag: string,
  iteration: number,
): Promise<Record<string, any>> {
  const name = "tb" + randomName(5);
  const task = join(work, name);
  mkdirSync(task);
  const endpoint = join(task, "endpoint");
  mkdirSync(endpoint);
  const path = join(endpoint, "http.sock");
  const pidfile = join(task, "pid");
  const oci = ociCommand(engine, work);
  const podman = engine.startsWith("podman");
  const legacy = engine === "podman-cli";
  let args = await podmanArgs(name, work, endpoint, tag);
  const row: Record<string, any> = { engine, sample: iteration };
  const handles: Bun.Subprocess[] = [];
  const startCpu = childrenCpu();
  const cleanupCallbacks: Array<() => Promise<unknown> | unknown> = [];
  const resourceCallbacks: Array<() => Promise<unknown> | unknown> = [];
  let cleanupClosed = false;
  let logFd = -1;

  const closeCleanup = async () => {
    if (cleanupClosed) return;
    cleanupClosed = true;
    let failure: unknown = null;
    while (cleanupCallbacks.length > 0) {
      const callback = cleanupCallbacks.pop()!;
      try {
        await callback();
      } catch (error) {
        if (failure === null) failure = error;
      }
    }
    if (failure !== null) throw failure;
  };

  try {
    logFd = openSync(join(task, "stdout"), "w");
    const start = now();
    const wall = realtimeNs();
    let cid: string | null = null;

    if (podman) {
      const command = podmanCommand();
      const cidfile = join(task, "cid");
      args = ["--cidfile", cidfile, ...args];
      const cidfiles = new Map<string, string | null>([[cidfile, null]]);
      cleanupCallbacks.push(() => removePodman(cidfiles));
      const phase = async (key: string, commandArgs: string[]) => {
        const phaseStart = now();
        const result = await run(commandArgs);
        row[`${key}_ms`] = Number(now() - phaseStart) / 1e6;
        return result;
      };
      if (legacy) {
        await phase("image_check", ["podman", "image", "exists", tag]);
        cid = await phase("create", [...command, "create", ...args]);
        cidfiles.set(cidfile, cid);
        await phase("start", [
          "systemd-run",
          "--user",
          "--scope",
          "--collect",
          "--quiet",
          "--",
          "podman",
          "start",
          cid,
        ]);
        const pid = Number(
          await phase("inspect", [
            "podman",
            "inspect",
            "--format",
            "{{.State.Pid}}",
            cid,
          ]),
        );
        row._pid = pid;
        for (const cmd of [
          ["wait"],
          ["logs", "--follow"],
        ]) {
          const handle = Bun.spawn(["podman", ...cmd, cid], {
            stdin: "ignore",
            stdout: "ignore",
            stderr: "ignore",
          });
          handles.push(handle);
          resourceCallbacks.push(() => reap(handle));
        }
      } else {
        cid = await phase("run", [
          ...command,
          "run",
          "-d",
          "--pidfile",
          pidfile,
          ...args,
        ]);
        cidfiles.set(cidfile, cid);
        row._pid = Number(readFileSync(pidfile, "utf8").trim());
      }
    } else if (engine === "native") {
      const app = Bun.spawn([join(root, program)], {
        stdin: "ignore",
        stdout: logFd,
        stderr: "inherit",
        env: { LISTEN_UNIX: path, GOMAXPROCS: "1" },
      });
      cleanupCallbacks.push(() => reap(app));
      row._pid = app.pid;
    } else {
      const configStart = now();
      writeFileSync(
        join(task, "config.json"),
        JSON.stringify(bundle(root, endpoint, program, name)),
      );
      row.config_ms = Number(now() - configStart) / 1e6;
      cleanupCallbacks.push(() => run([...oci, "delete", "--force", name]));
      const invoke = async (operation: string, ...command: string[]) => {
        const operationStart = now();
        const launcher = Bun.spawn([...oci, operation, ...command], {
          stdin: "ignore",
          stdout: logFd,
          stderr: "inherit",
        });
        const launcherPidfd = pidfdOpen(launcher.pid);
        try {
          if (!pollOne(launcherPidfd, 60_000)) {
            launcher.kill("SIGKILL");
            throw new Error(`Timeout: ${engine}`);
          }
          if ((await launcher.exited) !== 0) {
            throw new Error(`${engine} ${operation} failed`);
          }
        } finally {
          fdClose(launcherPidfd);
        }
        row[`${operation}_ms`] = Number(now() - operationStart) / 1e6;
      };
      const options = ["--pid-file", pidfile, "-b", task, name];
      if (engine.endsWith("-split")) {
        await invoke("create", ...options);
        await invoke("start", name);
      } else {
        await invoke("run", "-d", ...options);
      }
      row._pid = Number(readFileSync(pidfile, "utf8").trim());
    }

    const pid = row._pid as number;
    const launched = now();
    row.launch_ms = Number(launched - start) / 1e6;
    row.reaped_launch_cpu_ms = childrenCpu() - startCpu;
    const pidfd = pidfdOpen(pid);
    resourceCallbacks.push(() => {
      try {
        fdClose(pidfd);
      } catch {}
    });
    let retries = 0;
    while (true) {
      try {
        request(path, pid);
        break;
      } catch (error) {
        if (
          error instanceof SystemError &&
          (error.errno === 2 || error.errno === 111)
        ) {
          if (Number(now() - start) > 60e9) {
            throw new Error(`Timeout: ${path}`);
          }
          await Bun.sleep(
            Math.min(0.001 * 2 ** Math.min(retries, 5), 0.032) * 1000,
          );
          retries += 1;
          continue;
        }
        throw error;
      }
    }
    row.first_http_ms = Number(now() - start) / 1e6;
    row.retries = retries;
    let ts = now();
    request(path, pid);
    row.warm_http_ms = Number(now() - ts) / 1e6;
    await Bun.sleep(300);
    const lines = podman
      ? await run(["podman", "logs", cid!])
      : readFileSync(join(task, "stdout"), "utf8");
    const line = lines.split("\n").find((entry) => entry.includes('"ready_ns"'));
    if (!line) throw new Error("missing ready event");
    const match = line.match(/"ready_ns"\s*:\s*(\d+)/);
    if (!match) throw new Error("invalid ready event");
    const ready = BigInt(match[1]!);
    row.app_ready_ms = Number(ready - wall) / 1e6;
    row.ready_to_response_ms = row.first_http_ms - row.app_ready_ms;
    Object.assign(row, memory(pid));
    if (
      engine !== "native" &&
      (row.memory_limit !== String(LIMIT) ||
        row.pids_limit !== "64" ||
        row.cpu_limit !== "100000 100000")
    ) {
      throw new Error(`resource limits not applied: ${JSON.stringify(row)}`);
    }
    row.observer_pss_kib = handles.map((handle) => memory(handle.pid).app_pss_kib);
    ts = now();
    pidfdSendSignal(pidfd, 15);
    if (!pollOne(pidfd, 10_000)) throw new Error("Timeout: shutdown");
    await closeCleanup();
    for (const handle of handles) {
      const exited = await withTimeout(
        handle.exited.then(() => true),
        15_000,
        () => false,
      );
      if (!exited) throw new Error("observer process timeout");
    }
    row.stop_cleanup_ms = Number(now() - ts) / 1e6;
    delete row._pid;
    return row;
  } finally {
    if (!cleanupClosed) {
      try {
        await closeCleanup();
      } catch {
        // Preserve the primary failure from the sample body.
      }
    }
    while (resourceCallbacks.length > 0) {
      const callback = resourceCallbacks.pop()!;
      try {
        await callback();
      } catch {
        // Best-effort resource unwind after an earlier failure.
      }
    }
    if (logFd >= 0) {
      try {
        closeSync(logFd);
      } catch {}
    }
  }
}

function usageError(message: string): never {
  console.error(message);
  process.exit(2);
}

function parseArgs(argv: string[]): {
  layout: string;
  samples: number;
  pauseBeforeStart: boolean;
  workload: string;
  engines: string[];
} {
  let layout: string | null = null;
  let samples = 5;
  let pauseBeforeStart = false;
  let workload = "go";
  let engines = ["native", "crun", "youki", "podman-cli", "podman-run"];
  const choices = [
    "native",
    "crun",
    "youki",
    "crun-split",
    "youki-split",
    "podman-cli",
    "podman-run",
  ];
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]!;
    if (arg === "--samples") {
      const value = argv[++index];
      if (value === undefined || !/^[+-]?\d+$/.test(value)) {
        usageError("argument --samples: invalid int value");
      }
      samples = Number(value);
    } else if (arg === "--pause-before-start") {
      pauseBeforeStart = true;
    } else if (arg === "--workload") {
      const value = argv[++index];
      if (value !== "go" && value !== "rust") usageError("invalid workload");
      workload = value;
    } else if (arg === "--engines") {
      engines = [];
      while (index + 1 < argv.length && !argv[index + 1]!.startsWith("-")) {
        const value = argv[++index]!;
        if (!choices.includes(value)) usageError(`invalid engine: ${value}`);
        engines.push(value);
      }
      if (engines.length === 0) usageError("argument --engines: expected at least one");
    } else if (arg.startsWith("-")) {
      usageError(`unrecognized arguments: ${arg}`);
    } else if (layout === null) {
      layout = arg;
    } else {
      usageError(`unrecognized arguments: ${arg}`);
    }
  }
  if (layout === null) usageError("the following arguments are required: layout");
  return { layout, samples, pauseBeforeStart, workload, engines };
}

let stdinBuffer = "";
const stdinDecoder = new TextDecoder();
const stdinReader = Bun.stdin.stream().getReader();

async function readStdinLine(): Promise<string> {
  while (!stdinBuffer.includes("\n")) {
    const { value, done } = await stdinReader.read();
    if (done) break;
    stdinBuffer += stdinDecoder.decode(value, { stream: true });
  }
  const index = stdinBuffer.indexOf("\n");
  if (index < 0) {
    const line = stdinBuffer;
    stdinBuffer = "";
    return line;
  }
  const line = stdinBuffer.slice(0, index);
  stdinBuffer = stdinBuffer.slice(index + 1);
  return line;
}

async function main(): Promise<void> {
  const args = parseArgs(process.argv.slice(2));
  if (process.getuid() === 0) {
    console.error("run as a rootless user");
    process.exit(1);
  }
  process.on("SIGTERM", () => process.exit(143));
  await privateWork("tbr-", async (work) => {
    const root = join(work, "rootfs");
    for (const subdir of ["dev", "proc", "run/bench"]) {
      mkdirSync(join(root, subdir), { recursive: true });
    }
    mkdirSync(join(work, "states"));
    writeFileSync(join(work, "profile.json"), JSON.stringify(PROFILE));
    const binary = `${args.workload}-http`;
    const started = now();
    const [manifest, imageId] = prepare(args.layout, root, binary);
    console.log(
      JSON.stringify({
        kernel: kernelRelease(),
        machine: machine(),
        manifest,
        image_id: imageId,
        prepare_ms: Number(now() - started) / 1e6,
      }),
    );
    for (let sampleIndex = 0; sampleIndex < args.samples; sampleIndex += 1) {
      for (const engine of args.engines) {
        if (args.pauseBeforeStart) {
          process.stderr.write("PREPARED\n");
          const line = await readStdinLine();
          if (line.trim() !== "START") throw new Error("expected START");
        }
        const row = await sample(
          engine,
          work,
          root,
          binary,
          imageId,
          sampleIndex,
        );
        console.log(JSON.stringify(row));
      }
    }
  });
}

if (import.meta.main) {
  await main();
}
