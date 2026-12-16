/// Drive the unmodified Go end-to-end fixture over its own private loopback.
import { closeSync, openSync } from "node:fs";
import { request as httpRequest } from "node:http";
import { join } from "node:path";
import {
  bringUpLoopback,
  CLONE_NEWNET,
  monotonicNs,
  pollOne,
  setns,
} from "../linux.ts";

export const BOOTSTRAP = "/run/tako-bootstrap.json";
export const ENV = [
  "PATH=/",
  "GOMAXPROCS=1",
  "HOST=127.0.0.1",
  "PORT=3000",
  "TAKO_APP_NAME=bench",
  `TAKO_BOOTSTRAP_DATA=file:${BOOTSTRAP}`,
];

export function loopback(): void {
  // SIOCSIFFLAGS, IFF_UP. Called only inside the brand new task netns.
  bringUpLoopback();
}

export function request(
  path: string,
  host: string,
  token?: string | null,
): Promise<{ status: number; echoed: string | null; data: Buffer }> {
  return new Promise((resolvePromise, reject) => {
    const headers: Record<string, string> = {
      Host: host,
      Connection: "close",
    };
    if (token !== undefined && token !== null) {
      headers["x-tako-internal-token"] = token;
    }
    const req = httpRequest(
      {
        host: "127.0.0.1",
        port: 3000,
        path,
        method: "GET",
        headers,
        timeout: 2000,
      },
      (response) => {
        const chunks: Buffer[] = [];
        response.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
        response.on("end", () => {
          const echoed = response.headers["x-tako-internal-token"];
          resolvePromise({
            status: response.statusCode ?? 0,
            echoed:
              typeof echoed === "string" ? echoed : echoed?.[0] ?? null,
            data: Buffer.concat(chunks),
          });
        });
        response.on("error", reject);
      },
    );
    req.on("timeout", () => req.destroy(new Error("SDK request timeout")));
    req.on("error", reject);
    req.end();
  });
}

export async function probe(
  task: string,
  pidfd: number,
  token: string,
  start: bigint,
): Promise<[bigint, bigint]> {
  const old = openSync("/proc/self/ns/net", "r");
  const netFd = openSync(join(task, "net"), "r");
  try {
    setns(netFd, CLONE_NEWNET);
    let status = 0;
    let echoed: string | null = null;
    let data: Buffer;
    while (true) {
      try {
        const response = await request("/status", "bench.tako", token);
        status = response.status;
        echoed = response.echoed;
        data = response.data;
        break;
      } catch (error) {
        const code = (error as NodeJS.ErrnoException).code;
        const errno = (error as any).errno;
        if (code === "ECONNREFUSED" || errno === 111) {
          if (
            monotonicNs() - start >= 5_000_000_000n ||
            pollOne(pidfd, 0)
          ) {
            throw new Error("SDK readiness timeout or premature exit");
          }
          await Bun.sleep(1);
          continue;
        }
        throw error;
      }
    }
    const payload = JSON.parse(data.toString());
    if (
      status !== 200 ||
      echoed !== token ||
      payload.status !== "healthy" ||
      payload.pid !== 1
    ) {
      throw new Error("failed authenticated SDK readiness");
    }
    const ready = monotonicNs();
    let publicResponse = await request("/", "localhost");
    if (
      publicResponse.status !== 200 ||
      !publicResponse.data.includes(Buffer.from("<h1>Tako Go app</h1>"))
    ) {
      throw new Error("unexpected public response");
    }
    const first = monotonicNs();
    let denied = await request("/status", "bench.tako", "wrong");
    if (denied.status !== 401) {
      throw new Error("SDK accepted incorrect credentials");
    }
    return [ready - start, first];
  } finally {
    setns(old, CLONE_NEWNET);
    closeSync(netFd);
    closeSync(old);
  }
}
