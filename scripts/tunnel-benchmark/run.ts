#!/usr/bin/env bun
// Run paired before/after benchmarks inside a dedicated Docker container.
import { spawn, spawnSync } from "node:child_process";
import { writeFileSync } from "node:fs";

interface Options {
  container: string;
  before: string;
  after: string;
  impair: string;
  output: string;
  chunkBytes: number;
  bodyBytes: number;
  rounds: number;
}

function parseArgs(argv: string[]): Options {
  const values: Record<string, string> = {
    "chunk-bytes": "8192",
    "body-bytes": "2097152",
    rounds: "3",
  };
  const names = new Set([
    "container",
    "before",
    "after",
    "impair",
    "output",
    "chunk-bytes",
    "body-bytes",
    "rounds",
  ]);
  for (let index = 0; index < argv.length; index++) {
    const arg = argv[index];
    if (arg === "-h" || arg === "--help") {
      console.log(
        "usage: bun run.ts --container NAME --before PATH --after PATH --impair PATH --output PATH [--chunk-bytes N] [--body-bytes N] [--rounds N]",
      );
      process.exit(0);
    }
    if (!arg.startsWith("--")) throw new Error(`unknown argument: ${arg}`);
    const name = arg.slice(2);
    if (!names.has(name)) throw new Error(`unknown argument: ${arg}`);
    const value = argv[++index];
    if (value === undefined) throw new Error(`missing value for ${arg}`);
    values[name] = value;
  }
  for (const required of ["container", "before", "after", "impair", "output"]) {
    if (!values[required]) throw new Error(`--${required} is required`);
  }
  const integer = (name: string) => {
    const value = Number(values[name]);
    if (!Number.isSafeInteger(value) || value < 0) {
      throw new Error(`--${name} must be a non-negative integer`);
    }
    return value;
  };
  const rounds = integer("rounds");
  if (rounds < 1) throw new Error("--rounds must be at least 1");
  return {
    container: values.container,
    before: values.before,
    after: values.after,
    impair: values.impair,
    output: values.output,
    chunkBytes: integer("chunk-bytes"),
    bodyBytes: integer("body-bytes"),
    rounds,
  };
}

const args = parseArgs(process.argv.slice(2));
function docker(argsList: string[], options: { input?: string; timeout?: number } = {}) {
  const result = spawnSync("docker", argsList, {
    encoding: "utf8",
    input: options.input,
    timeout: options.timeout,
    stdio: ["pipe", "pipe", "pipe"],
  });
  if (result.error) throw result.error;
  return { status: result.status, stdout: result.stdout ?? "", stderr: result.stderr ?? "" };
}

function iptables(...arguments_: string[]) {
  const result = docker(["exec", args.container, "iptables", ...arguments_]);
  if (result.status !== 0) {
    throw new Error(`iptables ${arguments_.join(" ")} failed (${result.status}): ${result.stderr}`);
  }
}

interface ImpairProcess {
  ready: Promise<number>;
  finished: Promise<{ stats: Record<string, unknown>; stderr: string }>;
  child: ReturnType<typeof spawn>;
}

