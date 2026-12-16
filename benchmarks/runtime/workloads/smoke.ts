#!/usr/bin/env bun
/// Check semantics outside timed runs. Run with one or more Linux executables.
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import {
  mkdtempSync,
  rmSync,
} from "node:fs";
import { createConnection, createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { realtimeNs } from "../linux.ts";

class LineReader {
  private buffer = "";
  private lines: string[] = [];
  private waiters: Array<{
    resolve: (line: string | null) => void;
    timer?: ReturnType<typeof setTimeout>;
  }> = [];
  private closed = false;
  constructor(stream: NodeJS.ReadableStream) {
    stream.on("data", (chunk: Buffer | string) => {
      this.buffer += chunk.toString();
      let newline: number;
      while ((newline = this.buffer.indexOf("\n")) >= 0) {
        const line = this.buffer.slice(0, newline);
        this.buffer = this.buffer.slice(newline + 1);
        const waiter = this.waiters.shift();
        if (waiter) {
          if (waiter.timer !== undefined) clearTimeout(waiter.timer);
          waiter.resolve(line);
        } else this.lines.push(line);
      }
    });
    stream.on("end", () => {
      this.closed = true;
      for (const waiter of this.waiters.splice(0)) {
        if (waiter.timer !== undefined) clearTimeout(waiter.timer);
        waiter.resolve(null);
      }
    });
  }
  next(timeoutMs?: number): Promise<string | null> {
    if (this.lines.length > 0) return Promise.resolve(this.lines.shift()!);
    if (this.closed) return Promise.resolve(null);
    return new Promise((resolvePromise) => {
      const waiter: { resolve: (line: string | null) => void; timer?: ReturnType<typeof setTimeout> } = {
        resolve: (line) => resolvePromise(line),
      };
      if (timeoutMs !== undefined) {
        waiter.timer = setTimeout(() => {
          const index = this.waiters.indexOf(waiter);
          if (index >= 0) {
            this.waiters.splice(index, 1);
            resolvePromise(null);
          }
        }, timeoutMs);
      }
      this.waiters.push(waiter);
    });
  }
}

function freePort(): Promise<number> {
  return new Promise((resolvePromise, reject) => {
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
      server.close(() => resolvePromise(port));
    });
  });
}

function rawHttp(
  target: { path: string } | { host: string; port: number },
  method: string,
  timeoutMs = 3000,
): Promise<{ status: number; body: Buffer }> {
  return new Promise((resolvePromise, reject) => {
    const socket =
      "path" in target
        ? createConnection(target.path)
        : createConnection({ host: target.host, port: target.port });
    const chunks: Buffer[] = [];
    let settled = false;
    const finish = (error?: Error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      socket.destroy();
      if (error) {
        reject(error);
        return;
      }
      const data = Buffer.concat(chunks);
      const separator = data.indexOf("\r\n\r\n");
      const head = separator >= 0 ? data.subarray(0, separator).toString() : data.toString();
      const body = separator >= 0 ? data.subarray(separator + 4) : Buffer.alloc(0);
      const statusLine = head.split("\r\n")[0] ?? "";
      const match = statusLine.match(/^HTTP\/\d\.\d\s+(\d+)/);
      if (!match) {
        reject(new Error(`invalid HTTP response: ${statusLine}`));
        return;
      }
      resolvePromise({ status: Number(match[1]), body });
    };
    const timer = setTimeout(
      () => finish(new Error("HTTP timeout")),
      timeoutMs,
    );
    socket.on("connect", () => {
      socket.write(
        `${method} / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`,
      );
    });
    socket.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
    socket.on("end", () => finish());
    socket.on("error", (error) => finish(error));
  });
}

async function waitExit(
  child: ChildProcessWithoutNullStreams,
  timeoutMs: number,
): Promise<number> {
  if (child.exitCode !== null) return child.exitCode;
  return await new Promise<number>((resolvePromise, reject) => {
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      reject(new Error("process exit timeout"));
    }, timeoutMs);
    child.once("exit", (code) => {
      clearTimeout(timer);
      resolvePromise(code ?? -1);
    });
  });
}

async function check(program: string, unix: boolean): Promise<void> {
  const directory = mkdtempSync(join(tmpdir(), "tako-smoke-"));
  try {
    const path = join(directory, "app.sock");
    const port = await freePort();
    const env = {
      ...process.env,
      HOST: "127.0.0.1",
      PORT: String(port),
      UPSTREAM_URL: "",
      LISTEN_UNIX: unix ? path : "",
    };
    const start = realtimeNs();
    const child = spawn(program, [], {
      env,
      stdio: ["ignore", "pipe", "inherit"],
    });
    const reader = new LineReader(child.stdout);
    try {
      const readyLine = await reader.next(5000);
      if (readyLine === null) throw new Error("Timeout no ready event");
      const pidMatch = readyLine.match(/"pid"\s*:\s*(\d+)/);
      const readyMatch = readyLine.match(/"ready_ns"\s*:\s*(\d+)/);
      if (!pidMatch || !readyMatch) throw new Error("invalid ready event");
      if (Number(pidMatch[1]) !== child.pid) throw new Error("pid mismatch");
      const ready = BigInt(readyMatch[1]!);
      if (ready < start - 1_000_000n || ready > realtimeNs() + 1_000_000n) {
        throw new Error("ready timestamp out of range");
      }
      let afterHead = 0n;
      for (const method of ["HEAD", "GET", "GET"]) {
        const response = await rawHttp(
          unix ? { path } : { host: "127.0.0.1", port },
          method,
        );
        if (response.status !== 200) {
          throw new Error(`unexpected status ${response.status}`);
        }
        const expected = method === "GET" ? Buffer.from("ok") : Buffer.alloc(0);
        if (!response.body.equals(expected)) {
          throw new Error(`unexpected ${method} body: ${response.body.toString()}`);
        }
        if (method === "HEAD") {
          afterHead = realtimeNs();
          await Bun.sleep(10);
        }
      }
      child.kill("SIGTERM");
      const code = await waitExit(child, 6000);
      if (code !== 0) throw new Error(`exit code ${code}`);
      let firstLine: string | null = null;
      while (true) {
        const line = await reader.next(100);
        if (line === null) break;
        if (line.includes('"first_request_ns"')) {
          firstLine = line;
          break;
        }
      }
      if (!firstLine) throw new Error("missing first_request event");
      const firstMatch = firstLine.match(/"first_request_ns"\s*:\s*(\d+)/);
      if (!firstMatch) throw new Error("invalid first_request event");
      const first = BigInt(firstMatch[1]!);
      if (first < afterHead || first > realtimeNs() + 1_000_000n) {
        throw new Error("first_request timestamp out of range");
      }
    } finally {
      if (child.exitCode === null) {
        child.kill("SIGKILL");
        await new Promise<void>((resolvePromise) => child.once("exit", () => resolvePromise()));
      }
    }
    console.log(program, unix ? "unix" : "tcp", "passed");
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

for (const command of process.argv.slice(2)) {
  await check(command, false);
  await check(command, true);
}
