import { expect, test } from "bun:test";
import { createPublicKey, verify } from "node:crypto";
import { statSync } from "node:fs";
import {
  SCRIPTS,
  expectFail,
  expectOk,
  readFile,
  removeTemp,
  runAsync,
  tempDir,
  writeFile,
} from "./helpers";

const token = "tako_enroll_" + "ab".repeat(32);

function fixture(root: string) {
  // Exercise the generated installer's existing-host path without system
  // privileges, changing host files, or contacting any hosted service.
  const source = readFile(SCRIPTS + "/install-tako-server.sh");
  const end = source.indexOf("# The membership proof needs");
  expect(end).toBeGreaterThan(0);
  writeFile(root + "/lib/installed-pairing.sha256", "");
  const input = [
    "id() { echo 0; }",
    'systemctl() { echo "$*" >> "' + root + '/calls"; }',
    "sha256sum() { return 0; }",
    source
      .slice(0, end)
      .replace('SERVICE_MANAGER="$(detect_service_manager)"', "SERVICE_MANAGER=systemd")
      .replaceAll("/usr/local/libexec/tako/", root + "/lib/")
      .replaceAll("/etc/systemd/system/", root + "/")
      .replaceAll("/etc/tako-console", root + "/credentials")
      .replace("install -d -o root -g root", "install -d"),
    "exit 92",
  ].join("\n");
  return (args: string[], url: string, envToken?: string) =>
    runAsync("sh", ["-s", "--", ...args], {
      input,
      env: { TAKO_ENROLL_TOKEN: envToken, TAKO_CONSOLE_URL: url, TAKO_RESTART_SERVICE: "1" },
    });
}

test("invalid, conflicting and insecure enrollment arguments fail without disclosing the token", async () => {
  const root = tempDir();
  try {
    const install = fixture(root);
    for (const result of [
      await install(["--token", token + "+"], "https://app.tako.sh"),
      await install(["--token", token], "https://app.tako.sh", token),
      await install(["--token=" + token], "http://example.org"),
      await install(["--token", token], "http://localhost:1234@example.org:1234"),
      await install(["--token"], "https://app.tako.sh"),
    ]) {
      expectFail(result);
      expect(result.stderr).toContain("error:");
      expect(result.stdout + result.stderr).not.toContain(token);
    }
  } finally {
    removeTemp(root);
  }
});

test.skipIf(process.platform !== "linux")(
  "one-line install and env enrollment sign with a host-local key and never persist the token",
  async () => {
    const root = tempDir();
    const requests: { path: string; headers: Headers; body: string }[] = [];
    let status = 204;
    const server = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      async fetch(req) {
        requests.push({
          path: new URL(req.url).pathname,
          headers: req.headers,
          body: await req.text(),
        });
        return new Response(null, { status });
      },
    });
    try {
      const install = fixture(root);
      const url = server.url.origin;
      const result = await install(["--token", token], url);
      expectOk(result);
      expect(result.stdout + result.stderr).not.toContain(token);
      expect(readFile(root + "/calls")).toContain("restart tako-console-report.timer");
      for (const file of [
        "credentials/key",
        "credentials/origin",
        "lib/console-report",
        "tako-console-report.service",
        "tako-console-report.timer",
      ]) {
        expect(readFile(root + "/" + file)).not.toContain(token);
      }
      const key = readFile(root + "/credentials/key");
      expect(statSync(root + "/credentials/key").mode & 0o077).toBe(0);
      const pub = createPublicKey(key);
      const verifyRequest = (headers: Headers, message: string) => {
        expect(headers.get("X-Tako-Key")).toBe(
          pub.export({ format: "der", type: "spki" }).toString("base64"),
        );
        expect(
          verify(
            "sha256",
            Buffer.from(message),
            pub,
            Buffer.from(headers.get("X-Tako-Signature") ?? "", "base64"),
          ),
        ).toBe(true);
      };
      const registration = requests[0];
      expect(registration.path).toBe("/api/servers/enroll");
      expect(registration.headers.get("Authorization")).toBe("Bearer " + token);
      verifyRequest(registration.headers, "tako-enroll-0\n" + token);
      expectOk(
        await runAsync("sh", [root + "/lib/console-report"], {
          env: { CREDENTIALS_DIRECTORY: root + "/credentials", LC_ALL: "C" },
        }),
      );
      const report = requests[1];
      expect(report.path).toBe("/api/metrics");
      expect(report.headers.get("Authorization")).toBeNull();
      expect(JSON.parse(report.body).memoryTotalBytes).toBeGreaterThan(0);
      verifyRequest(
        report.headers,
        "tako-metrics-0\n" + report.headers.get("X-Tako-Time") + "\n" + report.body,
      );
      status = 401;
      const denied = await install([], url, token);
      expectFail(denied);
      expect(denied.stderr).toContain("HTTP 401");
      expect(readFile(root + "/credentials/key")).toBe(key);
      status = 204;
      expectOk(await install([], url, token));
      expect(readFile(root + "/credentials/key")).not.toBe(key);
    } finally {
      server.stop(true);
      removeTemp(root);
    }
  },
  15000,
);
