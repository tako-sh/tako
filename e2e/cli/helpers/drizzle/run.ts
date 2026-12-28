import { SQL } from "bun";
import { loadDb } from "../../../../sdk/javascript/src/db";
import { eq, sql } from "drizzle-orm";
import { drizzle } from "drizzle-orm/bun-sql";
import { migrate } from "drizzle-orm/bun-sql/migrator";
import { integer, pgTable, text, serial, boolean } from "drizzle-orm/pg-core";

const authors = pgTable("authors", {
  id: serial("id").primaryKey(),
  name: text("name").notNull(),
});
const posts = pgTable("posts", {
  id: serial("id").primaryKey(),
  authorId: integer("author_id")
    .notNull()
    .references(() => authors.id, { onDelete: "cascade" }),
  title: text("title").notNull(),
  published: boolean("published").notNull().default(false),
});

const client = new SQL(loadDb()["drizzle"]!.url);
const db = drizzle(client);
await migrate(db, { migrationsFolder: new URL("./migrations", import.meta.url).pathname });

const [author] = await db.insert(authors).values({ name: "Ada" }).returning();
await db.insert(posts).values([
  { authorId: author!.id, title: "Engines", published: true },
  { authorId: author!.id, title: "Notes" },
]);
const published = await db.select().from(posts).where(eq(posts.published, true));
const applied = await client.unsafe("SELECT count(*)::int AS n FROM drizzle.__drizzle_migrations");
await db
  .transaction(async (tx) => {
    await tx.insert(posts).values({ authorId: author!.id, title: "Draft" });
    tx.rollback();
  })
  .catch(() => {});
const total = await db.select({ n: sql<number>`count(*)::int` }).from(posts);
// Foreign keys are enforced, so deleting the author cascades.
await db.delete(authors).where(eq(authors.id, author!.id));
const orphans = await db.select({ n: sql<number>`count(*)::int` }).from(posts);

console.log(
  JSON.stringify({
    published: published.map((post) => post.title),
    migrations: Number(applied[0]?.["n"]),
    total: total[0]?.n,
    afterCascade: orphans[0]?.n,
  }),
);
await client.close();
