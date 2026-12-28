// PostgreSQL clients need a TCP endpoint synchronously, including during module
// initialization. Listen in a worker so waiting for its ephemeral port cannot
// block the event loop that binds it. Neither tokens nor SQL are interpreted.
const RELAY = `
  const net = require("node:net");
  const { port, path } = require("node:worker_threads").workerData;
  const ready = (value) => {
    Atomics.store(port, 0, value);
    Atomics.notify(port, 0);
  };
  const server = net.createServer((client) => {
    const socket = net.connect(path);
    const close = () => { client.destroy(); socket.destroy(); };
    client.on("error", close).on("close", close);
    socket.on("error", close).on("close", close);
    client.pipe(socket).pipe(client);
  });
  server.on("error", () => ready(-1));
  server.listen(0, "127.0.0.1", () => ready(server.address().port));
`;

let endpoint: string | undefined;

/** @internal */
export function databaseUrl(url: string): string {
  if (url !== "unix:///run/tako/db.sock") return url;
  return (endpoint ??= listen("/run/tako/db.sock"));
}

/** @internal */
export function listen(path: string): string {
  const { Worker } = process.getBuiltinModule("node:worker_threads");
  const port = new Int32Array(new SharedArrayBuffer(4));
  const worker = new Worker(RELAY, {
    eval: true,
    workerData: { port, path },
    execArgv: [],
    env: {},
  });
  worker.unref();
  Atomics.wait(port, 0, 0, 5000);
  const bound = Atomics.load(port, 0);
  if (bound <= 0) {
    void worker.terminate();
    throw new Error("Tako: could not open the local database connection");
  }
  return `http://127.0.0.1:${bound}`;
}
