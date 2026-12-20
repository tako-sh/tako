/// Verify the SDK bootstraps from a Bun program file in an empty release directory.
import {
  closeSync,
  createReadStream,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  renameSync,
  rmSync,
  symlinkSync,
  writeFileSync,
  writeSync,
} from "node:fs";
import { request as httpRequest } from "node:http";
import { createServer as createNetServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repo = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const root = mkdtempSync(join(tmpdir(), "tako-proof-"));
const src = join(root, "builder");
const release = join(root, "release");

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
      Promise.resolve().then(onTimeout).then(resolvePromise, reject);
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

function http(
  port: number,
  path: string,
  options: {
    method?: string;
    headers?: Record<string, string>;
    body?: string;
  } = {},
): Promise<{ status: number; body: Buffer }> {
  return new Promise((resolvePromise, reject) => {
    const req = httpRequest(
      {
        host: "127.0.0.1",
        port,
        path,
        method: options.method ?? "GET",
        headers: options.headers,
        timeout: 15_000,
      },
      (response) => {
        const chunks: Buffer[] = [];
        response.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
        response.on("end", () =>
          resolvePromise({
            status: response.statusCode ?? 0,
            body: Buffer.concat(chunks),
          }),
        );
        response.on("error", reject);
      },
    );
    req.on("timeout", () => req.destroy(new Error("HTTP timeout")));
    req.on("error", reject);
    if (options.body !== undefined) req.write(options.body);
    req.end();
  });
}

async function stopProcess(proc: Bun.Subprocess, timeoutMs = 15_000): Promise<void> {
  if (proc.exitCode !== null) return;
  proc.kill();
  await withTimeout(proc.exited, timeoutMs, async () => {
    proc.kill("SIGKILL");
    await proc.exited;
  });
}

const baseEnv: Record<string, string> = {
  TAKO_APP_NAME: "proof",
  TAKO_INTERNAL_SOCKET: join(release, "queue.sock"),
  PORT: "0",
  HOST: "127.0.0.1",
  PATH: release,
};
const bootstrap = JSON.stringify({
  token: "proof-token",
  secrets: { PROOF: "binding" },
});

function spawnChild(
  role: string,
  extraEnv: Record<string, string> = {},
  args: string[] = [],
): { child: Bun.Subprocess; readyFd: number; readyPath: string } {
  const control = mkdtempSync(join(root, "spawn-"));
  const bootstrapPath = join(control, "bootstrap.fifo");
  const readyPath = join(control, "ready.fifo");
  for (const path of [bootstrapPath, readyPath]) {
    const fifo = Bun.spawnSync({ cmd: ["mkfifo", path] });
    if (fifo.exitCode !== 0) fail(`mkfifo failed: ${fifo.stderr.toString()}`);
  }
  const env = {
    ...baseEnv,
    ...extraEnv,
    TAKO_RELEASE_ROLE: role,
  };
  const child = Bun.spawn(
    [
      "/bin/sh",
      "-c",
      'exec 3<"$1" 4>"$2"; shift 2; exec "$@"',
      "proof",
      bootstrapPath,
      readyPath,
      process.execPath,
      "--aot-program-file",
      "./app.aot",
      ...args,
    ],
    {
      cwd: release,
      env,
      stdin: "ignore",
      stdout: "inherit",
      stderr: "inherit",
    },
  );
  // The child shell opens the inherited ABI descriptors as FIFOs, matching
  // the pipe type expected by the compiled runtime entrypoints.
  const bootstrapFd = openSync(bootstrapPath, "w");
  writeSync(bootstrapFd, bootstrap);
  closeSync(bootstrapFd);
  const readyFd = openSync(readyPath, "r");
  return { child, readyFd, readyPath };
}

function readReadyPort(
  child: Bun.Subprocess,
  readyFd: number,
  readyPath: string,
  timeoutMs = 15_000,
): Promise<number> {
  return new Promise((resolvePromise, reject) => {
    let data = "";
    let settled = false;
    const stream = createReadStream(readyPath, {
      fd: readyFd,
      autoClose: false,
    });
    const finish = (error?: Error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      stream.destroy();
      try {
        closeSync(readyFd);
      } catch {}
      if (error) reject(error);
      else {
        const port = Number(data.trim());
        if (!Number.isInteger(port) || port <= 0) {
          reject(new Error(`invalid readiness port: ${JSON.stringify(data)}`));
        } else resolvePromise(port);
      }
    };
    const timer = setTimeout(() => finish(new Error("readiness timeout")), timeoutMs);
    stream.on("data", (chunk) => {
      data += chunk.toString();
    });
    stream.on("end", () => finish());
    stream.on("error", (error) => finish(error));
    child.exited.then((code) => {
      if (!settled && data.trim() === "") {
        finish(new Error(`http child exited before readiness with ${code}`));
      }
    });
  });
}

try {
  mkdirSync(src);
  mkdirSync(release);
  mkdirSync(join(src, "node_modules"));
  symlinkSync(join(repo, "sdk/javascript"), join(src, "node_modules", "tako.sh"));
  writeFileSync(
    join(src, "http.ts"),
    `
import { tako } from "tako.sh";
const seen = tako.secrets.PROOF;
export default async () => new Response(seen + ":" + await Bun.file("assets/proof.txt").text());
`,
  );
  writeFileSync(
    join(src, "job.ts"),
    `
import { tako, defineWorkflow } from "tako.sh";
const seen = tako.secrets.PROOF;
export default defineWorkflow("job", { worker: "background", handler: async () => seen });
`,
  );
  writeFileSync(
    join(src, "hook.ts"),
    `
import { tako } from "tako.sh";
const seen = tako.secrets.PROOF;
export default (argument: string) => Bun.write("hook-result", seen + ":" + argument);
`,
  );
  writeFileSync(
    join(src, "lookup.ts"),
    `
import { tako } from "tako.sh";
const seen = tako.secrets.PROOF;
export default (input: string) => seen + ":" + input;
`,
  );
  writeFileSync(
    join(src, "entry.ts"),
    `
import { startBunRelease } from "tako.sh/bun-release";
declare module "tako.sh" { interface TakoSecrets { readonly PROOF: string } }
await startBunRelease({
  app: () => import("./http.ts"),
  modules: {channels: [], presence: [], stores: []},
  workflows: [{file: "job.ts", load: () => import("./job.ts")}],
  networkHandlers: [{file: "lookup.ts", load: () => import("./lookup.ts")}],
  hook: () => import("./hook.ts"),
});
`,
  );
  mkdirSync(join(src, "assets"));
  writeFileSync(join(src, "assets/proof.txt"), "asset");

  const started = performance.now();
  const compile = Bun.spawn(
    [
      process.execPath,
      "compile",
      "--no-compile-runtime",
      "--no-compile-autoload-dotenv",
      "--no-compile-autoload-bunfig",
      "--outfile=app.aot",
      "entry.ts",
    ],
    {
      cwd: src,
      stdin: "ignore",
      stdout: "inherit",
      stderr: "inherit",
    },
  );
  if ((await compile.exited) !== 0) fail("bun compile failed");
  console.log("compile_seconds", ((performance.now() - started) / 1000).toFixed(2));
  renameSync(join(src, "app.aot"), join(release, "app.aot"));
  renameSync(join(src, "assets"), join(release, "assets"));
  rmSync(src, { recursive: true, force: true });

  const { child, readyFd, readyPath } = spawnChild("http", {
    TAKO_INSTANCE_ID: "proof-instance",
  });
  try {
    const port = await readReadyPort(child, readyFd, readyPath);
    const base = `http://127.0.0.1:${port}`;
    void base;
    const rootResponse = await http(port, "/", {
      headers: { Host: "public.example" },
    });
    if (!rootResponse.body.equals(Buffer.from("binding:asset"))) {
      fail(`unexpected root response: ${rootResponse.body}`);
    }
    const statusResponse = await http(port, "/status", {
      headers: { Host: "proof.tako", "x-tako-internal-token": "proof-token" },
    });
    const status = JSON.parse(statusResponse.body.toString());
    if (status.status !== "healthy" || status.instance_id !== "proof-instance") {
      fail(status);
    }
    const networkResponse = await http(port, "/network", {
      method: "POST",
      headers: {
        Host: "proof.tako",
        "x-tako-internal-token": "proof-token",
        "content-type": "application/json",
      },
      body: JSON.stringify({
        name: "lookup",
        request: { operation: "call", input: "network" },
      }),
    });
    const network = JSON.parse(networkResponse.body.toString());
    if (network.status !== "ok" || network.data !== "binding:network") {
      fail(network);
    }
  } finally {
    await stopProcess(child, 15_000);
  }

  const sockPath = join(release, "queue.sock");
  let connectionResolver!: (socket: import("node:net").Socket) => void;
  const connectionPromise = new Promise<import("node:net").Socket>((resolvePromise) => {
    connectionResolver = resolvePromise;
  });
  const listener = createNetServer((socket) => {
    // A worker can reconnect after completing the run. Only the first socket
    // is part of the fixture, and server.close() waits for every connection.
    listener.close();
    connectionResolver(socket);
  });
  await new Promise<void>((resolvePromise, reject) => {
    listener.once("error", reject);
    listener.listen(sockPath, () => resolvePromise());
  });
  let worker: Bun.Subprocess | null = null;
  try {
    const spawned = spawnChild("worker", {
      TAKO_INTERNAL_SOCKET: sockPath,
      TAKO_WORKFLOW_WORKER: "background",
    });
    worker = spawned.child;
    closeSync(spawned.readyFd);
    const socket = await withTimeout(connectionPromise, 15_000, () => {
      throw new Error("worker connection timeout");
    });
    let claimed = false;
    let buffer = "";
    let ended = false;
    await new Promise<void>((resolvePromise, reject) => {
      const processLine = (line: string): boolean => {
        if (!line) return false;
        const command = JSON.parse(line);
        const kind = command.command;
        let data: unknown = null;
        if (kind === "claim_run" && !claimed) {
          if (JSON.stringify(command.names) !== JSON.stringify(["job"])) {
            fail(command);
          }
          claimed = true;
          data = {
            id: "proof-run",
            worker_id: "claim-owner",
            name: "job",
            payload: {},
            status: "running",
            attempts: 1,
            max_attempts: 3,
            run_at_ms: 0,
            step_state: {},
          };
        }
        if (kind === "complete_run") {
          if (command.result !== "binding") fail(command);
        }
        const response = `${JSON.stringify({ status: "ok", data })}\n`;
        if (kind === "complete_run") {
          ended = true;
          socket.end(response, () => resolvePromise());
          return true;
        }
        socket.write(response);
        return false;
      };
      socket.on("data", (chunk) => {
        if (ended) return;
        buffer += chunk.toString();
        let newline: number;
        while ((newline = buffer.indexOf("\n")) >= 0) {
          const line = buffer.slice(0, newline);
          buffer = buffer.slice(newline + 1);
          if (processLine(line)) return;
        }
      });
      socket.on("error", reject);
      socket.on("end", () => {
        if (!ended) reject(new Error("worker closed before complete_run"));
      });
    });
    socket.destroy();
  } finally {
    if (worker) {
      worker.kill();
      await withTimeout(worker.exited, 10_000, async () => {
        worker!.kill("SIGKILL");
        await worker!.exited;
      });
    }
    if (listener.listening) listener.close();
    if (existsSync(sockPath)) rmSync(sockPath, { force: true });
  }

  const { child: hook, readyFd: hookReadyFd } = spawnChild("hook", {}, ["a b; $literal"]);
  closeSync(hookReadyFd);
  const hookCode = await withTimeout(hook.exited, 15_000, () => {
    hook.kill("SIGKILL");
    throw new Error("hook timeout");
  });
  if (hookCode !== 0) fail("hook process failed");
  const hookResult = readFileSync(join(release, "hook-result"), "utf8");
  if (hookResult !== "binding:a b; $literal") fail(hookResult);
  console.log(
    "Standalone HTTP, authenticated health, network handler, workflow, hook, binding, and declared asset passed.",
  );
} finally {
  rmSync(root, { recursive: true, force: true });
}
