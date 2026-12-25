import { expect, test } from "bun:test";
import { mkdtemp, realpath, rm, readdir, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { networkFixture } from "../helpers/network";
import { TakoTerminal, run } from "../helpers/terminal";

async function consoleFixture() {
  const cwd = await realpath(await mkdtemp(join(tmpdir(), "tako-managed-")));
  const home = join(cwd, "home");
  const networkId = networkFixture(home, { edge: { host: "192.0.2.10" } });
  const token = crypto.randomUUID();
  const device = crypto.randomUUID();
  let scope = "";
  let revoked = false;
  const uploads: unknown[] = [];
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(request) {
      const { pathname } = new URL(request.url);
      if (pathname === "/api/auth/device/code") {
        const input = (await request.json()) as { scope: string };
        scope = input.scope;
        return Response.json({
          user_code: "ABCD2345",
          device_code: device,
          interval: 1,
          expires_in: 20,
          verification_uri_complete: "https://untrusted.invalid/",
        });
      }
      if (pathname === "/api/auth/device/token") {
        const input = (await request.json()) as { device_code: string };
        if (input.device_code !== device) return new Response(null, { status: 400 });
        return Response.json({ access_token: token, scope });
      }
      if (revoked || request.headers.get("Authorization") !== "Bearer " + token)
        return new Response(null, { status: 401 });
      if (pathname === "/api/cli/workspaces")
        return Response.json({
          workspaces: [{ id: "studio", name: "Studio", slug: "studio-s2X5n", role: "owner" }],
          nextOffset: null,
        });
      if (pathname === "/api/cli/logout") {
        revoked = true;
        return new Response(null, { status: 204 });
      }
      if (pathname === "/api/cli/inventory") {
        if (request.method === "GET") return Response.json({ email: "mika@example.com" });
        if (request.method === "POST") uploads.push(await request.json());
        return new Response(null, { status: 204 });
      }
      return new Response(null, { status: 404 });
    },
  });
  return {
    options: {
      cwd,
      env: { TAKO_HOME: home, TAKO_CONSOLE_URL: server.url.origin, TAKO_TELEMETRY: "0" },
    },
    home,
    token,
    device,
    networkId,
    uploads,
    scope: () => scope,
    revoked: () => revoked,
    async close() {
      await server.stop(true);
      await rm(cwd, { recursive: true, force: true });
    },
  };
}

test("unattended login never shares inventory and logout revokes the private, origin-bound session", async () => {
  const fixture = await consoleFixture();
  try {
    const { options, token, device, home } = fixture;
    const login = await run(["--ci", "auth", "login"], options);
    expect(login.exitCode).toBe(0);
    expect(login.screen).toContain("ABCD-2345");
    expect(login.screen).not.toContain("untrusted.invalid");
    expect(login.screen).not.toContain(token);
    expect(login.screen).not.toContain(device);
    expect(fixture.scope()).toBe("workspaces:read");
    expect(fixture.uploads).toHaveLength(0);
    const dir = join(home, "console");
    const files = await readdir(dir);
    expect(files).toHaveLength(1);
    expect((await stat(join(dir, files[0]))).mode & 0o777).toBe(0o600);
    expect((await run(["auth", "status"], options)).screen).toContain("Studio");
    const other = {
      cwd: options.cwd,
      env: { ...options.env, TAKO_CONSOLE_URL: "https://other.invalid" },
    };
    expect((await run(["auth", "status"], other)).screen).toContain("Signed out");
    expect((await run(["auth", "logout"], options)).exitCode).toBe(0);
    expect(fixture.revoked()).toBe(true);
    expect(await readdir(dir)).toHaveLength(0);
  } finally {
    await fixture.close();
  }
}, 15000);

for (const allow of [true, false]) {
  test(
    "cached preview requires local approval after displaying the receiving account: " +
      (allow ? "accept" : "decline"),
    async () => {
      const fixture = await consoleFixture();
      const term = TakoTerminal.spawn({
        ...fixture.options,
        cols: 160,
        args: ["auth", "login", "--cached", "--no-browser"],
      });
      try {
        await term.waitForText("Send a preview");
        expect(term.screenText()).toContain("mika@example.com");
        expect(fixture.uploads).toHaveLength(0);
        term.write(allow ? "y" : "n");
        expect(await term.waitForExit()).toBe(0);
        expect(fixture.uploads).toEqual(
          allow
            ? [
                {
                  version: 0,
                  networkId: fixture.networkId,
                  servers: [{ name: "edge", id: expect.stringMatching(/^[a-f0-9]{64}$/) }],
                  resources: [],
                },
              ]
            : [],
        );
      } finally {
        await term.close();
        await fixture.close();
      }
    },
    15000,
  );
}
