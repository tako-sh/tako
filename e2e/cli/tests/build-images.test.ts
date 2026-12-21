import { expect, test } from "bun:test";
import {
  existsSync,
  chmodSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const tako =
  process.env["TAKO_BIN"] ??
  resolve(import.meta.dirname, "..", "..", "..", "target", "debug", "tako");

test("build publishes the staged recipe without loading or forwarding client credentials", () => {
  const root = mkdtempSync(join(tmpdir(), "tako-build-"));
  try {
    const project = join(root, "project");
    mkdirSync(project);
    writeFileSync(join(project, "tako.toml"), "runtime='go'\n[build]\ninclude=['ignored.txt']\n");
    writeFileSync(join(project, "main.go"), "package main\nfunc main() {}\n");
    writeFileSync(join(project, ".gitignore"), "ignored.txt\n");
    writeFileSync(join(project, "ignored.txt"), "selected input");
    writeFileSync(join(project, ".env"), "SECRET=hidden");
    writeFileSync(join(project, ".npmrc"), "credentials");
    const files = readdirSync(project);
    const docker = join(root, "docker");
    const digest = "sha256:" + "a".repeat(64);
    writeFileSync(
      docker,
      `#!/bin/sh
set -e
touch "$HOME/engine-invoked"
test "$1 $2 $3" = "buildx build --output"
test "$BUILDX_BUILDER" = "fixture"
test "$4" = "type=registry,oci-mediatypes=true,compression=zstd,compression-level=3,force-compression=true"
test -z "$TAKO_CLIENT_IDENTITY" 2>/dev/null || exit 1
test -z "$CI_SECRET" 2>/dev/null || exit 1
test -f ignored.txt
test ! -e .env
test ! -e .npmrc
while [ "$#" -gt 0 ]; do
  case "$1" in
    --metadata-file) metadata="$2"; shift ;;
    --file) grep -q 'FROM golang:' "$2"; grep -q 'COPY --from=build' "$2"; shift ;;
    --tag) test "$2" = "ghcr.io/team/test:ci"; shift ;;
    --platform) test "$2" = "linux/amd64,linux/arm64"; shift ;;
  esac
  shift
done
echo '{"containerimage.digest":"${digest}"}' > "$metadata"
`,
    );
    chmodSync(docker, 0o755);
    const args = [tako, "build", "--push", "ghcr.io/team/test:ci", "--ci", "--json"];
    const options = {
      cwd: project,
      env: {
        HOME: root,
        TAKO_BUILDER: "docker",
        BUILDX_BUILDER: "fixture",
        PATH: root + ":/usr/bin:/bin",
        TAKO_CLIENT_IDENTITY: "intentionally-invalid",
        CI_SECRET: "must-stay-on-client",
      },
    };
    const preview = Bun.spawnSync([...args, "--dry-run"], options);
    expect(preview.exitCode).not.toBe(0);
    expect(preview.stdout.toString() + preview.stderr.toString()).toContain(
      "does not support --dry-run",
    );
    expect(existsSync(join(root, "engine-invoked"))).toBe(false);
    expect(readdirSync(project)).toEqual(files);
    const result = Bun.spawnSync(args, options);
    expect(result.exitCode, result.stderr.toString()).toBe(0);
    expect(JSON.parse(result.stdout.toString())).toEqual({ image: "ghcr.io/team/test@" + digest });
    expect(readdirSync(project)).toEqual(files);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
