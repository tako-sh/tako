#!/usr/bin/env bun
/// Rootless idle density of launch.ts fixtures. Run on a dedicated Linux host.
///
/// Warm each copy sequentially, then sample all copies together. PSS covers the
/// tracked processes. Signed host and cgroup deltas also include page cache and
/// background activity, and can remain nonzero after all processes have exited.
import { randomBytes } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { machine, release as kernelRelease } from "node:os";
import { dirname, join } from "node:path";
import * as launch from "./launch.ts";
import {
  fdClose,
  pidfdOpen,
  pidfdSendSignal,
  pollReadable,
  SystemError,
} from "./linux.ts";

const ENGINES = ["native", "crun", "youki", "podman-run", "podman-cli"];
const ROLES = ["app", "conmon", "observer"];
export const SETTLE = 1.0;

type ProcessEntry = { role: string; pid: number; cid: string | null };

export function cgroup(pid: number): string {
  const relative = readFileSync(`/proc/${pid}/cgroup`, "utf8")
    .trim()
    .split("::")[1]!;
  if (!relative.startsWith("/") || relative.split("/").includes("..")) {
    throw new Error("run from the host cgroup namespace");
  }
  return join("/sys/fs/cgroup", relative.replace(/^\/+/, ""));
}

export function accounting(scope: string): {
  cgroup_bytes: number;
  mem_available_kib: number;
} {
  // Keep the accounting boundary fixed across all three readings. Under
  // systemd, the user slice includes sibling container and conmon scopes.
  const current = Number(
    readFileSync(join(scope, "memory.current"), "utf8").trim(),
  );
  let available = 0;
  for (const line of readFileSync("/proc/meminfo", "utf8").split("\n")) {
    if (line.startsWith("MemAvailable:")) {
      available = Number(line.split(/\s+/)[1]);
      break;
    }
  }
  return { cgroup_bytes: current, mem_available_kib: available };
}

function isRelativeTo(child: string, parent: string): boolean {
  const normalizedChild = child.endsWith("/") ? child.slice(0, -1) : child;
  const normalizedParent = parent.endsWith("/") ? parent.slice(0, -1) : parent;
  return (
    normalizedChild === normalizedParent ||
    normalizedChild.startsWith(`${normalizedParent}/`)
  );
}

export function measure(
  processes: Map<number, ProcessEntry>,
  engine: string,
  scope: string,
  groups: Set<string>,
): Record<string, any> {
  const pss: Record<string, Array<number | null>> = {
    app: [],
    conmon: [],
    observer: [],
  };
  const appGroups = new Map<string, number>();
  let outside = 0;
  for (const { role, pid, cid } of processes.values()) {
    const group = cgroup(pid);
    if (!isRelativeTo(group, scope)) outside += 1;
    if (role === "conmon" && cid && group.includes(cid)) groups.add(group);
    const stats = launch.memory(pid);
    pss[role]!.push(stats.app_pss_kib);
    if (role === "app" && engine !== "native") {
      if (
        stats.memory_limit !== String(launch.LIMIT) ||
        stats.pids_limit !== "64" ||
        stats.cpu_limit !== "100000 100000"
      ) {
        throw new Error("fixture resource limits not applied");
      }
      if (appGroups.has(group)) {
        throw new Error("expected a dedicated cgroup per container");
      }
      groups.add(group);
      appGroups.set(group, stats.cgroup_bytes);
    }
  }
  if (pollReadable([...processes.keys()], 0).length > 0) {
    throw new Error("a tracked process exited before idle sampling completed");
  }
  const totals: Record<string, number | null> = {};
  const counts: Record<string, number> = {};
  for (const role of ROLES) {
    const values = pss[role]!;
    counts[role] = values.length;
    totals[role] = values.includes(null)
      ? null
      : values.reduce((sum, value) => sum + (value ?? 0), 0);
  }
  const totalValues = ROLES.map((role) => totals[role]);
  const appBytes = [...appGroups.values()].reduce((sum, value) => sum + value, 0);
  return {
    process_counts: counts,
    pss_kib: totals,
    total_pss_kib: totalValues.includes(null)
      ? null
      : totalValues.reduce((sum, value) => sum + (value ?? 0), 0),
    outside_cgroup_scope: outside,
    app_cgroup_bytes: appGroups.size > 0 ? appBytes : null,
  };
}

export function waitExit(fds: Iterable<number>, timeoutSeconds: number): Set<number> {
  const pending = new Set(fds);
  const deadline = performance.now() + timeoutSeconds * 1000;
  while (pending.size > 0) {
    const ready = pollReadable(
      [...pending],
      Math.max(0, Math.ceil(deadline - performance.now())),
    );
    if (ready.length === 0) break;
    for (const fd of ready) pending.delete(fd);
  }
  return pending;
}

