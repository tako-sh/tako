"""Observe Podman as the service account. Fault injection is Docker-fixture-only."""

import json
import os
from pathlib import Path
import pwd
import re
import signal
import socket
import subprocess
import sys
import time

UNIT = "tako-server.service"
OWNER = "e2e-upgrade"
MARKER = Path("/opt/tako/.upgrade-reload")


def run(*args):
    return subprocess.check_output(args, timeout=15, text=True).strip()


def control(command, **params):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(4)
        sock.connect("/run/tako/tako.sock")
        sock.sendall((json.dumps(dict(command=command, **params)) + "\n").encode())
        response = json.loads(sock.makefile("rb").readline(65536))
    if response["status"] != "ok":
        raise RuntimeError(response["message"])
    return response["data"]


def primary():
    info = control("server_info")
    pid = int(run("systemctl", "show", "-p", "MainPID", "--value", UNIT))
    if pid <= 1 or info["pid"] != pid or info["standby"]:
        raise RuntimeError(f"systemd PID {pid} disagrees with primary {info['pid']}")
    return pid


def workload(kind):
    # Avoid writing inspect data containing application secrets to the runner.
    label = "sh.tako.compose.service" if kind == "compose" else "sh.tako.kind"
    expected = {"web", "worker", "nginx", "redis"} if kind == "compose" else {"http", "worker"}
    ids = run("podman", "ps", "--no-trunc", "--quiet", "--filter", f"label={label}").split()
    if not ids:
        raise RuntimeError(f"No {kind} containers")
    template = (
        '{{index .Config.Labels "' + label + '"}} {{.ID}} {{.State.Pid}} '
        '{{json .State.StartedAt}} {{json .NetworkSettings.Ports}}'
    )
    rows = {}
    for row in run("podman", "container", "inspect", "--format", template, *ids).splitlines():
        role, cid, pid, start, mappings = row.split(maxsplit=4)
        if role in rows or role not in expected or not re.fullmatch("[0-9a-f]{64}", cid):
            raise RuntimeError(f"Unexpected or duplicate {kind} container {role} ({cid})")
        start = json.loads(start)
        if int(pid) <= 1 or not Path(f"/proc/{pid}").exists() or start.startswith("0001-"):
            raise RuntimeError(f"Missing process or start timestamp for {role}")
        ports = sorted(
            int(binding["HostPort"])
            for entries in (json.loads(mappings) or {}).values()
            for binding in entries or []
            if binding.get("HostIp", binding.get("HostIP")) == "127.0.0.1"
        )
        if role in ("web", "http", "nginx") and len(ports) != 1:
            raise RuntimeError(f"Missing or ambiguous loopback port for {role}: {ports}")
        rows[role] = dict(id=cid, pid=int(pid), started=start, ports=ports)
    if rows.keys() != expected:
        raise RuntimeError(f"Expected {expected}, got {list(rows)}")
    if kind == "compose" and run("podman", "exec", rows["redis"]["id"], "redis-cli", "ping") != "PONG":
        raise RuntimeError("Redis did not answer PING")
    return rows


def wait_for_successor(old, timeout=75):
    deadline = time.monotonic() + timeout
    error = "old primary still running"
    while time.monotonic() < deadline:
        try:
            pid = primary()
            if pid != old and not Path(f"/proc/{old}").exists():
                return pid
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
            error = str(exc)
        time.sleep(0.25)
    raise RuntimeError(f"No successor for {old}: {error}")


