import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import {
  expectFail,
  expectOk,
  readFile,
  removeTemp,
  ROOT,
  run,
  SCRIPTS,
  tempDir,
  writeExecutable,
  writeFile,
} from "./helpers.ts";

function dedent(text: string): string {
  const lines = text.split("\n");
  const indents = lines
    .filter((line) => line.trim().length > 0)
    .map((line) => line.match(/^[ \t]*/)?.[0].length ?? 0);
  const prefix = Math.min(...indents);
  return lines.map((line) => line.slice(prefix)).join("\n");
}

function sha256(data: Uint8Array | string): string {
  return createHash("sha256").update(data).digest("hex");
}

describe("ReleaseSourceTests", () => {
  test("only successful master push artifacts can be signed", () => {
    const workflow = readFile(join(ROOT, ".github/workflows/release.yml"));
    const step = workflow.split("      - name: Verify CI build\n")[1].split("\n  sign-darwin:")[0];
    const script = dedent(step.split("        run: |\n")[1]);
    const repo = "tako-sh/tako";
    const sha = "a".repeat(40);
    const baseBuild = {
      id: 17,
      event: "push",
      head_branch: "master",
      head_sha: sha,
      head_repository: { full_name: repo },
      status: "completed",
      conclusion: "success",
    };
    const mockApi = `
gh() {
  case "$*" in
    "api --method GET repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs "*)
      printf '%s\\n' "$TEST_RUNS" ;;
    "api --paginate repos/$GITHUB_REPOSITORY/actions/runs/17/jobs "*) echo success ;;
    *) return 1 ;;
  esac
}
`;
    const cases: Array<[string, Record<string, unknown>, string, string, boolean]> = [
      ["push", {}, "17", "refs/heads/master", true],
      ["manual", {}, "", "refs/heads/master", true],
      ["fork", { head_repository: { full_name: "fork/tako" } }, "", "refs/heads/master", false],
      ["PR", { event: "pull_request" }, "", "refs/heads/master", false],
      ["feature build", { head_branch: "feature" }, "", "refs/heads/master", false],
      ["wrong commit", { head_sha: "b".repeat(40) }, "", "refs/heads/master", false],
      ["unsuccessful CI", { conclusion: "failure" }, "", "refs/heads/master", false],
      ["different triggering run", { id: 18 }, "17", "refs/heads/master", false],
      ["manual branch", {}, "", "refs/heads/feature", false],
      ["manual case variant", {}, "", "refs/heads/Master", false],
      ["manual tag", {}, "", "refs/tags/master", false],
    ];
    for (const [name, change, requested, ref, accepted] of cases) {
      const tmp = tempDir();
      try {
        const output = join(tmp, "outputs");
        const result = run("bash", [], {
          input: mockApi + script,
          env: {
            GITHUB_REPOSITORY: repo,
            RELEASE_SHA: sha,
            GITHUB_REF: ref,
            GITHUB_EVENT_NAME: requested ? "workflow_run" : "workflow_dispatch",
            REQUESTED_RUN_ID: requested,
            GITHUB_OUTPUT: output,
            TEST_RUNS: JSON.stringify({ workflow_runs: [{ ...baseBuild, ...change }] }),
          },
          timeout: 5000,
        });
        expect(result.status === 0, `${name}: ${result.stderr}`).toBe(accepted);
        if (accepted) {
          expect(readFile(output).split("\n").filter(Boolean)).toEqual([
            "run_id=17",
            "binaries=true",
          ]);
        } else {
          expect(existsSync(output)).toBe(false);
        }
      } finally {
        removeTemp(tmp);
      }
    }
  });
});

describe("InstallerTests", () => {
  test("installs macos bundle for each architecture", () => {
    for (const [machine, arch] of [
      ["x86_64", "x86_64"],
      ["arm64", "aarch64"],
    ] as const) {
      const directory = tempDir();
      try {
        const commands = join(directory, "commands");
        writeExecutable(
          join(commands, "uname"),
          `#!/bin/sh\ncase "$1" in -s) echo Darwin ;; -m) echo ${machine} ;; esac\n`,
        );
        writeExecutable(join(commands, "codesign"), "#!/bin/sh\nexit 0\n");
        const payload = join(directory, "payload");
        writeFile(join(payload, "Tako.app/Contents/MacOS/tako"), `CLI for ${arch}\n`);
        for (const name of ["tako-dev-server", "tako-dev-proxy"]) {
          writeFile(join(payload, name), `${name} for ${arch}\n`);
        }
        const archive = join(directory, `tako-darwin-${arch}.tar.gz`);
        const tar = run("tar", [
          "-czf",
          archive,
          "-C",
          payload,
          "Tako.app",
          "tako-dev-server",
          "tako-dev-proxy",
        ]);
        expectOk(tar);
        writeFile(
          `${archive}.sha256`,
          `${sha256(new Uint8Array(readFileBuffer(archive)))}  ${archive.split("/").pop()}\n`,
        );

        const installDir = join(directory, "bin");
        const appDir = join(directory, "apps");
        const result = run("sh", [join(SCRIPTS, "install-tako.sh")], {
          env: {
            PATH: `${commands}:${process.env.PATH}`,
            TAKO_INSTALL_DIR: installDir,
            TAKO_MACOS_APP_DIR: appDir,
            TAKO_DOWNLOAD_BASE_URL: pathToFileURL(directory).href,
            TAKO_URL: "",
          },
          timeout: 30_000,
        });
        expect(result.status, result.stdout + result.stderr).toBe(0);
        expect(readFile(join(installDir, "tako"))).toBe(`CLI for ${arch}\n`);
        for (const name of ["tako-dev-server", "tako-dev-proxy"]) {
          expect(readFile(join(installDir, name))).toBe(`${name} for ${arch}\n`);
        }
      } finally {
        removeTemp(directory);
      }
    }
  });
});

