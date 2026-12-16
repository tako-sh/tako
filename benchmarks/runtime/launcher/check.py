#!/usr/bin/env python3
"""Destructive lifecycle tests restricted to fresh private fixture generations."""
import contextlib
import json
import os
from pathlib import Path
import select
import shutil
import socket
import subprocess
import sys
import time

from compare import BINARY, bundle, cleanup, launch, require, setup, verify, write_plan


def command(work, *args, expected=0, stdin=None, pass_fds=()):
    result = subprocess.run([BINARY, *args], input=stdin, capture_output=True, cwd=work,
                            timeout=10, pass_fds=pass_fds)
    require(result.returncode == expected, (args[0], result.returncode, result.stderr))
    return result.stdout


@contextlib.contextmanager
def generation(work, parent):
    with bundle(work) as (task, output):
        try:
            yield task, output
        finally:
            cleanup("tako-launch", parent / task.name, None, task.name)


def hook(work, parent):
    for code in (0, 42):
        with generation(work, parent) as (task, _):
            write_plan(task, args=["/release-job", str(code)])
            (task / "endpoint/release").touch()
            command(work, "job", task.name, expected=code)
            require((task / "job.result").read_text().strip() == str(code), "wrong receipt")
            cleanup("tako-launch", parent / task.name, None, task.name)
            # Losing the receipt is ambiguous even after the leaf was removed.
            (task / "job.result").unlink()
            command(work, "job", task.name, expected=1)
            command(work, "run", task.name, expected=1)
            require((task / "endpoint/attempts").read_text() == f"{code}\n", "hook replay")


def interrupted_hook(work, parent):
    with generation(work, parent) as (task, _):
        write_plan(task, args=["/release-job", "0"])
        attempts = task / "endpoint/attempts"
        with subprocess.Popen([BINARY, "job", task.name], cwd=work) as recorder:
            try:
                deadline = time.monotonic() + 5
                while not attempts.exists() or not attempts.stat().st_size:
                    require(time.monotonic() < deadline, "hook did not start")
                    time.sleep(.005)
                recorder.kill()
            finally:
                (task / "endpoint/release").touch()
        cleanup("tako-launch", parent / task.name, None, task.name)
        require(not (task / "job.result").exists(), "fabricated hook success")
        command(work, "job", task.name, expected=1)
        require(attempts.read_text() == "0\n", "interrupted hook replayed")


def start_replica(work, task, log, volume):
    if not volume.exists():
        volume.mkdir()
    # Hand a named directory to one writer at a time, including across
    # generations. No external source paths enter the launch plan.
    volume.rename(task / "data")
    write_plan(task, args=["/probe", "replica"], env=["REPLICA=" + volume.name],
               readonly=False, pids=1, mounts=["data", "endpoint"])
    pid = int(command(work, "run", task.name))
    require(select.select([log], [], [], 5)[0] and os.read(log, 256) == b"ready\n",
            "replica not ready")
    require((task / "data/id").read_text() == volume.name, "wrong volume")
    return pid


def replicas(work, parent):
    with generation(work, parent) as (peer, output):
        peer_pid = start_replica(work, peer, output, work / "peer")
        data = work / "primary"
        for attempt in range(2):
            with generation(work, parent) as (task, log):
                pid = start_replica(work, task, log, data)
                with os.fdopen(os.pidfd_open(pid), "rb", 0) as fd:
                    if attempt == 0:
                        (parent / task.name / "cgroup.kill").write_text("1")
                    else:
                        (task / "endpoint/stop").touch()
                    require(select.select([fd], [], [], 5)[0], "replica stop timeout")
                    require(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) == (-9 if attempt == 0 else 0),
                            "incorrect replica exit")
                command(work, "state", task.name, expected=1)
                (task / "data").rename(data)
                require(int(command(work, "state", peer.name)) == peer_pid, "peer was restarted")
                require((peer / "data/id").read_text() == "peer", "peer data changed")
        (peer / "endpoint/stop").touch()
        with os.fdopen(os.pidfd_open(peer_pid), "rb", 0) as fd:
            require(select.select([fd], [], [], 5)[0], "peer stop timeout")
            require(os.waitpid(peer_pid, 0)[1] == 0, "incorrect peer exit")


def exec_command(task, pid, operation):
    path = task / "exec.json"
    path.touch(mode=0o600, exist_ok=False)
    path.write_text(json.dumps(["/probe", operation]))
    return ["exec", task.name, str(pid)]


