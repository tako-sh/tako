#!/usr/bin/env bun
/// Destructive lifecycle tests restricted to fresh private fixture generations.
import {
  chmodSync,
  chownSync,
  closeSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  openSync,
  readFileSync,
  readSync,
  renameSync,
  rmdirSync,
  statSync,
  symlinkSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createServer, type Server, type Socket } from "node:net";
import { basename, join } from "node:path";
import * as launch from "../launch.ts";
import {
  BINARY,
  cleanup,
  require,
  setup,
  verify,
  withBundle,
  write_plan,
} from "./compare.ts";
import {
  fdClose,
  pidfdOpen,
  pollOne,
  waitPid,
  waitStatusToExitcode,
} from "../linux.ts";

async function command(
  work: string,
  args: string[],
  options: {
    expected?: number;
    stdin?: Buffer | string;
  } = {},
): Promise<Buffer> {
  const expected = options.expected ?? 0;
  const proc = Bun.spawn([BINARY, ...args], {
    cwd: work,
    env: { ...process.env },
    stdin:
      options.stdin !== undefined
        ? typeof options.stdin === "string"
          ? new TextEncoder().encode(options.stdin)
          : options.stdin
        : "ignore",
    stdout: "pipe",
    stderr: "pipe",
    timeout: 10_000,
    killSignal: "SIGKILL",
  });
  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout as ReadableStream).arrayBuffer().then((b) => Buffer.from(b)),
    new Response(proc.stderr as ReadableStream).text(),
    proc.exited,
  ]);
  require(code === expected, JSON.stringify([args[0], code, stderr]));
  return stdout;
}

async function withGeneration<T>(
  work: string,
  parent: string,
  body: (task: string, output: number) => Promise<T>,
): Promise<T> {
  return await withBundle(work, false, async (task, output) => {
    try {
      return await body(task, output);
    } finally {
      await cleanup("tako-launch", join(parent, basename(task)), null, basename(task));
    }
  });
}

function touch(path: string): void {
  const fd = openSync(path, "a");
  closeSync(fd);
}

function readOnce(fd: number, timeoutMs: number): Buffer {
  if (!pollOne(fd, timeoutMs)) return Buffer.alloc(0);
  const buffer = Buffer.alloc(256);
  try {
    const count = readSync(fd, buffer, 0, buffer.length, null);
    return buffer.subarray(0, count);
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === "EAGAIN") return Buffer.alloc(0);
    throw error;
  }
}

function waitLine(stream: NodeJS.ReadableStream, timeoutMs: number): Promise<string> {
  return new Promise((resolvePromise, reject) => {
    let buffer = "";
    const timer = setTimeout(() => {
      cleanupListeners();
      reject(new Error("line timeout"));
    }, timeoutMs);
    const onData = (chunk: Buffer | string) => {
      buffer += chunk.toString();
      const newline = buffer.indexOf("\n");
      if (newline >= 0) {
        cleanupListeners();
        resolvePromise(buffer.slice(0, newline));
      }
    };
    const onError = (error: Error) => {
      cleanupListeners();
      reject(error);
    };
    const onEnd = () => {
      cleanupListeners();
      reject(new Error("stream closed"));
    };
    const cleanupListeners = () => {
      clearTimeout(timer);
      stream.removeListener("data", onData);
      stream.removeListener("error", onError);
      stream.removeListener("end", onEnd);
    };
    stream.on("data", onData);
    stream.on("error", onError);
    stream.on("end", onEnd);
  });
}

function waitExit(proc: ChildProcessWithoutNullStreams): Promise<number> {
  if (proc.exitCode !== null) return Promise.resolve(proc.exitCode);
  return new Promise((resolvePromise) => {
    proc.once("exit", (code, signal) =>
      resolvePromise(code ?? (signal ? -1 : -1)),
    );
  });
}

