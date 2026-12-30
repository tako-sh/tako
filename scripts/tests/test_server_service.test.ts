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
  "/usr/local/libexec/tako/activate-network",
  'sh "$TAKO_HOME/service"',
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
    writeFile(join(tmp, "service"), 'test "$*" = "80 443" && test "$TEST_RUNTIME_FAILS" = 0\n');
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
        TAKO_HTTP_PORT: "80",
        TAKO_HTTPS_PORT: "443",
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
  test("the proxy can serve SQL before the agent reports application readiness", () => {
    const unit = SOURCE.split("cat > /etc/systemd/system/tako-proxy.service <<EOF")[1]!.split("\nEOF")[0]!;
    expect(unit).toContain("Wants=tako-agent.service");
    expect(unit).toMatch(/^After=.*tako-proxy\.socket/m);
    expect(unit).not.toMatch(/^After=.*tako-agent\.service/m);
    expect(unit).toContain("TimeoutStartSec=180");
  });

  test("network activation failure prevents proxy handoff", () => {
    const { result, calls } = runSetup({ runtimeFails: true });
    expectFail(result);
    expect(calls).toEqual(["daemon-reload"]);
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

  const start = "enable --now tako-agent.service tako-proxy.socket tako-proxy.service tako-updater.timer";
  test("an enrolled host starts independent services without restarting running instances", () => {
    for (const active of [false,true]) {
      const { result, calls } = runSetup({active});
      expectOk(result, result.stderr);
      expect(calls).toEqual(["daemon-reload", start]);
    }
  });

  test("installation reports failure if systemd cannot start the components", () => {
    const {result,calls} = runSetup({enableFails:true});
    expectFail(result);
    expect(calls).toEqual(["daemon-reload", start]);
  });

  test("offline bootstrap does not request activation", () => {
    const {result,calls} = runSetup({restart:false});
    expectOk(result,result.stderr);
    expect(calls).toEqual(["daemon-reload"]);
  });

  test("image bootstrap does not require systemd", () => {
    const { result, calls } = runSetup({ restart: false, manager: "none" });
    expectOk(result, result.stderr);
    expect(calls).toEqual([]);
    expect(result.stdout).toContain("skipped service definition install");
  });
});
