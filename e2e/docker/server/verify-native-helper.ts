#!/usr/bin/env bun
/// Exercise the installed root helper and host WireGuard policy in a disposable container.
import { createSocket } from "node:dgram";
import {
  accessSync,
  constants,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  rmdirSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";

function fail(message: unknown): never {
  throw new Error(typeof message === "string" ? message : JSON.stringify(message));
}

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) fail(message);
}

async function run(
  args: string[],
  options: { input?: string | Uint8Array; timeout?: number } = {},
): Promise<string> {
  const proc = Bun.spawn(args, {
    stdin:
      options.input !== undefined
        ? typeof options.input === "string"
          ? new TextEncoder().encode(options.input)
          : options.input
        : "ignore",
    stdout: "pipe",
    stderr: "pipe",
    timeout: options.timeout ?? 40_000,
    killSignal: "SIGKILL",
  });
  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout as ReadableStream).text(),
    new Response(proc.stderr as ReadableStream).text(),
    proc.exited,
  ]);
  // Captured output can contain generated keys; never include it in an assertion.
  if (code !== 0) fail(`${args[0]} failed`);
  return stdout.trim();
}

function which(name: string): string | null {
  for (const dir of (process.env.PATH ?? "").split(":")) {
    if (!dir) continue;
    const path = join(dir, name);
    try {
      accessSync(path, constants.X_OK);
      return path;
    } catch {
      // Continue searching PATH.
    }
  }
  return null;
}

if (process.geteuid() !== 0 || !existsSync("/.dockerenv")) {
  fail("disposable root container required");
}
process.umask(0o077);

// The root helper must not need a privileged engine or engine socket.
assert(!which("docker") && !existsSync("/var/run/docker.sock"), "unexpected docker");
assert(!which("podman"), "unexpected podman");
await run(["env", "-i", "PATH=/usr/sbin:/usr/bin:/sbin:/bin", "crun", "--version"]);

const ident = "ab".repeat(16);
const dev = "tako" + ident.slice(0, 10);
const helper = "/usr/local/libexec/tako/tako-network-helper";
const configDir = "/etc/wireguard/tako";
const configStat = statSync(configDir);
assert(
  configStat.uid === 0 && (configStat.mode & 0o777) === 0o700,
  "unexpected helper config directory ownership",
);
const network = join("/opt/tako/networks", ident);
mkdirSync(network, { mode: 0o700 });
const privateKey = await run(["wg", "genkey"]);
const publicKey = await run(["wg", "pubkey"], { input: `${privateKey}\n` });
writeFileSync(
  join(network, "desired.json"),
  JSON.stringify({
    network_id: ident,
    device_id: "12".repeat(32),
    address: "fd12:7461:6b6f::1/128",
    private_key: privateKey,
    peers: [],
  }),
);
const deadline = performance.now() + 30_000;
while (!(existsSync("/run/systemd/private") && statSync("/run/systemd/private").isSocket())) {
  assert(performance.now() < deadline, "systemd did not become ready");
  await Bun.sleep(100);
}
await run(["systemctl", "start", "tako-network-helper.socket"]);

