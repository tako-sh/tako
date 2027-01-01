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

describe("NativeAgentLifecycleTests", () => {
  test("reinstall preserves private release indexes", () => {
    const tmp = tempDir();
    try {
      const home = join(tmp, "tako");
      mkdirSync(home);
      const archive = join(home, "apps/web/production/archives");
      const image = join(archive, "v1/images", "a".repeat(64));
      mkdirSync(image, { recursive: true, mode: 0o700 });
      const index = join(image, "index.json");
      writeFile(index, "{}");
      chmodSync(index, 0o400);
      const before = statSync(index);
      const result = sh(`chown() { printf "%s\\n" "$*"; }\n${DIRECTORY_SETUP}`, [], {
        env: { TAKO_USER: "tako", TAKO_HOME: home, socket_dir: `${tmp}/run/tako` },
        timeout: 5000,
      });
      expectOk(result, result.stderr);
      expect(result.stdout.split("\n").filter(Boolean)).toEqual([
        `tako:tako-app ${home}`,
        `tako:tako ${tmp}/run/tako`,
      ]);
      expect(statSync(archive).mode & 0o777).toBe(0o700);
      expect(statSync(index).mode & 0o777).toBe(0o400);
      expect(statSync(index).ino).toBe(before.ino);
    } finally {
      removeTemp(tmp);
    }
  });

  test("native binary gets no file capabilities", () => {
    expect(SOURCE).not.toContain("setcap ");
  });

  function maintenance(options: {
    action: string;
    device?: string;
    failIdentity?: boolean;
    failAgent?: boolean;
    resetState?: string;
    failCleanup?: boolean;
    withIndex?: boolean;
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
    if (options.withIndex) {
      const index = join(
        root,
        "opt/tako/apps/web/production/archives/v1/images",
        "a".repeat(64),
        "index.json",
      );
      writeFile(index, "{}");
      linkSync(index, join(root, "probe"));
    }
    writeFile(
      join(root, "usr/local/libexec/tako/install-settings"),
      `tako\n${root}/opt/tako\n${root}/run/tako/tako.sock\n`,
    );
    writeFile(join(root, "usr/local/bin/tako-agent"), "agent\n");
    writeFile(join(root, "etc/tako-console/identity"), "test identity");
    writeFile(join(root, "etc/tako/postgres-ha/node.json"), "{}");
    writeFile(join(root, "etc/tako/updates.json"), "{}");
    writeFile(join(root, "etc/tako/other.conf"), "administrator file");
    for (const unit of [
      "tako-network.socket",
      "tako-network.service",
      "tako-network.target",
      "tako-network@.service",
      "tako-console-report.service",
      "tako-console-report.timer",
    ]) {
      writeFile(join(root, "etc/systemd/system", unit), "unit");
    }
    writeFile(join(root, "etc/systemd/system/tako-network-agent.service"), "agent\n");
    writeFile(join(root, "etc/systemd/user/roka-runtime.service"), "runtime\n");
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
    const args = ["-s", "--", options.action];
    if (options.device !== undefined) args.push(options.device);
    const result = run("sh", args, {
      input: `systemctl() { printf 'systemctl %s\\n' "$*"; [ "$FAIL_AGENT:$*" != '1:try-restart tako-network-agent' ]; }
id() { echo 990; }
runuser() {
  printf 'runuser %s\\n' "$*"
  case "$*" in
    *check-identity*) [ "$FAIL_IDENTITY" != 1 ] ;;
    *runtime-ctl*reset) cat >/dev/null; [ "$FAIL_CLEANUP" != 1 ] ;;
  esac
}
setcap() { printf 'setcap %s\\n' "$*"; }
rm() { printf 'rm %s\\n' "$*"; command rm "$@"; }
${script}`,
      env: {
        FAIL_AGENT: options.failAgent ? "1" : "0",
        FAIL_IDENTITY: options.failIdentity ? "1" : "0",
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
          action === "reload"
            ? "systemctl reload tako-proxy.service"
            : "systemctl restart tako-agent.service",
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

  test("removal cleans detached apps before runtime and data", () => {
    const { root, result } = maintenance({ action: "implode" });
    try {
      expectOk(result, result.stderr);
      const calls = result.stdout.split("\n").filter(Boolean);
      const cleanup = calls.find((line) => line.endsWith("runtime-ctl reset"));
      expect(cleanup).toBeDefined();
      expect(cleanup!.startsWith("runuser -u tako -- env ")).toBe(true);
      const stop = calls.find((line) =>
        line.endsWith(
          "systemctl --user stop roka-runtime.service roka-runtime-network.service roka-runtime-anchor.service",
        ),
      );
      expect(stop).toBeDefined();
      expect(cleanup).toContain(`XDG_RUNTIME_DIR=${root}/run/user/990`);
      expect(cleanup).toContain(`DBUS_SESSION_BUS_ADDRESS=unix:path=${root}/run/user/990/bus`);
      const steps = [
        "systemctl stop tako-updater.timer",
        "systemctl stop tako-proxy.socket tako-proxy.service tako-agent.service",
        "systemctl start user@990.service",
        cleanup!,
        stop!,
        `rm -rf -- ${root}/opt/tako`,
      ];
      expect(calls.filter((line) => steps.includes(line))).toEqual(steps);
    } finally {
      removeTemp(root);
    }
  });

  test("remote uninstall checks the exact enrollment before touching services or data", () => {
    const device = "a".repeat(64);
    for (const options of [
      { action: "check-identity", device },
      { action: "implode", device, failIdentity: true },
      { action: "implode", device: "wrong" },
      { action: "implode", device },
    ]) {
      const { root, result } = maintenance(options);
      try {
        const approved = options.device === device && !options.failIdentity;
        expect(result.status === 0).toBe(approved);
        const removed = approved && options.action === "implode";
        expect(existsSync(join(root, "opt/tako"))).toBe(!removed);
        expect(result.stdout.includes("systemctl stop")).toBe(removed);
        if (options.device === device) {
          expect(result.stdout.startsWith(
            `runuser -u tako -- ${root}/usr/local/bin/tako-agent --data-dir ${root}/opt/tako check-identity ${device}\n`,
          )).toBe(true);
        }
      } finally {
        removeTemp(root);
      }
    }
  });

  test("failed runtime cleanup preserves runtime and data for retry", () => {
    const { root, result } = maintenance({ action: "implode", failCleanup: true });
    try {
      expect(result.status).not.toBe(0);
      expect(result.stdout).not.toContain("systemctl --user stop roka-runtime.service");
      expect(existsSync(join(root, "opt/tako"))).toBe(true);
      expect(existsSync(join(root, "etc/systemd/user/roka-runtime.service"))).toBe(true);
    } finally {
      removeTemp(root);
    }
  });

  test("only explicit removal unlinks the release index", () => {
    for (const action of ["restart", "reload", "implode"]) {
      const { root, result } = maintenance({ action, withIndex: true });
      try {
        expectOk(result, result.stderr);
        const probe = join(root, "probe");
        expect(statSync(probe).nlink).toBe(action === "implode" ? 1 : 2);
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
      expect(existsSync(join(root, "etc/tako/other.conf"))).toBe(true);
      expect(calls).toContain("systemctl disable --now tako-console-report.timer");
      expect(calls).toContain("systemctl disable --now tako-network.socket");
      for (const path of [
        "etc/systemd/system/tako-network-agent.service",
        "etc/systemd/system/tako-network.socket",
        "etc/systemd/system/tako-network.service",
        "etc/systemd/system/tako-network.target",
        "etc/systemd/system/tako-network@.service",
        "etc/systemd/system/tako-console-report.timer",
        "etc/systemd/system/tako-console-report.service",
        "etc/tako-console/identity",
        "etc/tako/postgres-ha",
        "etc/tako/updates.json",
        "usr/local/bin/tako-agent",
        "usr/local/libexec/tako/install-settings",
      ]) {
        expect(existsSync(join(root, path))).toBe(false);
      }
      expect(existsSync(join(root, "opt/tako"))).toBe(false);
    } finally {
      removeTemp(root);
    }
  });

  test("the removed reset action cannot change host state", () => {
    const { root, result } = maintenance({ action: "reset" });
    try {
      expect(result.status).not.toBe(0);
      expect(result.stdout).toBe("");
      expect(existsSync(join(root, "opt/tako"))).toBe(true);
    } finally {
      removeTemp(root);
    }
  });

  test("removal withdraws the owned link even without a node config", () => {
    const { root, result } = maintenance({
      action: "implode",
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

  test("removal stops before deleting data when link ownership check fails", () => {
    const { root, result } = maintenance({
      action: "implode",
      resetState: '{"networks":{"foreign":{}}}',
    });
    try {
      expect(result.status).not.toBe(0);
      expect(result.stderr).toContain("retry removal");
      expect(existsSync(join(root, "opt/tako"))).toBe(true);
    } finally {
      removeTemp(root);
    }
  });

  test("host administration is unavailable to the service account", () => {
    expect(SOURCE).not.toContain("NOPASSWD");
    const policy = SOURCE.split("polkit.addRule(")[1].split("\nEOF")[0];
    expect(policy).toContain("org.freedesktop.systemd1.manage-units");
    for (const action of [
      "reset",
      "implode",
      "tako-network.service",
      "tako-provision",
      "start-transient-unit",
    ]) {
      expect(policy).not.toContain(action);
    }
  });
});
