"""Observe the Tako runtime as the service account. Fault injection is Docker-fixture-only."""

from ipaddress import IPv4Address, IPv4Network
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


def inside(cid, *args):
    return run("/usr/local/bin/tako-server", "runtime-ctl", "exec", cid, *args)


def writer_state(cid):
    if inside(cid, "redis-cli", "ping") != "PONG":
        raise RuntimeError("Redis did not answer PING")
    owner, *starts = inside(cid, "sh", "-ec", "stat -c '%u:%g' /data/starts && cat /data/starts").splitlines()
    if not starts or not all(re.fullmatch(r"[A-Za-z0-9+/]{22}==", entry) for entry in starts):
        raise RuntimeError("Missing or corrupt Redis writer history")
    return dict(owner=owner, starts=starts)


def check_isolation():
    projects = {}
    for record in json.loads(run("/usr/local/bin/tako-server", "runtime-ctl", "list")):
        labels = record["labels"]
        role = labels.get("sh.tako.compose.service")
        if not record["running"] or role not in ("redis", "web"):
            continue
        services = projects.setdefault(labels["sh.tako.compose.project"], {})
        if role in services:
            raise RuntimeError(f"Duplicate {role} in isolation fixture")
        services[role] = record["id"]
    first, second = projects.values()
    for project in (first, second):
        redis = project["redis"]
        project["starts"] = writer_state(redis)["starts"]
        addresses = inside(redis, "ip", "-o", "-4", "addr", "show", "scope", "global")
        # A native service bridge can coexist with the private project
        # bridge. Only the latter permits direct connections within an app.
        project["ips"] = re.findall(r"inet ([0-9.]+)/", addresses)
        project["private"], = (ip for ip in project["ips"]
                               if IPv4Address(ip) in IPv4Network("10.128.0.0/9"))
    if set(first["ips"]) & set(second["ips"]) or set(first["starts"]) & set(second["starts"]):
        raise RuntimeError("Independent apps shared a private address or Redis data")
    for own, other in ((first, second), (second, first)):
        inside(own["web"], "bun", "/app/isolation.ts", own["private"], *other["ips"])


def workload(kind):
    # Avoid writing inspect data containing application secrets to the runner.
    label = "sh.tako.compose.service" if kind == "compose" else "sh.tako.kind"
    expected = {"web", "worker", "nginx", "redis"} if kind == "compose" else {"http", "worker"}
    rows = {}
    for record in json.loads(run("/usr/local/bin/tako-server", "runtime-ctl", "list")):
        role = record["labels"].get(label)
        if not record["running"] or not role:
            continue
        if record.get("runtime") != "tako-run":
            raise RuntimeError(f"Expected the installed tako-run backend for {role}")
        cid = record["id"]
        if role in rows or role not in expected or not re.fullmatch("[A-Za-z0-9][A-Za-z0-9_-]*", cid):
            raise RuntimeError(f"Unexpected or duplicate {kind} container {role} ({cid})")
        pid, start = int(record["pid"]), record["started_at"]
        if pid <= 1 or not Path(f"/proc/{pid}").exists() or not start:
            raise RuntimeError(f"Missing process or start timestamp for {role}")
        ports = sorted(int(binding["host"]) for binding in record["ports"])
        if role in ("web", "http", "nginx") and len(ports) != 1:
            raise RuntimeError(f"Missing or ambiguous loopback port for {role}: {ports}")
        rows[role] = dict(id=cid, pid=int(pid), started=start, ports=ports)
    if rows.keys() != expected:
        raise RuntimeError(f"Expected {expected}, got {list(rows)}")
    if kind == "compose":
        rows["redis"]["volume"] = writer_state(rows["redis"]["id"])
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


def restart_runtime(service, crash):
    def pid():
        return int(run("systemctl", "--user", "show", "-p", "MainPID", "--value", service))

    old = pid()
    if old <= 1:
        raise RuntimeError("Expected an active runtime")
    if crash:
        run("systemctl", "--user", "kill", "--signal=KILL", "--kill-whom=main", service)
    else:
        run("systemctl", "--user", "restart", service)
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        new = pid()
        if (new > 1 and new != old
                and run("systemctl", "--user", "show", "-p", "SubState", "--value", service) == "running"):
            try:
                run("/usr/local/bin/tako-server", "runtime-ctl", "check")
                print(f"Recovered {service} {old} -> {new}")
                return
            except subprocess.SubprocessError:
                pass
        time.sleep(0.25)
    raise RuntimeError(f"{service} failed to recover")


def main(action, *args):
    if action == "warm":
        status = control("status", app=args[0])
        if status["state"] != "running" or len(status["instances"]) != 1:
            raise RuntimeError(f"Expected one warm instance for {args[0]} immediately after deploy")
        return
    if action == "snapshot":
        print(json.dumps(workload(*args), sort_keys=True))
        return
    if (not Path("/.dockerenv").is_file() or socket.gethostname() not in {"server-ubuntu", "server-alma"}
            or os.getuid() != pwd.getpwnam("tako").pw_uid):
        raise RuntimeError("Proxy fault injection requires the disposable Tako Docker fixture")
    if action == "isolation":
        check_isolation()
    elif action == "enter":
        pid = primary()
        control("enter_upgrading", owner=OWNER)
        print(pid)
    elif action == "upgrade":
        reload_proxy(int(args[0]))
    elif action == "exit-upgrade":
        control("exit_upgrading", owner=OWNER)
        if control("server_info")["mode"] != "normal":
            raise RuntimeError("Rollback left the server in upgrade mode")
    elif action == "restart":
        old = primary()
        subprocess.run(["sudo", "-n", "/usr/local/bin/tako-server-service", "restart"],
                       check=True, timeout=90)
        print(f"Restarted primary {old} -> {wait_for_successor(old)}")
    elif action in {"crash", "interrupt-rollout"}:
        old = primary()
        os.kill(old, signal.SIGKILL)
        if action == "interrupt-rollout":
            restart_runtime("tako-runtime.service", False)
        print(f"systemd recovered primary {old} -> {wait_for_successor(old)}")
    elif action in {"runtime-restart", "runtime-crash"}:
        restart_runtime("tako-runtime.service", action == "runtime-crash")
    elif action == "broker-crash":
        restart_runtime("tako-runtime-network.service", True)
    elif action == "cold":
        if run("systemctl", "show", "-p", "ActiveState", "--value", UNIT) != "inactive":
            raise RuntimeError("Expected an inactive proxy before stopping containers")
        ids = [row["id"] for row in workload(*args).values()]
        for ident in ids:
            run("/usr/local/bin/tako-server", "runtime-ctl", "stop", ident)
        records = json.loads(run("/usr/local/bin/tako-server", "runtime-ctl", "list"))
        if any(record["running"] and record["id"] in ids for record in records):
            raise RuntimeError("Expected all fixture containers stopped")
    else:
        raise ValueError(action)


if __name__ == "__main__":
    main(*sys.argv[1:])