try {
  for (const action of ["apply", "apply", "isolate"]) {
    const payload =
      action === "apply"
        ? readFileSync(join(network, "desired.json"), "utf8")
        : undefined;
    const reply = JSON.parse(await run([helper, ident, action], { input: payload }));
    assert(reply.ok, "native helper rejected operation");
    assert(
      (await run(["wg", "show", dev, "public-key"])) === publicKey,
      "WireGuard key was not applied",
    );
    assert(
      (await run(["wg", "show", dev, "listen-port"])) === "51820",
      "WireGuard port was not applied",
    );
    const interfaces = JSON.parse(
      await run(["ip", "-j", "-6", "address", "show", "dev", dev]),
    );
    assert(
      interfaces.some((iface: any) =>
        (iface.addr_info ?? []).some(
          (addr: any) =>
            addr.local === "fd12:7461:6b6f::1" && addr.prefixlen === 128,
        ),
      ),
      "IPv6 address missing",
    );
    assert(readdirSync(configDir).length === 0, "temporary WireGuard configuration was not removed");
  }

  // A real peer in a separate namespace, with its UDP socket born in this
  // namespace. Exercise the installed helper and kernel, not a policy model.
  const peerPrivate = await run(["wg", "genkey"]);
  const peerPublic = await run(["wg", "pubkey"], { input: `${peerPrivate}\n` });
  await run(["ip", "netns", "add", "pq-peer"]);
  await run(["ip", "link", "add", "pq-peer", "type", "wireguard"]);
  await run(["wg", "setconf", "pq-peer", "/dev/stdin"], {
    input: `[Interface]\nPrivateKey = ${peerPrivate}\nListenPort = 51821\n`,
  });
  await run(["ip", "link", "set", "pq-peer", "netns", "pq-peer"]);
  await run(["ip", "-n", "pq-peer", "link", "set", "lo", "up"]);
  await run(["ip", "-n", "pq-peer", "-6", "addr", "add", "fd12:7461:6b6f::2/128", "dev", "pq-peer"]);
  await run(["ip", "-n", "pq-peer", "link", "set", "pq-peer", "up"]);
  await run(["ip", "-n", "pq-peer", "-6", "route", "add", "fd12:7461:6b6f::1/128", "dev", "pq-peer"]);
  const config = JSON.parse(readFileSync(join(network, "desired.json"), "utf8"));
  const psk = Buffer.alloc(32, 91).toString("base64");
  const peer = {
    device_id: "34".repeat(32),
    name: "peer",
    public_key: peerPublic,
    address: "fd12:7461:6b6f::2/128",
    kind: "laptop",
    preshared_key: psk,
    key_generation: "56".repeat(16),
    key_expires_at: Math.floor(Date.now() / 1000) + 60,
  };
  config.peers = [peer];
  assert(
    JSON.parse(await run([helper, ident, "apply"], { input: JSON.stringify(config) })).ok,
    "native helper rejected peer",
  );

  const echo = createSocket("udp6");
  echo.on("message", (data, sender) => {
    echo.send(data, sender.port, sender.address);
  });
  await new Promise<void>((resolve, reject) => {
    echo.once("error", reject);
    echo.bind({ address: "fd12:7461:6b6f::1", port: 53 }, () => resolve());
  });

  const setPeer = async (key: string | null) => {
    await run([
      "ip",
      "netns",
      "exec",
      "pq-peer",
      "wg",
      "set",
      "pq-peer",
      "peer",
      publicKey,
      "remove",
    ]);
    const keyed = key ? `PresharedKey = ${key}\n` : "";
    await run([
      "ip",
      "netns",
      "exec",
      "pq-peer",
      "wg",
      "setconf",
      "pq-peer",
      "/dev/stdin",
    ], {
      input:
        `[Interface]\nPrivateKey = ${peerPrivate}\n[Peer]\nPublicKey = ${publicKey}\n` +
        `${keyed}AllowedIPs = fd12:7461:6b6f::1/128\nEndpoint = 127.0.0.1:51820\n`,
    });
  };

  const reaches = async (): Promise<boolean> => {
    const code = `
import { createSocket } from "node:dgram";
const socket = createSocket("udp6");
const payload = Buffer.from(crypto.getRandomValues(new Uint8Array(32)));
let done = false;
const finish = (ok) => {
  if (done) return;
  done = true;
  try { socket.close(); } catch {}
  process.exit(ok ? 0 : 1);
};
socket.on("message", (data) => finish(Buffer.compare(Buffer.from(data), payload) === 0));
socket.send(payload, 53, "fd12:7461:6b6f::1", (error) => { if (error) finish(false); });
setTimeout(() => finish(false), 1000);
`;
    const proc = Bun.spawn(
      ["ip", "netns", "exec", "pq-peer", process.execPath, "-e", code],
      {
        stdin: "ignore",
        stdout: "ignore",
        stderr: "ignore",
        timeout: 3000,
        killSignal: "SIGKILL",
      },
    );
    return (await proc.exited) === 0;
  };

  try {
    await setPeer(null);
    assert(!(await reaches()), "classical-only peer passed the keyed transport");
    await setPeer(psk);
    assert(await reaches(), "keyed peer could not exchange encrypted data");
    // A restarted responder can recover a new key for the same request
    // generation, even when its wall-clock expiry happens to be unchanged.
    peer.preshared_key = Buffer.alloc(32, 92).toString("base64");
    assert(
      JSON.parse(
        await run([helper, ident, "apply"], { input: JSON.stringify(config) }),
      ).ok,
      "native helper rejected recovered key",
    );
    assert(!(await reaches()), "recovered key preserved the old WireGuard session");
    await setPeer(peer.preshared_key);
    assert(await reaches(), "recovered peer could not exchange encrypted data");
    peer.preshared_key = Buffer.alloc(32, 93).toString("base64");
    peer.key_generation = "78".repeat(16);
    peer.key_expires_at = Math.floor(Date.now() / 1000) + 8;
    assert(
      JSON.parse(
        await run([helper, ident, "apply"], { input: JSON.stringify(config) }),
      ).ok,
      "native helper rejected rotated key",
    );
    assert(!(await reaches()), "rotation preserved the old WireGuard session");
    await setPeer(peer.preshared_key);
    assert(await reaches(), "rotated peer could not exchange encrypted data");
    await run([
      "systemctl",
      "stop",
      "tako-network-helper.socket",
      "tako-network-helper.service",
    ]);
    while (Date.now() / 1000 <= peer.key_expires_at + 0.2) {
      await Bun.sleep(100);
    }
    assert(
      (await run(["wg", "show", dev, "peers"])).includes(peerPublic),
      "fixture lost its peer unexpectedly",
    );
    assert(!(await reaches()), "expired lease still passed data after the helper stopped");
  } finally {
    echo.close();
    await run(["ip", "netns", "delete", "pq-peer"]);
    await run(["systemctl", "start", "tako-network-helper.socket"]);
  }
  assert(
    JSON.parse(await run([helper, ident, "remove"])).ok,
    "native helper removal failed",
  );
  assert(
    !(await run(["wg", "show", "interfaces"])).split(/\s+/).includes(dev),
    "WireGuard interface was not removed",
  );
} finally {
  unlinkSync(join(network, "desired.json"));
  rmdirSync(network);
}

console.log(
  "PASS: installed helper exchanges keyed data, rejects classical peers, rotates sessions and enforces expiry after stopping",
);
