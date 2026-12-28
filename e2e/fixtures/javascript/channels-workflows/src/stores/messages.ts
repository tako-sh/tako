import { SQL } from "bun";
import { defineStore, tako } from "tako.sh";

let database: Promise<SQL> | undefined;

/** The `messages` database binding, created on first use. */
function db(): Promise<SQL> {
  database ??= (async () => {
    const binding = tako.db.messages;
    if (!binding) throw new Error("No database is bound as `messages`");
    const client = new SQL(binding.url);
    await client.unsafe(
      "CREATE TABLE IF NOT EXISTS messages (id SERIAL PRIMARY KEY, chat_id TEXT NOT NULL, message TEXT NOT NULL)",
    );
    return client;
  })().catch((error: unknown) => {
    database = undefined;
    throw error;
  });
  return database;
}

export async function appendMessage(chatId: string, message: string): Promise<void> {
  const sql = await db();
  await sql`INSERT INTO messages (chat_id,message) VALUES (${chatId},${message})`;
}

export default defineStore("messages", {
  paramsSchema: (t) => t.Object({ chat: t.Object({ id: t.String() }) }),
  auth: {
    verify: ({ header }) => (header?.value === "e2e" ? { subject: "e2e-user" } : false),
  },
  offline: { maxAgeMs: 60_000 },
  load: async ({ params, subject }) => {
    const sql = await db();
    const result =
      await sql`SELECT id,message FROM messages WHERE chat_id=${params.chat.id} ORDER BY id`;
    return {
      chatId: params.chat.id,
      subject,
      messages: result.map((row: { id: number; message: string }) => ({
        id: Number(row["id"]),
        message: String(row["message"]),
      })),
    };
  },
});
