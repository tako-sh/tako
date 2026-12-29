import { describe, expect, test } from "bun:test";
import {
  chmodSync,
  closeSync,
  existsSync,
  fstatSync,
  lstatSync,
  openSync,
  statSync,
  symlinkSync,
} from "node:fs";
import { join } from "node:path";
import {
  bytes,
  expectOk,
  readFile,
  removeTemp,
  run,
  SCRIPTS,
  sh,
  shellFunctions,
  tempDir,
  writeBytes,
  writeExecutable,
  writeFile,
} from "./helpers.ts";

const SOURCE = readFile(join(SCRIPTS, "install-tako-server.sh"));
const BOOTSTRAP = SOURCE.slice(
  SOURCE.indexOf('TAKO_USER="'),
  SOURCE.indexOf("github_auth_header() {"),
);
const hostKeyStart = SOURCE.indexOf("ensure_pairing_host_key() (");
const hostKeyEnd = SOURCE.indexOf("install_systemd_pairing_units() {");
const HOST_KEY = SOURCE.slice(hostKeyStart, hostKeyEnd);
const NATIVE =
  HOST_KEY +
  SOURCE.slice(
    SOURCE.indexOf("install_native_network() {"),
    SOURCE.indexOf("install_oci_runtime() {"),
  );
const IS_ENABLED = shellFunctions(SOURCE, ["is_enabled"]);
const hasSshKeygen = run("sh", ["-ec", "command -v ssh-keygen"]).status === 0;
const hasSystemdAnalyze = run("sh", ["-ec", "command -v systemd-analyze"]).status === 0;

function ensureKey(key: string) {
  return run(
    "sh",
    ["-eu", "-c", `${HOST_KEY}\numask 077; ensure_pairing_host_key "$1"`, "test", key],
    {
      timeout: 5000,
    },
  );
}