function readFileBuffer(path: string): Buffer {
  return readFileSync(path);
}

describe("IntelPublishTests", () => {
  function runPublish(latest: string, lookupStatus = 0) {
    const directory = tempDir();
    try {
      const command = join(directory, "gh");
      writeExecutable(
        command,
        `#!/bin/sh
case "$1" in
  api) printf "%s\\n" "$TEST_LATEST"; exit "$TEST_LOOKUP_STATUS" ;;
  release) printf "%s\\n" "$@" > "$TEST_UPLOAD_LOG" ;;
  *) exit 1 ;;
esac
`,
      );
      const log = join(directory, "upload.log");
      const result = run("bash", [join(SCRIPTS, "publish-intel-release.sh"), "a".repeat(40)], {
        cwd: directory,
        env: {
          PATH: `${directory}:${process.env.PATH}`,
          GH_REPO: "tako-sh/tako",
          TEST_LATEST: latest,
          TEST_LOOKUP_STATUS: String(lookupStatus),
          TEST_UPLOAD_LOG: log,
        },
        timeout: 30_000,
      });
      return {
        result,
        upload: existsSync(log) ? readFile(log).split("\n").filter(Boolean) : [],
      };
    } finally {
      removeTemp(directory);
    }
  }

  test("uploads archive and checksum for current release", () => {
    const { result, upload } = runPublish("a".repeat(40));
    expectOk(result, result.stderr);
    expect(upload).toEqual([
      "release",
      "upload",
      "latest",
      "--clobber",
      "signed-dist/tako-darwin-x86_64.tar.gz",
      "signed-dist/tako-darwin-x86_64.tar.gz.sha256",
      "signed-dist/tako-darwin-x86_64.tar.gz.sha256.sig",
      "signed-dist/tako-darwin-x86_64.tar.gz.sha256.ml-dsa-65.sig",
    ]);
  });

  test("skips upload when newer release has published", () => {
    const { result, upload } = runPublish("b".repeat(40));
    expectOk(result, result.stderr);
    expect(upload).toEqual([]);
  });

  test("failed release lookup cannot publish", () => {
    const { result, upload } = runPublish("", 1);
    expectFail(result);
    expect(upload).toEqual([]);
  });
});

describe("MacosPackageTests", () => {
  test("packages both architectures with verified checksums", () => {
    for (const arch of ["aarch64", "x86_64"]) {
      const directory = tempDir();
      try {
        const scripts = join(directory, "scripts");
        run("ln", ["-s", join(ROOT, "scripts"), scripts]);
        const commands = join(directory, "commands");
        writeExecutable(join(commands, "security"), "#!/bin/sh\nexit 0\n");
        writeExecutable(
          join(commands, "codesign"),
          '#!/bin/sh\nprintf "%s\\n" "$*" >> "$TEST_CODESIGN_LOG"\n',
        );
        writeExecutable(join(commands, "ditto"), '#!/bin/sh\ncp -R "$1" "$2"\n');
        const source = join(directory, `raw/bin-tako-darwin-${arch}`);
        for (const name of ["tako", "tako-dev-server", "tako-dev-proxy"]) {
          writeFile(join(source, name), `${name} for ${arch}\n`);
        }
        const log = join(directory, "codesign.log");
        const result = run("bash", [join(SCRIPTS, "sign-macos-release.sh"), arch], {
          cwd: directory,
          env: {
            PATH: `${commands}:${process.env.PATH}`,
            TAKO_CODESIGN_CERTIFICATE_BASE64: "Y2VydA==",
            TAKO_CODESIGN_CERTIFICATE_PASSWORD: "",
            TAKO_CODESIGN_IDENTITY: "test-identity",
            TAKO_APPLE_TEAM_ID: "test-team",
            TAKO_KEYCHAIN_ACCESS_GROUP: "test-group",
            TAKO_PROVISION_PROFILE_BASE64: "cHJvZmlsZQ==",
            TAKO_PROVISION_PROFILE_PATH: "",
            TEST_CODESIGN_LOG: log,
          },
          timeout: 30_000,
        });
        expect(result.status, result.stdout + result.stderr).toBe(0);
        const archive = join(directory, `signed-dist/tako-darwin-${arch}.tar.gz`);
        const expectedHash = sha256(readFileBuffer(archive));
        expect(readFile(`${archive}.sha256`).split(/\s+/)[0]).toBe(expectedHash);
        for (const name of ["Tako.app/Contents/MacOS/tako", "tako-dev-server", "tako-dev-proxy"]) {
          const extracted = run("tar", ["-xOzf", archive, name]);
          expectOk(extracted);
          expect(extracted.stdout).toBe(`${name.split("/").pop()} for ${arch}\n`);
        }
        const signing = readFile(log).split("\n").filter(Boolean);
        const signed = signing.filter((line) => line.includes("--force"));
        expect(signed.length).toBe(3);
        expect(signed.every((line) => line.includes("--sign test-identity"))).toBe(true);
        expect(signed.every((line) => line.includes("--pagesize 16384"))).toBe(arch === "aarch64");
        expect(signing.filter((line) => line.includes("--verify --strict")).length).toBe(4);
      } finally {
        removeTemp(directory);
      }
    }
  });
});
