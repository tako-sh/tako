import { startBunServer } from "../bun-server";
import type { EntrypointOptions } from "../create-entrypoint";
import { startBunWorker } from "../bun-worker";
import { initBootstrapFromFd, readBootstrapData } from "../secrets-fd";
import { initServerRuntime } from "../init";
import type { ModuleLoader } from "../module-loaders";

export interface BunReleaseOptions extends EntrypointOptions {
  workflows: readonly ModuleLoader[];
  networkHandlers: readonly ModuleLoader[];
  hook?: () => Promise<{ default?: unknown }>;
}

/** Called by the generated entry module in the standalone executable. */
export async function startBunRelease(options: BunReleaseOptions): Promise<void> {
  switch (process.env["TAKO_RELEASE_ROLE"]) {
    case "http":
      startBunServer({
        ...options,
        networkModules: { handlers: options.networkHandlers, workflows: options.workflows },
      });
      return;
    case "worker":
      await startBunWorker({ modules: options.workflows });
      return;
    case "hook": {
      if (!options.hook) throw new Error("This release has no JavaScript release hook");
      initBootstrapFromFd(readBootstrapData);
      initServerRuntime();
      const { default: hook } = await options.hook();
      if (typeof hook !== "function") {
        throw new Error("The Tako release hook must default-export a function");
      }
      await hook(...process.argv.slice(2));
      return;
    }
    default:
      throw new Error("TAKO_RELEASE_ROLE must select http, worker, or hook");
  }
}
