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
    standby?: boolean;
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
    writeFile(join(root, "usr/local/bin/tako-server.prev"), "previous binary\n");
    writeFile(join(root, "etc/systemd/system/tako-network-agent.service"), "agent\n");
    writeFile(join(root, "etc/systemd/user/tako-runtime.service"), "runtime\n");
    if (options.standby) {
      writeFile(join(root, "etc/systemd/system/tako-server-standby.service"), "standby\n");
    }
    let script = MAINTENANCE;
    if (options.resetState !== undefined) {
      const state = join(root, "var/lib/tako-network-helper");
      writeFile(join(state, "state.json"), options.resetState);
      writeExecutable(
        join(root, "usr/local/libexec/tako/tako-network-helper"),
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

  test("proxy reload and restart do not touch agent", () => {
    for (const action of ["reload", "restart"]) {
      const { root, result } = maintenance({ action });
      try {
        expectOk(result, result.stderr);
        expect(result.stdout.split("\n").filter(Boolean)).toEqual([
          "systemctl enable tako-server",
          `systemctl ${action} tako-server`,
        ]);
        expect(existsSync(join(root, "etc/systemd/system/tako-network-agent.service"))).toBe(true);
      } finally {
        removeTemp(root);
      }
    }
  });

  test("native rollback preserves capability-free executable", () => {
    const { root, result } = maintenance({ action: "rollback" });
    try {
      expectOk(result, result.stderr);
      expect(readFile(join(root, "usr/local/bin/tako-server"))).toBe("previous binary\n");
      expect(result.stdout.includes("setcap ")).toBe(false);
      expect(result.stdout.includes("systemctl ")).toBe(false);
    } finally {
      removeTemp(root);
    }
  });

  test("refresh restarts only an incompatible active controller", () => {
    const script = MAINTENANCE.replace('[ -S "$runtime_dir/bus" ]', "true");
    for (const [active, compatible, failRestart] of [
      [0, 0, 0],
      [1, 1, 0],
      [1, 0, 0],
      [1, 0, 1],
    ] as const) {
      const fake = `
id() { echo 990; }
runuser() {
  case "$*" in
    *is-active*) [ "$ACTIVE" = 1 ];;
    *runtime-ctl*) [ "$COMPATIBLE" = 1 ];;
    *restart*) echo "$*"; [ "$FAIL" = 0 ] || return 1; COMPATIBLE=1;;
  esac
}
`;
      const result = run("sh", ["-s", "--", "sync-runtime"], {
        input: fake + script,
        env: {
          ACTIVE: String(active),
          COMPATIBLE: String(compatible),
          FAIL: String(failRestart),
        },
        timeout: 5000,
      });
      expect(result.status === 0, result.stderr).toBe(failRestart === 0);
      expect(result.stdout.includes("restart tako-runtime.service")).toBe(
        Boolean(active && !compatible),
      );
      expect(result.stdout).not.toContain("tako-runtime-anchor");
      expect(result.stdout).not.toContain("tako-runtime-network");
    }
  });

  test("an unverified staged broker cannot replace an installed binary", () => {
    const root = tempDir();
    try {
      const installer = readFile(join(SCRIPTS, "server-installer/51-broker.sh"));
      writeFile(join(root, "stage/nats-server"), "corrupt");
      writeExecutable(join(root, "bin/nats-server"), "old");
      const result = sh(`${installer}\ninstall_broker_tools x86_64 stage bin`, [], { cwd: root });
      expect(result.status).toBe(1);
      expect(result.stderr).toContain("invalid nats-server executable");
      expect(readFile(join(root, "bin/nats-server"))).toBe("old");
      expect(existsSync(join(root, "bin/nats-server.new"))).toBe(false);
    } finally {
      removeTemp(root);
    }
  });

  test("previous refresh can undo an early install failure", () => {
    const root = tempDir();
    try {
      const tools = join(root, "usr/local/libexec/tako");
      mkdirSync(tools, { recursive: true });
      const binary = join(root, "usr/local/bin/tako-server");
      mkdirSync(join(root, "usr/local/bin"), { recursive: true });
      writeFile(binary, "old");
      writeFile(`${binary}.prev`, "old");
      const companions = ["umoci", "nats-server", "nats"];
      for (const name of companions) writeFile(join(tools, name), "old");
      writeFile(
        join(tools, "service"),
        "cp usr/local/bin/tako-server.prev usr/local/bin/tako-server\n",
      );
      writeFile(
        join(root, "service.new"),
        MAINTENANCE.replaceAll("/usr/local/", `${root}/usr/local/`)
          .replaceAll("tar -C / ", `tar -C ${root} `)
          .replaceAll("/run/user/", `${root}/run/user/`),
      );
      const workStart = SOURCE.indexOf('tmp_bin="$tmp_extract/tako-server"');
      const workEnd = SOURCE.indexOf('mkdir -p "$TAKO_HOME" "$socket_dir"');
      const work = SOURCE.slice(workStart, workEnd)
        .replaceAll("cd /", `cd ${root}`)
        .replaceAll("/usr/local/", `${root}/usr/local/`);
      const fake = `
SERVICE_MANAGER=systemd
TAKO_USER=tako
tmp_extract=.
arch=x86_64
id() { echo 990; }
getent() { :; }
usermod() { :; }
verify_oci_subids() { :; }
systemctl() { [ "$1" != is-active ]; }
install_upgrade_helpers() { cp service.new usr/local/libexec/tako/service; }
install_umoci() { echo new > "$3"; }
install_broker_tools() { echo new > "$3/nats-server"; echo new > "$3/nats"; }
need_cmd() { return 1; }
install() { echo 'simulated failure copying server' >&2; return 1; }
`;
      const result = run("sh", ["-eu"], {
        input: fake + work,
        cwd: root,
        timeout: 5000,
      });
      expect(result.status).not.toBe(0);
      expect(result.stderr).toContain("simulated failure copying server");
      for (const name of companions) expect(readFile(join(tools, name)).trim()).toBe("new");
      const rollback =
        "id() { echo 990; }\nsystemctl() { :; }\n" + readFile(join(tools, "service"));
      expectOk(sh(rollback, ["rollback"], { cwd: root, timeout: 5000 }));
      for (const name of companions) expect(readFile(join(tools, name))).toBe("old");
      expect(readFile(binary)).toBe("old");
      expect(existsSync(join(tools, "upgrade.prev.tar"))).toBe(false);
    } finally {
      removeTemp(root);
    }
  });

  test("runtime failure recovers active companions and preserves rollback backup for retry", () => {
    const root = tempDir();
    try {
      const binary = join(root, "usr/local/bin/tako-server");
      mkdirSync(join(root, "usr/local/bin"), { recursive: true });
      writeFile(`${binary}.prev`, "old");
      const backup = join(root, "usr/local/libexec/tako/upgrade.prev.tar");
      mkdirSync(join(root, "usr/local/libexec/tako"), { recursive: true });
      let script = MAINTENANCE.replaceAll("/usr/local/", `${root}/usr/local/`).replaceAll(
        "tar -C / ",
        `tar -C ${root} `,
      );
      script = script.replace('[ -S "$runtime_dir/bus" ]', '[ "$failure" != bus ]');
      const fake = `
id() { echo 990; }
systemctl() {
  echo "$*" >> calls
  case "$1" in
    is-active) [ "$3" = tako-network-helper.service ];;
  esac
}
runuser() {
  case "$*" in
    *is-active*) return 1;;
    *'restart tako-runtime.service') [ "$failure" != restart ];;
    *runtime-ctl*) [ "$failure" != readiness ];;
  esac
}
`;
      for (const failure of ["bus", "restart", "readiness"]) {
        expectOk(run("tar", ["-cf", backup, "--files-from", "/dev/null"]));
        const active = `${backup}.active`;
        writeFile(
          active,
          "tako-runtime\ntako-network-helper\ntako-network-agent\ntako-server-standby\n",
        );
        writeFile(join(root, "calls"), "");
        const result = run("sh", ["-s", "--", "rollback"], {
          input: fake + script,
          cwd: root,
          env: { failure },
          timeout: 5000,
        });
        expect(result.status).not.toBe(0);
        const calls = readFile(join(root, "calls")).split("\n").filter(Boolean);
        expect(calls).toContain("try-restart tako-network-helper.service");
        expect(calls).toContain("start tako-network-agent.service");
        expect(calls).toContain("start tako-server-standby.service");
        expect(existsSync(backup)).toBe(true);
        expect(existsSync(active)).toBe(true);
      }
    } finally {
      removeTemp(root);
    }
  });

  test("rollback restores matching companions and units", () => {
    const root = tempDir();
    try {
      const binary = join(root, "usr/local/bin/tako-server");
      mkdirSync(join(root, "usr/local/bin"), { recursive: true });
      writeFile(`${binary}.prev`, "old");
      const paths = [
        "usr/local/bin/tako-run",
        "usr/local/libexec/tako/tako-network-helper",
        "usr/local/libexec/tako/enter-runtime",
        "usr/local/libexec/tako/umoci",
        "usr/local/libexec/tako/nats-server",
        "usr/local/libexec/tako/nats",
        "etc/systemd/system/tako-network-agent.service",
        "etc/systemd/system/tako-server-standby.service",
        "etc/systemd/user/tako-runtime.service",
        "etc/systemd/system/tako-server.service",
      ];
      for (const path of paths) writeFile(join(root, path), "old");
      const backupStart = SOURCE.indexOf("# The previous refresh helper");
      const backupEnd = SOURCE.indexOf('install_umoci "$arch"');
      let old = SOURCE.slice(backupStart, backupEnd)
        .replaceAll("cd /", `cd ${root}`)
        .replaceAll("/usr/local/bin/", `${root}/usr/local/bin/`);
      const fake = `
id() { echo 990; }
systemctl() {
  unit="\${3:-\${2:-}}"
  unit="\${unit%.service}"
  case "$1" in
    is-active) test -e "$unit";;
    try-restart|restart|start)
      if [ "$1" = try-restart ] && [ ! -e "$unit" ]; then return 0; fi
      rm -f "$unit"
      test "$(cat usr/local/bin/tako-server)" = old || return 1
      touch "$unit";;
  esac
}
`;
      writeFile(join(root, "tako-network-agent"), "");
      expectOk(
        run("sh", ["-eu"], {
          cwd: root,
          input: fake + old,
          env: { SERVICE_MANAGER: "systemd" },
          timeout: 5000,
        }),
      );
      for (const path of paths) writeFile(join(root, path), "new");
      writeFile(binary, "new");
      let script = MAINTENANCE.replaceAll("/usr/local/", `${root}/usr/local/`)
        .replaceAll("tar -C / ", `tar -C ${root} `)
        .replaceAll("/run/user/", `${root}/run/user/`)
        .replaceAll("/etc/", `${root}/etc/`);
      const runAction = (action: string) =>
        run("sh", ["-s", "--", action], {
          cwd: root,
          input: fake + script,
          timeout: 5000,
        });
      expect(runAction("upgrade-companions").status).not.toBe(0);
      expect(existsSync(join(root, "tako-network-agent"))).toBe(false);
      expectOk(runAction("rollback"));
      expectOk(runAction("upgrade-companions"));
      expect(existsSync(join(root, "tako-network-agent"))).toBe(true);
      expect(existsSync(join(root, "tako-server-standby"))).toBe(false);
      expect(readFile(binary)).toBe("old");
      for (const path of paths) expect(readFile(join(root, path))).toBe("old");
    } finally {
      removeTemp(root);
    }
  });

  test("rollback recovers a controller that failed to restart", () => {
    const root = tempDir();
    try {
      const binary = join(root, "usr/local/bin/tako-server");
      mkdirSync(join(root, "usr/local/bin"), { recursive: true });
      writeFile(binary, "new");
      writeFile(`${binary}.prev`, "old");
      const backup = join(root, "usr/local/libexec/tako/upgrade.prev.tar");
      mkdirSync(join(root, "usr/local/libexec/tako"), { recursive: true });
      expectOk(run("tar", ["-cf", backup, "--files-from", "/dev/null"]));
      let script = MAINTENANCE.replaceAll("/usr/local/", `${root}/usr/local/`)
        .replaceAll("tar -C / ", `tar -C ${root} `)
        .replace('[ -S "$runtime_dir/bus" ]', "true");
      const fake = `
systemctl() { :; }
id() { echo 990; }
runuser() {
  case "$*" in
    *is-active*) test -e active;;
    *runtime-ctl*) test -e active && test "$(cat usr/local/bin/tako-server)" = old;;
    *'restart tako-runtime.service')
      rm -f active
      test "$(cat usr/local/bin/tako-server)" = old || return 1
      touch active;;
  esac
}
`;
      const runAction = (action: string) =>
        run("sh", ["-s", "--", action], {
          cwd: root,
          input: fake + script,
          timeout: 5000,
        });
      const active = join(root, "active");
      writeFile(active, "");
      expect(runAction("sync-runtime").status).not.toBe(0);
      expect(existsSync(active)).toBe(false);
      const rollback = runAction("rollback");
      expectOk(rollback, rollback.stderr);
      expect(readFile(binary)).toBe("old");
      expect(existsSync(active)).toBe(true);
      expect(existsSync(backup)).toBe(false);
    } finally {
      removeTemp(root);
    }
  });

  test("upgrade refreshes installed companions without starting inactive services", () => {
    for (const standby of [false, true]) {
      const { root, result } = maintenance({ action: "upgrade-companions", standby });
      try {
        expectOk(result, result.stderr);
        const expected = ["systemctl try-restart tako-network-agent"];
        if (standby) expected.push("systemctl try-restart tako-server-standby");
        expect(result.stdout.split("\n").filter(Boolean)).toEqual(expected);
      } finally {
        removeTemp(root);
      }
    }
  });

  test("upgrade reports a companion restart failure", () => {
    const { root, result } = maintenance({
      action: "upgrade-companions",
      failAgent: true,
    });
    try {
      expect(result.status).not.toBe(0);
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
          "systemctl stop tako-server tako-server-standby",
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
    for (const action of ["upgrade-companions", "rollback", "reset", "implode"]) {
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
      expect(existsSync(join(root, "usr/local/bin/tako-server.prev"))).toBe(true);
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

  test("reset is allowed to the service account", () => {
    const sudoers = SOURCE.split("cat > /etc/sudoers.d/tako <<EOF\n", 2)[1].split("\nEOF\n", 1)[0];
    expect(sudoers).toContain("$TAKO_SERVER_SERVICE_HELPER reset,");
  });
});