async function hook(work: string, parent: string): Promise<void> {
  for (const code of [0, 42]) {
    await withGeneration(work, parent, async (task) => {
      write_plan(task, { args: ["/release-job", String(code)] });
      touch(join(task, "endpoint/release"));
      await command(work, ["job", basename(task)], { expected: code });
      require(
        readFileSync(join(task, "job.result"), "utf8").trim() === String(code),
        "wrong receipt",
      );
      await cleanup("tako-launch", join(parent, basename(task)), null, basename(task));
      // Losing the receipt is ambiguous even after the leaf was removed.
      unlinkSync(join(task, "job.result"));
      await command(work, ["job", basename(task)], { expected: 1 });
      await command(work, ["run", basename(task)], { expected: 1 });
      require(
        readFileSync(join(task, "endpoint/attempts"), "utf8") === `${code}\n`,
        "hook replay",
      );
    });
  }
}

async function interrupted_hook(work: string, parent: string): Promise<void> {
  await withGeneration(work, parent, async (task) => {
    write_plan(task, { args: ["/release-job", "0"] });
    const attempts = join(task, "endpoint/attempts");
    const recorder = spawn(BINARY, ["job", basename(task)], {
      cwd: work,
      stdio: ["ignore", "inherit", "inherit"],
    });
    try {
      const deadline = performance.now() + 5000;
      while (!existsSync(attempts) || statSync(attempts).size === 0) {
        require(performance.now() < deadline, "hook did not start");
        await Bun.sleep(5);
      }
      recorder.kill("SIGKILL");
    } finally {
      touch(join(task, "endpoint/release"));
      await waitExit(recorder);
    }
    await cleanup("tako-launch", join(parent, basename(task)), null, basename(task));
    require(!existsSync(join(task, "job.result")), "fabricated hook success");
    await command(work, ["job", basename(task)], { expected: 1 });
    require(readFileSync(attempts, "utf8") === "0\n", "interrupted hook replayed");
  });
}

async function startReplica(
  work: string,
  task: string,
  log: number,
  volume: string,
): Promise<number> {
  if (!existsSync(volume)) mkdirSync(volume);
  // Hand a named directory to one writer at a time, including across
  // generations. No external source paths enter the launch plan.
  const data = join(task, "data");
  renameSync(volume, data);
  write_plan(task, {
    args: ["/probe", "replica"],
    env: [`REPLICA=${basename(volume)}`],
    readonly: false,
    pids: 1,
    mounts: ["data", "endpoint"],
  });
  const pid = Number((await command(work, ["run", basename(task)])).toString());
  require(readOnce(log, 5000).equals(Buffer.from("ready\n")), "replica not ready");
  require(readFileSync(join(task, "data/id"), "utf8") === basename(volume), "wrong volume");
  return pid;
}

async function replicas(work: string, parent: string): Promise<void> {
  await withGeneration(work, parent, async (peer, output) => {
    const peerPid = await startReplica(work, peer, output, join(work, "peer"));
    const data = join(work, "primary");
    for (let attempt = 0; attempt < 2; attempt += 1) {
      await withGeneration(work, parent, async (task, log) => {
        const pid = await startReplica(work, task, log, data);
        const fd = pidfdOpen(pid);
        try {
          if (attempt === 0) {
            writeFileSync(join(parent, basename(task), "cgroup.kill"), "1");
          } else {
            touch(join(task, "endpoint/stop"));
          }
          require(pollOne(fd, 5000), "replica stop timeout");
          const waited = waitPid(pid, 0);
          require(
            waited !== null &&
              waitStatusToExitcode(waited.status) === (attempt === 0 ? -9 : 0),
            "incorrect replica exit",
          );
        } finally {
          fdClose(fd);
        }
        await command(work, ["state", basename(task)], { expected: 1 });
        renameSync(join(task, "data"), data);
        require(
          Number((await command(work, ["state", basename(peer)])).toString()) ===
            peerPid,
          "peer was restarted",
        );
        require(readFileSync(join(peer, "data/id"), "utf8") === "peer", "peer data changed");
      });
    }
    touch(join(peer, "endpoint/stop"));
    const fd = pidfdOpen(peerPid);
    try {
      require(pollOne(fd, 5000), "peer stop timeout");
      const waited = waitPid(peerPid, 0);
      require(
        waited !== null && waitStatusToExitcode(waited.status) === 0,
        "incorrect peer exit",
      );
    } finally {
      fdClose(fd);
    }
  });
}

