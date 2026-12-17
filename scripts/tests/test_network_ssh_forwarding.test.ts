import { describe, expect, test } from "bun:test";
import { createSocket } from "node:dgram";
import { existsSync } from "node:fs";
import { createConnection, createServer, type Server } from "node:net";
import { userInfo } from "node:os";
import { join } from "node:path";
import {
  expectOk,
  readFile,
  removeTemp,
  ROOT,
  run,
  runAsync,
  tempDir,
  writeFile,
} from "./helpers.ts";

const OPTIONS = readFile(join(ROOT, "tako-network-helper/src/linux/loopback-options")).trim();
const toolsAvailable =
  existsSync("/usr/sbin/sshd") &&
  run("sh", ["-ec", "command -v ssh-keygen && command -v ssh"]).status === 0;

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      if (!address || typeof address === "string") {
        server.close();
        reject(new Error("no port"));
        return;
      }
      const port = address.port;
      server.close(() => resolve(port));
    });
  });
}

function outboundAddress(): Promise<string> {
  return new Promise((resolve, reject) => {
    const udp = createSocket("udp4");
    udp.once("error", reject);
    udp.connect(9, "192.0.2.1", () => {
      const address = udp.address().address;
      udp.close();
      resolve(address);
    });
  });
}

class Banner {
  server: Server;
  port!: number;
  constructor(host: string) {
    this.server = createServer((socket) => {
      socket.end("banner\n");
    });
    this.server.listen(0, host);
  }
  async listen(): Promise<void> {
    await new Promise<void>((resolve, reject) => {
      this.server.once("listening", resolve);
      this.server.once("error", reject);
    });
    const address = this.server.address();
    if (!address || typeof address === "string") throw new Error("no banner address");
    this.port = address.port;
  }
  close(): void {
    this.server.close();
  }
}

function sshCommand(root: string, port: number, options: string[] = []): string[] {
  return [
    "ssh",
    "-F",
    "/dev/null",
    "-i",
    join(root, "client"),
    "-o",
    "IdentitiesOnly=yes",
    "-o",
    "IdentityAgent=none",
    "-o",
    "BatchMode=yes",
    "-o",
    "StrictHostKeyChecking=yes",
    "-o",
    `UserKnownHostsFile=${join(root, "known_hosts")}`,
    "-p",
    String(port),
    ...options,
    `${userInfo().username}@127.0.0.1`,
  ];
}

async function forward(root: string, port: number, host: string, targetPort: number) {
  const args = sshCommand(root, port);
  return runAsync(
    "ssh",
    [...args.slice(1, -1), "-W", `${host}:${targetPort}`, args[args.length - 1]],
    {
      input: "",
      timeout: 20_000,
    },
  );
}

async function waitForSocket(path: string, deadline: number, what: string): Promise<void> {
  while (!existsSync(path)) {
    if (performance.now() > deadline) throw new Error(`${what} did not start`);
    await Bun.sleep(50);
  }
}

