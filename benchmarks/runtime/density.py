#!/usr/bin/env python3
"""Rootless idle density of launch.py fixtures. Run on a dedicated Linux host.

Warm each copy sequentially, then sample all copies together. PSS covers the
tracked processes. Signed host and cgroup deltas also include page cache and
background activity, and can remain nonzero after all processes have exited.
"""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import platform
import secrets
import select
import signal
import subprocess
import tempfile
import time

import launch

ENGINES = ["native", "crun", "youki", "podman-run", "podman-cli"]
ROLES = ["app", "conmon", "observer"]
SETTLE = 1.0


def cgroup(pid):
    rel = (Path("/proc") / str(pid) / "cgroup").read_text().strip().split("::")[1]
    if not rel.startswith("/") or ".." in Path(rel).parts:
        raise ValueError("run from the host cgroup namespace")
    return Path("/sys/fs/cgroup") / rel.lstrip("/")


def accounting(scope):
    # Keep the accounting boundary fixed across all three readings. Under
    # systemd, the user slice includes sibling container and conmon scopes.
    current = int((scope / "memory.current").read_text())
    available = next(int(line.split()[1]) for line in Path("/proc/meminfo").read_text().splitlines()
                     if line.startswith("MemAvailable:"))
    return {"cgroup_bytes": current, "mem_available_kib": available}


def measure(processes, engine, scope, groups):
    pss = {role: [] for role in ROLES}
    app_groups = {}
    outside = 0
    for role, pid, cid in processes.values():
        group = cgroup(pid)
        if not group.is_relative_to(scope):
            outside += 1
        if role == "conmon" and cid in str(group):
            groups.add(group)
        stats = launch.memory(pid)
        pss[role].append(stats["app_pss_kib"])
        if role == "app" and engine != "native":
            if (stats["memory_limit"], stats["pids_limit"], stats["cpu_limit"]) != (
                    str(launch.LIMIT), "64", "100000 100000"):
                raise RuntimeError("fixture resource limits not applied")
            if group in app_groups:
                raise RuntimeError("expected a dedicated cgroup per container")
            groups.add(group)
            app_groups[group] = stats["cgroup_bytes"]
    if select.select(list(processes), [], [], 0)[0]:
        raise RuntimeError("a tracked process exited before idle sampling completed")
    totals = {role: sum(values) if None not in values else None for role, values in pss.items()}
    return {"process_counts": {role: len(values) for role, values in pss.items()},
            "pss_kib": totals,
            "total_pss_kib": sum(totals.values()) if None not in totals.values() else None,
            "outside_cgroup_scope": outside,
            "app_cgroup_bytes": sum(app_groups.values()) if app_groups else None}


def wait_exit(fds, timeout):
    pending = set(fds)
    deadline = time.monotonic() + timeout
    while pending:
        done = select.select(list(pending), [], [], max(0, deadline - time.monotonic()))[0]
        if not done:
            break
        pending.difference_update(done)
    return pending


def start(engine, work, program, tag, processes, resources, containers, cidfiles):
    name = "tb" + secrets.token_hex(6)
    task = work / name
    endpoint = task / "endpoint"
    endpoint.mkdir(parents=True)
    path = endpoint / "http.sock"
    pidfile = task / "pid"
    root = work / "rootfs"

    def track(role, pid, cid=None):
        fd = os.pidfd_open(pid)
        resources.callback(os.close, fd)
        processes[fd] = (role, pid, cid)
        return pid

    def spawn(role, args, **kwargs):
        child = subprocess.Popen(args, stdout=subprocess.DEVNULL, **kwargs)
        resources.callback(launch.reap, child)
        return track(role, child.pid)

    if engine == "native":
        pid = spawn("app", [root / program], env={"LISTEN_UNIX": str(path), "GOMAXPROCS": "1"})
    elif engine.startswith("podman"):
        conmon = task / "conmon"
        cidfile = task / "cid"
        cidfiles[cidfile] = None
        command = launch.podman_command()
        args = ["--cidfile", str(cidfile), "--conmon-pidfile", str(conmon),
                *launch.podman_args(name, work, endpoint, tag)]
        if engine == "podman-cli":
            launch.run("podman", "image", "exists", tag)
            cidfiles[cidfile] = cid = launch.run(*command, "create", *args)
            launch.run("systemd-run", "--user", "--scope", "--collect", "--quiet",
                       "--", "podman", "start", cid)
            pid = track("app", int(launch.run("podman", "inspect", "--format", "{{.State.Pid}}", cid)))
            spawn("observer", ["podman", "wait", cid])
            spawn("observer", ["podman", "logs", "--follow", cid])
        else:
            cidfiles[cidfile] = cid = launch.run(*command, "run", "-d", "--pidfile", str(pidfile), *args)
            pid = track("app", int(pidfile.read_text()))
        track("conmon", int(conmon.read_text()), cid)
    else:
        cmd = launch.oci_command(engine, work)
        (task / "config.json").write_text(json.dumps(launch.bundle(root, endpoint, program, name)))
        containers.callback(launch.run, *cmd, "delete", "--force", name)
        subprocess.run([*cmd, "run", "-d", "--pid-file", str(pidfile), "-b", str(task), name],
                       stdout=subprocess.DEVNULL, check=True, timeout=60)
        pid = track("app", int(pidfile.read_text()))

    deadline = time.monotonic() + 60
    while True:
        try:
            launch.request(path, pid)
            return
        except (FileNotFoundError, ConnectionRefusedError):
            if time.monotonic() >= deadline:
                raise TimeoutError("waiting for fixture readiness")
            time.sleep(0.01)


