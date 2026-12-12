import ping from "./src/workflows/ping";

export default async function fetch(req: Request): Promise<Response> {
  if (req.method === "POST" && new URL(req.url).pathname === "/ping") {
    const id = await ping.enqueue({ value: await req.text() });
    return Response.json(await ping.result(id, { timeout: "30s" }));
  }
  return new Response("ok");
}