def reload_proxy(old):
    if primary() != old or control("server_info")["mode"] != "upgrading":
        raise RuntimeError("Installer restarted the proxy or cleared the upgrade lock")
    # An automatic systemd restart can also change MainPID. Verify that the
    # successor took over the original systemd service invocation.
    def invocation():
        return run("systemctl", "show", "-p", "InvocationID", "--value", UNIT)

    before = invocation()
    with MARKER.open("x") as stream:
        stream.write(OWNER + "\n")
    MARKER.chmod(0o644)
    subprocess.run(["sudo", "-n", "/usr/local/bin/tako-server-service", "reload"],
                   check=True, timeout=20)
    new = wait_for_successor(old)
    if not before or invocation() != before or MARKER.exists():
        raise RuntimeError("Upgrade lost its systemd invocation or missed the handoff marker")
    if control("server_info")["mode"] != "upgrading":
        raise RuntimeError("Upgrade lock did not survive handover")
    subprocess.run(["sudo", "-n", "/usr/local/bin/tako-server-service", "upgrade-companions"],
                   check=True, timeout=45)
    control("exit_upgrading", owner=OWNER)
    if primary() != new or control("server_info")["mode"] != "normal":
        raise RuntimeError("Successor did not exit upgrade mode")
    print(f"Upgrade completed inside invocation {before}: {old} -> {new}")


def lose_port(kind):
    # Stop the proxy first, so its recovery loop cannot race fault injection.
    if run("systemctl", "show", "-p", "ActiveState", "--value", UNIT) != "inactive":
        raise RuntimeError("Expected an inactive proxy before port fault")
    port = workload(kind)["web" if kind == "compose" else "http"]["ports"][0]
    if not 1 <= port <= 65535:
        raise ValueError("Invalid published port")
    listener = run("ss", "-H", "-ltnp", f"sport = :{port}")
    matches = re.findall(rf'127\.0\.0\.1:{port}\s+.*\("rootlessport",pid=(\d+),', listener)
    if len(matches) != 1:
        if '"pasta"' in listener or '"passt"' in listener:
            print("SKIP dedicated helper loss: Podman is using pasta port forwarding")
            return
        raise RuntimeError(f"Could not identify the dedicated port helper: {listener}")
    pid = int(matches[0])
    proc = Path(f"/proc/{pid}")
    if (proc.stat().st_uid != os.getuid() or proc.joinpath("comm").read_text().strip() != "rootlessport"
            or "/user.slice/" not in proc.joinpath("cgroup").read_text()):
        raise RuntimeError("Refusing to signal an unrelated process")
    os.kill(pid, signal.SIGKILL)
    for _ in range(50):
        if not run("ss", "-H", "-ltn", f"sport = :{port}"):
            print(f"Lost rootlessport {pid} for {port}")
            return
        time.sleep(0.1)
    raise RuntimeError("Port helper still listening")


def main(action, *args):
    if action == "snapshot":
        print(json.dumps(workload(*args), sort_keys=True))
        return
    if (not Path("/.dockerenv").is_file() or socket.gethostname() not in {"server-ubuntu", "server-alma"}
            or os.getuid() != pwd.getpwnam("tako").pw_uid):
        raise RuntimeError("Proxy fault injection requires the disposable Tako Docker fixture")
    if action == "enter":
        pid = primary()
        control("enter_upgrading", owner=OWNER)
        print(pid)
    elif action == "upgrade":
        reload_proxy(int(args[0]))
    elif action == "restart":
        old = primary()
        subprocess.run(["sudo", "-n", "/usr/local/bin/tako-server-service", "restart"],
                       check=True, timeout=90)
        print(f"Restarted primary {old} -> {wait_for_successor(old)}")
    elif action == "crash":
        old = primary()
        os.kill(old, signal.SIGKILL)
        print(f"systemd recovered primary {old} -> {wait_for_successor(old)}")
    elif action == "lose-port":
        lose_port(*args)
    elif action == "cold":
        if run("systemctl", "show", "-p", "ActiveState", "--value", UNIT) != "inactive":
            raise RuntimeError("Expected an inactive proxy before stopping containers")
        ids = [row["id"] for row in workload(*args).values()]
        subprocess.run(["podman", "stop", "--time", "8", *ids], check=True, timeout=50)
        if "true" in run("podman", "container", "inspect", "--format", "{{.State.Running}}", *ids):
            raise RuntimeError("Expected all fixture containers stopped")
    else:
        raise ValueError(action)


if __name__ == "__main__":
    main(*sys.argv[1:])