describe("PairingHostKeyTests", () => {
  test.skipIf(!hasSshKeygen)("new and recovered public keys allow service to read them", () => {
    const tmp = tempDir();
    try {
      const key = join(tmp, "host");
      const pub = `${key}.pub`;
      const first = ensureKey(key);
      expectOk(first, first.stderr);
      const privateBytes = bytes(key);
      const publicBytes = bytes(pub);
      expect(statSync(key).mode & 0o777).toBe(0o600);
      expect(statSync(pub).mode & 0o777).toBe(0o644);
      removeTemp(pub);
      const second = ensureKey(key);
      expectOk(second, second.stderr);
      expect(statSync(pub).mode & 0o777).toBe(0o644);
      expect(Buffer.from(bytes(pub)).toString().split(/\s+/).slice(0, 2)).toEqual(
        Buffer.from(publicBytes).toString().split(/\s+/).slice(0, 2),
      );
      expect(Buffer.from(bytes(key)).equals(Buffer.from(privateBytes))).toBe(true);
    } finally {
      removeTemp(tmp);
    }
  });

  test.skipIf(!hasSshKeygen)("retry repairs existing private-mode public key", () => {
    const tmp = tempDir();
    try {
      const key = join(tmp, "host");
      const pub = `${key}.pub`;
      expect(ensureKey(key).status).toBe(0);
      const privateBytes = bytes(key);
      const publicBytes = bytes(pub);
      chmodSync(pub, 0o600);
      const fd = openSync(pub, "r");
      try {
        expect(ensureKey(key).status).toBe(0);
        const previous = fstatSync(fd);
        expect(statSync(pub).ino).not.toBe(previous.ino);
        expect(previous.mode & 0o777).toBe(0o600);
      } finally {
        closeSync(fd);
      }
      expect(statSync(pub).mode & 0o777).toBe(0o644);
      expect(Buffer.from(bytes(pub)).toString().split(/\s+/).slice(0, 2)).toEqual(
        Buffer.from(publicBytes).toString().split(/\s+/).slice(0, 2),
      );
      expect(Buffer.from(bytes(key)).equals(Buffer.from(privateBytes))).toBe(true);
      const parts = Buffer.from(bytes(pub)).toString().split(/\s+/).slice(0, 2);
      const valid = `${parts.join(" ")} administrator comment\n`;
      writeFile(pub, valid);
      expect(ensureKey(key).status).toBe(0);
      expect(readFile(pub)).toBe(valid);
    } finally {
      removeTemp(tmp);
    }
  });

  test.skipIf(!hasSshKeygen)("unsafe public key rejected without touching target", () => {
    const tmp = tempDir();
    try {
      const key = join(tmp, "host");
      const pub = `${key}.pub`;
      expect(ensureKey(key).status).toBe(0);
      const privateBytes = bytes(key);
      removeTemp(pub);
      symlinkSync(key, pub);
      expect(ensureKey(key).status).not.toBe(0);
      expect(statSync(key).mode & 0o777).toBe(0o600);
      expect(Buffer.from(bytes(key)).equals(Buffer.from(privateBytes))).toBe(true);
      expect(lstatSync(pub).isSymbolicLink()).toBe(true);
    } finally {
      removeTemp(tmp);
    }
  });

  test.skipIf(!hasSshKeygen)("stale public key is repaired to match current private key", () => {
    const tmp = tempDir();
    try {
      const key = join(tmp, "host");
      const pub = `${key}.pub`;
      expect(ensureKey(key).status).toBe(0);
      const privateBytes = bytes(key);
      const publicParts = Buffer.from(bytes(pub)).toString().split(/\s+/).slice(0, 2);
      const other = join(tmp, "other");
      expectOk(run("ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-f", other]));
      writeBytes(pub, bytes(`${other}.pub`));
      expect(ensureKey(key).status).toBe(0);
      expect(Buffer.from(bytes(pub)).toString().split(/\s+/).slice(0, 2)).toEqual(publicParts);
      expect(Buffer.from(bytes(key)).equals(Buffer.from(privateBytes))).toBe(true);
    } finally {
      removeTemp(tmp);
    }
  });

  test.skipIf(!hasSshKeygen)("failed key derivation allows retry after private key repair", () => {
    const tmp = tempDir();
    try {
      const key = join(tmp, "host");
      const pub = `${key}.pub`;
      expect(ensureKey(key).status).toBe(0);
      const privateBytes = bytes(key);
      removeTemp(pub);
      writeFile(key, "incomplete key");
      expect(ensureKey(key).status).not.toBe(0);
      expect(existsSync(pub)).toBe(false);
      writeBytes(key, privateBytes);
      expect(ensureKey(key).status).toBe(0);
      expect(readFile(pub)).toStartWith("ssh-ed25519 ");
    } finally {
      removeTemp(tmp);
    }
  });

  test.skipIf(!hasSshKeygen)("existing public key preserved when private key missing", () => {
    const tmp = tempDir();
    try {
      const key = join(tmp, "host");
      const pub = `${key}.pub`;
      writeFile(pub, "preserve this identity");
      expect(ensureKey(key).status).not.toBe(0);
      expect(readFile(pub)).toBe("preserve this identity");
      expect(existsSync(key)).toBe(false);
    } finally {
      removeTemp(tmp);
    }
  });
});

describe("ImageHostKeyTests", () => {
  test("offline package keys are scrubbed on failure and retry", () => {
    const blockStart = SOURCE.indexOf('image_generated_keys=""');
    const blockEnd = SOURCE.indexOf("validate_ssh_pubkey() {");
    const block = SOURCE.slice(blockStart, blockEnd);
    const tmp = tempDir();
    try {
      const admin = join(tmp, "ssh_host_rsa_key");
      writeFile(admin, "existing administrator key");
      const packageKey = join(tmp, "ssh_host_ed25519_key");
      let script = IS_ENABLED + block.replaceAll("/etc/ssh", tmp);
      script += SOURCE.slice(
        SOURCE.indexOf('tmp_payload="$(mktemp)"'),
        SOURCE.indexOf('echo "Downloading tako-server:'),
      );
      script += '\nprintf pkg > "$1"; printf public > "$1.pub"\n';
      for (const [ending, status] of [
        ["exit 1", 1],
        ["kill -TERM $$", 1],
        ["exit 0", 0],
      ] as const) {
        const result = sh(`${script}${ending}`, [packageKey], {
          env: { SERVICE_MANAGER: "none", TAKO_RESTART_SERVICE: "0" },
          timeout: 5000,
        });
        expect(result.status === status, result.stderr).toBe(true);
        expect(readFile(admin)).toBe("existing administrator key");
        expect(existsSync(packageKey)).toBe(false);
        expect(existsSync(`${packageKey}.pub`)).toBe(false);
      }
    } finally {
      removeTemp(tmp);
    }
  });
});

