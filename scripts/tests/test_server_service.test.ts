import { describe, expect, test } from "bun:test";
import { join } from "node:path";
import {
  expectFail,
  expectOk,
  readFile,
  removeTemp,
  run,
  SCRIPTS,
  shellFunctions,
  tempDir,
  writeFile,
} from "./helpers.ts";

const SOURCE = readFile(join(SCRIPTS, "install-tako-server.sh"));
const IS_ENABLED = shellFunctions(SOURCE, ["is_enabled"]);
const START = SOURCE.lastIndexOf('\nif [ "$SERVICE_MANAGER" = "systemd" ]; then\n');
const END = SOURCE.indexOf('\necho "OK installed tako-server"');
if (START < 0 || END < 0) throw new Error("could not locate service setup block");
const SERVICE_SETUP = SOURCE.slice(START, END).replace(
  "/usr/local/libexec/tako/service",
  '"$TAKO_HOME/service"',
);

interface SetupOptions {
  active?: boolean;
  restart?: boolean;
  enableFails?: boolean;
  manager?: string;
  enrolled?: boolean;
  handoff?: boolean;
  runtimeFails?: boolean;
}

function runSetup(options: SetupOptions = {}) {
  const tmp = tempDir();
  try {
    writeFile(join(tmp, "service"), 'test "$*" = sync-runtime && test "$TEST_RUNTIME_FAILS" = 0\n');
    if (options.enrolled !== false) writeFile(join(tmp, "native-network.json"), "");
    const log = join(tmp, "systemctl.log");
    const input = `${IS_ENABLED}
can_handoff_pairing_token() { [ -n "$TAKO_PAIRING_TOKEN_FILE" ]; }
issue_pairing_token() { printf 'issued\\n' >> "$TEST_SYSTEMCTL_LOG"; }
systemctl() {
  printf '%s\\n' "$*" >> "$TEST_SYSTEMCTL_LOG"
  case "$1" in
    is-active) [ "$TEST_SERVICE_ACTIVE" = 1 ] ;;
    enable)
      if [ "$TEST_ENABLE_FAILS" = 1 ]; then
        echo 'Failed to enable unit' >&2
        return 1
      fi
      ;;
    start|restart) TEST_SERVICE_ACTIVE=1 ;;
  esac
}
${SERVICE_SETUP}`;
    const result = run("sh", ["-eu"], {
      input,
      env: {
        SERVICE_MANAGER: options.manager ?? "systemd",
        TAKO_HOME: tmp,
        TAKO_PAIRING_TOKEN_FILE: options.handoff ? join(tmp, "token") : "",
        TAKO_RESTART_SERVICE: options.restart === false ? "0" : "1",
        TEST_SERVICE_ACTIVE: options.active ? "1" : "0",
        TEST_ENABLE_FAILS: options.enableFails ? "1" : "0",
        TEST_RUNTIME_FAILS: options.runtimeFails ? "1" : "0",
        TEST_SYSTEMCTL_LOG: log,
      },
      timeout: 10_000,
    });
    let calls: string[] = [];
    try {
      calls = readFile(log).split("\n").filter(Boolean);
    } catch {}
    return { result, calls };
  } finally {
    removeTemp(tmp);
  }
}

describe("ServerServiceTests", () => {
  test("runtime failure prevents proxy handoff", () => {
    for (const restart of [true, false]) {
      const { result, calls } = runSetup({ active: true, restart, runtimeFails: true });
      expectFail(result);
      expect(calls).toEqual(["daemon-reload"]);
    }
  });

  test("unpaired host starts only pairing then issues token", () => {
    const { result, calls } = runSetup({ enrolled: false, handoff: true });
    expectOk(result, result.stderr);
    expect(calls).toEqual([
      "daemon-reload",
      "enable --now tako-pairing-complete.path",
      "enable tako-pairing.service",
      "restart tako-pairing.service",
      "issued",
    ]);
  });

  test("unattended host requires a protected handoff", () => {
    const { result, calls } = runSetup({ enrolled: false });
    expectOk(result, result.stderr);
    expect(calls).toEqual(["daemon-reload"]);
    expect(result.stdout).toContain("TAKO_PAIRING_TOKEN_FILE");
  });

  test("default install enables stopped service before starting", () => {
    const { result, calls } = runSetup();
    expectOk(result, result.stderr);
    expect(calls.indexOf("enable tako-server")).toBeLessThan(calls.indexOf("start tako-server"));
  });

  test("default install enables running service before restarting", () => {
    const { result, calls } = runSetup({ active: true });
    expectOk(result, result.stderr);
    expect(calls.indexOf("enable tako-server")).toBeLessThan(calls.indexOf("restart tako-server"));
  });

  test("install fails before starting when boot startup cannot be enabled", () => {
    for (const active of [false, true]) {
      const { result, calls } = runSetup({ active, enableFails: true });
      expectFail(result);
      expect(result.stderr).toContain("Failed to enable unit");
      expect(calls).toEqual(["daemon-reload", "enable tako-server"]);
    }
  });

  test("refresh repairs boot startup without restarting running service", () => {
    const { result, calls } = runSetup({ active: true, restart: false });
    expectOk(result, result.stderr);
    expect(calls).toEqual(["daemon-reload", "is-active --quiet tako-server", "enable tako-server"]);
    expect(result.stdout).toContain("without restarting");
  });

  test("refresh fails when boot startup cannot be repaired", () => {
    const { result } = runSetup({ active: true, restart: false, enableFails: true });
    expectFail(result);
    expect(result.stderr).toContain("Failed to enable unit");
    expect(result.stdout).not.toContain("OK refreshed");
  });

  test("bootstrap does not enable or start stopped service", () => {
    const { result, calls } = runSetup({ restart: false });
    expectOk(result, result.stderr);
    expect(calls).toEqual(["daemon-reload", "is-active --quiet tako-server"]);
    expect(result.stdout).toContain("service (not started)");
  });

  test("image bootstrap does not require systemd", () => {
    const { result, calls } = runSetup({ restart: false, manager: "none" });
    expectOk(result, result.stderr);
    expect(calls).toEqual([]);
    expect(result.stdout).toContain("skipped service definition install");
  });
});
