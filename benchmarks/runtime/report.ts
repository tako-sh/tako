#!/usr/bin/env bun
/// Print nearest-rank latency percentiles for a single launch or lifecycle JSONL file.
import { readFileSync } from "node:fs";
import { gunzipSync } from "node:zlib";

function percentile(values: number[], p: number): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.ceil((sorted.length * p) / 100) - 1]!;
}

function round3(value: number): string {
  const rounded = Math.round(value * 1000) / 1000;
  return Number.isInteger(rounded) ? rounded.toFixed(1) : String(rounded);
}

function printStats(engine: string, key: string, values: number[]): void {
  // A shorter run cannot resolve p99.9 separately from its maximum.
  const tail = values.length >= 1000 ? round3(percentile(values, 99.9)) : "";
  console.log(
    [
      engine,
      key,
      values.length,
      round3(percentile(values, 50)),
      round3(percentile(values, 95)),
      round3(percentile(values, 99)),
      tail,
    ].join(","),
  );
}

function readLines(path: string): any[] {
  const raw = path.endsWith(".gz")
    ? gunzipSync(readFileSync(path)).toString()
    : readFileSync(path, "utf8");
  const lines = raw.split("\n");
  if (lines.length > 0 && lines[lines.length - 1] === "") lines.pop();
  return lines.map((line) => JSON.parse(line));
}

function isClose(a: number, b: number): boolean {
  if (a === b) return true;
  return Math.abs(a - b) <= 1e-9 * Math.max(Math.abs(a), Math.abs(b));
}

function proxy(path: string, bursts: number): void {
  const groups = new Map<
    string,
    { engine: string; size: number; samples: Map<number, number[]> }
  >();
  for (const row of readLines(path)) {
    const engine = row.engine as string;
    const size = row.concurrency as number;
    const values = row.proxy_ms as number[];
    const key = `${engine}\0${size}`;
    let entry = groups.get(key);
    if (!entry) {
      entry = { engine, size, samples: new Map() };
      groups.set(key, entry);
    }
    if (
      entry.samples.has(row.sample) ||
      values.length !== size ||
      !values.every((value) => Number.isFinite(value) && value > 0)
    ) {
      throw new Error("invalid or repeated proxy sample");
    }
    entry.samples.set(row.sample, values);
  }
  const allowed = new Set(["crun", "tako-run", "roka-run"]);
  const engines = new Set([...groups.values()].map((entry) => entry.engine));
  const sizes = [1, 10, 100, 1000];
  if (
    (!engines.has("tako-run") && !engines.has("roka-run")) ||
    [...engines].some((engine) => !allowed.has(engine)) ||
    [...engines].some((engine) => sizes.some((size) => !groups.has(`${engine}\0${size}`))) ||
    groups.size !== engines.size * sizes.length
  ) {
    throw new Error("incomplete proxy series");
  }
  console.log("engine,metric,samples,p50_ms,p95_ms,p99_ms,p99.9_ms");
  const sorted = [...groups.values()].sort(
    (a, b) => a.engine.localeCompare(b.engine) || a.size - b.size,
  );
  for (const { engine, size, samples } of sorted) {
    let expectedIds: number[];
    if (size === 1) {
      expectedIds = Array.from({ length: 1000 }, (_, index) => index);
    } else {
      // Each block records its 100 individual starts, followed by
      // one burst of each size in increasing order.
      const first = 100 + [10, 100, 1000].indexOf(size);
      expectedIds = [];
      for (let id = first; id < first + bursts * 100; id += 100) {
        expectedIds.push(id);
      }
    }
    const actual = [...samples.keys()].sort((a, b) => a - b);
    if (
      actual.length !== expectedIds.length ||
      actual.some((value, index) => value !== expectedIds[index])
    ) {
      throw new Error("missing proxy samples");
    }
    printStats(engine, `proxy_${size}`, [...samples.values()].flat());
  }
}

