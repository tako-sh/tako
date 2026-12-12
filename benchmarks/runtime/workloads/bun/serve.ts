// Keep the wall clock in integer nanoseconds when serializing to stdout.
const origin = BigInt(Math.round(performance.timeOrigin * 1_000_000));
const now = () => origin + BigInt(Math.round(performance.now() * 1_000_000));

export function serve(handler: (req: Request) => Response | Promise<Response>) {
  const { LISTEN_UNIX, HOST, PORT } = process.env;
  let first = true;
  const fetch = (req: Request) => {
    if (first && req.method === "GET") {
      first = false;
      console.log(`{"first_request_ns":${now()}}`);
    }
    return handler(req);
  };
  const server = LISTEN_UNIX
    ? Bun.serve({ unix: LISTEN_UNIX, fetch })
    : Bun.serve({ hostname: HOST || "0.0.0.0", port: Number(PORT || 3000), fetch });
  process.once("SIGTERM", async () => {
    await server.stop(false);
    process.exit(0);
  });
  console.log(`{"ready_ns":${now()},"pid":${process.pid}}`);
}
