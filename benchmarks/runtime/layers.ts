#!/usr/bin/env bun
/// Rootless two-layer preparation and writable replica isolation smoke test.
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { homedir, machine } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";
import { archive, digest } from "./archive.ts";
import * as launch from "./launch.ts";
import {
  fdClose,
  monotonicNs,
  pidfdOpen,
  pidfdSendSignal,
  pollOne,
  SystemError,
  withTimeout,
} from "./linux.ts";

const SELF = fileURLToPath(import.meta.url);

function layout(image: string, app: string | null): string {
  const objects = join(image, "blobs", "sha256");
  mkdirSync(objects, { recursive: true });
  const store = (kind: string, input: Buffer | object): any => {
    const data = Buffer.isBuffer(input)
      ? input
      : Buffer.from(JSON.stringify(input));
    const pin = digest(data);
    writeFileSync(join(objects, pin.slice(7)), data);
    return {
      size: data.length,
      digest: pin,
      mediaType: `application/vnd.oci.image.${kind}`,
    };
  };
  const base: Array<{ name: string; content: Buffer }> = [
    { name: "keep", content: Buffer.from("base") },
    { name: "deleted", content: Buffer.from("gone") },
    { name: "replace", content: Buffer.from("old") },
    { name: "d/old", content: Buffer.from("gone") },
    { name: "d/sub/old", content: Buffer.from("gone") },
  ];
  if (app) {
    base.push(
      { name: "go-http", content: readFileSync(app) },
      { name: "dev/", content: Buffer.alloc(0) },
      { name: "proc/", content: Buffer.alloc(0) },
      { name: "run/", content: Buffer.alloc(0) },
      { name: "run/bench/", content: Buffer.alloc(0) },
    );
  }
  const first = archive(
    base.map((member) => ({
      name: member.name,
      content: member.content,
      mode: member.name === "go-http" ? 0o755 : 0o644,
      type: member.name.endsWith("/") ? ("directory" as const) : ("file" as const),
    })),
  );
  // Whiteouts after new members must not remove this layer's own data.
  const second = archive([
    { name: "replace", content: Buffer.from("new"), mode: 0o644 },
    { name: "d/new", content: Buffer.from("new"), mode: 0o644 },
    { name: ".wh.deleted", content: Buffer.alloc(0), mode: 0o644 },
    { name: ".wh.replace", content: Buffer.alloc(0), mode: 0o644 },
    { name: "d/.wh..wh..opq", content: Buffer.alloc(0), mode: 0o644 },
  ]);
  const architecture =
    machine() === "x86_64"
      ? "amd64"
      : machine() === "aarch64" || machine() === "arm64"
        ? "arm64"
        : (() => {
            throw new Error("unsupported architecture");
          })();
  const config = store("config.v1+json", {
    architecture,
    config: app ? { Entrypoint: ["/go-http"] } : {},
    os: "linux",
    rootfs: { type: "layers", diff_ids: [digest(first), digest(second)] },
  });
  const manifest = store("manifest.v1+json", {
    schemaVersion: 2,
    mediaType: "application/vnd.oci.image.manifest.v1+json",
    config,
    layers: [
      store("layer.v1.tar", first),
      store("layer.v1.tar+gzip", gzipSync(second)),
    ],
  });
  writeFileSync(
    join(image, "index.json"),
    JSON.stringify({ schemaVersion: 2, manifests: [manifest] }),
  );
  writeFileSync(join(image, "oci-layout"), '{"imageLayoutVersion":"1.0.0"}');
  return manifest.digest;
}

function verify(root: string): void {
  const expected = new Set(["keep", "replace", "d"]);
  if (existsSync(join(root, "go-http"))) {
    for (const name of ["go-http", "dev", "proc", "run"]) expected.add(name);
  }
  const names = new Set(readdirSync(root));
  if (
    names.size !== expected.size ||
    [...names].some((name) => !expected.has(name))
  ) {
    throw new Error(`unexpected root entries: ${[...names].join(", ")}`);
  }
  if (readFileSync(join(root, "keep"), "utf8") !== "base") {
    throw new Error("keep content mismatch");
  }
  if (readFileSync(join(root, "replace"), "utf8") !== "new") {
    throw new Error("replace content mismatch");
  }
  const dNames = readdirSync(join(root, "d"));
  if (dNames.length !== 1 || dNames[0] !== "new") {
    throw new Error(`unexpected d entries: ${dNames.join(", ")}`);
  }
  if (readFileSync(join(root, "d/new"), "utf8") !== "new") {
    throw new Error("d/new content mismatch");
  }
}

