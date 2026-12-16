#!/usr/bin/env bun
/// One rootless supervisor per fleet size, one prepared Go rootfs for all runs.
import { randomBytes } from "node:crypto";
import {
  closeSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { homedir, machine, release as kernelRelease } from "node:os";
import { basename, join, resolve } from "node:path";
import * as density from "./density.ts";
import * as launch from "./launch.ts";
import { wait_for } from "./lifecycle.ts";
import {
  connectUnix,
  fdClose,
  peerCreds,
  pidfdOpen,
  pollOne,
  readLineFd,
  recvSome,
  writeAll,
} from "./linux.ts";

function check(ok: unknown, message: string): void {
  if (!ok) throw new Error(message);
}

function emit(fields: Record<string, unknown>): void {
  console.log(JSON.stringify(fields));
}

function diskBytes(root: string): number {
  // Linux st_blocks counts allocated 512-byte blocks. Count each inode once.
  const blocks = new Map<string, bigint>();
  const visit = (path: string) => {
    const stat = lstatSync(path, { bigint: true });
    blocks.set(`${stat.dev}:${stat.ino}`, stat.blocks);
    if (stat.isDirectory()) {
      for (const entry of readdirSync(path, { withFileTypes: true })) {
        visit(join(path, entry.name));
      }
    }
  };
  visit(root);
  let total = 0n;
  for (const value of blocks.values()) total += value;
  return Number(total * 512n);
}

function prepareApps(work: string, count: number): string[] {
  const apps = join(work, "apps");
  mkdirSync(apps, { mode: 0o700 });
  const tasks: string[] = [];
  for (let index = 0; index < count; index += 1) {
    const name = "tb" + randomBytes(5).toString("hex");
    const task = join(apps, name);
    mkdirSync(task, { mode: 0o700 });
    mkdirSync(join(task, "states"), { mode: 0o700 });
    mkdirSync(join(task, "endpoint"), { mode: 0o700 });
    writeFileSync(join(task, "name"), name);
    const spec = launch.bundle(
      join(work, "rootfs"),
      join(task, "endpoint"),
      "go-http",
      name,
    );
    writeFileSync(join(task, "config.json"), JSON.stringify(spec));
    tasks.push(task);
  }
  return tasks;
}

function control(
  work: string,
  supervisor: number,
  task: string,
  op = "?",
): number | null {
  const fd = connectUnix(join(work, "control"));
  try {
    const credentials = peerCreds(fd);
    check(
      credentials.pid === supervisor && credentials.uid === process.geteuid(),
      "unexpected supervisor identity",
    );
    const name = basename(task);
    writeAll(fd, Buffer.from(op + name, "ascii"));
    if (op === "A") {
      const reply = recvSome(fd, 30_000, 1);
      check(reply.length > 0 && reply[0] === 0x2b, `activation failed for ${name}`);
      return null;
    }
    const line = readLineFd(fd, 30_000, 32);
    check(
      line.endsWith("\n") && /^\d+$/.test(line.slice(0, -1)),
      "invalid task status",
    );
    return Number(line.slice(0, -1));
  } finally {
    fdClose(fd);
  }
}

async function snapshot(
  work: string,
  supervisor: number,
  scope: string | null,
): Promise<Record<string, any>> {
  await Bun.sleep(density.SETTLE * 1000);
  const stats = launch.memory(supervisor);
  return {
    supervisor_pss_kib: stats.app_pss_kib,
    supervisor_cgroup_bytes: stats.cgroup_bytes,
    user_slice: scope ? density.accounting(scope) : null,
    app_disk_bytes: diskBytes(join(work, "apps")),
  };
}

function sameFile(left: string, right: string): boolean {
  const a = statSync(left, { bigint: true });
  const b = statSync(right, { bigint: true });
  return a.dev === b.dev && a.ino === b.ino;
}

async function measure(
  work: string,
  tasks: string[],
  supervisor: number,
  groups: Set<string>,
  scope: string | null,
): Promise<Record<string, any>> {
  const query = (task: string, op = "?"): number | null =>
    control(work, supervisor, task, op);

  const sleeping = async (): Promise<Record<string, any>> => {
    for (const task of tasks) {
      check(query(task) === 0, `${basename(task)} still running`);
      const leftover = readdirSync(join(task, "states")).filter(
        (name) => !['.cache', '.empty-directory'].includes(name),
      );
      check(
        leftover.length === 0 &&
          !existsSync(join(task, "endpoint", "http.sock")) &&
          !existsSync(join(task, "pid")),
        `task state leaked for ${basename(task)}`,
      );
    }
    return await snapshot(work, supervisor, scope);
  };

  const before = await sleeping();
  const activations: number[] = [];
  const fds = new Map<number, { role: string; pid: number; cid: string | null }>();
  const resources: Array<() => void> = [];
  try {
    for (const task of tasks) {
      const start = launch.now();
      await query(task, "A");
      activations.push(Number(launch.now() - start) / 1e6);
      const pid = (await query(task))!;
      check(pid > 1, `missing workload for ${basename(task)}`);
      const fd = pidfdOpen(pid);
      resources.push(() => fdClose(fd));
      fds.set(fd, { role: "app", pid, cid: null });
      const group = density.cgroup(pid);
      groups.add(group);
      // crun typically places the payload in <unit>.scope/container.
      // Both the payload cgroup and its dedicated scope must disappear.
      const parent = join(group, "..");
      const parentName = basename(resolve(parent));
      if (
        parentName.endsWith(".scope") &&
        parentName.includes(basename(task))
      ) {
        groups.add(resolve(parent));
      }
      check(
        sameFile(join(work, "rootfs", "go-http"), `/proc/${pid}/exe`),
        `${basename(task)} did not share the prepared executable`,
      );
      launch.request(join(task, "endpoint", "http.sock"), pid);
    }

    const running = await snapshot(work, supervisor, scope);
    // Reuse density's controller, distinct cgroup and pidfd liveness checks.
    const stats = density.measure(
      fds,
      "fleet",
      scope ?? "/sys/fs/cgroup",
      groups,
    );
    if (scope) {
      check(!stats.outside_cgroup_scope, "application outside the user slice");
    }
    check(
      !groups.has(density.cgroup(supervisor)),
      "app shares supervisor cgroup",
    );
    const pss = running.supervisor_pss_kib as number | null;
    const appPss = stats.pss_kib.app as number | null;
    Object.assign(running, {
      app_pss_kib: appPss,
      app_cgroup_bytes: stats.app_cgroup_bytes,
      total_pss_kib:
        pss === null || appPss === null ? null : pss + appPss,
    });
    const start = launch.now();
    for (const task of tasks) {
      check(
        (await query(task, "S")) === 0,
        `stop failed for ${basename(task)}`,
      );
    }
    check(density.waitExit(fds.keys(), 10).size === 0, "workloads did not exit");
    await wait_for(
      () => ![...groups].some((group) => existsSync(group)),
      15,
    );
    const stopMs = Number(launch.now() - start) / 1e6;
    const after = await sleeping();
    return {
      sleeping: before,
      running,
      stopped: after,
      activation_ms: activations,
      stop_cleanup_ms: stopMs,
      shared_executables: 1,
      remaining_cgroups: 0,
    };
  } finally {
    while (resources.length > 0) resources.pop()!();
  }
}

async function cleanup(
  work: string,
  unit: string,
  tasks: string[],
  groups: Set<string>,
): Promise<void> {
  // Stop the launcher before touching its private OCI state. Retain the work
  // directory on incomplete cleanup so a failed run can be recovered.
  const ctl = ["systemctl", "--user"];
  if (
    (await launch.run([...ctl, "show", unit, "--property=LoadState", "--value"])) !==
    "not-found"
  ) {
    await launch.run([...ctl, "stop", unit]);
  }
  const failures: unknown[] = [];
  for (const task of tasks) {
    const taskName = basename(task);
    if (existsSync(join(task, "states", taskName))) {
      try {
        await launch.run([
          "crun",
          "--root",
          join(task, "states"),
          "--systemd-cgroup",
          "delete",
          "--force",
          taskName,
        ]);
      } catch (error) {
        failures.push(error);
      }
    }
  }
  if (failures.length > 0) {
    throw new Error(`cleanup incomplete, inspect ${work}`);
  }
  await wait_for(
    () => ![...groups].some((group) => existsSync(group)),
    15,
  );
  try {
    unlinkSync(join(work, "control"));
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
  }
  rmSync(join(work, "apps"), { recursive: true, force: true });
}

async function sample(
  work: string,
  runtime: string,
  count: number,
): Promise<void> {
  const tasks = prepareApps(work, count);
  const unit = `tako-fleet-${randomBytes(6).toString("hex")}.service`;
  // User journal access varies across hosted runners. Capture both the
  // supervisor's errors and crun's stderr before cleanup removes the bundle.
  const errors = join(work, `${unit}.log`);
  const groups = new Set<string>();
  let scope: string | null = `/sys/fs/cgroup/user.slice/user-${process.getuid()}.slice`;
  if (!existsSync(join(scope, "memory.current"))) scope = null;
  const baseline = scope ? density.accounting(scope) : null;
  let pid = 0;
  let startupMs = 0;
  let result: Record<string, any>;
  try {
    try {
      const start = launch.now();
      await launch.run([
        "systemd-run",
        "--user",
        "--quiet",
        "--collect",
        "--service-type=exec",
        "--unit",
        unit,
        "--working-directory",
        work,
        "--property",
        `StandardError=append:${errors}`,
        `--setenv=PATH=${process.env.PATH ?? ""}`,
        runtime,
        "fleet",
      ]);
      pid = Number(
        await launch.run([
          "systemctl",
          "--user",
          "show",
          unit,
          "--property=MainPID",
          "--value",
        ]),
      );
      check(pid > 1, "missing fleet supervisor");
      await wait_for(async () => (await control(work, pid, tasks[0]!)) === 0);
      startupMs = Number(launch.now() - start) / 1e6;
      if (scope) {
        const group = density.cgroup(pid);
        check(
          group === scope || group.startsWith(`${scope}/`),
          "supervisor outside the user slice",
        );
      }
      const fd = pidfdOpen(pid);
      try {
        result = await measure(work, tasks, pid, groups, scope);
        check(!pollOne(fd, 0), "supervisor exited during sampling");
      } finally {
        fdClose(fd);
      }
    } catch (error) {
      if (existsSync(errors)) {
        const text = readFileSync(errors, "utf8").slice(-4096);
        if (error instanceof Error) {
          (error as any).note = text;
        }
      }
      throw error;
    }
  } finally {
    await cleanup(work, unit, tasks, groups);
  }
  emit({
    engine: "fleet",
    copies: count,
    supervisor_pid: pid,
    startup_ms: startupMs,
    before_user_slice: baseline,
    after_user_slice: scope ? density.accounting(scope) : null,
    ...result!,
  });
}

function parseArgs(argv: string[]): {
  layout: string;
  runtime: string;
  counts: number[];
} {
  let layout: string | null = null;
  let runtime: string | null = null;
  let counts = [1, 10, 50];
  const validCounts = new Set([1, 10, 50]);
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]!;
    if (arg === "--counts") {
      counts = [];
      while (index + 1 < argv.length && !argv[index + 1]!.startsWith("-")) {
        const value = Number(argv[++index]);
        if (!validCounts.has(value)) throw new Error("invalid count");
        counts.push(value);
      }
      if (counts.length === 0) throw new Error("--counts requires values");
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
  return { layout, runtime, counts };
}

if (import.meta.main) {
  const args = parseArgs(process.argv.slice(2));
  if (process.geteuid() === 0) {
    throw new Error("run as a rootless user");
  }
  process.on("SIGTERM", () => process.exit(143));
  const runtimePath = resolve(args.runtime);
  const layoutPath = resolve(args.layout);
  const work = mkdtempSync(join(homedir(), "tbf-"));
  try {
    const start = launch.now();
    const manifest = JSON.parse(
      readFileSync(join(layoutPath, "index.json"), "utf8"),
    ).manifests[0].digest;
    await launch.run([runtimePath, "prepare", layoutPath, manifest], {
      cwd: work,
    });
    const prepareMs = Number(launch.now() - start) / 1e6;
    emit({
      manifest,
      kernel: kernelRelease(),
      machine: machine(),
      prepare_ms: prepareMs,
      rootfs_disk_bytes: diskBytes(join(work, "rootfs")),
      workload: "go",
      settle_s: density.SETTLE,
    });
    for (const count of args.counts) {
      await sample(work, runtimePath, count);
    }
  } catch (error) {
    if (existsSync(join(work, "apps"))) {
      process.stderr.write(`Inspect incomplete fleet state in ${work}\n`);
    } else {
      rmSync(work, { recursive: true, force: true });
    }
    throw error;
  }
  rmSync(work, { recursive: true, force: true });
}
