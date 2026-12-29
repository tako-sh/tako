import { describe, expect, test } from "bun:test";
import { chmodSync, existsSync, linkSync, mkdirSync, statSync } from "node:fs";
import { join } from "node:path";
import {
  bytes,
  expectOk,
  readFile,
  removeTemp,
  run,
  SCRIPTS,
  sh,
  tempDir,
  writeExecutable,
  writeFile,
} from "./helpers.ts";

const SOURCE = readFile(join(SCRIPTS, "install-tako-server.sh"));
const MAINTENANCE = SOURCE.split("cat > \"$helper_dir/service.new\" <<'EOF'\n", 2)[1].split(
  "\nEOF\n",
  1,
)[0];
const DIRECTORY_SETUP = SOURCE.slice(
  SOURCE.indexOf('mkdir -p "$TAKO_HOME" "$socket_dir"'),
  SOURCE.indexOf('echo "OK prepared data and socket directories"'),
);

function retainedLayer(home: string): { layer: string; archive: string } {
  const store = join(home, "image-store");
  const archive = join(home, "apps/web/production/archives");
  const image = join(archive, "v1/images", "a".repeat(64));
  mkdirSync(store, { recursive: true, mode: 0o700 });
  chmodSync(store, 0o700);
  mkdirSync(archive, { recursive: true, mode: 0o700 });
  chmodSync(archive, 0o700);
  mkdirSync(image, { recursive: true });
  const layer = join(store, "b".repeat(64));
  writeFile(layer, "compressed layer");
  chmodSync(layer, 0o600);
  linkSync(layer, join(image, "b".repeat(64)));
  return { layer, archive };
}

