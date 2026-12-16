#!/usr/bin/env bun
/**
 * Test the embedded system tunnel with real systemd-resolved in a disposable container.
 *
 * Needs root, iproute2, wg, wireguard-go, dbus, systemd-resolved and Bun.
 * Pass the Tako binary as argv[2]. Never run on a workstation: this owns the
 * container's resolver, network namespace, and hosts file for the duration.
 */
import { createSocket } from "node:dgram";
import { lookup } from "node:dns/promises";
import {
  chownSync,
  closeSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const NETWORK = "00000000010000000000000000000000";
const INTERFACE = "tako0000000001";
const PRIVATE_A = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
const PUBLIC_A = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
const PRIVATE_B = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
const PUBLIC_B = "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f";

function fail(message: unknown): never {
  throw new Error(typeof message === "string" ? message : JSON.stringify(message));
}

async function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  onTimeout: () => T | Promise<T>,
): Promise<T> {
  return await new Promise<T>((resolvePromise, reject) => {
    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      Promise.resolve()
        .then(onTimeout)
        .then(resolvePromise, reject);
    }, timeoutMs);
    promise.then(
      (value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolvePromise(value);
      },
      (error) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

function key(value: string): string {
  return Buffer.from(value, "hex").toString("base64");
}

function spawnCapture(
  args: string[],
  options: { input?: string; timeout?: number } = {},
): { exitCode: number; stdout: string; stderr: string } {
  const proc = Bun.spawnSync({
    cmd: args,
    stdin: options.input !== undefined ? new TextEncoder().encode(options.input) : "ignore",
    stdout: "pipe",
    stderr: "pipe",
    timeout: options.timeout ?? 30_000,
  });
  return {
    exitCode: proc.exitCode ?? -1,
    stdout: proc.stdout.toString(),
    stderr: proc.stderr.toString(),
  };
}

function command(...args: string[]): string {
  const result = spawnCapture(args);
  if (result.exitCode !== 0) fail(`${args.join(" ")} failed: ${result.stderr}`);
  return result.stdout;
}

function commandStatus(args: string[]): number {
  return spawnCapture(args).exitCode;
}

function helper(
  operation: string,
  ok = true,
  kwargs: Record<string, unknown> = {},
): Record<string, any> {
  const response = spawnCapture([process.argv[2]!, "__network-tunnel"], {
    input: JSON.stringify({ operation, interface: INTERFACE, ...kwargs }),
    timeout: 35_000,
  });
  if (response.exitCode !== 0) fail(`network tunnel helper exited ${response.exitCode}`);
  if (response.stderr !== "") fail(response.stderr);
  const reply = JSON.parse(response.stdout);
  if ((reply.error === null) !== ok) fail(reply);
  return reply;
}

function pwnam(name: string): { uid: number; gid: number } {
  for (const line of readFileSync("/etc/passwd", "utf8").split("\n")) {
    const fields = line.split(":");
    if (fields[0] === name) {
      return { uid: Number(fields[2]), gid: Number(fields[3]) };
    }
  }
  fail(`unknown user ${name}`);
}

async function stopSubprocess(proc: Bun.Subprocess, timeoutMs = 5000): Promise<void> {
  if (proc.exitCode !== null) return;
  proc.kill();
  await withTimeout(proc.exited, timeoutMs, async () => {
    proc.kill("SIGKILL");
    await proc.exited;
  });
}

async function readFirstLine(
  stream: ReadableStream<Uint8Array>,
): Promise<string> {
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  try {
    while (!buffer.includes("\n")) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
    }
  } finally {
    reader.releaseLock();
  }
  return buffer.split("\n")[0]!.trim();
}

function ipv6LoopbackForQuestion(data: Buffer): Buffer | null {
  let pos = 12;
  while (pos < data.length && data[pos] !== 0) pos += data[pos]! + 1;
  const end = pos + 5;
  const isAaaa = data[pos + 1] === 0 && data[pos + 2] === 28;
  const header = Buffer.alloc(12);
  data.copy(header, 0, 0, 2);
  header.writeUInt16BE(0x8180, 2);
  header.writeUInt16BE(1, 4);
  header.writeUInt16BE(isAaaa ? 1 : 0, 6);
  header.writeUInt16BE(0, 8);
  header.writeUInt16BE(0, 10);
  if (!isAaaa) return Buffer.concat([header, data.subarray(12, end)]);
  const answer = Buffer.alloc(28);
  answer.writeUInt16BE(0xc00c, 0);
  answer.writeUInt16BE(28, 2);
  answer.writeUInt16BE(1, 4);
  answer.writeUInt32BE(0, 6);
  answer.writeUInt16BE(16, 10);
  Buffer.from([0xfd, 0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]).copy(answer, 12);
  return Buffer.concat([header, data.subarray(12, end), answer]);
}

async function dnsServer(): Promise<void> {
  const socket = createSocket("udp6");
  socket.on("message", (data, sender) => {
    const response = ipv6LoopbackForQuestion(data);
    if (response) socket.send(response, sender.port, sender.address);
  });
  await new Promise<void>((resolve, reject) => {
    socket.once("error", reject);
    socket.bind({ address: "fd42::1", port: 53 }, () => resolve());
  });
  console.log("ready");
}

async function main(): Promise<void> {
  if (process.geteuid() !== 0 || !existsSync("/.dockerenv")) {
    fail("run as root in a disposable container");
  }
  if (!existsSync("/dev/net/tun")) {
    mkdirSync("/dev/net", { recursive: true });
    command("mknod", "/dev/net/tun", "c", "10", "200");
    command("chmod", "600", "/dev/net/tun");
  }
  const hosts = readFileSync("/etc/hosts");
  const resolverConfig = readFileSync("/etc/resolv.conf");
  mkdirSync("/run/dbus", { recursive: true });
  command("dbus-daemon", "--system", "--fork");
  const resolvedUser = pwnam("systemd-resolve");
  mkdirSync("/run/systemd/resolve", { recursive: true });
  chownSync("/run/systemd/resolve", resolvedUser.uid, resolvedUser.gid);
  const logDir = mkdtempSync(join(tmpdir(), "tako-resolved-log-"));
  const logPath = join(logDir, "resolved.log");
  const logFd = openSync(logPath, "w+");
  const resolved = Bun.spawn(["/usr/lib/systemd/systemd-resolved"], {
    stdout: "ignore",
    stderr: logFd,
  });
  try {
    const deadline = performance.now() + 10_000;
    while (commandStatus(["resolvectl", "status"]) !== 0) {
      if (performance.now() >= deadline) {
        fail(readFileSync(logPath, "utf8"));
      }
      await Bun.sleep(100);
    }
    writeFileSync("/etc/resolv.conf", "nameserver 127.0.0.53\n");
    command("ip", "netns", "add", "peer");
    command("ip", "link", "add", "underlay", "type", "veth", "peer", "name", "peer-underlay");
    command("ip", "link", "set", "peer-underlay", "netns", "peer");
    command("ip", "addr", "add", "192.0.2.1/24", "dev", "underlay");
    command("ip", "link", "set", "underlay", "up");
    for (const args of [
      ["addr", "add", "192.0.2.2/24", "dev", "peer-underlay"],
      ["link", "set", "peer-underlay", "up"],
      ["link", "set", "lo", "up"],
    ]) {
      command("ip", "-n", "peer", ...args);
    }
    command("ip", "netns", "exec", "peer", "wireguard-go", "wg-peer");
    const keyDir = mkdtempSync(join(tmpdir(), "tako-wg-key-"));
    try {
      const privatePath = join(keyDir, "private");
      writeFileSync(privatePath, key(PRIVATE_A));
      command(
        "ip",
        "netns",
        "exec",
        "peer",
        "wg",
        "set",
        "wg-peer",
        "private-key",
        privatePath,
        "listen-port",
        "51820",
        "peer",
        key(PUBLIC_B),
        "allowed-ips",
        "fd42::2/128",
      );
    } finally {
      rmSync(keyDir, { recursive: true, force: true });
    }
    command("ip", "-n", "peer", "addr", "add", "fd42::1/128", "dev", "wg-peer");
    command("ip", "-n", "peer", "link", "set", "wg-peer", "up");
    command("ip", "-n", "peer", "-6", "route", "add", "fd42::2/128", "dev", "wg-peer");

    const scriptPath = fileURLToPath(import.meta.url);
    const dns = Bun.spawn(
      [
        "ip",
        "netns",
        "exec",
        "peer",
        process.execPath,
        scriptPath,
        "--dns-server",
      ],
      { stdout: "pipe", stderr: "inherit" },
    );
    try {
      if ((await readFirstLine(dns.stdout)) !== "ready") fail("DNS fixture did not become ready");
      const configuration =
        `[Interface]\nPrivateKey = ${key(PRIVATE_B)}\nAddress = fd42::2/128\n\n` +
        `[Peer]\nPublicKey = ${key(PUBLIC_A)}\nAllowedIPs = fd42::1/128\n` +
        `Endpoint = 192.0.2.2:51820\nPersistentKeepalive = 25\n`;
      const request = {
        network: NETWORK,
        configuration,
        names: [{ name: "foobar", address: "fd42::1" }],
      };
      try {
        // A host-name conflict rolls back DNS and the interface, preserving the file.
        helper("start", false, {
          ...request,
          names: [{ name: "localhost", address: "fd42::1" }],
        });
        if (helper("inspect").public_key !== null) fail("conflicting name left key");
        if (!readFileSync("/etc/hosts").equals(hosts)) fail("conflicting name changed hosts");
        helper("start", true, request);
        if (!command("resolvectl", "dns", INTERFACE).includes("fd42::1")) {
          fail("resolvectl dns missing address");
        }
        if (!command("resolvectl", "domain", INTERFACE).split(/\s+/).includes("~tako")) {
          fail("resolvectl domain missing ~tako");
        }
        if (!command("resolvectl", "default-route", INTERFACE).includes("no")) {
          fail("default route was enabled");
        }
        for (const name of ["foobar", "foobar.tako", "shop.production.tako"]) {
          const address = (await lookup(name, { family: 6 })).address;
          if (address !== "fd42::1") fail(`${name} resolved to ${address}`);
        }
        // Resolving through the tunnel completed a handshake and received traffic.
        const report = String(helper("handshakes").public_key).split(/\s+/);
        if (
          report[0] !== key(PUBLIC_A) ||
          !(Number(report[1]) > 0) ||
          !(Number(report[2]) > 0)
        ) {
          fail(`unexpected handshake report: ${report.join(" ")}`);
        }
        helper("sync", true, request);
        helper("stop", true, { public_key: key(PUBLIC_B) });
        if (!readFileSync("/etc/hosts").equals(hosts)) fail("stop left hosts changes");
        if (command("resolvectl", "dns").includes(INTERFACE)) {
          fail("stop left per-link DNS");
        }

        // A malformed hosts block must not keep the interface up; retain state so
        // cleanup can be retried even after its saved interface name is removed.
        helper("start", true, request);
        const managedHosts = readFileSync("/etc/hosts", "utf8");
        writeFileSync(
          "/etc/hosts",
          managedHosts.replace(
            `# END TAKO NETWORK ${NETWORK}`,
            "# damaged end marker",
          ),
        );
        helper("stop", false, { public_key: key(PUBLIC_B) });
        if (commandStatus(["ip", "link", "show", INTERFACE]) === 0) {
          fail("damaged hosts block left interface up");
        }
        writeFileSync("/etc/hosts", managedHosts);
        if (helper("inspect").public_key !== null) fail("cleanup did not clear key");
        if (!readFileSync("/etc/hosts").equals(hosts)) fail("retry cleanup left hosts");

        // Removing a link clears its per-link DNS settings without needing a live
        // resolver service. Disconnect must still succeed if that service is down.
        helper("start", true, request);
        await stopSubprocess(resolved);
        helper("stop", true, { public_key: key(PUBLIC_B) });
      } finally {
        try {
          helper("stop", true, { public_key: key(PUBLIC_B) });
        } catch {
          // Preserve the original assertion failure while best-effort cleaning up.
        }
        await stopSubprocess(dns);
        writeFileSync("/etc/resolv.conf", resolverConfig);
        if (commandStatus(["ip", "netns", "exec", "peer", "ip", "link", "delete", "wg-peer"]) !== 0) {
          // Peer deletion during teardown is best-effort when setup failed early.
        }
        if (commandStatus(["ip", "netns", "delete", "peer"]) !== 0) {
          // A missing namespace is already torn down.
        }
        if (resolved.exitCode === null) await stopSubprocess(resolved);
      }
      if (!readFileSync("/etc/hosts").equals(hosts)) fail("final hosts mismatch");
      if (helper("inspect").public_key !== null) fail("final tunnel state leaked");
      console.log(
        "Private names, real split DNS, encrypted transport, conflict rollback, and recoverable cleanup passed",
      );
    } finally {
      await stopSubprocess(dns);
      if (resolved.exitCode === null) await stopSubprocess(resolved);
    }
  } finally {
    closeSync(logFd);
    rmSync(logDir, { recursive: true, force: true });
  }
}

if (process.argv[2] === "--dns-server") {
  await dnsServer();
} else {
  await main();
}