async function replica(name: string): Promise<void> {
  const root = process.env.TAKO_BENCH_ROOTFS!;
  verify(root);
  writeFileSync(join(root, "keep"), name);
  unlinkSync(join(root, "replace"));
  writeFileSync(name, "");
  const other = name === "b" ? "a" : "b";
  const deadline = performance.now() + 10_000;
  while (!existsSync(other)) {
    if (performance.now() >= deadline) {
      throw new Error("Timeout peer overlay did not mount");
    }
    await Bun.sleep(10);
  }
  if (
    readFileSync(join(root, "keep"), "utf8") !== name ||
    existsSync(join(root, "replace"))
  ) {
    throw new Error("replica view mismatch");
  }
  verify(join(process.cwd(), "prepared/rootfs"));
}

async function serve(work: string, bun: boolean): Promise<void> {
  const root = process.env.TAKO_BENCH_ROOTFS!;
  if (!bun) verify(root);
  const endpoint = join(work, "endpoint");
  mkdirSync(endpoint);
  mkdirSync(join(work, "states"));
  const name = "layer-fixture";
  const spec = launch.bundle(
    root,
    endpoint,
    bun ? "bun-http" : "go-http",
    name,
  );
  if (bun) {
    // The compiled fixture uses newer epoll, thread and file operations.
    const policy = spec.linux.seccomp.syscalls[0].names as string[];
    policy.push("epoll_pwait2", "close_range", "open", "sysinfo", "getrusage");
  }
  // unshare already supplied a private, mapped user namespace, and the
  // enclosing user scope enforces the budget across crun and the app.
  const policy = spec.linux;
  for (const key of ["uidMappings", "gidMappings", "resources", "cgroupsPath"]) {
    delete policy[key];
  }
  policy.namespaces = policy.namespaces.filter(
    (namespace: { type: string }) => namespace.type !== "user",
  );
  writeFileSync(join(work, "config.json"), JSON.stringify(spec));
  const runtime = [
    launch.crunOverride() || "crun",
    "--root",
    join(work, "states"),
    "--cgroup-manager=disabled",
  ];
  const pidfile = join(work, "pid");
  try {
    const start = monotonicNs();
    const child = Bun.spawn(
      [...runtime, "run", "-d", "--pid-file", pidfile, "-b", work, name],
      { stdin: "ignore", stdout: "inherit", stderr: "inherit" },
    );
    const childPidfd = pidfdOpen(child.pid);
    try {
      if (!pollOne(childPidfd, 30_000)) {
        child.kill("SIGKILL");
        throw new Error("Timeout crun launch");
      }
      if ((await child.exited) !== 0) throw new Error("crun run failed");
    } finally {
      fdClose(childPidfd);
    }
    const launched = monotonicNs();
    const pid = Number(readFileSync(pidfile, "utf8").trim());
    const pidfd = pidfdOpen(pid);
    try {
      const deadline = performance.now() + 15_000;
      while (true) {
        try {
          launch.request(join(endpoint, "http.sock"), pid);
          break;
        } catch (error) {
          if (
            error instanceof SystemError &&
            (error.errno === 2 || error.errno === 111)
          ) {
            if (performance.now() >= deadline || pollOne(pidfd, 10)) {
              throw error;
            }
            continue;
          }
          throw error;
        }
      }
      const first = monotonicNs();
      launch.request(join(endpoint, "http.sock"), pid);
      const warm = monotonicNs();
      const actual = launch.memory(pid);
      if (
        actual.memory_limit !== String(launch.LIMIT) ||
        actual.pids_limit !== "64" ||
        actual.cpu_limit !== "100000 100000"
      ) {
        throw new Error(`missing scope limits: ${JSON.stringify(actual)}`);
      }
      console.log(
        JSON.stringify({
          run_ms: Number(launched - start) / 1e6,
          first_http_ms: Number(first - start) / 1e6,
          warm_http_ms: Number(warm - first) / 1e6,
          ...actual,
        }),
      );
      pidfdSendSignal(pidfd, 15);
      if (!pollOne(pidfd, 10_000)) {
        throw new Error("fixture failed to stop");
      }
    } finally {
      fdClose(pidfd);
    }
  } finally {
    if (existsSync(join(work, "states", name))) {
      await launch.run([...runtime, "delete", "--force", name]);
    }
  }
  console.log(
    "Verified HTTP through crun on the prepared overlay with enforced cgroup limits",
  );
}