def workers(work, parent):
    with (generation(work, parent) as (task, output), generation(work, parent) as (other, _),
          socket.socket(socket.AF_UNIX) as listener, open("/dev/null", "rb") as sentinel):
        for item in (task, other):
            (item / "data").mkdir()
            (item / "secret").write_text("token")
            (item / "sdk").mkdir()
        listener.bind(str(task / "sdk/sdk.sock"))
        listener.settimeout(5)
        listener.listen()
        write_plan(task, args=["/probe", "worker"], env=["TASK=first"], hostname="worker",
                   cwd="/data", mounts=["sdk", "secret", "data", "endpoint"])
        write_plan(other, args=["/release-job", "0"])
        second = int(command(work, "run", other.name))
        os.environ["SENTINEL"] = "must not be inherited"
        with subprocess.Popen([BINARY, "serve"], cwd=work, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, pass_fds=(sentinel.fileno(),)) as server:
            server.stdin.write(b"../other\n")
            server.stdin.flush()
            require(select.select([server.stdout], [], [], 5)[0] and server.stdout.readline() == b"error\n",
                    "bad request compromised launcher")
            server.stdin.write(task.name.encode() + b"\n")
            server.stdin.flush()
            require(select.select([server.stdout], [], [], 5)[0], "handoff timeout")
            first = int(server.stdout.readline())
            server.kill()
        with listener.accept()[0] as peer:
            require(peer.recv(10) == b"ready", "SDK handshake")
        require(select.select([output], [], [], 5)[0] and os.read(output, 256) == b"started\n",
                "lost worker log")
        require(int(command(work, "state", task.name)) == first, "lost task identity")
        record = (task / "init").read_bytes()
        (task / "init").write_text(f"{first} 0")
        command(work, "state", task.name, expected=1)
        (task / "init").write_bytes(record)
        verify(first, task, parent / task.name)
        verify(second, other, parent / other.name)
        require(not (other / "data/marker").exists(), "cross-task write")
        require((task / "data/marker").read_text() == "worker", "missing data")
        # A fresh process must be able to inspect and enter only the right init.
        command(work, *exec_command(task, second, "health"), expected=1)
        reply = command(work, *exec_command(task, first, "health"), stdin=b"ping")
        require(reply == b"healthy\n", "exec I/O")
        with subprocess.Popen([BINARY, *exec_command(task, first, "block")],
                              cwd=work, stdout=subprocess.PIPE) as helper:
            require(select.select([helper.stdout], [], [], 5)[0], "exec timeout")
            require(helper.stdout.readline() == b"blocking\n", "missing exec")
            members = (parent / task.name / "cgroup.procs").read_text().splitlines()
            child, = [int(item) for item in members if int(item) != first]
            with os.fdopen(os.pidfd_open(child), "rb", 0) as fd:
                helper.kill()
                require(select.select([fd], [], [], 5)[0], "orphaned exec")
                require(os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]) == -9,
                        "cancelled exec was not killed")
        (task / "data/stop").touch()
        (other / "endpoint/release").touch()
        for pid, expected in ((first, 42), (second, 0)):
            with os.fdopen(os.pidfd_open(pid), "rb", 0) as fd:
                require(select.select([fd], [], [], 5)[0], "exit timeout")
                require(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) == expected, "lost exit")


def nonroot(work, parent):
    with generation(work, parent) as (task, _):
        os.chown(task / "endpoint", 1000, 1001)
        write_plan(task, args=["/release-job", "0"], uid=1000, gid=1001, umask=0o077)
        (task / "endpoint/release").touch()
        command(work, "job", task.name)
        marker = (task / "endpoint/attempts").stat()
        require((marker.st_uid, marker.st_gid) == (1000, 1001), "incorrect mapped identity")


def rejected(work, parent):
    for change in [dict(args=["/missing"]), dict(mounts=["arbitrary"]), dict(hooks=[]),
                   dict(memory=0), dict(cwd="/proc/self/fd/3"), dict(args=["relative"]), dict(version=1)]:
        with generation(work, parent) as (task, _):
            change.setdefault("args", ["/release-job", "0"])
            write_plan(task, **change)
            command(work, "run", task.name, expected=1)
    with generation(work, parent) as (task, _):
        write_plan(task, args=["/release-job", "0"])
        mount = task / "rootfs/run/bench"
        mount.rmdir()
        mount.symlink_to("/data")
        command(work, "run", task.name, expected=1)
        require(not (task / "endpoint/attempts").exists(), "symlink accepted")


if __name__ == "__main__":
    parent = setup()
    with launch.private_work("tc-") as work:
        root = work / "lower"
        for path in ("proc", "dev", "run/bench", "run/tako", "data"):
            (root / path).mkdir(parents=True)
        (root / "run/tako-bootstrap.json").touch()
        root.chmod(0o755)
        launch.prepare(Path(sys.argv[1]), root, "release-job")
        shutil.copy(sys.argv[2], root / "probe")
        for test in (hook, interrupted_hook, workers, replicas, nonroot, rejected):
            test(work, parent)
            print(test.__name__, "passed", flush=True)