describe("NativeAgentLifecycleTests", () => {
  test("reinstall keeps retained layers private and linked", () => {
    const tmp = tempDir();
    try {
      const home = join(tmp, "tako");
      mkdirSync(home);
      const { layer, archive } = retainedLayer(home);
      const before = statSync(layer);
      const result = sh(`chown() { printf "%s\\n" "$*"; }\n${DIRECTORY_SETUP}`, [], {
        env: { TAKO_USER: "tako", TAKO_HOME: home, socket_dir: `${tmp}/run/tako` },
        timeout: 5000,
      });
      expectOk(result, result.stderr);
      expect(result.stdout.split("\n").filter(Boolean)).toEqual([
        `tako:tako-app ${home}`,
        `tako:tako ${tmp}/run/tako`,
      ]);
      for (const path of [join(home, "image-store"), archive]) {
        expect(statSync(path).mode & 0o777).toBe(0o700);
      }
      expect(statSync(layer).mode & 0o777).toBe(0o600);
      expect(statSync(layer).ino).toBe(before.ino);
      expect(statSync(layer).nlink).toBe(2);
    } finally {
      removeTemp(tmp);
    }
  });

  test("native binary gets no file capabilities", () => {
    expect(SOURCE).not.toContain("setcap ");
  });

  function maintenance(options: {
    action: string;
    failAgent?: boolean;
    resetState?: string;
    failCleanup?: boolean;
    withLayer?: boolean;
  }) {
    const root = tempDir();
    for (const directory of [
      "usr/local/bin",
      "usr/local/libexec/tako",
      "etc/systemd/system",
      "etc/systemd/user",
      "etc/tako",
      "etc/sudoers.d",
      "opt/tako",
      "run/tako",
    ]) {
      mkdirSync(join(root, directory), { recursive: true });
    }
    if (options.withLayer) {
      const { layer } = retainedLayer(join(root, "opt/tako"));
      linkSync(layer, join(root, "probe"));
    }
    writeFile(
      join(root, "usr/local/libexec/tako/install-settings"),
      `tako\n${root}/opt/tako\n${root}/run/tako/tako.sock\n`,
    );
    writeFile(join(root, "usr/local/bin/tako-agent"), "agent\n");
    writeFile(join(root, "etc/systemd/system/tako-network-agent.service"), "agent\n");
    writeFile(join(root, "etc/systemd/user/tako-runtime.service"), "runtime\n");
    let script = MAINTENANCE.replaceAll("exec systemctl", "systemctl");
    if (options.resetState !== undefined) {
      const state = join(root, "var/lib/tako-network");
      writeFile(join(state, "state.json"), options.resetState);
      writeExecutable(
        join(root, "usr/local/libexec/tako/tako-network"),
        `#!/bin/sh
[ "$1" = --reset ] || exit 1
echo 'withdraw network'
! grep -q foreign "${state}/state.json"
`,
      );
    }
    for (const prefix of ["/usr/local/", "/etc/", "/opt/", "/run/", "/var/lib/"]) {
      script = script.replaceAll(prefix, `${root}${prefix}`);
    }
    const result = run("sh", ["-s", "--", options.action], {
      input: `systemctl() { printf 'systemctl %s\\n' "$*"; [ "$FAIL_AGENT:$*" != '1:try-restart tako-network-agent' ]; }
id() { echo 990; }
runuser() { printf 'runuser %s\\n' "$*"; cat >/dev/null; case "$*" in *runtime-ctl*reset) [ "$FAIL_CLEANUP" != 1 ];; esac; }
setcap() { printf 'setcap %s\\n' "$*"; }
rm() { printf 'rm %s\\n' "$*"; command rm "$@"; }
${script}`,
      env: {
        FAIL_AGENT: options.failAgent ? "1" : "0",
        FAIL_CLEANUP: options.failCleanup ? "1" : "0",
      },
      timeout: 5000,
    });
    return { root, result };
  }

  test("reload and restart only affect their intended unit", () => {
    for (const action of ["reload", "restart"]) {
      const { root, result } = maintenance({ action });
      try {
        expectOk(result, result.stderr);
        expect(result.stdout.split("\n").filter(Boolean)).toEqual([
          action === "reload" ? "systemctl reload tako-proxy.service" : "systemctl restart tako-agent.service",
        ]);
        expect(existsSync(join(root, "etc/systemd/system/tako-network-agent.service"))).toBe(true);
      } finally {
        removeTemp(root);
      }
    }
  });

  test("an unverified staged snapshot client cannot replace an installed binary", () => {
    const root = tempDir();
    try {
      const installer = readFile(join(SCRIPTS, "server-installer/51-broker.sh"));
      writeFile(join(root, "stage/nats"), "corrupt");
      writeExecutable(join(root, "bin/nats"), "old");
      const result = sh(`${installer}\ninstall_broker_tools x86_64 stage bin`, [], { cwd: root });
      expect(result.status).toBe(1);
      expect(result.stderr).toContain("invalid nats executable");
      expect(readFile(join(root, "bin/nats"))).toBe("old");
      expect(existsSync(join(root, "bin/nats.new"))).toBe(false);
    } finally {
      removeTemp(root);
    }
  });

  test("reset and implode clean detached apps before runtime and data", () => {
    for (const action of ["reset", "implode"]) {
      const { root, result } = maintenance({ action });
      try {
        expectOk(result, result.stderr);
        const calls = result.stdout.split("\n").filter(Boolean);
        const cleanup = calls.find((line) => line.endsWith("runtime-ctl reset"));
        expect(cleanup).toBeDefined();
        expect(cleanup!.startsWith("runuser -u tako -- env ")).toBe(true);
        const stop = calls.find((line) =>
          line.endsWith(
            "systemctl --user stop tako-runtime.service tako-runtime-network.service tako-runtime-anchor.service",
          ),
        );
        expect(stop).toBeDefined();
        expect(cleanup).toContain(`XDG_RUNTIME_DIR=${root}/run/user/990`);
        expect(cleanup).toContain(`DBUS_SESSION_BUS_ADDRESS=unix:path=${root}/run/user/990/bus`);
        const steps = [
          "systemctl stop tako-updater.timer tako-proxy.socket tako-proxy.service tako-agent.service",
          "systemctl start user@990.service",
          cleanup!,
          stop!,
          `rm -rf -- ${root}/opt/tako`,
        ];
        expect(calls.filter((line) => steps.includes(line))).toEqual(steps);
      } finally {
        removeTemp(root);
      }
    }
  });

  test("failed runtime cleanup preserves runtime and data for retry", () => {
    const { root, result } = maintenance({ action: "implode", failCleanup: true });
    try {
      expect(result.status).not.toBe(0);
      expect(result.stdout).not.toContain("systemctl --user stop tako-runtime.service");
      expect(existsSync(join(root, "opt/tako"))).toBe(true);
      expect(existsSync(join(root, "etc/systemd/user/tako-runtime.service"))).toBe(true);
    } finally {
      removeTemp(root);
    }
  });

  test("only explicit removal unlinks both copies of retained layer", () => {
    for (const action of ["restart", "reload", "reset", "implode"]) {
      const { root, result } = maintenance({ action, withLayer: true });
      try {
        expectOk(result, result.stderr);
        const probe = join(root, "probe");
        expect(statSync(probe).nlink).toBe(action === "reset" || action === "implode" ? 1 : 3);
        expect(bytes(probe).length).toBeGreaterThan(0);
      } finally {
        removeTemp(root);
      }
    }
  });

  test("implode stops and removes agent before removing data", () => {
    const { root, result } = maintenance({ action: "implode" });
    try {
      expectOk(result, result.stderr);
      const calls = result.stdout.split("\n").filter(Boolean);
      expect(calls).toContain("systemctl disable --now tako-network-agent.service");
      expect(calls.indexOf("systemctl disable --now tako-network-agent.service")).toBeLessThan(
        calls.indexOf("systemctl daemon-reload"),
      );
      expect(calls.indexOf("systemctl disable --now tako-network-agent.service")).toBeLessThan(
        calls.indexOf(`rm -rf -- ${root}/opt/tako`),
      );
      expect(existsSync(join(root, "etc/systemd/system/tako-network-agent.service"))).toBe(false);
      expect(existsSync(join(root, "opt/tako"))).toBe(false);
    } finally {
      removeTemp(root);
    }
  });

  test("reset withdraws agent and deletes data but keeps tako installed", () => {
    const { root, result } = maintenance({ action: "reset" });
    try {
      expectOk(result, result.stderr);
      const calls = result.stdout.split("\n").filter(Boolean);
      expect(calls.indexOf("systemctl disable --now tako-network-agent.service")).toBeLessThan(
        calls.indexOf(`rm -rf -- ${root}/opt/tako`),
      );
      expect(calls).not.toContain("systemctl daemon-reload");
      expect(existsSync(join(root, "opt/tako"))).toBe(false);
      expect(existsSync(join(root, "etc/systemd/system/tako-network-agent.service"))).toBe(true);
      expect(existsSync(join(root, "usr/local/bin/tako-agent"))).toBe(true);
      expect(existsSync(join(root, "usr/local/libexec/tako/install-settings"))).toBe(true);
    } finally {
      removeTemp(root);
    }
  });

  test("reset removes owned link even without a node config", () => {
    const { root, result } = maintenance({
      action: "reset",
      resetState: '{"networks":{"owned":{}}}',
    });
    try {
      expectOk(result, result.stderr);
      expect(result.stdout).toContain("withdraw network");
      expect(existsSync(join(root, "opt/tako"))).toBe(false);
    } finally {
      removeTemp(root);
    }
  });

  test("reset stops before deleting data when link ownership check fails", () => {
    const { root, result } = maintenance({
      action: "reset",
      resetState: '{"networks":{"foreign":{}}}',
    });
    try {
      expect(result.status).not.toBe(0);
      expect(result.stderr).toContain("retry reset");
      expect(existsSync(join(root, "opt/tako"))).toBe(true);
    } finally {
      removeTemp(root);
    }
  });

  test("host administration is unavailable to the service account", () => {
    expect(SOURCE).not.toContain("NOPASSWD");
    const policy = SOURCE.split("polkit.addRule(")[1].split("\nEOF")[0];
    expect(policy).toContain("org.freedesktop.systemd1.manage-units");
    for (const action of ["reset","implode","tako-network.service","tako-provision","start-transient-unit"]) {
      expect(policy).not.toContain(action);
    }
  });
});
