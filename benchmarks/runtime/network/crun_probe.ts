#!/usr/bin/env bun
/// Direct crun networking smoke test for the trusted Go benchmark image.
import { randomBytes } from "node:crypto";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { request as httpRequest } from "node:http";
import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import * as probe from "./probe.ts";
import * as launch from "../launch.ts";
import { fdClose, pidfdOpen, pollOne } from "../linux.ts";

const SELF = fileURLToPath(import.meta.url);

function request(address: string, expected = 200): Promise<Buffer> {
  const deadline = performance.now() + 20_000;
  return (async () => {
    while (true) {
      try {
        const response = await new Promise<{ status: number; body: Buffer }>(
          (resolvePromise, reject) => {
            const req = httpRequest(
              {
                host: address,
                port: 3000,
                path: "/",
                method: "GET",
                timeout: 6000,
              },
              (res) => {
                const chunks: Buffer[] = [];
                res.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
                res.on("end", () =>
                  resolvePromise({
                    status: res.statusCode ?? 0,
                    body: Buffer.concat(chunks).subarray(0, 4096),
                  }),
                );
                res.on("error", reject);
              },
            );
            req.on("timeout", () => req.destroy(new Error("request timeout")));
            req.on("error", (error) => reject(error));
            req.end();
          },
        );
        const body = Buffer.from(response.body.toString().trim());
        if (response.status !== expected || (expected === 200 && body.toString() !== "ok")) {
          throw new Error(
            `${address} returned ${response.status} ${JSON.stringify(body.toString())}`,
          );
        }
        console.log(address, response.status, body.toString());
        return body;
      } catch (error) {
        const code = (error as NodeJS.ErrnoException).code;
        const errno = (error as any).errno;
        if (code === "ECONNREFUSED" || errno === 111) {
          if (performance.now() >= deadline) throw error;
          await Bun.sleep(10);
          continue;
        }
        throw error;
      }
    }
  })();
}

async function withTask<T>(
  work: string,
  ns: number,
  ident: number,
  gateway: string,
  upstream: string | null,
  body: () => Promise<T>,
): Promise<T> {
  const name = "tn" + randomBytes(6).toString("hex");
  const directory = join(work, name);
  const root = join(directory, "rootfs");
  for (const subdir of ["dev", "proc", "etc"]) {
    mkdirSync(join(root, subdir), { recursive: true });
  }
  // The only shared input is the verified binary. No host data or runtime
  // sockets are mounted, and each task runs as a different subordinate UID.
  copyFileSync(join(work, "go-http"), join(root, "go-http"));
  writeFileSync(join(root, "etc/resolv.conf"), `nameserver ${gateway}\n`);
  const spec = launch.bundle(root, directory, "go-http", name);
  spec.mounts = spec.mounts.filter((mount: any) => mount.type !== "bind");
  const processSpec = spec.process;
  processSpec.env = [
    "HOST=0.0.0.0",
    "PORT=3000",
    "GOMAXPROCS=1",
    "GODEBUG=netdns=go",
  ];
  if (upstream) processSpec.env.push(`UPSTREAM_URL=http://${upstream}:3000/`);
  processSpec.user = { uid: 1000, gid: 1000 };
  const linux = spec.linux;
  for (const key of ["uidMappings", "gidMappings"]) {
    linux[key].push({ hostID: ident, containerID: 1000, size: 1 });
  }
  const network = linux.namespaces.find((entry: any) => entry.type === "network");
  network.path = `/proc/${process.pid}/fd/${ns}`;
  writeFileSync(join(directory, "config.json"), JSON.stringify(spec));
  const oci = launch.ociCommand("crun", work);
  const pidfile = join(directory, "pid");
  let handle = -1;
  try {
    const child = Bun.spawn(
      [...oci, "run", "--detach", "--pid-file", pidfile, "-b", directory, name],
      {
        stdin: "ignore",
        stdout: "inherit",
        stderr: "inherit",
        timeout: 60_000,
        killSignal: "SIGKILL",
      },
    );
    if ((await child.exited) !== 0) throw new Error("crun run failed");
    const pid = Number(readFileSync(pidfile, "utf8").trim());
    handle = pidfdOpen(pid);
    try {
      if (statSync(`/proc/${pid}`).uid !== ident) {
        throw new Error(`unexpected uid for ${name}`);
      }
      return await body();
    } finally {
      await launch.run([...oci, "delete", "--force", name]);
      if (!pollOne(handle, 5000)) {
        throw new Error(`${name} remained alive after deletion`);
      }
    }
  } finally {
    if (handle >= 0) fdClose(handle);
    if (existsSync(join(work, "states", name))) {
      await launch.run([...oci, "delete", "--force", name]);
    }
  }
}

async function main(): Promise<void> {
  const argv = process.argv.slice(2);
  let inner = false;
  let layout: string | null = null;
  for (const arg of argv) {
    if (arg === "--inner") inner = true;
    else if (arg.startsWith("-")) throw new Error(`unrecognized arguments: ${arg}`);
    else if (layout === null) layout = arg;
    else throw new Error(`unrecognized arguments: ${arg}`);
  }
  if (layout === null) throw new Error("layout is required");
  if (!inner) {
    if (process.getuid() === 0) throw new Error("Run as a non-root user");
    const unshareBinary = Bun.which("unshare") ?? "unshare";
    process.execve(unshareBinary, [
      unshareBinary,
      "--map-auto",
      "--map-root-user",
      process.execPath,
      SELF,
      "--inner",
      layout,
    ]);
  }
  process.on("SIGTERM", () => process.exit(143));
  process.umask(0o022);
  await probe.withNetworks(async (web, peer, other) => {
    const work = mkdtempSync(join(homedir(), "tako-crun-"));
    try {
      mkdirSync(join(work, "states"));
      const [manifest, imageId] = launch.prepare(layout!, work, "go-http");
      console.log(JSON.stringify({ manifest, image_id: imageId }));
      await withTask(work, web, 1, "10.120.1.1", null, async () => {
        await request("10.120.1.2");
        await withTask(work, peer, 2, "10.120.1.1", "web", async () =>
          withTask(
            work,
            other,
            3,
            "10.120.2.1",
            "10.120.1.2",
            async () => {
              await request("10.120.1.3");
              const denial = await request("10.120.2.2", 502);
              if (
                !denial.toString().includes("10.120.1.2:3000") ||
                !["timeout", "deadline exceeded", "connection refused"].some(
                  (reason) => denial.toString().includes(reason),
                )
              ) {
                throw new Error(
                  `unexpected failure: ${JSON.stringify(denial.toString())}`,
                );
              }
              await request("10.120.1.3");
            },
          ),
        );
      });
      // crun retains these runtime-wide caches across task deletion.
      const leftover = readdirSync(join(work, "states")).filter(
        (name) => !['.cache', '.empty-directory'].includes(name),
      );
      if (leftover.length > 0) {
        throw new Error(`Leaked crun state: ${JSON.stringify(leftover.sort())}`);
      }
    } finally {
      rmSync(work, { recursive: true, force: true });
    }
  });
  console.log("PASS direct crun DNS, HTTP, cross-network denial, teardown");
}

if (import.meta.main) {
  await main();
}