function install(options: {
  manager?: string;
  restart?: string;
  prepared?: boolean;
  agentFails?: boolean;
}) {
  const root = tempDir();
  for (const directory of [
    "usr/local/libexec/tako",
    "etc/ssh/tako-network",
    "etc/systemd/system",
    "var/lib/tako-network",
    "opt/tako/networks",
    "extract/scripts",
  ]) {
    writeFile(join(root, directory, ".keep"), "");
  }
  writeFile(join(root, "etc/ssh/sshd_config"), "Include /etc/ssh/sshd_config.d/*.conf\n");
  writeFile(join(root, "extract/tako-network"), '#!/bin/sh\n[ "$1" = --setup ]\n');
  if (options.prepared) writeFile(join(root, "opt/tako/native-network.json"), "{}\n");
  let script = NATIVE;
  for (const prefix of ["/usr/local/", "/etc/", "/var/lib/", "/opt/tako/", "/run/sshd"]) {
    script = script.replaceAll(prefix, root + prefix);
  }
  const result = run("sh", ["-eu"], {
    input: `${IS_ENABLED}
install() { shift 4; command install "$@"; }
chown() { :; }
id() { printf '1001\\n'; }
systemctl() {
  printf '%s\\n' "$*" >> "$TEST_ROOT/systemctl.log"
  case "$1" in
    is-active) return 1 ;;
    restart) [ "$TEST_AGENT_FAILS" = 0 ] ;;
  esac
}
${script}
install_native_network
`,
    env: {
      TEST_ROOT: root,
      TAKO_USER: "tako",
      TAKO_HOME: "/opt/tako",
      SERVICE_MANAGER: options.manager ?? "none",
      TAKO_RESTART_SERVICE: options.restart ?? "0",
      TEST_AGENT_FAILS: options.agentFails ? "1" : "0",
      tmp_extract: join(root, "extract"),
    },
    timeout: 10_000,
  });
  return { root, result };
}