function execCommand(task: string, pid: number, operation: string): string[] {
  const path = join(task, "exec.json");
  const fd = openSync(path, "wx", 0o600);
  closeSync(fd);
  writeFileSync(path, JSON.stringify(["/probe", operation]));
  return ["exec", basename(task), String(pid)];
}

async function workers(work: string, parent: string): Promise<void> {
  await withGeneration(work, parent, async (task, output) => {
    await withGeneration(work, parent, async (other) => {
      for (const item of [task, other]) {
        mkdirSync(join(item, "data"));
        writeFileSync(join(item, "secret"), "token");
        mkdirSync(join(item, "sdk"));
      }
      let connectionResolver!: (socket: Socket) => void;
      const connectionPromise = new Promise<Socket>((resolvePromise) => {
        connectionResolver = resolvePromise;
      });
      const listener: Server = createServer((socket) => connectionResolver(socket));
      const socketPath = join(task, "sdk/sdk.sock");
      await new Promise<void>((resolvePromise, reject) => {
        listener.once("error", reject);
        listener.listen(socketPath, () => resolvePromise());
      });
      listener.unref();
      write_plan(task, {
        args: ["/probe", "worker"],
        env: ["TASK=first"],
        hostname: "worker",
        cwd: "/data",
        mounts: ["sdk", "secret", "data", "endpoint"],
      });
      write_plan(other, { args: ["/release-job", "0"] });
      const second = Number(
        (await command(work, ["run", basename(other)])).toString(),
      );
      process.env.SENTINEL = "must not be inherited";
      const sentinel = openSync("/dev/null", "r");
      const server = spawn(BINARY, ["serve"], {
        cwd: work,
        env: { ...process.env },
        stdio: ["pipe", "pipe", "inherit", sentinel],
      });
      let first: number;
      try {
        server.stdin.write("../other\n");
        const errorLine = await waitLine(server.stdout, 5000);
        require(errorLine === "error", "bad request compromised launcher");
        server.stdin.write(`${basename(task)}\n`);
        const firstLine = await waitLine(server.stdout, 5000);
        first = Number(firstLine);
        require(Number.isInteger(first), "handoff timeout");
        server.kill("SIGKILL");
      } finally {
        await waitExit(server);
        closeSync(sentinel);
      }
      const peer = await connectionPromise;
      const handshake = await new Promise<Buffer>((resolvePromise, reject) => {
        const timer = setTimeout(
          () => reject(new Error("SDK handshake timeout")),
          5000,
        );
        peer.once("data", (chunk) => {
          clearTimeout(timer);
          resolvePromise(Buffer.from(chunk));
        });
        peer.once("error", reject);
      });
      peer.destroy();
      require(handshake.equals(Buffer.from("ready")), "SDK handshake");
      require(
        readOnce(output, 5000).equals(Buffer.from("started\n")),
        "lost worker log",
      );
      require(
        Number((await command(work, ["state", basename(task)])).toString()) === first,
        "lost task identity",
      );
      const record = readFileSync(join(task, "init"));
      writeFileSync(join(task, "init"), `${first} 0`);
      await command(work, ["state", basename(task)], { expected: 1 });
      writeFileSync(join(task, "init"), record);
      verify(first, task, join(parent, basename(task)));
      verify(second, other, join(parent, basename(other)));
      require(!existsSync(join(other, "data/marker")), "cross-task write");
      require(readFileSync(join(task, "data/marker"), "utf8") === "worker", "missing data");
      // A fresh process must be able to inspect and enter only the right init.
      await command(work, execCommand(task, second, "health"), { expected: 1 });
      const reply = await command(work, execCommand(task, first, "health"), {
        stdin: Buffer.from("ping"),
      });
      require(reply.equals(Buffer.from("healthy\n")), "exec I/O");
      const helper = spawn(BINARY, execCommand(task, first, "block"), {
        cwd: work,
        env: { ...process.env },
        stdio: ["ignore", "pipe", "inherit"],
      });
      try {
        const line = await waitLine(helper.stdout, 5000);
        require(line === "blocking", "missing exec");
        const members = readFileSync(
          join(parent, basename(task), "cgroup.procs"),
          "utf8",
        )
          .split(/\r?\n/)
          .filter(Boolean)
          .map(Number);
        const child = members.find((member) => member !== first);
        require(child !== undefined, "missing exec child");
        const fd = pidfdOpen(child!);
        try {
          helper.kill("SIGKILL");
          require(pollOne(fd, 5000), "orphaned exec");
          const waited = waitPid(child!, 0);
          require(
            waited !== null && waitStatusToExitcode(waited.status) === -9,
            "cancelled exec was not killed",
          );
        } finally {
          fdClose(fd);
        }
      } finally {
        if (helper.exitCode === null) helper.kill("SIGKILL");
        await waitExit(helper);
      }
      touch(join(task, "data/stop"));
      touch(join(other, "endpoint/release"));
      for (const [pid, expected] of [
        [first, 42],
        [second, 0],
      ] as const) {
        const fd = pidfdOpen(pid);
        try {
          require(pollOne(fd, 5000), "exit timeout");
          const waited = waitPid(pid, 0);
          require(
            waited !== null && waitStatusToExitcode(waited.status) === expected,
            "lost exit",
          );
        } finally {
          fdClose(fd);
        }
      }
      await new Promise<void>((resolvePromise) => listener.close(() => resolvePromise()));
    });
  });
}

