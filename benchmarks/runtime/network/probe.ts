#!/usr/bin/env bun
/// Run as an ordinary user with Bun. No Podman or internet required.
import { createSocket } from "node:dgram";
import {
  accessSync,
  closeSync,
  constants,
  existsSync,
  mkdtempSync,
  openSync,
  readFileSync,
  rmSync,
} from "node:fs";
import { networkInterfaces, tmpdir } from "node:os";
import { createConnection, createServer, type Server } from "node:net";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { sha256Hex } from "../archive.ts";
import {
  CLONE_NEWNET,
  monotonicNs,
  setns,
  unshare,
} from "../linux.ts";

const SELF = fileURLToPath(import.meta.url);

function helperPath(name: string): string {
  for (const directory of ["/usr/lib/podman", "/usr/libexec/podman", "/usr/bin"]) {
    const path = join(directory, name);
    if (!existsSync(path)) continue;
    try {
      accessSync(path, constants.X_OK);
      return path;
    } catch {
      // Try the next search directory.
    }
  }
  throw new Error(`Missing ${name}`);
}

async function configure(
  operation: string,
  ns: number,
  data: Buffer,
  config: string,
): Promise<void> {
  const start = monotonicNs();
  const proc = Bun.spawn(
    [
      helperPath("netavark"),
      "--rootless=true",
      "--firewall-driver=nftables",
      "--config",
      config,
      "--aardvark-binary",
      helperPath("aardvark-dns"),
      operation,
      `/proc/${process.pid}/fd/${ns}`,
    ],
    {
      stdin: data,
      stdout: "pipe",
      stderr: "inherit",
      timeout: 30_000,
      killSignal: "SIGKILL",
    },
  );
  const stdout = await new Response(proc.stdout as ReadableStream).text();
  const code = await proc.exited;
  const elapsedUs = Math.floor(Number(monotonicNs() - start) / 1000);
  console.log(operation, JSON.parse(data.toString()).container_name, elapsedUs, "us");
  if (code !== 0) {
    throw new Error(stdout || `netavark exited ${code}`);
  }
}

function openNamespace(): number {
  return openSync("/proc/self/ns/net", constants.O_RDONLY);
}

async function withEndpoint<T>(
  network: number,
  host: number,
  alias: string,
  owner: number,
  config: string,
  body: (ns: number) => Promise<T>,
): Promise<T> {
  const name = `bench${network}`;
  const base = `10.120.${network}.`;
  const data = Buffer.from(
    JSON.stringify({
      container_id: (network * 256 + host).toString(16).padStart(64, "0"),
      container_name: `${name}-${host}`,
      networks: {
        [name]: {
          interface_name: "eth0",
          static_ips: [`${base}${host}`],
          aliases: [alias],
        },
      },
      network_info: {
        [name]: {
          id: sha256Hex(Buffer.from(name)),
          name,
          network_interface: `tkb${network}`,
          driver: "bridge",
          internal: false,
          dns_enabled: true,
          ipv6_enabled: false,
          options: { isolate: "true" },
          subnets: [
            {
              subnet: `${base}0/24`,
              gateway: `${base}1`,
            },
          ],
        },
      },
    }),
  );
  unshare(CLONE_NEWNET);
  try {
    const namespace = openNamespace();
    try {
      setns(owner, 0);
      try {
        await configure("setup", namespace, data, config);
        try {
          return await body(namespace);
        } finally {
          // A failed setup may already have attached the veth.
          await configure("teardown", namespace, data, config);
        }
      } finally {
        // Restore the owner before the endpoint namespace handle closes.
        setns(owner, 0);
      }
    } finally {
      closeSync(namespace);
    }
  } finally {
    setns(owner, 0);
  }
}

