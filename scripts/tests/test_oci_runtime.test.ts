import { describe, expect, test } from "bun:test";
import { chmodSync } from "node:fs";
import { join } from "node:path";
import {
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
const DEPENDENCIES = SOURCE.slice(
  SOURCE.indexOf("need_cmd() {"),
  SOURCE.indexOf("verify_runtime_libraries() {"),
).replace("/usr/bin/unshare --help", "unshare --help");

function unit(manager: string, name: string): string {
  const start = `cat > /etc/systemd/${manager}/${name}.service <<EOF\n`;
  const index = SOURCE.indexOf(start);
  if (index < 0) throw new Error(`missing unit source for ${name}`);
  return SOURCE.slice(index + start.length).split("\nEOF\n")[0];
}

function executable(path: string, script: string): void {
  writeExecutable(path, `#!/bin/sh\nset -eu\n${script}\n`);
}

describe("OciRuntimeTests", () => {
  test("independent runtime units", () => {
    const anchor = unit("user", "tako-runtime-anchor");
    expect(anchor).toContain("[Service]\n");
    expect(anchor.split("\n[Service]\n")[0]).not.toContain("ExecStart=");
    expect(anchor).toContain("--map-auto --map-root-user --mount --propagation private --net");
    expect(anchor).toContain("NoNewPrivileges=no");
    expect(anchor).toContain("Delegate=cpu memory pids cpuset");
    expect(anchor).toContain("DelegateSubgroup=driver");
    const network = unit("user", "tako-runtime-network");
    expect(network).toContain("Requires=tako-runtime-anchor.service");
    expect(network).toContain("Environment=TAKO_NETWORK_ANCHOR=tako-runtime-anchor.service");
    expect(network).toContain("Type=notify");
    expect(network).toContain("ExecStart=/usr/local/bin/tako-server runtime-network");
    const runtime = unit("user", "tako-runtime");
    expect(runtime).toContain("Requires=tako-runtime-network.service");
    expect(runtime).toContain("After=tako-runtime-network.service");
    expect(runtime).toContain("ExecStart=/usr/local/libexec/tako/enter-runtime");
    expect(runtime).toContain("Environment=TAKO_RUNTIME_BINARY=/usr/local/bin/tako-server");
    expect(runtime).not.toContain("NSENTER");
    expect(runtime).toContain("ExecStartPost=/usr/local/libexec/tako/check-runtime");
    const ready = unit("system", "tako-runtime-ready");
    expect(ready).toContain("Requires=user@$tako_uid.service");
    expect(ready).toContain("ExecStart=systemctl --user start tako-runtime.service");
    for (const service of [network, runtime, ready]) {
      expect(service).not.toContain("PartOf=tako-server");
      expect(service).toContain(
        "Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus",
      );
    }
    for (const serverName of ["tako-server", "tako-server-standby"]) {
      const service = unit("system", serverName);
      expect(service).toContain("Requires=tako-runtime-ready.service");
      expect(service).toContain("KillMode=mixed");
    }
  });

  test("entry and job dispatch across rollback", () => {
    const installStart = SOURCE.indexOf("  cat > /usr/local/libexec/tako/enter-runtime.new");
    const installEnd = SOURCE.indexOf("  cat > /usr/local/libexec/tako/check-runtime");
    if (installStart < 0 || installEnd < 0) throw new Error("missing entry-runtime install block");
    let install = SOURCE.slice(installStart, installEnd);
    const tmp = tempDir();
    try {
      install = install
        .replaceAll("/usr/local/libexec/tako", tmp)
        .replaceAll("/usr/local/bin", tmp)
        .replaceAll("/usr/bin/nsenter", join(tmp, "nsenter"));
      const entry = join(tmp, "enter-runtime");
      const server = join(tmp, "tako-server");
      const runtime = join(tmp, "tako-oci");
      writeFile(join(runtime, "owner.pid"), "123\n");

      const invoke = (...args: string[]) =>
        run(entry, args, {
          env: {
            PROBE: "0",
            RESULT: "0",
            PATH: `${tmp}:/usr/bin:/bin`,
            XDG_RUNTIME_DIR: tmp,
          },
          timeout: 5000,
        });
      const invokeWith = (options: { probe?: number; result?: number }, ...args: string[]) =>
        run(entry, args, {
          env: {
            PROBE: String(options.probe ?? 0),
            RESULT: String(options.result ?? 0),
            PATH: `${tmp}:/usr/bin:/bin`,
            XDG_RUNTIME_DIR: tmp,
          },
          timeout: 5000,
        });
      const lines = (result: ReturnType<typeof run>) =>
        result.stdout === "" ? [] : result.stdout.replace(/\n+$/, "").split("\n");
      const expectInvoke = (
        options: { probe?: number; result?: number },
        args: string[],
        expected: string[],
      ) => {
        const result = invokeWith(options, ...args);
        expect(result.status, result.stderr).toBe(options.result ?? 0);
        expect(lines(result)).toEqual(expected);
      };

      executable(
        server,
        `if [ "\${2:-}" = --probe ]; then exit "$PROBE"; fi
if [ "$1" = runtime-enter ]; then echo "\${TAKO_RUNTIME_LAUNCHER:-direct}"; fi
printf '%s\\n' "$@"
exit "$RESULT"`,
      );
      executable(join(tmp, "nsenter"), `printf '%s\\n' nsenter "$@" ""`);
      expectOk(sh(install));
      expectInvoke({}, [], ["direct", "runtime-enter"]);

      writeFile(join(tmp, "tako-server.prev"), "");
      expectInvoke({}, [], [entry, "runtime-enter"]);
      expectInvoke({ result: 1 }, [], [entry, "runtime-enter"]);
      expectInvoke({ probe: 127, result: 127 }, [], []);
      const command = ["/bin/sh", "-ec", 'exec "$@"', "tako-job", "a b", "$variable"];
      const job = ["runtime-exec", "123", ...command];
      expectInvoke({ result: 2 }, job, job);

      executable(server, "exit 2");
      executable(join(tmp, "id"), 'case "$1" in -u) echo 990 ;; -Gn) echo tako ;; esac');
      executable(join(tmp, "stat"), "echo 990");
      executable(join(tmp, "readlink"), 'echo "$1"');
      const flags = [
        "--target",
        "123",
        "--user",
        "--net",
        "--mount",
        "--preserve-credentials",
        "--",
      ];
      expectInvoke({}, [], ["nsenter", ...flags, server, "runtime"]);
      expectInvoke({}, job, ["nsenter", ...flags, ...command]);
      writeFile(
        join(tmp, "userns/nsenter"),
        '#!/bin/sh\nset -eu\nprintf \'%s\\n\' confined "$@" ""\n',
      );
      chmodSync(join(tmp, "userns/nsenter"), 0o755);
      expectInvoke({}, job, ["confined", ...flags, ...command]);

      expectInvoke({ result: 1 }, ["runtime-exec", "124", ...command], []);
      writeFile(join(tmp, "install-settings"), "");
      expectInvoke({ result: 1 }, [], []);
      expectInvoke({ result: 1 }, job, []);
      void invoke;
    } finally {
      removeTemp(tmp);
    }
  });

  test("registry setting survives refresh and protects retained releases", () => {
    const tmp = tempDir();
    try {
      let script = DEPENDENCIES.replaceAll("/usr/local/libexec/tako/", `${tmp}/`).replaceAll(
        "apt-get",
        "aptget",
      );
      script += `
SERVICE_MANAGER=none
need_cmd() { [ "$1" != /usr/bin/skopeo ]; }
aptget() { :; }
oci_network_program() { echo "$1"; }
netavark() { echo "netavark 1.16.1"; }
unshare() { echo --map-auto; }
install_oci_runtime
`;
      const runInstall = (env: Record<string, string>) =>
        sh(script, [], { env: { TAKO_HOME: tmp, ...env }, timeout: 5000 });
      const apps = join(tmp, "apps");
      writeFile(join(apps, ".keep"), "");
      expect(runInstall({ TAKO_REGISTRY_PULLS: "0" }).stderr).toContain("fresh upload-only");
      expect(runInstall({ TAKO_REGISTRY_PULLS: "bad" }).stderr).toContain("must be 0 or 1");
      writeFile(join(tmp, "registry-pulls"), "0\n");
      const result = runInstall({});
      expectOk(result, result.stderr);
      expect(runInstall({ TAKO_REGISTRY_PULLS: "1" }).stderr).toContain("/usr/bin/skopeo");
    } finally {
      removeTemp(tmp);
    }
  });

  test("absolute dependency requires an executable file", () => {
    const tmp = tempDir();
    try {
      const path = join(tmp, "bwrap");
      writeFile(path, "");
      const result = sh(
        `${DEPENDENCIES}
if need_cmd "$root" || need_cmd "$root/bwrap"; then exit 1; fi
chmod +x "$root/bwrap"
need_cmd "$root/bwrap"
`,
        [],
        { env: { root: tmp }, timeout: 5000 },
      );
      expectOk(result, result.stderr);
    } finally {
      removeTemp(tmp);
    }
  });

  test("install minimal dependencies", () => {
    for (const [manager, mapping, routes] of [
      ["aptget", "uidmap", "iproute2"],
      ["dnf", "shadow-utils", "iproute"],
    ] as const) {
      const script =
        DEPENDENCIES.replaceAll("apt-get", "aptget").replace(
          "/usr/lib/systemd/user/dbus.socket",
          "/dev/null",
        ) +
        `
SERVICE_MANAGER=none
installed=no
TAKO_HOME=/nonexistent
need_cmd() {
  case "$1" in aptget|dnf|yum|pacman) [ "$1" = "$manager" ];; *) [ "$installed" = yes ];; esac
}
aptget() { printf '%s\\n' "$@"; installed=yes; }
dnf() { printf '%s\\n' "$@"; installed=yes; }
oci_network_program() { [ "$installed" = yes ] && echo "$1"; }
netavark() { echo "netavark \${NETAVARK_VERSION:-1.16.1}"; }
unshare() { echo --map-auto; }
install_server_dependencies
# Refreshing a provisioned host must not run another package transaction.
install_server_dependencies
`;
      const result = sh(script, [], { env: { manager }, timeout: 5000 });
      expectOk(result, result.stderr);
      expect(
        result.stdout
          .split("\n")
          .filter(Boolean)
          .filter((line) => line === "install").length,
      ).toBe(1);
      const packages = new Set(result.stdout.split("\n").filter(Boolean));
      for (const required of [
        "slirp4netns",
        "bubblewrap",
        "skopeo",
        "util-linux",
        mapping,
        "wireguard-tools",
        routes,
        "nftables",
        "openssh-server",
        "sudo",
        "tar",
        "zstd",
        "coreutils",
        "curl",
        "openssl",
      ]) {
        expect(packages.has(required), `${manager}: missing ${required}`).toBe(true);
      }
      for (const forbidden of ["docker", "podman", "docker-compose"]) {
        expect(packages.has(forbidden)).toBe(false);
      }
      const resultNoSkopeo = sh(script, [], {
        env: { manager, TAKO_REGISTRY_PULLS: "0" },
        timeout: 5000,
      });
      expectOk(resultNoSkopeo, resultNoSkopeo.stderr);
      expect(resultNoSkopeo.stdout.split("\n").includes("skopeo")).toBe(false);
      for (const version of ["1.9.9", "invalid", "1.10.0", "2.1.0"]) {
        const resultVersion = sh(script, [], {
          env: { manager, NETAVARK_VERSION: version },
          timeout: 5000,
        });
        expect(resultVersion.status === 0, version).toBe(
          version === "1.10.0" || version === "2.1.0",
        );
      }
    }
  });

  test("umoci rejects replaced or wrong architecture executable", () => {
    const tmp = tempDir();
    try {
      const sourcePath = join(tmp, "source");
      const target = join(tmp, "installed");
      writeFile(sourcePath, "bad executable");
      writeFile(target, "old executable");
      for (const arch of ["x86_64", "aarch64", "mips"]) {
        const result = run("sh", ["-eu", "-s", "--", arch, sourcePath, target], {
          input: `${DEPENDENCIES}\ninstall_umoci "$@"\n`,
        });
        expect(result.status).not.toBe(0);
        expect(readFile(target)).toBe("old executable");
      }
    } finally {
      removeTemp(tmp);
    }
  });

  test("fails on missing subordinate ranges without rewriting", () => {
    const tmp = tempDir();
    try {
      const script =
        DEPENDENCIES.replaceAll("/etc/sub", `${tmp}/sub`) +
        `
id() { echo 990; }
TAKO_USER=tako
verify_oci_subids
`;
      writeFile(join(tmp, "subuid"), "tako:100000:65536\n");
      for (const count of [0, 65535, 65536]) {
        const contents = `other:100000:65536\n990:165536:${count}\n`;
        const path = join(tmp, "subgid");
        writeFile(path, contents);
        const result = sh(script, [], { timeout: 5000 });
        expect(result.status === 0).toBe(count === 65536);
        expect(readFile(path)).toBe(contents);
      }
    } finally {
      removeTemp(tmp);
    }
  });
});
