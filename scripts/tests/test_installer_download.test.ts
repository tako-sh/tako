import { describe, expect, test } from "bun:test";
import { createServer } from "node:http";
import { join } from "node:path";
import { readFile, runAsync, SCRIPTS, removeTemp, tempDir } from "./helpers.ts";

const archive = Buffer.from("verified archive contents");

async function checkRetry(legacyCurl: boolean): Promise<void> {
  const attempts: string[] = [];
  const server = createServer((request, response) => {
    attempts.push(request.url ?? "");
    if (legacyCurl && attempts.length === 1) {
      response.statusCode = 503;
      response.end();
      return;
    }
    response.statusCode = 200;
    response.setHeader("Content-Length", String(archive.length));
    if (attempts.length === 1) {
      response.write("partial");
      response.socket?.resetAndDestroy();
      return;
    }
    response.end(archive);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("no server address");

  const directory = tempDir();
  try {
    const source = readFile(join(SCRIPTS, "install-tako-server.sh"));
    let functions = source.slice(
      source.indexOf("github_auth_header() {"),
      source.indexOf("is_enabled() {"),
    );
    expect(functions.length).toBeGreaterThan(0);
    if (legacyCurl) {
      functions += `
curl() {
  for arg do [ "$arg" != --retry-all-errors ] || return 2; done
  command curl "$@"
}
`;
    }
    const destination = join(directory, "archive");
    const script = `need_cmd() { command -v "$1" >/dev/null; }
${functions}
download_file "$1" "$2"`;
    const result = await runAsync(
      "sh",
      ["-ec", script, "sh", `http://127.0.0.1:${address.port}/archive`, destination],
      { env: { no_proxy: "127.0.0.1" }, timeout: 15_000 },
    );
    expect(result.status, result.stderr).toBe(0);
    expect(attempts).toEqual(["/archive", "/archive"]);
    expect(readFile(destination)).toBe(archive.toString());
  } finally {
    server.close();
    removeTemp(directory);
  }
}

describe("InstallerDownloadTests", () => {
  test("reset restarts download without retaining partial archive", async () => {
    await checkRetry(false);
  });

  test("older curl can retry transient HTTP error", async () => {
    await checkRetry(true);
  });
});