async function resolveAlias(
  ns: number,
  network: number,
  owner: number,
): Promise<void> {
  setns(ns, 0);
  try {
    const dns = createSocket("udp4");
    try {
      await new Promise<void>((resolvePromise, reject) => {
        dns.once("error", reject);
        dns.connect(53, `10.120.${network}.1`, () => resolvePromise());
      });
      dns.on("error", () => {});
      const query = Buffer.from(
        "123401000001000000000000037765620000010001",
        "hex",
      ); // web A
      const deadline = performance.now() + 5000;
      const wanted = Buffer.from([10, 120, network, 2]);
      while (performance.now() < deadline) {
        dns.send(query);
        const reply = await new Promise<Buffer | null>((resolvePromise) => {
          const timer = setTimeout(() => {
            dns.removeListener("message", onMessage);
            resolvePromise(null);
          }, 300);
          const onMessage = (message: Buffer) => {
            clearTimeout(timer);
            dns.removeListener("message", onMessage);
            resolvePromise(Buffer.from(message));
          };
          dns.once("message", onMessage);
        });
        if (
          reply &&
          reply[0] === 0x12 &&
          reply[1] === 0x34 &&
          (reply[3]! & 15) === 0 &&
          reply[6] === 0 &&
          reply[7] === 1 &&
          reply.subarray(12).includes(wanted)
        ) {
          return;
        }
        await Bun.sleep(10);
      }
      throw new Error(`Incorrect or missing web alias on network ${network}`);
    } finally {
      dns.close();
    }
  } finally {
    setns(owner, 0);
  }
}

function tcpConnect(host: string, port: number, timeoutMs: number): Promise<boolean> {
  return new Promise((resolvePromise) => {
    const socket = createConnection({ host, port });
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      resolvePromise(ok);
    };
    socket.setTimeout(timeoutMs, () => finish(false));
    socket.once("connect", () => finish(true));
    socket.once("error", () => finish(false));
  });
}

async function check(
  web: number,
  peer: number,
  other: number,
  owner: number,
): Promise<void> {
  await resolveAlias(peer, 1, owner);
  await resolveAlias(other, 2, owner);
  let listener: Server | null = null;
  try {
    setns(web, 0);
    listener = createServer();
    await new Promise<void>((resolvePromise, reject) => {
      listener!.once("error", reject);
      listener!.listen({ host: "10.120.1.2", port: 0 }, () => resolvePromise());
    });
    const address = listener.address();
    if (!address || typeof address === "string") {
      throw new Error("listener address unavailable");
    }
    const port = address.port;
    setns(peer, 0);
    if (!(await tcpConnect("10.120.1.2", port, 2000))) {
      throw new Error("same-network connection failed");
    }
    setns(other, 0);
    if (await tcpConnect("10.120.1.2", port, 1000)) {
      throw new Error("Cross-network connection succeeded");
    }
  } finally {
    if (listener) {
      await new Promise<void>((resolvePromise) => listener!.close(() => resolvePromise()));
    }
    setns(owner, 0);
  }
}

export async function withNetworks<T>(
  body: (web: number, peer: number, other: number) => Promise<T>,
): Promise<T> {
  if (
    process.getuid() !== 0 ||
    readFileSync("/proc/self/uid_map", "utf8").trim().split(/\s+/)[1] === "0"
  ) {
    throw new Error("Expected a rootless user namespace");
  }
  unshare(CLONE_NEWNET);
  const ip = Bun.spawnSync(["ip", "link", "set", "lo", "up"]);
  if (ip.exitCode !== 0) throw new Error(ip.stderr.toString());
  const owner = openNamespace();
  const config = mkdtempSync(join(tmpdir(), "tako-probe-"));
  try {
    let result: T;
    await withEndpoint(1, 2, "web", owner, config, async (web) =>
      withEndpoint(1, 3, "client", owner, config, async (peer) =>
        withEndpoint(2, 2, "web", owner, config, async (other) => {
          await check(web, peer, other, owner);
          result = await body(web, peer, other);
        }),
      ),
    );
    const leaked = Object.keys(networkInterfaces()).filter((name) => name !== "lo");
    if (leaked.length > 0) {
      throw new Error("Leaked links in owner namespace");
    }
    return result!;
  } finally {
    closeSync(owner);
    rmSync(config, { recursive: true, force: true });
  }
}

async function main(): Promise<void> {
  if (process.argv.length === 2 && process.getuid() !== 0) {
    const unshareBinary = Bun.which("unshare") ?? "unshare";
    process.execve(unshareBinary, [
      unshareBinary,
      "--user",
      "--map-root-user",
      process.execPath,
      SELF,
      "inner",
    ]);
  }
  if (
    process.argv.slice(2).length !== 1 ||
    process.argv[2] !== "inner"
  ) {
    throw new Error("Run as a non-root user without arguments");
  }
  await withNetworks(async () => {});
  console.log("PASS scoped DNS, peer TCP, cross-network isolation, teardown");
}

if (import.meta.main) {
  await main();
}