describe("NativeInstallerTests", () => {
  test("bootstrap installs verified helper and independent boot unit", () => {
    const { root, result } = install({});
    expectOk(result, result.stderr);
    expect(existsSync(join(root, "usr/local/libexec/tako/tako-network"))).toBe(true);
    expect(SOURCE).not.toContain("python");
    const unit = readFile(join(root, "etc/systemd/system/tako-network@.service"));
    expect(unit).toContain("%i isolate");
    expect(unit).not.toContain("ExecStop");
    expect(unit).not.toContain("PartOf=tako-server");
    const service = readFile(join(root, "etc/systemd/system/tako-network.service"));
    expect(service).toContain("tako-network --serve");
    removeTemp(root);
  });

  test("agent unit owns its children without proxy lifetime or privileges", () => {
    const { root, result } = install({});
    expectOk(result, result.stderr);
    const unitPath = join(root, "etc/systemd/system/tako-network-agent.service");
    const unit = readFile(unitPath);
    expect(statSync(unitPath).mode & 0o777).toBe(0o644);
    for (const line of [
      "User=tako",
      "Group=tako",
      "NoNewPrivileges=true",
      "CapabilityBoundingSet=CAP_NET_BIND_SERVICE",
      "AmbientCapabilities=CAP_NET_BIND_SERVICE",
      "UMask=0077",
      "TimeoutStopSec=120",
      "KillMode=control-group",
      "ProtectSystem=strict",
      "ReadWritePaths=/opt/tako",
      "Type=exec",
      `ConditionPathExists=${root}/opt/tako/native-network.json`,
      `ExecStart=${root}/usr/local/bin/tako-server --network-agent --data-dir /opt/tako`,
      "Requires=tako-network.socket",
    ]) {
      expect(unit.split("\n")).toContain(line);
    }
    for (const forbidden of [
      "CAP_NET_ADMIN",
      "CAP_SETUID",
      "PartOf=",
      "BindsTo=",
      "ExecStop=",
      "Requires=tako-server",
      "RuntimeDirectory=tako",
      "ExecReload=",
    ]) {
      expect(unit).not.toContain(forbidden);
    }
    expect(unit).toContain("Before=tako-server.service tako-server-standby.service");
    removeTemp(root);
  });

  test("agent activation requires config and restart mode", () => {
    for (const prepared of [false, true]) {
      for (const restart of ["0", "false", "1"]) {
        const { root, result } = install({
          manager: "systemd",
          restart,
          prepared,
        });
        expectOk(result, result.stderr);
        const calls = readFile(join(root, "systemctl.log")).split("\n").filter(Boolean);
        expect(calls).toContain("enable tako-network-agent.service");
        const activation = calls.filter(
          (call) => call.startsWith("start ") || call.startsWith("restart "),
        );
        const expected = prepared && restart === "1" ? ["restart tako-network-agent.service"] : [];
        expect(activation).toEqual(expected);
        expect(calls.indexOf("enable --now tako-network.socket")).toBeLessThan(
          calls.indexOf("enable tako-network-agent.service"),
        );
        if (expected.length) {
          expect(calls.indexOf("enable tako-network-agent.service")).toBeLessThan(
            calls.indexOf(expected[0]),
          );
        }
        removeTemp(root);
      }
    }
  });

  test("agent start failure fails install", () => {
    const { root, result } = install({
      manager: "systemd",
      restart: "1",
      prepared: true,
      agentFails: true,
    });
    expect(result.status).not.toBe(0);
    expect(result.stdout).not.toContain("OK native network agent installed");
    removeTemp(root);
  });

  test("image bootstrap writes agent without activation", () => {
    const { root, result } = install({ manager: "none", prepared: true });
    expectOk(result, result.stderr);
    expect(existsSync(join(root, "etc/systemd/system/tako-network-agent.service"))).toBe(true);
    expect(existsSync(join(root, "systemctl.log"))).toBe(false);
    removeTemp(root);
  });

  test.skipIf(!hasSystemdAnalyze)("generated units pass offline systemd verification", () => {
    const { root, result } = install({});
    expectOk(result, result.stderr);
    const server = join(root, "usr/local/bin/tako-server");
    writeExecutable(server, "#!/bin/sh\nexit 0\n");
    const unitDir = join(root, "etc/systemd/system");
    const units = run("find", [unitDir, "-maxdepth", "1", "-name", "tako-*", "-type", "f"]);
    const files = units.stdout.split("\n").filter(Boolean).sort();
    const verified = run("systemd-analyze", ["verify", "--man=no", ...files], {
      env: { SYSTEMD_UNIT_PATH: `${unitDir}:` },
      timeout: 10_000,
    });
    if (
      verified.status !== 0 &&
      verified.stderr.trim() === "SO_PASSCRED failed: Operation not permitted"
    ) {
      return;
    }
    expectOk(verified, verified.stdout + verified.stderr);
    removeTemp(root);
  });

  test("complete release is required before replacing any binary", () => {
    const check =
      SOURCE.slice(
        SOURCE.indexOf("verify_runtime_libraries() {"),
        SOURCE.indexOf("detect_libc() {"),
      ) +
      SOURCE.slice(
        SOURCE.indexOf("for binary in tako-server"),
        SOURCE.indexOf('tmp_bin="$tmp_extract/tako-server"'),
      );
    const tmp = tempDir();
    try {
      const server = join(tmp, "tako-server");
      const helper = join(tmp, "tako-network");
      const valid = (missing = "") => {
        const probe = `
need_cmd() { return 0; }
ldd() { if [ "\${1##*/}" = "$mock_missing" ]; then echo 'libexample.so => not found'; fi; }
`;
        return (
          run("sh", ["-eu"], {
            input: probe + check,
            env: { tmp_extract: tmp, mock_missing: missing },
          }).status === 0
        );
      };
      writeFile(server, "server");
      expect(valid()).toBe(false);
      writeFile(helper, "");
      expect(valid()).toBe(false);
      removeTemp(helper);
      symlinkSync(server, helper);
      expect(valid()).toBe(false);
      removeTemp(helper);
      writeFile(helper, "helper");
      expect(valid()).toBe(false);
      const runtime = join(tmp, "tako-run");
      symlinkSync(server, runtime);
      expect(valid()).toBe(false);
      removeTemp(runtime);
      writeFile(runtime, "launcher");
      expect(valid()).toBe(false);
      writeFile(join(tmp, "tako-runtime"), "controller");
      expect(valid("tako-runtime")).toBe(false);
      expect(valid()).toBe(true);
      expect(valid("tako-run")).toBe(false);
      expect(valid("tako-server")).toBe(false);
      expect(valid("tako-network")).toBe(false);
    } finally {
      removeTemp(tmp);
    }
  });

  test("unsupported paths fail during bootstrap", () => {
    const check = (env: Record<string, string>) => run("sh", ["-eu"], { input: BOOTSTRAP, env });
    expect(check({ TAKO_USER: "custom" }).status).toBe(1);
    expect(check({ TAKO_HOME: "/srv/tako" }).status).toBe(1);
    for (const path of [
      "relative.sock",
      "/run/tako/bad path",
      "/run/custom.sock",
      "/custom.sock",
      "/var/run/custom.sock",
      "/run/systemd/custom.sock",
      "/run/tako/",
      "/run/tako/.",
      "/run/tako/..",
      "/run/tako/../custom.sock",
      "/run/tako/nested/custom.sock",
      "/var/run/tako//custom.sock",
    ]) {
      const result = check({ TAKO_SOCKET: path });
      expect(result.status, path).toBe(1);
      expect(result.stderr, path).toContain("error:");
    }
    for (const path of ["/run/tako/custom.sock", "/var/run/tako/tako.sock"]) {
      expect(check({ TAKO_SOCKET: path }).status, path).toBe(0);
    }
  });

  test("socket directory cannot redirect ownership changes", () => {
    const tmp = tempDir();
    try {
      const directory = join(tmp, "tako");
      symlinkSync(tmp, directory);
      const result = run("sh", ["-eu"], {
        input: BOOTSTRAP.replaceAll("/run/tako", directory),
        env: { TAKO_SOCKET: join(directory, "tako.sock") },
      });
      expect(result.status).toBe(1);
      expect(result.stderr).toContain("symlink");
    } finally {
      removeTemp(tmp);
    }
  });

  test("bootstrap rejects legacy VPN settings before modifying the host", () => {
    const tmp = tempDir();
    try {
      const marker = join(tmp, "vpn-provider");
      const input = BOOTSTRAP.replaceAll("/usr/local/libexec/tako/vpn-provider", marker);
      const check = (env: Record<string, string> = {}) =>
        run("sh", ["-eu"], { input, env: { TAKO_VPN: "", TAKO_VPN_PROVIDER: "", ...env } });

      expect(check().status).toBe(0);
      for (const env of [
        { TAKO_VPN: "netbird", TAKO_VPN_PROVIDER: "native" },
        { TAKO_VPN: "native", TAKO_VPN_PROVIDER: "tailscale" },
      ]) {
        const result = check(env);
        expect(result.status).toBe(1);
        expect(result.stderr).toContain("only native Tako networking");
        expect(result.stderr).toContain("tako network server add");
      }
      expect(existsSync(marker)).toBe(false);

      writeFile(marker, "native\n");
      expect(check({ TAKO_VPN: "native" }).status).toBe(0);
      writeFile(marker, "netbird\n");
      const result = check({ TAKO_VPN: "native" });
      expect(result.status).toBe(1);
      expect(result.stderr).toContain(marker);
      expect(result.stderr).toContain("tako network server add");
      expect(readFile(marker)).toBe("netbird\n");
    } finally {
      removeTemp(tmp);
    }
  });

  test("runtime cannot regain net admin after setuid", () => {
    const runtime = SOURCE.slice(SOURCE.indexOf("install_systemd_service_unit() {"));
    for (const line of runtime.split("\n")) {
      if (line.startsWith("AmbientCapabilities=") || line.startsWith("CapabilityBoundingSet=")) {
        expect(line).not.toContain("NET_ADMIN");
        expect(line).not.toContain("$TAKO_NETWORK_BOUNDING_CAPABILITY");
      }
    }
    for (const line of SOURCE.split("\n")) {
      if (line.includes("NOPASSWD:")) {
        expect(line).not.toContain("tako-network");
      }
    }
    const { root, result } = install({});
    expectOk(result, result.stderr);
    const unit = readFile(join(root, "etc/systemd/system/tako-network.service"));
    expect(unit).toContain("User=root");
    expect(unit).toContain("CAP_NET_ADMIN");
    expect(unit).toContain(" --serve");
    const socket = readFile(join(root, "etc/systemd/system/tako-network.socket"));
    expect(socket).toContain("SocketMode=0660");
    expect(socket).toContain("SocketGroup=tako");
    expect(socket).toContain("ListenStream=/run/tako-network.sock");
    removeTemp(root);
  });
});