function startImpair(delay: number, loss: number, seed: number): ImpairProcess {
  const child = spawn(
    "docker",
    [
      "exec",
      args.container,
      "bun",
      args.impair,
      "--delay-ms",
      String(delay),
      "--loss",
      String(loss),
      "--seed",
      String(seed),
    ],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  let stdout = "";
  let stderr = "";
  let ready = false;
  let readyResolve!: (pid: number) => void;
  let readyReject!: (error: Error) => void;
  const readyPromise = new Promise<number>((resolve, reject) => {
    readyResolve = resolve;
    readyReject = reject;
  });
  const timeout = setTimeout(() => {
    if (!ready) readyReject(new Error("packet impairment did not start"));
  }, 10_000);
  child.stdout?.setEncoding("utf8");
  child.stderr?.setEncoding("utf8");
  child.stdout?.on("data", (chunk: string) => {
    stdout += chunk;
    if (!ready) {
      const newline = stdout.indexOf("\n");
      if (newline >= 0) {
        const line = stdout.slice(0, newline).trim();
        const match = /^READY\s+(\d+)$/.exec(line);
        clearTimeout(timeout);
        if (match) {
          ready = true;
          readyResolve(Number(match[1]));
        } else {
          readyReject(new Error(`packet impairment did not start: ${line}`));
        }
      }
    }
  });
  child.stderr?.on("data", (chunk: string) => {
    stderr += chunk;
  });
  const finished = new Promise<{ stats: Record<string, unknown>; stderr: string }>(
    (resolve, reject) => {
      child.on("error", reject);
      child.on("close", (code) => {
        clearTimeout(timeout);
        if (!ready) {
          readyReject(new Error(`packet impairment did not start (${code}): ${stderr}`));
          return;
        }
        const lines = stdout
          .split(/\r?\n/)
          .map((line) => line.trim())
          .filter(Boolean);
        try {
          const stats = JSON.parse(lines[lines.length - 1] ?? "");
          resolve({ stats, stderr });
        } catch {
          reject(new Error(`invalid packet impairment output: ${stdout}\n${stderr}`));
        }
      });
    },
  );
  return { ready: readyPromise, finished, child };
}

const results: Array<Record<string, unknown>> = [];
const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

async function main() {
  iptables("-N", "TAKO_BENCH");
  try {
    iptables("-I", "OUTPUT", "-j", "TAKO_BENCH");
    for (const direction of ["-s", "-d"]) {
      iptables(
        "-A",
        "TAKO_BENCH",
        direction,
        "127.0.0.2",
        "-j",
        "NFQUEUE",
        "--queue-num",
        "42",
        "--queue-bypass",
      );
    }
    for (const [label, delay, loss] of [
      ["local", 0, 0],
      ["100ms", 50, 0],
      ["100ms-loss1pct", 50, 0.01],
    ] as const) {
      for (const concurrency of [1, 8]) {
        for (let repeat = 0; repeat < args.rounds; repeat++) {
          const variants: Array<["before" | "after", string]> = [
            ["before", args.before],
            ["after", args.after],
          ];
          if (repeat % 2) variants.reverse();
          for (const [version, binary] of variants) {
            const impair = startImpair(delay, loss, repeat + 1);
            let pid: number;
            try {
              pid = await impair.ready;
            } catch (error) {
              impair.child.kill("SIGKILL");
              throw error;
            }
            let row: Record<string, unknown> | undefined;
            try {
              const run = spawnSync(
                "docker",
                [
                  "exec",
                  "-e",
                  `TUNNEL_BENCH_CONCURRENCY=${concurrency}`,
                  "-e",
                  `TUNNEL_BENCH_CHUNK_BYTES=${args.chunkBytes}`,
                  "-e",
                  `TUNNEL_BENCH_BODY_BYTES=${args.bodyBytes}`,
                  args.container,
                  binary,
                  "concurrent_transport",
                  "--ignored",
                  "--nocapture",
                ],
                { encoding: "utf8", timeout: 130_000 },
              );
              if (run.error) throw run.error;
              if (run.status !== 0) {
                throw new Error(`${run.stdout ?? ""}${run.stderr ?? ""}`);
              }
              const line = (run.stdout ?? "")
                .split(/\r?\n/)
                .find((entry) => entry.startsWith("TUNNEL_BENCH "));
              if (!line) throw new Error(`missing TUNNEL_BENCH output: ${run.stdout}`);
              row = JSON.parse(line.slice("TUNNEL_BENCH ".length));
            } finally {
              const killed = docker(["exec", args.container, "kill", "-TERM", String(pid)]);
              if (killed.status !== 0) {
                impair.child.kill("SIGKILL");
              }
              const finished = await Promise.race([
                impair.finished,
                sleep(10_000).then(() => {
                  impair.child.kill("SIGKILL");
                  throw new Error("packet impairment did not stop");
                }),
              ]);
              if (row) {
                Object.assign(row, {
                  profile: label,
                  version,
                  repeat: repeat + 1,
                  ...finished.stats,
                });
                results.push(row);
                writeFileSync(args.output, JSON.stringify(results, null, 2));
                console.log(JSON.stringify(row));
                await sleep(100);
              }
            }
          }
        }
      }
    }
  } finally {
    docker(["exec", args.container, "iptables", "-D", "OUTPUT", "-j", "TAKO_BENCH"]);
    docker(["exec", args.container, "iptables", "-F", "TAKO_BENCH"]);
    docker(["exec", args.container, "iptables", "-X", "TAKO_BENCH"]);
  }
}

main().catch((error) => {
  console.error(error instanceof Error ? error.message : String(error));
  process.exit(1);
});
