#!/usr/bin/env bun
/// Stage or verify a reboot on a dedicated disposable guest. Never reboot it here.
import {
  mkdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { request as httpRequest } from "node:http";
import { homedir } from "node:os";
import { join } from "node:path";
import * as launch from "./launch.ts";
import * as lifecycle from "./lifecycle.ts";
import { connectUnix, fdClose, readLineFd, writeAll } from "./linux.ts";

const WORK = join(homedir(), "tako-reboot-test");
const UNIT = "tako-reboot-test.service";
const BOOT = readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim();

async function control(op = "?"): Promise<number> {
  const fd = connectUnix(join(WORK, "control"));
  try {
    writeAll(fd, Buffer.from(op, "ascii"));
    const line = readLineFd(fd, 20_000, 32);
    return Number(line.trim());
  } finally {
    fdClose(fd);
  }
}

function getRoot(): Promise<{ status: number; body: Buffer }> {
  return new Promise((resolvePromise, reject) => {
    const req = httpRequest(
      {
        host: "127.0.0.1",
        port: 18081,
        path: "/",
        method: "GET",
        timeout: 35_000,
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
    req.on("timeout", () => req.destroy(new Error("request timeout")));
    req.on("error", reject);
    req.end();
  });
}

async function main(args: {
  phase: string;
  layout?: string;
}): Promise<void> {
  if (process.getuid() === 0) {
    throw new Error("Use a dedicated unprivileged service account");
  }
  const before = join(WORK, "old.boot");
  if (args.phase === "stage") {
    if (!args.layout) {
      throw new Error("stage requires the path to the Go fixture OCI layout");
    }
    mkdirSync(WORK, { mode: 0o700 });
    await lifecycle.setup(WORK, args.layout, "/usr/local/bin/tako-runtime-bench");
    writeFileSync(before, BOOT);
    await launch.run(["systemctl", "--user", "enable", "--now", UNIT]);
  } else if (readFileSync(before, "utf8").trim() === BOOT) {
    throw new Error("The guest has not rebooted");
  }
  await lifecycle.wait_for(async () => (await control()) === 0);
  const response = await getRoot();
  if (response.status !== 200 || !response.body.equals(Buffer.from("ok"))) {
    throw new Error("fixture request failed");
  }
  const pid = await control();
  const count = readFileSync(join(WORK, "app.log"), "utf8").split('"ready_ns"').length - 1;
  if (pid < 2 || count !== (args.phase === "stage" ? 1 : 2)) {
    throw new Error("missing workload or unexpected launch count");
  }
  console.log(
    JSON.stringify({
      phase: args.phase,
      boot: BOOT,
      pid,
      name: readFileSync(join(WORK, "name"), "utf8"),
      count,
    }),
  );
  if (args.phase === "verify") {
    if ((await control("S")) !== 0) throw new Error("cleanup failed");
    await launch.run(["systemctl", "--user", "disable", "--now", UNIT]);
  }
}

if (import.meta.main) {
  const argv = process.argv.slice(2);
  const phase = argv[0];
  if (phase !== "stage" && phase !== "verify") {
    throw new Error("usage: reboot.ts stage|verify [layout]");
  }
  if (argv.length > 2) throw new Error(`unrecognized arguments: ${argv.slice(2).join(" ")}`);
  if (phase === "stage" && !argv[1]) {
    throw new Error("stage requires the path to the Go fixture OCI layout");
  }
  await main({ phase, layout: argv[1] });
}
