#!/usr/bin/env bun
/**
 * Exercise the embedded tunnel in a disposable Linux network namespace.
 *
 * Requires root, /dev/net/tun, iproute2 and ping. Pass the Tako binary as argv[2].
 * Do not run against a workstation's network namespace.
 */
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createConnection } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

const TAKO = process.argv[2]!;
const INTERFACE_A = "tako0000000001";
const INTERFACE_B = "tako0000000002";
const NAMESPACE: Record<string, string> = {
  [INTERFACE_A]: "tako-test-a",
  [INTERFACE_B]: "tako-test-b",
};
const PRIVATE_A = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
const PUBLIC_A = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
const PRIVATE_B = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
const PUBLIC_B = "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f";

function fail(message: unknown): never {
  throw new Error(typeof message === "string" ? message : JSON.stringify(message));
}

function key(value: string): string {
  return Buffer.from(value, "hex").toString("base64");
}

function invoke(
  args: string[],
  options: { input?: string; timeout?: number } = {},
): { exitCode: number; stdout: string; stderr: string } {
  const proc = Bun.spawnSync({
    cmd: args,
    env: { ...process.env },
    stdin: options.input !== undefined ? new TextEncoder().encode(options.input) : "ignore",
    stdout: "pipe",
    stderr: "pipe",
    timeout: options.timeout ?? 40_000,
  });
  return {
    exitCode: proc.exitCode ?? -1,
    stdout: proc.stdout.toString(),
    stderr: proc.stderr.toString(),
  };
}

function run(args: string[], options: { input?: string; timeout?: number } = {}): string {
  const result = invoke(args, options);
  if (result.exitCode !== 0) {
    fail(`${args[0]} failed: ${result.stderr}`);
  }
  return result.stdout.trim();
}

function helper(
  operation: string,
  interfaceName: string,
  ok = true,
  kwargs: Record<string, unknown> = {},
): Record<string, any> {
  const payload: Record<string, unknown> = {
    operation,
    interface: interfaceName,
    ...kwargs,
  };
  if (operation === "start" || operation === "sync") {
    payload.network = interfaceName.slice(4) + "0".repeat(22);
    payload.names = [
      {
        name: interfaceName === INTERFACE_A ? "server-b" : "server-a",
        address: interfaceName === INTERFACE_A ? "fd42::2" : "fd42::1",
      },
    ];
  }
  const response = invoke(
    ["ip", "netns", "exec", NAMESPACE[interfaceName]!, TAKO, "__network-tunnel"],
    { input: JSON.stringify(payload), timeout: 35_000 },
  );
  if (response.exitCode !== 0) {
    fail(`network tunnel helper exited ${response.exitCode}`);
  }
  if (response.stderr !== "") fail(response.stderr);
  const reply = JSON.parse(response.stdout);
  if ((reply.error === null) !== ok) fail(reply);
  return reply;
}

function configuration(
  privateKey: string,
  address: string,
  peerKey: string,
  peerAddress: string,
  port: number | string,
): string {
  return (
    `[Interface]\nPrivateKey = ${key(privateKey)}\nAddress = ${address}/128\n` +
    `\n[Peer]\nPublicKey = ${key(peerKey)}\nAllowedIPs = ${peerAddress}/128\n` +
    `Endpoint = ${address === "fd42::1" ? "192.0.2.2" : "192.0.2.1"}:${port}\nPersistentKeepalive = 25\n`
  );
}

function status(interfaceName: string): Promise<Record<string, string>> {
  return new Promise((resolve, reject) => {
    const socket = createConnection(`/var/run/wireguard/${interfaceName}.sock`);
    let data = "";
    let settled = false;
    const finish = (error?: Error) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      if (error) reject(error);
      else {
        const entries: Record<string, string> = {};
        for (const line of data.split(/\r?\n/)) {
          if (!line) continue;
          const at = line.indexOf("=");
          if (at < 0) continue;
          entries[line.slice(0, at)] = line.slice(at + 1);
        }
        resolve(entries);
      }
    };
    socket.setTimeout(5000, () => finish(new Error("status socket timeout")));
    socket.on("connect", () => socket.write("get=1\n\n"));
    socket.on("data", (chunk) => {
      data += chunk.toString();
      if (data.endsWith("\n\n")) finish();
    });
    socket.on("error", (error) => finish(error));
    socket.on("close", () => {
      if (!settled && data.endsWith("\n\n")) finish();
    });
  });
}

