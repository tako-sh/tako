#!/usr/bin/env bun
/// Build the two trusted Bun comparison fixtures on a pinned amd64 Debian layout.

import {
  copyFileSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";
import { archive, digest, sha256Hex } from "./archive.ts";
import { monotonicNs } from "./linux.ts";

const BASE = "311f7a192fd9a92b165a86b32fa3aae9005b11849bfb1db2d4fd784559ee464f";
const LAYERS = join(dirname(fileURLToPath(import.meta.url)), "layers.ts");

function build(base: string, executable: string, output: string): void {
  const source = join(base, "blobs/sha256");
  const objects = join(output, "blobs/sha256");
  mkdirSync(objects, { recursive: true });

  const read = (pin: string): Buffer => {
    const data = readFileSync(join(source, pin));
    if (sha256Hex(data) !== pin) throw new Error("unexpected base digest");
    return data;
  };
  const store = (kind: string, input: Buffer | object): any => {
    const data = Buffer.isBuffer(input)
      ? input
      : Buffer.from(JSON.stringify(input));
    const pin = sha256Hex(data);
    writeFileSync(join(objects, pin), data);
    return {
      size: data.length,
      digest: `sha256:${pin}`,
      mediaType: `application/vnd.oci.image.${kind}`,
    };
  };

  const manifest = JSON.parse(read(BASE).toString());
  const config = JSON.parse(read(manifest.config.digest.slice(7)).toString());
  for (const layer of manifest.layers) {
    const key = layer.digest.slice(7);
    writeFileSync(join(objects, key), read(key));
  }

  const payload = archive([
    {
      name: "bun-http",
      content: readFileSync(executable),
      mode: 0o755,
    },
    {
      name: "run/bench/",
      content: Buffer.alloc(0),
      mode: 0o755,
      type: "directory",
    },
  ]);
  config.rootfs.diff_ids.push(digest(payload));
  config.config = { Entrypoint: ["/bun-http"] };
  delete config.history;
  manifest.config = store("config.v1+json", config);
  manifest.layers.push(store("layer.v1.tar+gzip", gzipSync(payload, { level: 1 })));
  const entry = store("manifest.v1+json", manifest);
  writeFileSync(
    join(output, "index.json"),
    JSON.stringify({ schemaVersion: 2, manifests: [entry] }),
  );
  copyFileSync(join(base, "oci-layout"), join(output, "oci-layout"));
  console.log(entry.digest);
}

async function measure(
  work: string,
  pin: string,
  workload: string,
  samples: number,
  runtime: string,
): Promise<void> {
  // The enclosing user scope charges the entire launcher, overlay consumer
  // and application. The inner measurements isolate just crun and HTTP.
  for (let n = 0; n < samples; n += 1) {
    const start = Number(monotonicNs());
    const proc = Bun.spawn(
      [
        "systemd-run",
        "--user",
        "--scope",
        "--collect",
        "--quiet",
        "-p",
        "CPUQuota=100%",
        "-p",
        "TasksMax=64",
        "-p",
        "MemoryMax=128M",
        "--",
        "unshare",
        "--map-auto",
        "--map-root-user",
        "--mount",
        "--net",
        "--pid",
        "--fork",
        "--kill-child",
        "--mount-proc",
        "--",
        resolve(runtime),
        "layers",
        "overlay",
        pin,
        "--",
        process.execPath,
        LAYERS,
        "--serve-bun",
      ],
      {
        cwd: work,
        stdin: "ignore",
        stdout: "pipe",
        stderr: "inherit",
        timeout: 90_000,
        killSignal: "SIGKILL",
      },
    );
    const stdout = await new Response(proc.stdout as ReadableStream).text();
    if ((await proc.exited) !== 0) throw new Error("measurement failed");
    const elapsed = (Number(monotonicNs()) - start) / 1e6;
    const events = stdout
      .split("\n")
      .filter((line) => line.startsWith("{"))
      .map((line) => JSON.parse(line));
    const measurements = events.find((row) => "first_http_ms" in row);
    if (!measurements) throw new Error("missing measurement event");
    console.log(
      JSON.stringify({
        engine: workload,
        manifest: pin,
        sample: n,
        scope_through_teardown_ms: elapsed,
        ...measurements,
      }),
    );
  }
}

if (import.meta.main) {
  const argv = process.argv.slice(2);
  const mode = argv[0];
  if (mode === "build") {
    const [, layout, binary, output] = argv;
    if (!layout || !binary || !output || argv.length !== 4) {
      throw new Error("usage: bun_image.ts build LAYOUT BINARY OUTPUT");
    }
    build(layout, binary, output);
  } else if (mode === "measure") {
    const positionals: string[] = [];
    let samples = 10;
    for (let index = 1; index < argv.length; index += 1) {
      const arg = argv[index]!;
      if (arg === "--samples") {
        const value = argv[++index];
        if (value === undefined || !/^[+-]?\d+$/.test(value)) {
          throw new Error("invalid --samples");
        }
        samples = Number(value);
      } else if (arg.startsWith("-")) {
        throw new Error(`unrecognized arguments: ${arg}`);
      } else {
        positionals.push(arg);
      }
    }
    if (positionals.length !== 4) {
      throw new Error("usage: bun_image.ts measure WORK PIN WORKLOAD RUNTIME");
    }
    const [work, pin, workload, runtime] = positionals as [
      string,
      string,
      string,
      string,
    ];
    if (workload !== "minimal" && workload !== "framework") {
      throw new Error("invalid workload");
    }
    await measure(work, pin, workload, samples, runtime);
  } else {
    throw new Error("usage: bun_image.ts build|measure ...");
  }
}
