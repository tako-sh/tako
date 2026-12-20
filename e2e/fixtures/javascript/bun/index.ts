import { tako } from "tako.sh";

declare module "tako.sh" {
  interface TakoSecrets {
    readonly FIXTURE_BINDING: string;
  }
}

const fixtureBinding = tako.secrets.FIXTURE_BINDING;

async function fetch(request: Request) {
  const url = new URL(request.url);
  if (url.pathname === "/api/secret") {
    return Response.json({ has_secret: fixtureBinding === "available-at-import" });
  }
  if (url.pathname === "/hook-check") {
    return new Response(await Bun.file(`${process.env.TAKO_DATA_DIR}/migration.txt`).text());
  }
  if (url.pathname === "/release-check") {
    return new Response(await Bun.file("migrations/input.txt").text());
  }
  if (url.pathname === "/cache" && request.method === "POST") {
    const key = crypto.randomUUID();
    await tako.cache.put(key, { version: 1 }, { ttl: 60_000 });
    await tako.cache.put(key, 2, { ttl: 60_000, shared: true });
    const hit = await tako.cache.get<{ version: number }>(key);
    await tako.cache.delete(key);
    const shared = await tako.cache.get<number>(key, { shared: true });
    await tako.cache.delete(key, { shared: true });
    return Response.json({
      ok:
        hit?.version === 1 &&
        shared === 2 &&
        (await tako.cache.get(key)) === undefined &&
        (await tako.cache.get(key, { shared: true })) === undefined,
    });
  }
  if (url.pathname === "/") {
    return new Response("<!doctype html><html><body><h1>Tako app</h1></body></html>", {
      headers: {
        "content-type": "text/html; charset=utf-8",
      },
    });
  }

  return new Response("Not Found", { status: 404 });
}

export default Object.assign(fetch, {
  async ready() {
    if (fixtureBinding !== "available-at-import") throw new Error("missing fixture binding");
    const input = await Bun.file("migrations/input.txt").text();
    if (input.trim() === "fail-ready") throw new Error("fixture readiness failed");
    tako.logger.info("Bun image fixture ready");
  },
});
