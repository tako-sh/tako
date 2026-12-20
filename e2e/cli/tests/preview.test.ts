import { expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { TakoTerminal } from "../helpers/terminal";

const tako = process.env.TAKO_BIN ?? resolve(import.meta.dirname, "../../../target/debug/tako");

const imageId = "sha256:" + "a".repeat(64);

function fixture(config: string, docker: string, imageConfig: object = {}) {
  const home = mkdtempSync(join(tmpdir(), "tako-preview-"));
  const cwd = join(home, "app");
  mkdirSync(cwd);
  writeFileSync(join(cwd, "tako.toml"), config);
  writeFileSync(
    join(home, "docker"),
    `#!/bin/sh
set -e
test -z "$TAKO_CLIENT_IDENTITY$CI_SECRET" || exit 99
echo "$*" >> "$HOME/calls"
if [ "$1 $2" = "image inspect" ]; then
  cat <<'JSON'
${JSON.stringify({ Id: imageId, Config: imageConfig })}
JSON
  exit 0
fi
${docker}
`,
    { mode: 0o755 },
  );
  return {
    home,
    cwd,
    options: {
      cwd,
      env: {
        HOME: home,
        PATH: home + ":/usr/bin:/bin",
        TAKO_TELEMETRY: "0",
        TAKO_CLIENT_IDENTITY: "not-an-identity",
        CI_SECRET: "private",
      },
    },
    calls: () => readFileSync(join(home, "calls"), "utf8").trim().split("\n"),
    remove: () => rmSync(home, { recursive: true, force: true }),
  };
}

test("preview builds the generated production image locally and tears it down", () => {
  const f = fixture(
    `runtime = "go"
[vars]
FLAVOR="base"
[vars.staging]
FLAVOR="stage"
`,
    `
if [ "$1" = buildx ]; then
  test "$2 $3" = "build --load"
  grep -q 'FROM golang:' Tako.generated.Dockerfile
  grep -Fq 'CMD ["./app"]' Tako.generated.Dockerfile
  test -f main.go
  test ! -e .env
elif [ "$1" = run ]; then
  echo "app output"
fi`,
  );
  try {
    writeFileSync(join(f.cwd, "main.go"), "package main\nfunc main() {}\n");
    writeFileSync(join(f.cwd, ".env"), "PRIVATE=true\n");
    const result = Bun.spawnSync(
      [tako, "preview", "--port", "8181", "--env", "staging", "--json"],
      f.options,
    );
    expect(result.exitCode, result.stderr.toString()).toBe(0);
    expect(JSON.parse(result.stdout.toString())).toEqual({
      event: "starting",
      url: "http://127.0.0.1:8181",
    });
    expect(result.stderr.toString()).toContain("app output");
    const calls = f.calls();
    expect(calls).toHaveLength(5);
    const name = calls[0]!.match(/--tag (tako-preview-[a-f0-9]+):local/)![1];
    expect(calls[0]).not.toContain("--push");
    expect(calls[1]).toEndWith(name + ":local");
    expect(calls[2]).toContain("127.0.0.1:8181:3000");
    expect(calls[2]).toContain("FLAVOR=stage");
    expect(calls[2]).toContain("ENV=staging");
    expect(calls[2]).toEndWith(imageId);
    expect(calls[3]).toBe("rm --force --volumes " + name);
    expect(calls[4]).toBe("image rm " + name + ":local");
    expect(existsSync(join(f.cwd, "Tako.generated.Dockerfile"))).toBe(false);
  } finally {
    f.remove();
  }
});

test("preview runs an existing image with its command and cleans up on failure", () => {
  const f = fixture(
    `image="example.test/app:1"
[container_options]
sdk=false
entrypoint="/start"
command=["serve", "two words"]
port=9000
user={uid=1000,gid=1001}
`,
    `
if [ "$1" = run ]; then
  for arg do last="$arg"; done
  test "$last" = "two words" || exit 9
  exit 17
elif [ "$1" = rm ]; then
  exit 12
fi`,
  );
  try {
    for (const args of [["--port", "0"], ["--dry-run"], ["--service", "invalid"]]) {
      expect(Bun.spawnSync([tako, "preview", ...args], f.options).exitCode).not.toBe(0);
    }
    expect(existsSync(join(f.home, "calls"))).toBe(false);
    const result = Bun.spawnSync([tako, "preview"], f.options);
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain("17");
    const calls = f.calls();
    expect(calls).toHaveLength(3);
    expect(calls[1]).toContain("127.0.0.1:3000:9000");
    expect(result.stderr.toString()).toContain("cleanup failed for " + calls[2]!.split(" ").at(-1));
    expect(calls[1]).toContain("--env PORT=9000");
    expect(calls[1]).toContain(
      "--user 1000:1001 --tmpfs /tako/data:rw,uid=1000,gid=1001,mode=0700",
    );
    expect(calls[1]).toContain(`--entrypoint /start ${imageId} serve two words`);
    expect(calls[2]).toStartWith("rm --force --volumes tako-preview-");
  } finally {
    f.remove();
  }
});

test("preview installs a source app once in the image before launching its original command", () => {
  const f = fixture(
    `runtime="node"
main="index.js"
[vars]
APP_ONLY="yes"
`,
    `
if [ "$1" = buildx ]; then
  grep -q 'LABEL sh.tako.install=' Tako.generated.Dockerfile
  test ! -e node_modules
  test ! -e nested/node_modules
  test ! -e nested/.npmrc
fi`,
    {
      Labels: { "sh.tako.install": JSON.stringify(["npm", "ci", "--omit=dev"]) },
      Entrypoint: ["/bin/dispatcher", "-v"],
      Cmd: ["node", "index.js"],
      Env: ["npm_config_cache=/app-cache"],
    },
  );
  try {
    writeFileSync(join(f.cwd, "package.json"), "{}");
    writeFileSync(join(f.cwd, "package-lock.json"), "{}");
    writeFileSync(join(f.cwd, "index.js"), "export default {};");
    mkdirSync(join(f.cwd, "node_modules"));
    mkdirSync(join(f.cwd, "nested/node_modules"), { recursive: true });
    writeFileSync(join(f.cwd, "nested/.npmrc"), "private");
    const result = Bun.spawnSync([tako, "preview"], f.options);
    expect(result.exitCode, result.stderr.toString()).toBe(0);
    const calls = f.calls();
    const name = calls[0]!.match(/--tag (tako-preview-[a-f0-9]+):local/)![1]!;
    expect(calls).toHaveLength(9);
    expect(calls[2]).toStartWith("run --no-healthcheck --name " + name + "-install ");
    expect(calls[2]).toContain("src=tako-preview-cache-");
    expect(calls[2]).toContain("dst=/tako/cache,volume-nocopy");
    expect(calls[2]).toContain("npm_config_cache=/tako/cache/npm");
    expect(calls[2]).toEndWith(imageId + " ci --omit=dev");
    expect(calls[2]).not.toMatch(/node_modules|APP_ONLY|TAKO_DATA_DIR|--publish/);
    expect(calls[3]).toBe(`commit ${name}-install ${name}:prepared`);
    expect(calls[4]).toBe("rm --force --volumes " + name + "-install");
    expect(calls[5]).toContain("APP_ONLY=yes");
    expect(calls[5]).toContain("npm_config_cache=/app-cache");
    expect(calls[5]).not.toContain("/tako/cache");
    expect(calls[5]).toEndWith(name + ":prepared /bin/dispatcher -v node index.js");
    expect(calls[6]).toBe("rm --force --volumes " + name);
    expect(calls[7]).toBe("image rm " + name + ":prepared");
    expect(calls[8]).toBe("image rm " + name + ":local");
  } finally {
    f.remove();
  }
});

test("preview cleans up a failed install without starting the app", () => {
  const f = fixture(
    'image="example.test/app:1"\ninstall=["custom", "two words"]\n',
    `if [ "$1" = run ]; then
  for arg do last="$arg"; done
  test "$last" = "two words" || exit 9
  echo "bad lockfile" >&2
  exit 17
fi`,
    { Cmd: ["start"], Labels: { "sh.tako.install": '["ignored"]' } },
  );
  try {
    const result = Bun.spawnSync([tako, "preview"], f.options);
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain("bad lockfile");
    const calls = f.calls();
    expect(calls[1]).toContain("--entrypoint custom");
    expect(calls[2]).toStartWith("rm --force --volumes tako-preview-");
    expect(calls.join("\n")).not.toMatch(/commit|--publish|ignored/);
  } finally {
    f.remove();
  }
});

test("preview cleans up a tag when Buildx fails after loading it", () => {
  const f = fixture(
    'container="Dockerfile"\n',
    `
case "$1 $2" in
  "buildx build") echo "late failure" >&2; exit 1 ;;
  "image ls") echo 123abc ;;
  "image rm") exit 0 ;;
  *) exit 9 ;;
esac`,
  );
  try {
    writeFileSync(join(f.cwd, "Dockerfile"), "FROM scratch\n");
    const result = Bun.spawnSync([tako, "preview"], f.options);
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain("late failure");
    const calls = f.calls();
    const tag = calls[0]!.match(/--tag (tako-preview-[a-f0-9]+:local)/)![1];
    expect(calls.slice(1)).toEqual([
      "image ls --quiet --filter reference=" + tag,
      "image rm " + tag,
    ]);
  } finally {
    f.remove();
  }
});

for (const cleanup of [0, 1]) {
  test(
    "preview interruption reports the result of volume cleanup (exit " + cleanup + ")",
    async () => {
      const f = fixture(
        'image="example.test/app:1"\n',
        `
if [ "$1" = run ]; then
  trap 'exit 0' INT TERM
  touch "$HOME/running"
  while :; do sleep 1; done
elif [ "$1" = rm ]; then
  exit ${cleanup}
fi`,
      );
      const child = Bun.spawn([tako, "preview"], { ...f.options, stdout: "pipe", stderr: "pipe" });
      try {
        for (let n = 0; n < 150 && !existsSync(join(f.home, "running")); n++) await Bun.sleep(20);
        expect(existsSync(join(f.home, "running"))).toBe(true);
        child.kill("SIGINT");
        expect(await child.exited).toBe(130);
        const message = await new Response(child.stderr).text();
        expect(message.includes("cleanup failed for " + f.calls()[2]!.split(" ").at(-1))).toBe(
          cleanup !== 0,
        );
        expect(f.calls()[2]).toStartWith("rm --force --volumes tako-preview-");
      } finally {
        if (child.exitCode === null) child.kill();
        f.remove();
      }
    },
    15000,
  );
}

test("Compose preview isolates build tags, host ports and project state", async () => {
  const f = fixture(
    '[compose]\nfile = "compose.yaml"\n',
    `
test "$1" = compose
while test "$1" != --file; do shift; done
case "$3" in
  config) cat >/dev/null; echo '{"services":{"api":{"expose":["8081"]},"web":{"expose":["8080"]},"db":{}}}' ;;
  up) cp "$2" "$HOME/applied.json" ;;
  down) test -f "$2" ;;
  *) exit 3 ;;
esac`,
  );
  try {
    writeFileSync(join(f.cwd, "Dockerfile"), "FROM scratch\n");
    writeFileSync(
      join(f.cwd, "compose.yaml"),
      `services:
  api:
    image: example.test/api:1
    expose: ["8081"]
    x-tako: {http: true}
  web:
    build: .
    image: example.test/app:other
    expose: ["8080"]
    x-tako: {http: true}
  db:
    image: example.test/db:1
    ports: ["5432:5432"]
`,
    );
    const ambiguous = Bun.spawnSync([tako, "preview", "--json"], f.options);
    expect(ambiguous.exitCode).not.toBe(0);
    expect(JSON.parse(ambiguous.stdout.toString()).error.message).toContain(
      "Pass --service <name>. Choices: api, web.",
    );
    expect(existsSync(join(f.home, "calls"))).toBe(false);

    const term = TakoTerminal.spawn({ args: ["preview"], ...f.options });
    try {
      await term.waitForText("Select HTTP service to preview");
      term.write("j\r");
      expect(await term.waitForExit()).toBe(0);
    } finally {
      await term.close();
    }
    const model = JSON.parse(readFileSync(join(f.home, "applied.json"), "utf8"));
    expect(model.services.web.image).toBeUndefined();
    expect(model.services.web.build).toBe(".");
    expect(model.services.web.ports).toEqual(["127.0.0.1:3000:8080/tcp"]);
    expect(model.services.api.ports).toBeUndefined();
    expect(model.services.db.image).toBe("example.test/db:1");
    expect(model.services.db.ports).toBeUndefined();
    const calls = f.calls();
    expect(calls).toHaveLength(3);
    const project = calls[1]!.match(/--project-name (tako-preview-[a-f0-9]+)/)![1]!;
    expect(calls[1]).toEndWith("up --build");
    expect(calls[2]).toContain("--project-name " + project);
    expect(calls[2]).toContain("down --volumes --remove-orphans");
  } finally {
    f.remove();
  }
});