async function start(
  engine: string,
  work: string,
  program: string,
  tag: string,
  processes: Map<number, ProcessEntry>,
  resources: Array<() => Promise<unknown> | unknown>,
  containers: Array<() => Promise<unknown> | unknown>,
  cidfiles: Map<string, string | null>,
): Promise<void> {
  const name = "tb" + randomBytes(6).toString("hex");
  const task = join(work, name);
  const endpoint = join(task, "endpoint");
  mkdirSync(endpoint, { recursive: true });
  const path = join(endpoint, "http.sock");
  const pidfile = join(task, "pid");
  const root = join(work, "rootfs");

  const track = (role: string, pid: number, cid: string | null = null): number => {
    const fd = pidfdOpen(pid);
    resources.push(() => fdClose(fd));
    processes.set(fd, { role, pid, cid });
    return pid;
  };
  const spawn = (
    role: string,
    args: string[],
    options: { env?: Record<string, string> } = {},
  ): number => {
    const child = Bun.spawn(args, {
      env: options.env,
      stdin: "ignore",
      stdout: "ignore",
      stderr: "inherit",
    });
    resources.push(() => launch.reap(child));
    return track(role, child.pid);
  };

  let pid: number;
  if (engine === "native") {
    pid = spawn("app", [join(root, program)], {
      env: { LISTEN_UNIX: path, GOMAXPROCS: "1" },
    });
  } else if (engine.startsWith("podman")) {
    const conmon = join(task, "conmon");
    const cidfile = join(task, "cid");
    cidfiles.set(cidfile, null);
    const command = launch.podmanCommand();
    const args = [
      "--cidfile",
      cidfile,
      "--conmon-pidfile",
      conmon,
      ...(await launch.podmanArgs(name, work, endpoint, tag)),
    ];
    let cid: string;
    if (engine === "podman-cli") {
      await launch.run(["podman", "image", "exists", tag]);
      cid = await launch.run([...command, "create", ...args]);
      cidfiles.set(cidfile, cid);
      await launch.run([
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
      pid = track(
        "app",
        Number(
          await launch.run([
            "podman",
            "inspect",
            "--format",
            "{{.State.Pid}}",
            cid,
          ]),
        ),
      );
      spawn("observer", ["podman", "wait", cid]);
      spawn("observer", ["podman", "logs", "--follow", cid]);
    } else {
      cid = await launch.run([
        ...command,
        "run",
        "-d",
        "--pidfile",
        pidfile,
        ...args,
      ]);
      cidfiles.set(cidfile, cid);
      pid = track("app", Number(readFileSync(pidfile, "utf8").trim()));
    }
    track("conmon", Number(readFileSync(conmon, "utf8").trim()), cid);
  } else {
    const cmd = launch.ociCommand(engine, work);
    writeFileSync(
      join(task, "config.json"),
      JSON.stringify(launch.bundle(root, endpoint, program, name)),
    );
    containers.push(() => launch.run([...cmd, "delete", "--force", name]));
    const child = Bun.spawn(
      [...cmd, "run", "-d", "--pid-file", pidfile, "-b", task, name],
      {
        stdin: "ignore",
        stdout: "ignore",
        stderr: "inherit",
        timeout: 60_000,
        killSignal: "SIGKILL",
      },
    );
    if ((await child.exited) !== 0) throw new Error("container run failed");
    pid = track("app", Number(readFileSync(pidfile, "utf8").trim()));
  }

  const deadline = performance.now() + 60_000;
  while (true) {
    try {
      launch.request(path, pid);
      return;
    } catch (error) {
      if (
        error instanceof SystemError &&
        (error.errno === 2 || error.errno === 111)
      ) {
        if (performance.now() >= deadline) {
          throw new Error("Timeout waiting for fixture readiness");
        }
        await Bun.sleep(10);
        continue;
      }
      throw error;
    }
  }
}

export async function sample(
  engine: string,
  count: number,
  work: string,
  program: string,
  tag: string,
  iteration: number,
): Promise<Record<string, any>> {
  const processes = new Map<number, ProcessEntry>();
  const harness = cgroup(process.pid);
  let scope = harness;
  for (let parent = dirname(harness); parent !== "/" && parent !== "."; parent = dirname(parent)) {
    if (parent.split("/").at(-1) === `user-${process.getuid()}.slice`) {
      scope = parent;
      break;
    }
  }
  const groups = new Set<string>();
  const before = accounting(scope);
  const resources: Array<() => Promise<unknown> | unknown> = [];
  const containers: Array<() => Promise<unknown> | unknown> = [];
  const cidfiles = new Map<string, string | null>();
  containers.push(() => launch.removePodman(cidfiles));
  const closeContainers = async () => {
    while (containers.length > 0) await containers.pop()!();
  };
  const closeResources = async () => {
    while (resources.length > 0) await resources.pop()!();
  };
  let row: Record<string, any>;
  let idle: ReturnType<typeof accounting>;
  try {
    try {
      for (let index = 0; index < count; index += 1) {
        await start(
          engine,
          work,
          program,
          tag,
          processes,
          resources,
          containers,
          cidfiles,
        );
      }
      await Bun.sleep(SETTLE * 1000);
      row = measure(processes, engine, scope, groups);
      idle = accounting(scope);
      const ts = launch.now();
      const apps = [...processes.entries()]
        .filter(([, entry]) => entry.role === "app")
        .map(([fd]) => fd);
      for (const fd of apps) pidfdSendSignal(fd, 15);
      if (waitExit(apps, 10).size > 0) {
        throw new Error("Timeout shutdown of idle applications");
      }
      await closeContainers();
      const pending = waitExit(processes.keys(), 10);
      row.stop_cleanup_ms = Number(launch.now() - ts) / 1e6;
      row.remaining_processes = [...pending].map(
        (fd) => processes.get(fd)!.role,
      );
    } finally {
      await closeContainers();
      await closeResources();
    }
  } finally {
    await closeContainers();
    await closeResources();
  }
  await Bun.sleep(SETTLE * 1000);
  const after = accounting(scope);
  const remaining: boolean[] = [];
  for (const group of groups) {
    let events: string;
    try {
      events = readFileSync(join(group, "cgroup.events"), "utf8");
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (code === "ENOENT") continue;
      throw error;
    }
    remaining.push(events.split("\n").includes("populated 1"));
  }
  Object.assign(row, {
    engine,
    copies: count,
    sample: iteration,
    before,
    idle,
    after,
    cgroup_scope: scope === harness ? "harness" : "user_slice",
    idle_cgroup_delta_bytes: idle!.cgroup_bytes - before.cgroup_bytes,
    post_cgroup_delta_bytes: after.cgroup_bytes - before.cgroup_bytes,
    idle_host_delta_kib:
      before.mem_available_kib - idle!.mem_available_kib,
    post_host_delta_kib:
      before.mem_available_kib - after.mem_available_kib,
    remaining_cgroups: remaining.length,
    populated_cgroups: remaining.filter(Boolean).length,
  });
  return row;
}

function usageError(message: string): never {
  console.error(message);
  process.exit(2);
}

async function main(): Promise<void> {
  const argv = process.argv.slice(2);
  let layout: string | null = null;
  let samples = 1;
  let workload = "go";
  let counts = [1, 10, 50];
  let engines = [...ENGINES];
  const countChoices = new Set([1, 10, 50]);
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]!;
    if (arg === "--samples") {
      const value = argv[++index];
      if (value === undefined || !/^[+-]?\d+$/.test(value)) {
        usageError("argument --samples: invalid int value");
      }
      samples = Number(value);
    } else if (arg === "--workload") {
      const value = argv[++index];
      if (value !== "go" && value !== "rust") usageError("invalid workload");
      workload = value;
    } else if (arg === "--counts") {
      counts = [];
      while (index + 1 < argv.length && !argv[index + 1]!.startsWith("-")) {
        const value = Number(argv[++index]);
        if (!countChoices.has(value)) usageError("invalid count");
        counts.push(value);
      }
      if (counts.length === 0) usageError("argument --counts: expected at least one");
    } else if (arg === "--engines") {
      engines = [];
      while (index + 1 < argv.length && !argv[index + 1]!.startsWith("-")) {
        const value = argv[++index]!;
        if (!ENGINES.includes(value)) usageError("invalid engine");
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
  if (process.getuid() === 0 || samples < 1) {
    usageError("run as a rootless user with at least one sample");
  }
  process.on("SIGTERM", () => process.exit(143));
  await launch.privateWork("tbd-", async (work) => {
    const root = join(work, "rootfs");
    for (const subdir of ["dev", "proc", "run/bench"]) {
      mkdirSync(join(root, subdir), { recursive: true });
    }
    mkdirSync(join(work, "states"));
    writeFileSync(join(work, "profile.json"), JSON.stringify(launch.PROFILE));
    const program = `${workload}-http`;
    const [manifest, imageId] = launch.prepare(layout!, root, program);
    console.log(
      JSON.stringify({
        kernel: kernelRelease(),
        machine: machine(),
        manifest,
        image_id: imageId,
        workload,
        settle_s: SETTLE,
      }),
    );
    for (let sampleIndex = 0; sampleIndex < samples; sampleIndex += 1) {
      for (const count of counts) {
        for (const engine of engines) {
          const row = await sample(
            engine,
            count,
            work,
            program,
            imageId,
            sampleIndex,
          );
          console.log(JSON.stringify(row));
          if (
            row.remaining_processes.length > 0 ||
            row.populated_cgroups > 0
          ) {
            throw new Error("benchmark processes did not stop");
          }
        }
      }
    }
  });
}

if (import.meta.main) {
  await main();
}
