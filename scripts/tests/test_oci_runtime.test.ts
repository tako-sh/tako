import { describe, expect, test } from "bun:test";
import { join } from "node:path";
import {
  expectOk,
  readFile,
  removeTemp,
  run,
  SCRIPTS,
  sh,
  tempDir,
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

describe("OciRuntimeTests", () => {
  test("independent runtime units", () => {
    const anchor = unit("user", "roka-runtime-anchor");
    expect(anchor).toContain("[Service]\n");
    expect(anchor.split("\n[Service]\n")[0]).not.toContain("ExecStart=");
    expect(anchor).toContain("--map-auto --map-root-user --mount --propagation private --net");
    expect(anchor).toContain("/usr/local/bin/roka-runtime runtime-anchor");
    expect(anchor).toContain("NoNewPrivileges=no");
    expect(anchor).toContain("Delegate=cpu memory pids cpuset");
    expect(anchor).toContain("DelegateSubgroup=driver");
    const network = unit("user", "roka-runtime-network");
    expect(network).toContain("Requires=roka-runtime-anchor.service");
    expect(network).toContain("Environment=ROKA_NETWORK_ANCHOR=roka-runtime-anchor.service");
    expect(network).toContain("Type=notify");
    expect(network).toContain("ExecStart=/usr/local/bin/roka-runtime runtime-network");
    const runtime = unit("user", "roka-runtime");
    expect(runtime).toContain("Requires=roka-runtime-network.service");
    expect(runtime).toContain("After=roka-runtime-network.service");
    expect(runtime).toContain("Type=notify");
    expect(runtime).toContain("WatchdogSec=30s");
    expect(network).toContain("WatchdogSec=30s");
    expect(runtime).toContain("ExecStart=/usr/local/bin/roka-runtime runtime-enter");
    expect(runtime).toContain("Environment=ROKA_RUNTIME_BINARY=/usr/local/bin/roka-runtime");
    expect(network).toContain("Environment=ROKA_PEER_PORTS=$peer_ports");
    expect(runtime).toContain("Environment=ROKA_PEER_PORTS=$peer_ports");
    const grants = runtime.match(/^Environment='ROKA_BIND_RULES=(.*)'$/m)?.[1];
    expect(JSON.parse(grants ?? "null")).toEqual([
      { source: "$TAKO_HOME/apps/*/*/data/app", target: "*", writable: true },
      { source: "$TAKO_HOME/shared/data/app", target: "/tako/shared-data", writable: true },
      { source: "$TAKO_HOME/runtime/compose/*", target: "/run/tako" },
      { source: "$TAKO_HOME/runtime/images/*", target: "/run/tako-images" },
    ]);
    const ready = unit("system", "tako-runtime-ready");
    expect(ready).toContain("Requires=user@$tako_uid.service");
    expect(ready).toContain("ExecStart=systemctl --user start roka-runtime.service");
    expect(ready).toContain("ExecStart=/usr/local/bin/roka-runtime runtime-ctl check");
    for (const service of [network, runtime, ready]) {
      expect(service).not.toContain("PartOf=tako-server");
      expect(service).toContain(
        "Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$tako_uid/bus",
      );
    }
    const agent = unit("system","tako-agent");
    const proxy = unit("system","tako-proxy");
    expect(agent).toContain("Requires=tako-runtime-ready.service");
    expect(agent).toContain("RuntimeDirectoryMode=0700");
    expect(agent).toContain("StateDirectory=tako-rollout");
    expect(agent).toContain("StateDirectoryMode=0711");
    expect(proxy).toContain("KillMode=mixed");
    expect(proxy).toContain("Requires=tako-proxy.socket");
    expect(proxy).not.toContain("Requires=tako-agent.service");
    for (const service of [agent,proxy]) {
      expect(service).toContain("WatchdogSec=30s");
      expect(service).toContain("NoNewPrivileges=yes");
      expect(service).toContain("CapabilityBoundingSet=\n");
      expect(service).not.toContain("AmbientCapabilities=");
    }
  });

  test("the agent can stage tasks and transfers without exposing other home directories", () => {
    const agent = unit("system", "tako-agent");
    const runtime = unit("user", "roka-runtime");
    const xdg = runtime.match(/^Environment=XDG_RUNTIME_DIR=(.+)$/m)![1];
    expect(agent).toContain(`Environment=XDG_RUNTIME_DIR=${xdg}\n`);
    expect(agent).toContain("ProtectHome=tmpfs\n");
    expect(agent.match(/^BindPaths=.+$/gm)).toEqual([
      `BindPaths=${xdg}`,
      "BindPaths=$runtime_home/.local/share/roka-runtime/volumes",
    ]);
    expect(unit("system", "tako-proxy")).toContain("ProtectHome=yes\n");
  });

  test("rejects previous OCI runtime installations before provisioning", () => {
    const guard = SOURCE.slice(SOURCE.indexOf("for legacy_unit in "), SOURCE.indexOf("# Never repurpose"));
    const tmp = tempDir();
    try {
      const check = () => sh(guard.replaceAll("/etc/systemd/user/", `${tmp}/`));
      writeFile(join(tmp, "roka-runtime.service"), "");
      expectOk(check());
      writeFile(join(tmp, "tako-runtime-network.service"), "");
      const result = check();
      expect(result.status).toBe(1);
      expect(result.stderr).toContain("previous Tako OCI runtime cannot be upgraded in place");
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
        manager === "aptget" ? "polkitd" : "polkit",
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