function command(...args: string[]): string {
  return run(args);
}

async function waitRemoved(interfaceName: string): Promise<void> {
  const deadline = performance.now() + 10_000;
  while (
    invoke(["ip", "-n", NAMESPACE[interfaceName]!, "link", "show", "dev", interfaceName])
      .exitCode === 0
  ) {
    if (performance.now() >= deadline) fail(`interface leaked: ${interfaceName}`);
    await Bun.sleep(50);
  }
}

if (process.platform !== "linux" || process.geteuid() !== 0 || !existsSync("/.dockerenv")) {
  fail("run as root in a disposable Linux container");
}

// Resolver integration is exercised by private-dns.ts. These independent network
// namespaces use a stub adapter because the host D-Bus cannot see their links.
const adapter = mkdtempSync(join(tmpdir(), "tako-resolver-adapter-"));
const adapterResolvectl = join(adapter, "resolvectl");
writeFileSync(adapterResolvectl, "#!/bin/sh\nexit 0\n");
chmodSync(adapterResolvectl, 0o700);
process.env.PATH = `${adapter}:${process.env.PATH ?? ""}`;
const resolver = readFileSync("/etc/resolv.conf");
const hosts = readFileSync("/etc/hosts");
writeFileSync("/etc/resolv.conf", "nameserver 127.0.0.53\n");
if (!existsSync("/dev/net/tun")) {
  mkdirSync("/dev/net", { recursive: true });
  command("mknod", "/dev/net/tun", "c", "10", "200");
  chmodSync("/dev/net/tun", 0o600);
}
for (const namespace of Object.values(NAMESPACE)) {
  if (command("ip", "netns", "list").includes(namespace)) {
    fail(`namespace already exists: ${namespace}`);
  }
  command("ip", "netns", "add", namespace);
  command("ip", "-n", namespace, "link", "set", "lo", "up");
}
command("ip", "link", "add", "underlay-a", "type", "veth", "peer", "name", "underlay-b");
for (const [suffix, address] of [
  ["a", "192.0.2.1/24"],
  ["b", "192.0.2.2/24"],
] as const) {
  const namespace = `tako-test-${suffix}`;
  const interfaceName = `underlay-${suffix}`;
  command("ip", "link", "set", interfaceName, "netns", namespace);
  command("ip", "-n", namespace, "addr", "add", address, "dev", interfaceName);
  command("ip", "-n", namespace, "link", "set", interfaceName, "up");
}