async function nonroot(work: string, parent: string): Promise<void> {
  await withGeneration(work, parent, async (task) => {
    chownSync(join(task, "endpoint"), 1000, 1001);
    write_plan(task, {
      args: ["/release-job", "0"],
      uid: 1000,
      gid: 1001,
      umask: 0o077,
    });
    touch(join(task, "endpoint/release"));
    await command(work, ["job", basename(task)]);
    const marker = statSync(join(task, "endpoint/attempts"), { bigint: true });
    require(
      marker.uid === 1000n && marker.gid === 1001n,
      "incorrect mapped identity",
    );
  });
}

async function rejected(work: string, parent: string): Promise<void> {
  for (const change of [
    { args: ["/missing"] },
    { mounts: ["arbitrary"] },
    { hooks: [] },
    { memory: 0 },
    { cwd: "/proc/self/fd/3" },
    { args: ["relative"] },
    { version: 1 },
  ]) {
    await withGeneration(work, parent, async (task) => {
      const plan = { args: ["/release-job", "0"], ...change };
      write_plan(task, plan);
      await command(work, ["run", basename(task)], { expected: 1 });
    });
  }
  await withGeneration(work, parent, async (task) => {
    write_plan(task, { args: ["/release-job", "0"] });
    const mount = join(task, "rootfs/run/bench");
    rmdirSync(mount);
    symlinkSync("/data", mount);
    await command(work, ["run", basename(task)], { expected: 1 });
    require(!existsSync(join(task, "endpoint/attempts")), "symlink accepted");
  });
}

if (import.meta.main) {
  const argv = process.argv.slice(2);
  if (argv.length !== 2) throw new Error("usage: check.ts LAYOUT PROBE");
  const parent = setup();
  await launch.privateWork("tc-", async (work) => {
    const root = join(work, "lower");
    for (const path of ["proc", "dev", "run/bench", "run/tako", "data"]) {
      mkdirSync(join(root, path), { recursive: true });
    }
    touch(join(root, "run/tako-bootstrap.json"));
    chmodSync(root, 0o755);
    launch.prepare(argv[0]!, root, "release-job");
    copyFileSync(argv[1]!, join(root, "probe"));
    chmodSync(join(root, "probe"), statSync(argv[1]!).mode & 0o777);
    for (const test of [
      ["hook", hook],
      ["interrupted_hook", interrupted_hook],
      ["workers", workers],
      ["replicas", replicas],
      ["nonroot", nonroot],
      ["rejected", rejected],
    ] as const) {
      await test[1](work, parent);
      console.log(`${test[0]} passed`);
    }
  });
}
