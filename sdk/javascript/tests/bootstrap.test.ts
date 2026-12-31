import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import {
  bootstrapEnvData,
  getInternalToken,
  getStorageBindings,
  initBootstrap,
  injectBootstrap,
  loadSecrets,
} from "../src/tako/secrets";

const original = { API_KEY: process.env.API_KEY, DATABASE_URL: process.env.DATABASE_URL };
afterEach(() => {
  for (const [key, value] of Object.entries(original)) {
    if (value === undefined) delete process.env[key];
    else process.env[key] = value;
  }
});

describe("initBootstrap", () => {
  beforeEach(() => {
    // Reset the module-level store between tests.
    injectBootstrap({ token: null, secretNames: [] });
  });

  test("parses envelope and exposes token + secrets", () => {
    const envelope = JSON.stringify({
      token: "tok-abc",
      secretNames: ["DATABASE_URL", "API_KEY"],
      storages: {
        uploads: {
          provider: "s3",
          bucket: "app-uploads",
          endpoint: "https://abc.r2.cloudflarestorage.com",
          region: "auto",
          access_key_id: "key-id",
          secret_access_key: "secret",
        },
      },
    });

    process.env.DATABASE_URL = "postgresql://x";
    process.env.API_KEY = "sk-123";
    initBootstrap(envelope);

    expect(getInternalToken()).toBe("tok-abc");
    const secrets = loadSecrets();
    expect(secrets["DATABASE_URL"]).toBe("postgresql://x");
    expect(secrets["API_KEY"]).toBe("sk-123");
    expect(secrets["PATH"]).toBeUndefined();
    expect(JSON.stringify(secrets)).toBe('"[REDACTED]"');
    expect({ ...secrets }).toEqual({});
    expect(bootstrapEnvData()).not.toContain("sk-123");
    expect(getStorageBindings()["uploads"]).toMatchObject({ bucket: "app-uploads" });
  });

  test("empty envelope (no Tako metadata) leaves store empty", () => {
    initBootstrap(null);

    expect(getInternalToken()).toBeNull();
    const secrets = loadSecrets();
    expect(secrets["ANY"]).toBeUndefined();
  });

  test("envelope with empty secrets still has token", () => {
    const envelope = JSON.stringify({ token: "only-token", secretNames: [] });

    initBootstrap(envelope);

    expect(getInternalToken()).toBe("only-token");
  });

  test("reads container bootstrap data from env once", () => {
    process.env.API_KEY = "secret";
    const envelope = JSON.stringify({ token: "tok-env", secretNames: ["API_KEY"] });
    process.env.TAKO_BOOTSTRAP_DATA = envelope;

    initBootstrap();

    expect(getInternalToken()).toBe("tok-env");
    expect(loadSecrets()["API_KEY"]).toBe("secret");
    const child = Bun.spawnSync(
      [
        process.execPath,
        "-e",
        "console.log(JSON.stringify([process.env.API_KEY, process.env.TAKO_BOOTSTRAP_DATA]))",
      ],
      { env: process.env },
    );
    expect(JSON.parse(child.stdout.toString())).toEqual(["secret", null]);
    expect(process.env.TAKO_BOOTSTRAP_DATA).toBeUndefined();
  });
});

describe("mounted container bootstrap", () => {
  const marker = "file:/run/tako-bootstrap.json";

  test("only the fixed marker reads a file and replacement clears its origin", () => {
    const read = spyOn(process.getBuiltinModule("node:fs"), "readFileSync").mockReturnValue(
      JSON.stringify({ token: "mounted", secretNames: ["API_KEY"] }),
    );
    try {
      for (const data of ["file:/tmp/bootstrap.json", marker + " ", marker + ".bak"]) {
        expect(() => injectBootstrap(data)).toThrow("invalid bootstrap JSON");
      }
      expect(read).not.toHaveBeenCalled();
      process.env.API_KEY = "value";
      process.env.TAKO_BOOTSTRAP_DATA = marker;
      initBootstrap();
      expect(getInternalToken()).toBe("mounted");
      expect(loadSecrets()["API_KEY"]).toBe("value");
      expect(process.env.TAKO_BOOTSTRAP_DATA).toBeUndefined();
      expect(bootstrapEnvData()).toBe(marker);
      expect(read).toHaveBeenCalledTimes(1);
      expect(read).toHaveBeenCalledWith("/run/tako-bootstrap.json", "utf8");

      injectBootstrap(JSON.stringify({ token: "inline", secretNames: [] }));
      expect(JSON.parse(bootstrapEnvData()!).token).toBe("inline");
    } finally {
      read.mockRestore();
      injectBootstrap({ token: null, secretNames: [] });
    }
  });

  test("a mounted envelope is parsed as JSON exactly once", () => {
    const read = spyOn(process.getBuiltinModule("node:fs"), "readFileSync").mockReturnValue(marker);
    try {
      expect(() => injectBootstrap(marker)).toThrow("invalid bootstrap JSON");
      expect(read).toHaveBeenCalledTimes(1);
    } finally {
      read.mockRestore();
    }
  });

  for (const entry of ["direct import", "Bun release hook"]) {
    test(`${entry} consumes mounted bindings once before use`, async () => {
      const index = new URL("../src/index.ts", import.meta.url).pathname;
      const release = new URL("../src/tako/entrypoints/bun-release.ts", import.meta.url).pathname;
      const script = `
        const fs = process.getBuiltinModule("node:fs");
        const original = fs.readFileSync;
        let reads = 0;
        fs.readFileSync = (path, ...rest) => {
          if (path !== "/run/tako-bootstrap.json") return original(path, ...rest);
          if (process.env.TAKO_BOOTSTRAP_DATA) throw new Error("unconsumed marker");
          reads++;
          return JSON.stringify({
            token: "token", secretNames: ["KEY"],
            storages: { files: {
              provider: "s3", bucket: "files", region: "auto",
              endpoint: "https://example.r2.cloudflarestorage.com",
              access_key_id: "example", secret_access_key: "x".repeat(150000)
            } },
            databases: { main: { url: "http://127.0.0.1:1234", authToken: "db" } },
          });
        };
        async function check() {
          const { tako } = await import(${JSON.stringify(index)});
          console.log(JSON.stringify([tako.secrets.KEY.length, tako.db.main.url, reads]));
        }
        if (${entry === "Bun release hook"}) {
          const { startBunRelease } = await import(${JSON.stringify(release)});
          await startBunRelease({ workflows: [], networkHandlers: [], hook: async () => {
            if (reads !== 1) throw new Error("hook loaded before bootstrap");
            return { default: check };
          } });
        } else {
          await check();
        }
      `;
      const child = Bun.spawn([process.execPath, "-e", script], {
        env: {
          ...process.env,
          KEY: "test",
          TAKO_BOOTSTRAP_DATA: marker,
          TAKO_RELEASE_ROLE: "hook",
        },
        stdout: "pipe",
        stderr: "pipe",
      });
      const [code, out, err] = await Promise.all([
        child.exited,
        new Response(child.stdout).text(),
        new Response(child.stderr).text(),
      ]);
      expect(err).toBe("");
      expect(code).toBe(0);
      expect(JSON.parse(out)).toEqual([
        4,
        "postgresql://tako:db@127.0.0.1:1234/tako?sslmode=disable",
        1,
      ]);
    });
  }
});
