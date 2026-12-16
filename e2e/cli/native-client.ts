#!/usr/bin/env bun
/// Offline native CLI checks. Run with the built CLI path as the sole argument.
import {
  chmodSync,
  existsSync,
  linkSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  symlinkSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const binary = realpathSync(process.argv[2]!);
const root = mkdtempSync(join(tmpdir(), "tako-native-client-"));

try {
  const home = join(root, "owner");
  mkdirSync(home, { mode: 0o700 });

  function fail(message: string): never {
    throw new Error(message);
  }

  function run(...args: string[]): string {
    return runIn(home, true, ...args).stdout;
  }

  function runIn(
    directory: string,
    ok: boolean,
    ...args: string[]
  ): { stdout: string; stderr: string; exitCode: number } {
    const proc = Bun.spawnSync({
      cmd: [binary, "--ci", "--json", ...args],
      cwd: root,
      env: { ...process.env, TAKO_HOME: directory },
      stdout: "pipe",
      stderr: "pipe",
      timeout: 20_000,
    });
    const status = proc.exitCode ?? -1;
    const stdout = proc.stdout.toString();
    const stderr = proc.stderr.toString();
    if ((status === 0) !== ok) {
      fail(JSON.stringify([args, status, stdout, stderr]));
    }
    return { stdout, stderr, exitCode: status };
  }

  function files(dir: string, prefix = ""): string[] {
    if (!existsSync(dir)) return [];
    const result: string[] = [];
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        result.push(...files(full, relative));
      } else if (entry.isFile()) {
        result.push(relative);
      }
    }
    return result.sort();
  }

  function profilesUnder(base: string): string[] {
    return files(base).filter((relative) =>
      /^networks\/[^/]+\/[^/]+\/profile\.json$/.test(relative),
    );
  }

  function tree(): Record<string, string> {
    const result: Record<string, string> = {};
    for (const relative of files(home)) {
      result[relative] = readFileSync(join(home, relative)).toString("base64");
    }
    return result;
  }

  run("network", "create", "office");
  const saved = profilesUnder(home)
    .map((relative) => join(home, relative))
    .filter((path) => path.includes("/networks/"));
  if (saved.length === 0) fail("missing network profile");
  const profilePath = saved.sort()[0]!;
  const profile = JSON.parse(readFileSync(profilePath, "utf8"));
  const keyPath = files(home)
    .filter((relative) => /^network-keys\/[^/]+\.json$/.test(relative))
    .map((relative) => join(home, relative))
    .sort()[0];
  if (!keyPath) fail("missing network keys");
  const keys = JSON.parse(readFileSync(keyPath, "utf8"));
  const exported = join(root, "public.json");
  run("network", "export", "office", "--output", exported);
  if (!Bun.deepEquals(JSON.parse(readFileSync(exported, "utf8")), profile)) {
    fail("exported profile differs from saved profile");
  }
  const exportedText = readFileSync(exported, "utf8");
  for (const field of [
    "wg_private_key",
    "ssh_private_key",
    "encryption_private_key",
  ]) {
    if (exportedText.includes(field)) fail(`export leaked ${field}`);
    if (exportedText.includes(keys[field])) fail(`export leaked ${field} value`);
  }
  run("network", "import", exported);
  const listed = run("network", "list");
  if (
    !listed.includes("office") ||
    !listed.includes(profile.snapshot.network.id)
  ) {
    fail("imported network missing from list");
  }
  const foreign = join(root, "foreign");
  mkdirSync(foreign, { mode: 0o700 });
  runIn(foreign, false, "network", "import", exported);
  if (profilesUnder(foreign).length > 0) {
    fail("foreign import created a profile");
  }
  let before = tree();
  const request = join(root, "request.json");
  for (const args of [
    ["network", "create", "dry"],
    ["network", "request", "--name", "laptop", "--output", request],
    ["network", "export", "office", "--output", join(root, "dry-export.json")],
    ["network", "import", exported],
    ["connect", "office"],
    ["disconnect", "office"],
  ]) {
    run("--dry-run", ...args);
    if (JSON.stringify(tree()) !== JSON.stringify(before)) {
      fail(`dry run changed state: ${JSON.stringify(args)}`);
    }
  }
  if (existsSync(request) || existsSync(join(root, "dry-export.json"))) {
    fail("dry run wrote output");
  }
  run("network", "request", "--name", "laptop", "--output", request);
  const publicRequest = JSON.parse(readFileSync(request, "utf8"));
  const requestKeys = join(
    home,
    "network-keys",
    `${publicRequest.request_id}.json`,
  );
  if (!existsSync(requestKeys)) fail("request keys missing");
  const requestText = readFileSync(request, "utf8");
  if (
    requestText.includes("PRIVATE KEY") ||
    requestText.includes("wg_private_key")
  ) {
    fail("request leaked private keys");
  }
  before = tree();
  runIn(home, false, "network", "request", "--name", "laptop", "--output", request);
  if (JSON.stringify(tree()) !== JSON.stringify(before)) {
    fail("duplicate request changed state");
  }
  runIn(home, false, "network", "export", "office", "--output", exported);
  for (const hard of [false, true]) {
    const linkedProfile = join(
      root,
      hard ? "hard-profile.json" : "symlink-profile.json",
    );
    if (hard) {
      linkSync(exported, linkedProfile);
    } else {
      symlinkSync(exported, linkedProfile);
    }
    runIn(home, false, "network", "import", linkedProfile, "--dry-run");
    unlinkSync(linkedProfile);
  }
  const linkedDirectory = join(root, "linked-directory");
  symlinkSync(home, linkedDirectory);
  runIn(
    linkedDirectory,
    false,
    "network",
    "request",
    "--name",
    "linked",
    "--output",
    join(root, "linked-request.json"),
  );
  if (existsSync(join(root, "linked-request.json"))) {
    fail("symlinked home wrote request");
  }
  const originalKeys = readFileSync(keyPath);
  for (const link of ["symlink", "hardlink"]) {
    unlinkSync(keyPath);
    const other = join(root, `${link}-keys.json`);
    writeFileSync(other, originalKeys);
    chmodSync(other, 0o600);
    if (link === "symlink") {
      symlinkSync(other, keyPath);
    } else {
      linkSync(other, keyPath);
    }
    runIn(
      home,
      false,
      "network",
      "export",
      "office",
      "--output",
      join(root, `${link}.json`),
    );
    if (!readFileSync(other).equals(originalKeys)) {
      fail(`${link} key target changed`);
    }
  }
  unlinkSync(keyPath);
  writeFileSync(keyPath, originalKeys);
  chmodSync(keyPath, 0o600);
  const badProject = join(root, "tako.toml");
  writeFileSync(badProject, "not valid toml [");
  for (const args of [["connect"], ["ssh", "edge"]]) {
    runIn(home, false, "--dry-run", ...args);
    runIn(
      home,
      false,
      "--dry-run",
      "--config",
      join(root, "missing.toml"),
      ...args,
    );
  }
  unlinkSync(badProject);
  const config = join(home, "networks", "identities.json");
  writeFileSync(config, "not valid json [");
  runIn(home, false, "network", "list");
  console.log(
    "PASS native create/request/export/import/list/dry-run, own-key transfer, key links, corrupt config",
  );
} finally {
  rmSync(root, { recursive: true, force: true });
}
