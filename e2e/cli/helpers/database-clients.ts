// Run under tako run. Only emit query results, never binding credentials.
import { SQL } from "bun";
import { loadDb } from "../../../sdk/javascript/src/db";

const main = loadDb()["main"];
if (!main) throw new Error("no database is bound as main");
const db = new SQL(main.url);
async function fails(run: () => Promise<unknown>) {
  try {
    await run();
    return false;
  } catch {
    return true;
  }
}
const report: Record<string, unknown> = { protocol: new URL(main.url).protocol };
try {
  await db`CREATE TABLE IF NOT EXISTS users (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text UNIQUE NOT NULL, data bytea, score double precision)`;
  report["previousRows"] = (await db`SELECT count(*)::int AS n FROM users`)[0].n;
  const name = crypto.randomUUID();
  const [inserted] =
    await db`INSERT INTO users (name,data,score) VALUES (${name}, ${Buffer.from([1, 2, 3])}, ${1.5}) RETURNING id, data, score`;
  report["insert"] = Number(inserted.id) > 0;
  report["blob"] = Array.from(inserted.data);
  report["score"] = inserted.score;
  report["bigint"] = (await db`SELECT 9007199254740993::bigint AS n`)[0].n.toString();
  report["rollback"] = await fails(() =>
    db.begin(async (tx) => {
      await tx`INSERT INTO users(name) VALUES ('rolled-back')`;
      await tx`INSERT INTO users(name) VALUES (${name})`;
    }),
  );
  report["rolledBack"] = (
    await db`SELECT count(*)::int AS n FROM users WHERE name='rolled-back'`
  )[0].n;
  await db.begin(async (tx) => {
    await tx`INSERT INTO users(name) VALUES (${crypto.randomUUID()})`;
  });
  report["syntax"] = await fails(() => db.unsafe("SELEC 1"));
  report["privilege"] = await fails(() => db`CREATE ROLE forbidden`);
  report["file"] = await fails(() => db`SELECT pg_read_file('/etc/passwd')`);
  report["many"] = (await db`SELECT generate_series(1,5000)`).length;
  const invalid = new URL(main.url);
  invalid.password = "wrong";
  const other = new SQL(invalid.href);
  try {
    report["badToken"] = await fails(() => other`SELECT 1`);
  } finally {
    await other.close();
  }
  console.log(JSON.stringify(report));
} finally {
  await db.close();
}