try {
  // Route conflict must fail startup and remove the partially configured tunnel.
  command("ip", "-n", NAMESPACE[INTERFACE_A]!, "-6", "route", "add", "fd42::2/128", "dev", "lo");
  let configA = configuration(PRIVATE_A, "fd42::1", PUBLIC_B, "fd42::2", 9);
  let configB = configuration(PRIVATE_B, "fd42::2", PUBLIC_A, "fd42::1", 9);
  helper("start", INTERFACE_A, false, { configuration: configA });
  await waitRemoved(INTERFACE_A);
  if (helper("inspect", INTERFACE_A).public_key !== null) fail("failed start left public key");
  command("ip", "-n", NAMESPACE[INTERFACE_A]!, "-6", "route", "del", "fd42::2/128", "dev", "lo");

  try {
    helper("start", INTERFACE_A, true, { configuration: configA });
    helper("start", INTERFACE_B, true, { configuration: configB });
    if (helper("inspect", INTERFACE_A).public_key !== key(PUBLIC_A)) fail("A public key mismatch");
    if (helper("inspect", INTERFACE_B).public_key !== key(PUBLIC_B)) fail("B public key mismatch");
    configA = configuration(
      PRIVATE_A,
      "fd42::1",
      PUBLIC_B,
      "fd42::2",
      (await status(INTERFACE_B)).listen_port!,
    );
    configB = configuration(
      PRIVATE_B,
      "fd42::2",
      PUBLIC_A,
      "fd42::1",
      (await status(INTERFACE_A)).listen_port!,
    );
    helper("sync", INTERFACE_A, true, { configuration: configA });
    helper("sync", INTERFACE_B, true, { configuration: configB });

    // Reject a mismatched identity without disturbing the working tunnel.
    helper("stop", INTERFACE_A, false, { public_key: key(PUBLIC_B) });
    helper("sync", INTERFACE_A, false, { configuration: configB });
    if (helper("inspect", INTERFACE_A).public_key !== key(PUBLIC_A)) {
      fail("mismatched identity disturbed tunnel");
    }

    // These endpoints are separate hosts: successful pings must cross the encrypted tunnel.
    for (const [interfaceName, address] of [
      [INTERFACE_A, "fd42::2"],
      [INTERFACE_B, "fd42::1"],
    ] as const) {
      command(
        "ip",
        "netns",
        "exec",
        NAMESPACE[interfaceName]!,
        "ping",
        "-6",
        "-c",
        "2",
        "-w",
        "10",
        address,
      );
    }
    const a = await status(INTERFACE_A);
    const b = await status(INTERFACE_B);
    if (!(Number(a.tx_bytes) > 0 && Number(b.rx_bytes) > 0)) fail("no encrypted traffic counters");
    for (const [interfaceName, peer] of [
      [INTERFACE_A, "fd42::2"],
      [INTERFACE_B, "fd42::1"],
    ] as const) {
      const routes = command("ip", "-n", NAMESPACE[interfaceName]!, "-6", "route", "show");
      if (!routes.includes(`${peer} dev ${interfaceName}`)) fail(routes);
      if (routes.includes("default")) fail("default route leaked");
    }
    // A second sync preserves the same device and listening port.
    const index = JSON.parse(
      command("ip", "-n", NAMESPACE[INTERFACE_A]!, "-j", "link", "show", "dev", INTERFACE_A),
    )[0].ifindex;
    const port = (await status(INTERFACE_A)).listen_port!;
    helper("sync", INTERFACE_A, true, { configuration: configA });
    const indexAfter = JSON.parse(
      command("ip", "-n", NAMESPACE[INTERFACE_A]!, "-j", "link", "show", "dev", INTERFACE_A),
    )[0].ifindex;
    if (indexAfter !== index) fail("sync replaced device");
    if ((await status(INTERFACE_A)).listen_port !== port) fail("sync changed port");
    if (!(Number((await status(INTERFACE_A)).tx_bytes) >= Number(a.tx_bytes))) {
      fail("traffic counters decreased");
    }
  } finally {
    for (const [interfaceName, publicKey] of [
      [INTERFACE_A, PUBLIC_A],
      [INTERFACE_B, PUBLIC_B],
    ] as const) {
      helper("stop", interfaceName, true, { public_key: key(publicKey) });
      await waitRemoved(interfaceName);
      if (helper("inspect", interfaceName).public_key !== null) {
        fail(`${interfaceName} retained public key`);
      }
    }
  }

  for (const interfaceName of [INTERFACE_A, INTERFACE_B]) {
    if (command("ip", "-n", NAMESPACE[interfaceName]!, "-6", "route", "show").includes("default")) {
      fail("route leaked after stop");
    }
  }
  for (const interfaceName of [INTERFACE_A, INTERFACE_B]) {
    command("ip", "netns", "delete", NAMESPACE[interfaceName]!);
  }
  if (!readFileSync("/etc/hosts").equals(hosts)) fail("/etc/hosts changed");
  writeFileSync("/etc/resolv.conf", resolver);
  console.log("Embedded tunnel lifecycle, encrypted traffic, ownership, and rollback passed");
} finally {
  writeFileSync("/etc/resolv.conf", resolver);
  rmSync(adapter, { recursive: true, force: true });
}