async function exercise(binary: string, app?: string): Promise<void> {
  if (process.geteuid() === 0) {
    throw new Error("run as a non-root user with assertions enabled");
  }
  const work = mkdtempSync(join(homedir(), "tako-layers-"));
  try {
    const pin = layout(join(work, "image"), app ? resolve(app) : null);
    const cmd = [
      "unshare",
      "--user",
      "--map-root-user",
      "--mount",
      "--net",
      "--pid",
      "--fork",
      "--kill-child",
      "--mount-proc",
      "--",
      resolve(binary),
      "layers",
    ];
    await launch.run([...cmd, "prepare", "image", pin], {
      cwd: work,
      timeout: 160_000,
    });
    verify(join(work, "prepared/rootfs"));
    const processes: Bun.Subprocess[] = [];
    let statuses: number[];
    try {
      for (const name of ["a", "b"]) {
        processes.push(
          Bun.spawn(
            [
              ...cmd,
              "overlay",
              pin,
              "--",
              process.execPath,
              SELF,
              "--replica",
              name,
            ],
            {
              cwd: work,
              stdin: "ignore",
              stdout: "inherit",
              stderr: "inherit",
            },
          ),
        );
      }
      statuses = await Promise.all(
        processes.map(async (proc) => {
          const code = await withTimeout(proc.exited, 30_000, () => {
            proc.kill("SIGKILL");
            throw new Error("replica wait timeout");
          });
          return code;
        }),
      );
    } finally {
      for (const proc of processes) {
        if (proc.exitCode === null) proc.kill("SIGKILL");
      }
      await Promise.all(processes.map((proc) => proc.exited.catch(() => 0)));
    }
    if (statuses!.length !== 2 || statuses![0] !== 0 || statuses![1] !== 0) {
      throw new Error(`replica statuses: ${JSON.stringify(statuses)}`);
    }
    if (app) {
      const proc = Bun.spawn(
        [
          "systemd-run",
          "--user",
          "--scope",
          "--collect",
          "--quiet",
          "-p",
          "CPUQuota=100%",
          "-p",
          "TasksMax=64",
          "-p",
          "MemoryMax=128M",
          "--",
          ...cmd,
          "overlay",
          pin,
          "--",
          process.execPath,
          SELF,
          "--serve",
        ],
        {
          cwd: work,
          stdin: "ignore",
          stdout: "inherit",
          stderr: "inherit",
        },
      );
      const code = await withTimeout(proc.exited, 60_000, () => {
        proc.kill("SIGKILL");
        throw new Error("serve timeout");
      });
      if (code !== 0) throw new Error(`serve failed with ${code}`);
    }
    verify(join(work, "prepared/rootfs"));
    if (readdirSync(work).some((name) => name.startsWith("instance-"))) {
      throw new Error("instance directories remained");
    }
    console.log(
      "Verified plain and gzip layers, late whiteouts, two isolated overlays and cleanup",
    );
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

if (import.meta.main) {
  const argv = process.argv.slice(2);
  if (argv[0] === "--replica") {
    await replica(argv[1]!);
  } else if (argv[0] === "--serve" || argv[0] === "--serve-bun") {
    const trial = mkdtempSync(join(process.cwd(), "trial-"));
    try {
      await serve(trial, argv[0] === "--serve-bun");
    } finally {
      rmSync(trial, { recursive: true, force: true });
    }
  } else {
    await exercise(argv[0]!, argv[1]);
  }
}
