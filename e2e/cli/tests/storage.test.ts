import { expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

test("local object storage accepts SDK signatures, persists objects and denies anonymous reads", async () => {
  const root = resolve(import.meta.dir, "../../..");
  const cli = process.env["TAKO_BIN"] ?? join(root, "target/debug/tako");
  const project = await mkdtemp(join(tmpdir(), "s3-run-"));
  try {
    await writeFile(
      join(project, "tako.toml"),
      'name = "s3-run"\nruntime = "bun"\n[envs.development]\nstorages = { uploads = "local" }\n',
    );
    const run = async (source: string) => {
      const script = `import {loadStorages} from ${JSON.stringify(join(root, "sdk/javascript/src/storage.ts"))};
        const {uploads} = loadStorages();
        const key = "nested/a b.txt";
        ${source}`;
      const child = Bun.spawn([cli, "run", "--", process.execPath, "-e", script], {
        cwd: project,
        env: { ...process.env, TAKO_HOME: join(project, ".home"), TAKO_TELEMETRY: "0" },
        stdout: "pipe",
        stderr: "pipe",
      });
      const [code, output, error] = await Promise.all([
        child.exited,
        new Response(child.stdout).text(),
        new Response(child.stderr).text(),
      ]);
      if (code !== 0) throw Error(error || output);
      return output.trim();
    };
    expect(
      await run(`
      const url = await uploads.createUploadUrl(key, {contentType:"text/plain"});
      const options = await fetch(url, {method:"OPTIONS"});
      const res = await fetch(url, {method:"PUT", body:"hello", headers:{"content-type":"text/plain"}});
      if (!res.ok) throw Error(await res.text());
      console.log(options.headers.get("access-control-allow-origin"));
    `),
    ).toBe("*");
    expect(
      await run(`
      const url = await uploads.createDownloadUrl(key);
      const res = await fetch(url);
      const anonymous = await fetch(url.split("?")[0]);
      console.log(anonymous.status, await res.text());
    `),
    ).toBe("403 hello");
  } finally {
    await rm(project, { recursive: true, force: true });
  }
});
