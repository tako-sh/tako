import { createEntrypoint, type EntrypointOptions } from "./create-entrypoint";
import { installConsoleBridge } from "./console-bridge";
import { installErrorHooks } from "./error-hooks";
import { installStdioBridge } from "./stdio-bridge";
import { initBootstrap } from "./secrets";
import { createGracefulShutdown } from "./shutdown";

export function startBunServer(options?: EntrypointOptions): void {
  installStdioBridge("app");
  installErrorHooks("app");
  installConsoleBridge("app");
  const containerHttp = initBootstrap();
  const { run, host, port, setDraining } = createEntrypoint({
    ...options,
    containerHttp,
  });

  let server: ReturnType<typeof Bun.serve> | undefined;

  void run((handleRequest) => {
    server = Bun.serve({ hostname: host, port, fetch: handleRequest });
    return server.port;
  });

  process.on(
    "SIGTERM",
    createGracefulShutdown({
      setDraining,
      stopServer: () => server?.stop(),
      forceClose: () => void server?.stop(true),
    }),
  );
}
