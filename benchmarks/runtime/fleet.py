#!/usr/bin/env python3
"""One rootless supervisor per fleet size, one prepared Go rootfs for all runs."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import platform
import secrets
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

import density
import launch
from lifecycle import wait_for


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def emit(**fields):
    print(json.dumps(fields), flush=True)


def disk_bytes(root):
    # Linux st_blocks counts allocated 512-byte blocks. Count each inode once.
    blocks = {}
    for entry in [root, *root.rglob("*")]:
        stat = entry.lstat()
        blocks[stat.st_dev, stat.st_ino] = stat.st_blocks
    return sum(blocks.values()) * 512


def prepare_apps(work, count):
    apps = work / "apps"
    apps.mkdir(mode=0o700)
    tasks = []
    for _ in range(count):
        name = "tb" + secrets.token_hex(5)
        task = apps / name
        task.mkdir(mode=0o700)
        (task / "states").mkdir(mode=0o700)
        (task / "endpoint").mkdir(mode=0o700)
        (task / "name").write_text(name)
        spec = launch.bundle(work / "rootfs", task / "endpoint", "go-http", name)
        (task / "config.json").write_text(json.dumps(spec))
        tasks.append(task)
    return tasks


def control(work, supervisor, task, op=b"?") -> int | None:
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(30)
        conn.connect(str(work / "control"))
        creds = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("iII"))
        pid, uid, _ = struct.unpack("iII", creds)
        check(pid == supervisor and uid == os.geteuid(), "unexpected supervisor identity")
        conn.sendall(op + task.name.encode("ascii"))
        if op == b"A":
            check(conn.recv(1) == b"+", f"activation failed for {task.name}")
            return None
        with conn.makefile("rb") as stream:
            line = stream.readline(32)
        check(line.endswith(b"\n") and line[:-1].isdigit(), "invalid task status")
        return int(line)


def snapshot(work, supervisor, scope):
    time.sleep(density.SETTLE)
    stats = launch.memory(supervisor)
    return {
        "supervisor_pss_kib": stats["app_pss_kib"],
        "supervisor_cgroup_bytes": stats["cgroup_bytes"],
        "user_slice": density.accounting(scope) if scope else None,
        "app_disk_bytes": disk_bytes(work / "apps"),
    }


def measure(work, tasks, supervisor, groups, scope):
    def query(task, op=b"?"):
        return control(work, supervisor, task, op)

    def sleeping():
        for task in tasks:
            check(query(task) == 0, f"{task.name} still running")
            leftover = set(os.listdir(task / "states")) - {".cache", ".empty-directory"}
            check(not leftover and not (task / "endpoint/http.sock").exists()
                  and not (task / "pid").exists(), f"task state leaked for {task.name}")
        return snapshot(work, supervisor, scope)

    before = sleeping()
    activations = []
    fds = {}
    with ExitStack() as handles:
        for task in tasks:
            start = launch.now()
            query(task, b"A")
            activations.append((launch.now() - start) / 1e6)
            pid = query(task)
            check(pid > 1, f"missing workload for {task.name}")
            fd = os.pidfd_open(pid)
            handles.callback(os.close, fd)
            fds[fd] = ("app", pid, None)
            group = density.cgroup(pid)
            groups.add(group)
            # crun typically places the payload in <unit>.scope/container.
            # Both the payload cgroup and its dedicated scope must disappear.
            if group.parent.name.endswith(".scope") and task.name in group.parent.name:
                groups.add(group.parent)
            check((work / "rootfs/go-http").samefile(f"/proc/{pid}/exe"),
                  f"{task.name} did not share the prepared executable")
            launch.request(task / "endpoint/http.sock", pid)

        running = snapshot(work, supervisor, scope)
        # Reuse density's controller, distinct cgroup and pidfd liveness checks.
        stats = density.measure(fds, "fleet", scope or Path("/sys/fs/cgroup"), groups)
        if scope:
            check(not stats["outside_cgroup_scope"], "application outside the user slice")
        check(density.cgroup(supervisor) not in groups, "app shares supervisor cgroup")
        pss = running["supervisor_pss_kib"]
        app_pss = stats["pss_kib"]["app"]
        running.update(app_pss_kib=app_pss, app_cgroup_bytes=stats["app_cgroup_bytes"],
                       total_pss_kib=None if pss is None or app_pss is None else pss + app_pss)
        start = launch.now()
        for task in tasks:
            check(query(task, b"S") == 0, f"stop failed for {task.name}")
        check(not density.wait_exit(fds, 10), "workloads did not exit")
        wait_for(lambda: not any(group.exists() for group in groups), 15)
        stop_ms = (launch.now() - start) / 1e6
    after = sleeping()
    return dict(sleeping=before, running=running, stopped=after,
                activation_ms=activations, stop_cleanup_ms=stop_ms,
                shared_executables=1, remaining_cgroups=0)


def cleanup(work, unit, tasks, groups):
    # Stop the launcher before touching its private OCI state. Retain the work
    # directory on incomplete cleanup so a failed run can be recovered.
    ctl = ["systemctl", "--user"]
    if launch.run(*ctl, "show", unit, "--property=LoadState", "--value") != "not-found":
        launch.run(*ctl, "stop", unit)
    failures = []
    for task in tasks:
        if (task / "states" / task.name).exists():
            try:
                launch.run("crun", "--root", str(task / "states"), "--systemd-cgroup",
                           "delete", "--force", task.name)
            except (OSError, subprocess.SubprocessError) as error:
                failures.append(error)
    if failures:
        raise ExceptionGroup(f"cleanup incomplete, inspect {work}", failures)
    wait_for(lambda: not any(group.exists() for group in groups), 15)
    (work / "control").unlink(missing_ok=True)
    shutil.rmtree(work / "apps")


def sample(work, runtime, count):
    tasks = prepare_apps(work, count)
    unit = f"tako-fleet-{secrets.token_hex(6)}.service"
    # User journal access varies across hosted runners. Capture both the
    # supervisor's errors and crun's stderr before cleanup removes the bundle.
    errors = work / f"{unit}.log"
    groups = set()
    scope = Path(f"/sys/fs/cgroup/user.slice/user-{os.getuid()}.slice")
    if not (scope / "memory.current").is_file():
        scope = None
    baseline = density.accounting(scope) if scope else None
    try:
        start = launch.now()
        launch.run("systemd-run", "--user", "--quiet", "--collect", "--service-type=exec",
                   "--unit", unit, "--working-directory", str(work),
                   "--property", f"StandardError=append:{errors}",
                   "--setenv=PATH=" + os.environ["PATH"], str(runtime), "fleet")
        pid = int(launch.run("systemctl", "--user", "show", unit, "--property=MainPID", "--value"))
        check(pid > 1, "missing fleet supervisor")
        wait_for(lambda: control(work, pid, tasks[0]) == 0)
        startup_ms = (launch.now() - start) / 1e6
        if scope:
            check(density.cgroup(pid).is_relative_to(scope), "supervisor outside the user slice")
        with os.fdopen(os.pidfd_open(pid), "rb", 0) as fd:
            result = measure(work, tasks, pid, groups, scope)
            check(not select.select([fd], [], [], 0)[0], "supervisor exited during sampling")
    except Exception as error:
        if errors.is_file():
            error.add_note(errors.read_text(errors="replace")[-4096:])
        raise
    finally:
        cleanup(work, unit, tasks, groups)
    emit(engine="fleet", copies=count, supervisor_pid=pid, startup_ms=startup_ms,
         before_user_slice=baseline, after_user_slice=density.accounting(scope) if scope else None,
         **result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("layout", type=Path)
    parser.add_argument("runtime", type=Path)
    parser.add_argument("--counts", nargs="+", type=int, choices=[1, 10, 50], default=[1, 10, 50])
    args = parser.parse_args()
    if os.geteuid() == 0:
        parser.error("run as a rootless user")
    signal.signal(signal.SIGTERM, launch.terminate)
    runtime = args.runtime.resolve(strict=True)
    layout = args.layout.resolve(strict=True)
    work = Path(tempfile.mkdtemp(prefix="tbf-", dir=Path.home()))
    try:
        start = launch.now()
        manifest = json.loads((layout / "index.json").read_bytes())["manifests"][0]["digest"]
        launch.run(str(runtime), "prepare", str(layout), manifest, cwd=work)
        prepare_ms = (launch.now() - start) / 1e6
        emit(manifest=manifest, kernel=platform.release(), machine=platform.machine(),
             prepare_ms=prepare_ms, rootfs_disk_bytes=disk_bytes(work / "rootfs"),
             workload="go", settle_s=density.SETTLE)
        for count in args.counts:
            sample(work, runtime, count)
    except BaseException:
        if (work / "apps").exists():
            print(f"Inspect incomplete fleet state in {work}", file=sys.stderr)
        else:
            shutil.rmtree(work)
        raise
    shutil.rmtree(work)


if __name__ == "__main__":
    main()