describe("ForwardingPolicyTests", () => {
  test.skipIf(!toolsAvailable)(
    "key grants a shell and loopback forwarding only",
    async () => {
      const root = tempDir();
      const cleanups: Array<() => void> = [];
      try {
        for (const name of ["client", "host"]) {
          expectOk(run("ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-f", join(root, name)]));
        }
        const publicParts = readFile(join(root, "client.pub")).trim().split(/\s+/);
        const authorized = join(root, "authorized_keys");
        writeFile(
          authorized,
          `from="127.0.0.1",no-agent-forwarding,no-X11-forwarding,${OPTIONS} ${publicParts[0]} ${publicParts[1]}\n`,
        );
        const port = await freePort();
        writeFile(
          join(root, "known_hosts"),
          `[127.0.0.1]:${port} ${readFile(join(root, "host.pub"))}`,
        );
        const sshd = Bun.spawn(
          [
            "/usr/sbin/sshd",
            "-D",
            "-e",
            "-f",
            "/dev/null",
            "-h",
            join(root, "host"),
            "-p",
            String(port),
            "-o",
            "ListenAddress=127.0.0.1",
            "-o",
            "PasswordAuthentication=no",
            "-o",
            "KbdInteractiveAuthentication=no",
            "-o",
            "StrictModes=no",
            "-o",
            "UsePAM=no",
            "-o",
            "PermitRootLogin=prohibit-password",
            "-o",
            `AuthorizedKeysFile=${authorized}`,
            "-o",
            `PidFile=${join(root, "sshd.pid")}`,
          ],
          { stdout: "ignore", stderr: "ignore" },
        );
        cleanups.push(() => sshd.kill("SIGTERM"));
        const deadline = performance.now() + 5000;
        while (true) {
          try {
            await new Promise<void>((resolve, reject) => {
              const socket = createConnection({ host: "127.0.0.1", port });
              socket.once("connect", () => {
                socket.destroy();
                resolve();
              });
              socket.once("error", reject);
            });
            break;
          } catch {
            if (performance.now() > deadline) throw new Error("sshd did not start");
            await Bun.sleep(50);
          }
        }

        const base = sshCommand(root, port);
        const shell = run("ssh", [...base.slice(1), "echo", "shell-ok"], { timeout: 20_000 });
        expectOk(shell, shell.stderr);
        expect(shell.stdout.trim()).toBe("shell-ok");

        const loopback = new Banner("127.0.0.1");
        await loopback.listen();
        cleanups.push(() => loopback.close());
        for (const host of ["127.0.0.1", "localhost"]) {
          const result = await forward(root, port, host, loopback.port);
          expect(result.stdout).toBe("banner\n");
        }

        const address = await outboundAddress();
        if (!address.startsWith("127.")) {
          const other = new Banner(address);
          await other.listen();
          cleanups.push(() => other.close());
          const direct = await new Promise<string>((resolve, reject) => {
            const socket = createConnection({ host: address, port: other.port }, () => {});
            let data = "";
            socket.on("data", (chunk) => {
              data += chunk;
              socket.destroy();
              resolve(data);
            });
            socket.once("error", reject);
          });
          expect(direct).toBe("banner\n");
          expect((await forward(root, port, address, other.port)).stdout).toBe("");
        }

        // permitopen also governs Unix-socket forwards.
        const socketDir = tempDir();
        cleanups.push(() => removeTemp(socketDir));
        const target = join(socketDir, "target.sock");
        let forwarded = false;
        const unixServer = createServer((socket) => {
          forwarded = true;
          socket.end("unix\n");
        });
        await new Promise<void>((resolve) => unixServer.listen(target, resolve));
        cleanups.push(() => unixServer.close());
        const local = join(socketDir, "local.sock");
        const localForward = Bun.spawn(
          [
            ...base.slice(0, -1),
            "-N",
            "-o",
            "ExitOnForwardFailure=yes",
            "-L",
            `${local}:${target}`,
            base[base.length - 1],
          ],
          { stdin: "ignore", stdout: "ignore", stderr: "ignore" },
        );
        cleanups.push(() => localForward.kill("SIGTERM"));
        await waitForSocket(local, performance.now() + 10_000, "local forward");
        const received = await new Promise<string>((resolve, reject) => {
          const client = createConnection(local);
          let data = "";
          const timer = setTimeout(() => {
            client.destroy();
            reject(new Error("unix-socket forward timed out"));
          }, 5000);
          client.on("data", (chunk) => {
            data += chunk;
          });
          client.on("close", () => {
            clearTimeout(timer);
            resolve(data);
          });
          client.once("error", (error: NodeJS.ErrnoException) => {
            // A denied forward can reset the local socket instead of sending EOF.
            if (error.code !== "ECONNRESET") reject(error);
          });
        });
        expect(received).toBe("");
        expect(forwarded).toBe(false);

        const remote = run(
          "ssh",
          [
            ...base.slice(1, -1),
            "-o",
            "ExitOnForwardFailure=yes",
            "-R",
            `${await freePort()}:127.0.0.1:${loopback.port}`,
            base[base.length - 1],
            "true",
          ],
          { timeout: 20_000 },
        );
        expect(remote.status).not.toBe(0);
        expect(remote.stderr).toContain("remote port forwarding failed");

        const agent = run(
          "ssh",
          [
            ...base.slice(1, -1),
            "-A",
            base[base.length - 1],
            "sh -c 'printf %s \"${SSH_AUTH_SOCK:-none}\"'",
          ],
          { timeout: 20_000 },
        );
        expect(agent.stdout, `status=${agent.status} stderr=${agent.stderr}`).toBe("none");
      } finally {
        for (const cleanup of cleanups.reverse()) {
          try {
            cleanup();
          } catch {}
        }
        removeTemp(root);
      }
    },
    60_000,
  );
});