function summarize(path: string): void {
  const groups = new Map<string, any[]>();
  const manifests = new Set<string>();
  let expected: any = null;
  let completed = false;
  for (const row of readLines(path)) {
    if (completed) throw new Error("unexpected rows after launch teardown");
    if (Object.hasOwn(row, "idle_launcher_pss_kib") || row.service_teardown === true) {
      completed = true;
    }
    if (Object.hasOwn(row, "engines") && Object.hasOwn(row, "samples")) {
      if (expected !== null) throw new Error("multiple launch series");
      expected = row;
    }
    if (Object.hasOwn(row, "manifest")) manifests.add(row.manifest);
    if (Object.hasOwn(row, "first_http_ms")) {
      const engine = row.engine ?? "supervisor";
      let rows = groups.get(engine);
      if (!rows) {
        rows = [];
        groups.set(engine, rows);
      }
      rows.push(row);
    }
  }
  if (expected !== null) {
    if (!completed) throw new Error("missing launch teardown");
    const fields = [
      "prepare_ms",
      "launch_ms",
      "app_ready_ms",
      "first_http_ms",
      "wake_ready_ms",
      "wake_http_ms",
      "stop_ms",
    ];
    for (const rows of groups.values()) {
      for (const row of rows) {
        if (!fields.every((field) => Number.isFinite(row[field]) && Number(row[field]) > 0)) {
          throw new Error("invalid launch measurement");
        }
        if (expected.workload === "installed-sdk") {
          if (
            !(
              row.create_ms > 0 &&
              row.create_ms <= row.prepare_ms &&
              row.launch_ms <= row.app_ready_ms
            )
          ) {
            throw new Error("inconsistent installed task timeline");
          }
        }
        if (
          Math.max(row.launch_ms, row.app_ready_ms) > row.first_http_ms ||
          !isClose(row.prepare_ms + row.app_ready_ms, row.wake_ready_ms) ||
          !isClose(row.prepare_ms + row.first_http_ms, row.wake_http_ms)
        ) {
          throw new Error("inconsistent launch timeline");
        }
      }
    }
    const samples = Array.from({ length: expected.samples }, (_, index) => index);
    const engineSet = new Set(expected.engines);
    if (
      groups.size !== engineSet.size ||
      [...groups.keys()].some((engine) => !engineSet.has(engine)) ||
      [...groups.values()].some((rows) => {
        const actual = rows.map((row) => row.sample).sort((a, b) => a - b);
        return (
          actual.length !== samples.length ||
          actual.some((value, index) => value !== samples[index])
        );
      })
    ) {
      throw new Error("incomplete or repeated launch series");
    }
  }
  if (groups.size === 0 || manifests.size !== 1) {
    throw new Error("expected samples for exactly one image");
  }
  const manifest = [...manifests][0]!;
  console.log(`\n${path} (${manifest})`);
  console.log("engine,metric,samples,p50_ms,p95_ms,p99_ms,p99.9_ms");
  for (const [engine, rows] of groups) {
    const fields = [
      ...new Set(rows.flatMap((row) => Object.keys(row).filter((key) => key.endsWith("_ms")))),
    ].sort();
    for (const key of fields) {
      const values = rows.filter((row) => Object.hasOwn(row, key)).map((row) => row[key] as number);
      printStats(engine, key, values);
    }
  }
  if (groups.has("native")) {
    for (const [engine, rows] of groups) {
      if (engine === "native") continue;
      for (const field of ["app_ready_ms", "first_http_ms"]) {
        const delta = [50, 95, 99].map(
          (p) =>
            percentile(
              rows.map((row) => row[field] as number),
              p,
            ) -
            percentile(
              groups.get("native")!.map((row) => row[field] as number),
              p,
            ),
        );
        console.log(
          [engine, `difference_of_quantiles_${field}`, rows.length, ...delta.map(round3), ""].join(
            ",",
          ),
        );
      }
    }
  }
}

function usageError(message: string): never {
  console.error(message);
  process.exit(2);
}

const results: string[] = [];
let proxyMode = false;
let bursts = 10;
const argv = process.argv.slice(2);
for (let index = 0; index < argv.length; index += 1) {
  const arg = argv[index]!;
  if (arg === "--proxy") {
    proxyMode = true;
  } else if (arg === "--bursts") {
    const value = argv[++index];
    if (value === undefined || !/^[+-]?\d+$/.test(value)) {
      usageError("argument --bursts: invalid int value");
    }
    bursts = Number(value);
  } else if (arg.startsWith("-")) {
    usageError(`unrecognized arguments: ${arg}`);
  } else {
    results.push(arg);
  }
}
if (results.length === 0) usageError("the following arguments are required: results");
for (const filename of results) {
  if (proxyMode) proxy(filename, bursts);
  else summarize(filename);
}