def sample(engine, count, work, program, tag, iteration):
    processes = {}
    harness = cgroup(os.getpid())
    scope = next((p for p in harness.parents if p.name == f"user-{os.getuid()}.slice"), harness)
    groups = set()
    before = accounting(scope)
    with ExitStack() as resources, ExitStack() as containers:
        cidfiles = {}
        containers.callback(launch.remove_podman, cidfiles)
        for _ in range(count):
            start(engine, work, program, tag, processes, resources, containers, cidfiles)
        time.sleep(SETTLE)
        row = measure(processes, engine, scope, groups)
        idle = accounting(scope)
        ts = launch.now()
        apps = [fd for fd, (role, _, _) in processes.items() if role == "app"]
        for fd in apps:
            signal.pidfd_send_signal(fd, signal.SIGTERM)
        if wait_exit(apps, 10):
            raise TimeoutError("shutdown of idle applications")
        containers.close()
        pending = wait_exit(processes, 10)
        row["stop_cleanup_ms"] = (launch.now() - ts) / 1e6
        row["remaining_processes"] = [processes[fd][0] for fd in pending]
    time.sleep(SETTLE)
    after = accounting(scope)
    remaining = []
    for group in groups:
        try:
            events = (group / "cgroup.events").read_text().splitlines()
        except FileNotFoundError:
            continue
        remaining.append("populated 1" in events)
    row.update(engine=engine, copies=count, sample=iteration, before=before, idle=idle, after=after,
               cgroup_scope="harness" if scope == harness else "user_slice",
               idle_cgroup_delta_bytes=idle["cgroup_bytes"] - before["cgroup_bytes"],
               post_cgroup_delta_bytes=after["cgroup_bytes"] - before["cgroup_bytes"],
               idle_host_delta_kib=before["mem_available_kib"] - idle["mem_available_kib"],
               post_host_delta_kib=before["mem_available_kib"] - after["mem_available_kib"],
               remaining_cgroups=len(remaining), populated_cgroups=sum(remaining))
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("layout", type=Path)
    parser.add_argument("--samples", type=int, default=1)
    parser.add_argument("--workload", choices=["go", "rust"], default="go")
    parser.add_argument("--counts", nargs="+", type=int, choices=[1, 10, 50], default=[1, 10, 50])
    parser.add_argument("--engines", nargs="+", choices=ENGINES, default=ENGINES)
    args = parser.parse_args()
    if os.getuid() == 0 or args.samples < 1:
        parser.error("run as a rootless user with at least one sample")
    signal.signal(signal.SIGTERM, launch.terminate)
    with tempfile.TemporaryDirectory(prefix="tbd-", dir=Path.home()) as d:
        work = Path(d)
        root = work / "rootfs"
        for subdir in ("dev", "proc", "run/bench"):
            (root / subdir).mkdir(parents=True)
        (work / "states").mkdir()
        (work / "profile.json").write_text(json.dumps(launch.PROFILE))
        program = args.workload + "-http"
        manifest = launch.prepare(args.layout, root, program)
        tag = f"localhost/tako-bench-{args.workload}:latest"
        print(json.dumps({"kernel": platform.release(), "machine": platform.machine(),
                          "manifest": manifest, "workload": args.workload, "settle_s": SETTLE}), flush=True)
        for n in range(args.samples):
            for count in args.counts:
                for engine in args.engines:
                    row = sample(engine, count, work, program, tag, n)
                    print(json.dumps(row), flush=True)
                    if row["remaining_processes"] or row["populated_cgroups"]:
                        raise RuntimeError("benchmark processes did not stop")


if __name__ == "__main__":
    main()
