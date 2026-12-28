/**
 * Loopback latency of the hosted database protocol.
 *
 *   cargo build --release -p tako-db --example serve
 *   bun e2e/cli/helpers/database-bench.ts target/release/examples/serve
 */
import { SQL } from "bun";
import { createDbBag } from "../../../sdk/javascript/src/db";

const serve = process.argv[2];
if (!serve) throw new Error("usage: bun database-bench.ts <path to the serve example>");
const RUNS = 2000;
const WARMUP = 200;

const server = Bun.spawn([serve], { stdin: "pipe", stdout: "pipe" });
const { value } = await server.stdout.getReader().read();
const config = JSON.parse(new TextDecoder().decode(value).split("\n")[0]!) as {
  url: string;
  authToken: string;
};

function report(name: string, samples: number[]): void {
  samples.sort((a, b) => a - b);
  const at = (p: number) => samples[Math.min(samples.length - 1, Math.floor(p * samples.length))]!;
  const us = (ms: number) => `${(ms * 1000).toFixed(0).padStart(6)} µs`;
  console.log(`${name.padEnd(34)} p50 ${us(at(0.5))}   p99 ${us(at(0.99))}`);
}

async function measure(name: string, run: (i: number) => unknown): Promise<void> {
  for (let i = 0; i < WARMUP; i++) await run(i);
  const samples: number[] = [];
  for (let i = 0; i < RUNS; i++) {
    const start = performance.now();
    await run(i);
    samples.push(performance.now() - start);
  }
  report(name, samples);
}

const schema = "CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, name TEXT, price REAL)";
const seed = `INSERT INTO items VALUES ${Array.from(
  { length: 1000 },
  (_, i) => `(${i + 1}, 'item ${i + 1}', ${i * 1.5})`,
).join(",")}`;

const db = new SQL(createDbBag(() => ({ main: config }))["main"]!.url);
try {
  await db.unsafe(schema);
  await db.unsafe(seed);
  await measure(
    "Bun SQL point select",
    (i) => db`SELECT id,name,price FROM items WHERE id=${(i % 1000) + 1}`,
  );
  await measure(
    "Bun SQL 100 rows",
    (i) => db`SELECT id,name,price FROM items WHERE id>${i % 900} LIMIT 100`,
  );
  await measure(
    "Bun SQL insert",
    (i) =>
      db`INSERT INTO items (id,name,price) VALUES (${1001 + i},${"n" + i},${i}) ON CONFLICT DO NOTHING`,
  );
} finally {
  await db.close();
  await server.stdin.end();
  await server.exited;
}
