#!/usr/bin/env bun
/**
 * Run the ignored userspace transport test against a reference WireGuard peer.
 *
 * Run only inside a disposable privileged container with iproute2, wireguard-tools,
 * util-linux and Bun (wireguard-go when the kernel lacks WireGuard). argv[2] is the
 * Tako Rust test binary. The server setup needs root; the actual TCP client runs as
 * an unprivileged user, without a TUN device or local route.
 */
import {
  chmodSync,
  chownSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { createConnection, createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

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

async function run(
  args: string[],
  options: {
    env?: Record<string, string | undefined>;
    timeout?: number;
    inherit?: boolean;
  } = {},
): Promise<{ exitCode: number; stdout: string; stderr: string }> {
  const proc = Bun.spawn(args, {
    env: options.env ?? { ...process.env },
    stdin: "ignore",
    stdout: options.inherit ? "inherit" : "pipe",
    stderr: options.inherit ? "inherit" : "pipe",
    timeout: options.timeout ?? 60_000,
    killSignal: "SIGKILL",
  });
  const [stdout, stderr, exitCode] = await Promise.all([
    options.inherit ? Promise.resolve("") : new Response(proc.stdout as ReadableStream).text(),
    options.inherit ? Promise.resolve("") : new Response(proc.stderr as ReadableStream).text(),
    proc.exited,
  ]);
  return { exitCode, stdout, stderr };
}

async function command(...args: string[]): Promise<string> {
  const result = await run(args);
  if (result.exitCode !== 0) {
    fail(`${args.join(" ")} failed: ${result.stderr}`);
  }
  return result.stdout;
}

function hasUser(uid: number): boolean {
  for (const line of readFileSync("/etc/passwd", "utf8").split("\n")) {
    const fields = line.split(":");
    if (Number(fields[2]) === uid) return true;
  }
  return false;
}

async function waitForPort(port: number, deadlineMs: number): Promise<void> {
  const deadline = performance.now() + deadlineMs;
  while (true) {
    const connected = await new Promise<boolean>((resolve) => {
      const socket = createConnection({ host: "127.0.0.1", port });
      const finish = (ok: boolean) => {
        socket.removeAllListeners();
        socket.destroy();
        resolve(ok);
      };
      socket.setTimeout(200, () => finish(false));
      socket.once("connect", () => finish(true));
      socket.once("error", () => finish(false));
    });
    if (connected) return;
    if (performance.now() >= deadline) fail(`timed out waiting for port ${port}`);
    await Bun.sleep(50);
  }
}

async function stopSubprocess(proc: Bun.Subprocess, timeoutMs = 5000): Promise<void> {
  if (proc.exitCode !== null) return;
  proc.kill();
  await withTimeout(proc.exited, timeoutMs, async () => {
    proc.kill("SIGKILL");
    await proc.exited;
  });
}

const testBinary = process.argv[2]!;

if (
  process.platform !== "linux" ||
  process.geteuid() !== 0 ||
  !existsSync("/.dockerenv")
) {
  fail("run as root in a disposable Linux container");
}
writeFileSync("/proc/sys/net/ipv6/ip_nonlocal_bind", "1\n");
if (!existsSync("/dev/net/tun")) {
  mkdirSync("/dev/net", { recursive: true });
  await command("mknod", "/dev/net/tun", "c", "10", "200");
  chmodSync("/dev/net/tun", 0o600);
}
const privateKey = Buffer.from(
  "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
  "hex",
);
const peerKey = Buffer.from(
  "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f",
  "hex",
);
mkdirSync("/etc/wireguard", { recursive: true, mode: 0o700 });
const keyDir = mkdtempSync(join("/etc/wireguard", "tako-test-"));
const uid = statSync(testBinary).uid || 65534;
const sshRoot = mkdtempSync(join(tmpdir(), "tako ssh % test-"));

const unprivilegedPrefix = [
  "setpriv",
  `--reuid=${uid}`,
  `--regid=${uid}`,
  "--clear-groups",
  "--",
];

let listener: ReturnType<typeof createServer> | null = null;
try {
  // Ubuntu confines wg configuration reads to /etc/wireguard. Keep the
  // disposable fixture keys private inside that permitted directory.
  const keyPath = join(keyDir, "key");
  const pskPath = join(keyDir, "psk");
  writeFileSync(keyPath, privateKey.toString("base64"));
  writeFileSync(pskPath, Buffer.alloc(32, 91).toString("base64"));
  chmodSync(keyPath, 0o600);
  chmodSync(pskPath, 0o600);
  if ((await run(["ip", "link", "add", "wg-test", "type", "wireguard"])).exitCode !== 0) {
    await command("wireguard-go", "wg-test");
  }
  try {
    await command(
      "wg",
      "set",
      "wg-test",
      "private-key",
      keyPath,
      "peer",
      peerKey.toString("base64"),
      "preshared-key",
      pskPath,
      "allowed-ips",
      "fd42::2/128",
    );
    await command("ip", "addr", "add", "fd42::1/128", "dev", "wg-test");
    await command("ip", "link", "set", "wg-test", "up");
    await command("ip", "-6", "route", "add", "fd42::2/128", "dev", "wg-test");
    const port = (await command("wg", "show", "wg-test", "listen-port")).trim();

    let accepted = 0;
    let completed = 0;
    let resolveEcho!: () => void;
    const echoDone = new Promise<void>((resolve) => {
      resolveEcho = resolve;
    });
    listener = createServer((connection) => {
      accepted += 1;
      connection.on("data", (chunk) => connection.write(chunk));
      connection.on("error", () => {});
      connection.on("end", () => {
        connection.end();
        completed += 1;
        if (completed >= 2) resolveEcho();
      });
    });
    await new Promise<void>((resolve, reject) => {
      listener!.once("error", reject);
      listener!.listen({ host: "fd42::1", port: 2222, ipv6Only: true }, () =>
        resolve(),
      );
    });

    // Only the reference server owns a link; the client cannot open TUN.
    if (existsSync("/dev/net/tun")) chmodSync("/dev/net/tun", 0);
    const interfaces = await command("ip", "-j", "link");
    const routes = await command("ip", "-6", "route");
    const hosts = readFileSync("/etc/hosts");
    const resolver = readFileSync("/etc/resolv.conf");

    const testArgs = [
      testBinary,
      "--exact",
      "network::ssh_tunnel::tests::rootless_tcp_roundtrip",
      "--ignored",
      "--nocapture",
    ];
    const testResult = await run([...unprivilegedPrefix, ...testArgs], {
      env: { ...process.env, TAKO_TEST_WG_ENDPOINT: `127.0.0.1:${port}` },
      timeout: 90_000,
      inherit: true,
    });
    if (testResult.exitCode !== 0) {
      fail(`rootless transport test failed with ${testResult.exitCode}`);
    }
    const workerFinished = await withTimeout(
      echoDone.then(() => true),
      2000,
      () => false,
    );
    if (!workerFinished) fail("echo worker did not finish");
    if (accepted < 2) fail("echo server did not accept two connections");
    if (interfaces !== (await command("ip", "-j", "link"))) fail("interfaces changed");
    if (routes !== (await command("ip", "-6", "route"))) fail("routes changed");
    if (!hosts.equals(readFileSync("/etc/hosts"))) fail("hosts changed");
    if (!resolver.equals(readFileSync("/etc/resolv.conf"))) fail("resolver changed");

    // Verify actual OpenSSH multiplexing and the connect/session lock.
    chmodSync(sshRoot, 0o700);
    chownSync(sshRoot, uid, uid);
    try {
      if (!hasUser(uid)) {
        await command(
          "useradd",
          "--uid",
          String(uid),
          "--no-create-home",
          "--home-dir",
          sshRoot,
          "tako-test-client",
        );
      }
      const clientKey = join(sshRoot, "client");
      const hostKey = join(sshRoot, "host");
      const knownHosts = join(sshRoot, "known_hosts");
      for (const path of [clientKey, hostKey]) {
        await command("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", path);
      }
      writeFileSync(
        knownHosts,
        `[127.0.0.1]:2223 ${readFileSync(`${hostKey}.pub`, "utf8")}`,
      );
      for (const entry of readdirSync(sshRoot)) {
        chownSync(join(sshRoot, entry), uid, uid);
      }
      mkdirSync("/run/sshd", { recursive: true });
      await command("usermod", "-p", "invalid-password-hash", "root");
      const sshd = Bun.spawn(
        [
          "/usr/sbin/sshd",
          "-D",
          "-e",
          "-f",
          "/dev/null",
          "-h",
          hostKey,
          "-p",
          "2223",
          "-o",
          "ListenAddress=127.0.0.1",
          "-o",
          "PasswordAuthentication=no",
          "-o",
          "PermitRootLogin=prohibit-password",
          "-o",
          "StrictModes=no",
          "-o",
          "UsePAM=no",
          "-o",
          `AuthorizedKeysFile="${clientKey.replaceAll("%", "%%")}.pub"`,
        ],
        { stdout: "ignore", stderr: "ignore" },
      );
      try {
        await waitForPort(2223, 5000);
        const sshResult = await run(
          [
            ...unprivilegedPrefix,
            testBinary,
            "--exact",
            "network::ssh_session::tests::multiplex_and_connect_exclusion",
            "--ignored",
            "--nocapture",
          ],
          {
            env: {
              ...process.env,
              TAKO_HOME: sshRoot,
              TAKO_TEST_SSH_KEY: clientKey,
              TAKO_TEST_SSH_HOSTS: knownHosts,
            },
            timeout: 30_000,
            inherit: true,
          },
        );
        if (sshResult.exitCode !== 0) {
          fail(`SSH session test failed with ${sshResult.exitCode}`);
        }
      } finally {
        await stopSubprocess(sshd);
      }
    } finally {
      rmSync(sshRoot, { recursive: true, force: true });
    }
  } finally {
    await command("ip", "link", "delete", "wg-test");
    if (listener) {
      await new Promise<void>((resolve) => listener!.close(() => resolve()));
    }
    rmSync(keyDir, { recursive: true, force: true });
  }
} finally {
  rmSync(keyDir, { recursive: true, force: true });
  rmSync(sshRoot, { recursive: true, force: true });
}
console.log("Unprivileged TCP over embedded WireGuard passed; system networking unchanged");
