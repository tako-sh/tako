#!/usr/bin/env python3
"""Interleaved, warm-cache launches in a dedicated rootless namespace anchor."""
import argparse
import contextlib
import ctypes
import errno
import json
import os
from pathlib import Path
import secrets
import select
import shutil
import signal
import subprocess
import sys
import time

import sdk

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import launch

RUNTIME = HERE.parents[2] / "tako-run"
BINARY = RUNTIME / "target/release/tako-run"
CGROUP = Path("/sys/fs/cgroup")
MASKS = (RUNTIME / "masked.txt").read_text().splitlines()
now = time.monotonic_ns


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def config(task, group, profile, use_sdk):
    spec = launch.bundle(task / "rootfs", task / "endpoint", "app", task.name)
    linux = spec["linux"]
    del linux["uidMappings"], linux["gidMappings"]
    linux.update(namespaces=[{"type": k} for k in ("pid", "mount", "uts", "ipc", "cgroup")]
                 + [{"type": "network", "path": str(task / "net")}],
                 cgroupsPath="/" + str(group.relative_to(CGROUP)),
                 seccomp=profile, maskedPaths=MASKS, rootfsPropagation="private")
    if use_sdk:
        spec["process"]["env"] = sdk.ENV
        spec["mounts"].append({"destination": sdk.BOOTSTRAP, "type": "bind",
                               "source": str(task / "secret"),
                               "options": ["bind", "ro", "nosuid", "nodev", "noexec"]})
    return spec


def write_plan(task, **settings):
    plan = dict(version=0, args=["/app"], env=["PATH=/", "LISTEN_UNIX=" + launch.SOCKET,
                "GOMAXPROCS=1"], hostname="bench", cwd="/", uid=0, gid=0, umask=0o022,
                memory=launch.LIMIT, pids=64, cpu_quota=100000,
                readonly=True, mounts=["endpoint"])
    plan.update(settings)
    path = task / "launch.json"
    path.touch(mode=0o600, exist_ok=False)
    path.write_text(json.dumps(plan))


def status(proc):
    return dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())


def verify(pid, task, group, use_sdk=False):
    proc = Path("/proc") / str(pid)
    driver = Path("/proc/self")
    for ns in ["mnt", "ipc", "pid", "uts", "cgroup", "net", "user"]:
        path = "ns/" + ns
        require((proc / path).samefile(driver / path) == (ns == "user"), f"wrong {ns} namespace")
    require((proc / "ns/net").samefile(task / "net"), "wrong endpoint network")
    require((proc / "cgroup").read_text().strip() == f"0::/{group.relative_to(CGROUP)}",
            "wrong cgroup")
    for key, expected in [("cpu.max", "100000 100000"), ("memory.max", "134217728"),
                          ("pids.max", "64")]:
        require((group / key).read_text().strip() == expected, key)
    fields = status(proc)
    require(fields["NoNewPrivs"].strip() == "1" and fields["Seccomp"].strip() == "2"
            and int(fields["Seccomp_filters"]) > int(status(driver)["Seccomp_filters"]),
            "missing NNP or seccomp")
    require(not fields["Groups"].strip(), "supplementary groups")
    for name in ("CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"):
        require(int(fields[name], 16) == 0, name)
    mounts = {row.split()[4]: set(row.split()[5].split(","))
              for row in (proc / "mountinfo").read_text().splitlines()}
    locked = {"nosuid", "nodev", "noexec"}
    require({"ro", "nosuid", "nodev"} <= mounts["/"], "unsafe root")
    require(locked | {"ro"} <= mounts["/proc"], "unsafe proc")
    require(locked | {"rw"} <= mounts["/run/bench"], "unsafe socket mount")
    require({"nosuid", "noexec"} <= mounts["/dev"], "unsafe dev")
    if use_sdk:
        require(locked | {"ro"} <= mounts[sdk.BOOTSTRAP], "unsafe SDK bootstrap")
    for path in MASKS:
        if Path(path).exists():
            require(path in mounts, f"unmasked {path}")


def cleanup(engine, group, crun, name):
    if group.exists():
        (group / "cgroup.kill").write_text("1")
    # Reap any adopted crun launchers. The resident process remains alive.
    deadline = now() + 5_000_000_000
    while True:
        try:
            if not os.waitpid(-1, os.WNOHANG)[0]:
                if not group.exists() or not (group / "cgroup.procs").read_text():
                    break
                require(now() < deadline, "unreaped task")
                time.sleep(.001)
        except ChildProcessError:
            break
    if engine == "crun":
        launch.run(*crun, "delete", "--force", name)
    elif group.exists():
        # A killed process can disappear from cgroup.procs while its last
        # thread is still exiting. Only a successful rmdir releases the name.
        while True:
            try:
                group.rmdir()
                break
            except OSError as error:
                if error.errno != errno.EBUSY or now() >= deadline:
                    raise
                time.sleep(.001)
    require(not group.exists(), "leaked cgroup")


def invoke(command, work, log, errors=None):
    # Python's wait(timeout) polls on older versions. Use a pidfd instead.
    with subprocess.Popen(command, cwd=work, stdin=subprocess.DEVNULL, stdout=log, stderr=errors) as child:
        with os.fdopen(os.pidfd_open(child.pid), "rb", 0) as fd:
            if not select.select([fd], [], [], 10)[0]:
                child.kill()
                raise TimeoutError("launcher")
        require(child.wait() == 0, "launch failed")
        return int(child.stdout.readline()) if child.stdout is not None else None


@contextlib.contextmanager
def resident(work, mode):
    with subprocess.Popen([BINARY, mode], cwd=work, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE) as server:
        try:
            yield server
        finally:
            server.stdin.close()
            try:
                require(server.wait(timeout=5) == 0, "resident launcher failed")
            except subprocess.TimeoutExpired:
                server.kill()
                raise


def checked(result):
    if result != 0:
        number = ctypes.get_errno()
        raise OSError(number, os.strerror(number))


def nonblocking(path, flags):
    return os.open(path, flags | os.O_NONBLOCK | os.O_NOFOLLOW)


@contextlib.contextmanager
def readers(task):
    with (open(task / "stdout.pipe", "r+b", buffering=0, opener=nonblocking) as output,
          open(task / "stderr.pipe", "r+b", buffering=0, opener=nonblocking) as errors):
        try:
            yield output.fileno()
        except BaseException:
            # An empty nonblocking FIFO returns None. Preserve the launch
            # failure whether or not the application wrote diagnostics.
            detail = errors.read(4096)
            if detail:
                print("task stderr:", detail.decode(errors="replace"), file=sys.stderr)
            raise


@contextlib.contextmanager
def writers(task):
    with (open(task / "stdout.pipe", "wb", buffering=0) as output,
          open(task / "stderr.pipe", "wb", buffering=0) as errors):
        yield output, errors


@contextlib.contextmanager
def bundle(work, use_sdk=False):
    # Match Tako's native namespace and overlay setup without timing
    # mount(8) or unshare(1) startup. This controller is single-threaded.
    require(not any(c in str(work) for c in ":,\\\n"), "unsafe overlay path")
    libc = ctypes.CDLL(None, use_errno=True)
    task = work / ("task-" + secrets.token_hex(16))
    task.mkdir(mode=0o700)
    for name in ("upper", "work", "rootfs", "endpoint"):
        (task / name).mkdir()
    for name in ("stdout", "stderr"):
        os.mkfifo(task / (name + ".pipe"), mode=0o600)
    net = task / "net"
    net.touch()
    target = task / "rootfs"
    with contextlib.ExitStack() as stack:
        with open("/proc/self/ns/net", "rb") as old:
            os.unshare(os.CLONE_NEWNET)
            try:
                if use_sdk:
                    sdk.loopback()
                checked(libc.mount(b"/proc/self/ns/net", bytes(net), None, 4096, None))  # MS_BIND
                stack.callback(lambda: checked(libc.umount(bytes(net))))
            finally:
                os.setns(old.fileno(), os.CLONE_NEWNET)
        options = f"lowerdir={work}/lower,upperdir={task}/upper,workdir={task}/work,userxattr"
        checked(libc.mount(b"overlay", bytes(target), b"overlay", 6, options.encode()))  # nosuid,nodev
        stack.callback(lambda: checked(libc.umount(bytes(target))))
        with readers(task) as stdout:
            yield task, stdout
    # Never walk a merged image or remove recovery state after a failure.
    shutil.rmtree(task)


def sample(engine, work, parent, profile, server, use_sdk):
    wake = now()
    with bundle(work, use_sdk) as (task, stdout), contextlib.ExitStack() as stack:
        if use_sdk:
            token = secrets.token_hex(32)
            secret = task / "secret"
            secret.touch(mode=0o600, exist_ok=False)
            secret.write_text(json.dumps(dict(token=token)))
        group = parent / task.name
        require(not group.exists(), "task name already used")
        crun = [launch.crun_override() or "crun", "--root", work / "state", "--cgroup-manager=cgroupfs"]
        if engine == "crun":
            (task / "config.json").write_text(json.dumps(config(task, group, profile, use_sdk)))
            log, errors = stack.enter_context(writers(task))
            command = [*crun, "run", "-d", "--pid-file", task / "pid", "-b", task, task.name]
        else:
            if use_sdk:
                write_plan(task, env=sdk.ENV, mounts=["endpoint", "secret"])
            else:
                write_plan(task)
            command = [BINARY, "run", task.name]
        stack.callback(cleanup, engine, group, crun, task.name)
        start = now()
        wall = time.time_ns()
        if engine == "crun":
            invoke(command, work, log, errors)
            pid = int((task / "pid").read_text())
        elif engine == "tako-launch":
            pid = invoke(command, work, subprocess.PIPE)
        else:
            server.stdin.write(task.name.encode() + b"\n")
            server.stdin.flush()
            require(select.select([server.stdout], [], [], 10)[0], "resident timeout")
            response = server.stdout.readline()
            require(response.strip().isdigit(), "resident launch failed")
            pid = int(response)
        launched = now()
        with os.fdopen(os.pidfd_open(pid), "rb", 0) as fd:
            if use_sdk:
                elapsed, first = sdk.probe(task, fd, token, start)
            else:
                while True:
                    try:
                        launch.request(task / "endpoint/http.sock", pid)
                        break
                    except (FileNotFoundError, ConnectionRefusedError):
                        require(now() - start < 5_000_000_000, "HTTP timeout")
                        require(not select.select([fd], [], [], .0001)[0], "premature exit")
                first = now()
                ready, request = map(json.loads, os.read(stdout, 8192).splitlines())
                elapsed = ready["ready_ns"] - wall
                require(ready["pid"] == 1 and 0 < elapsed <= request["first_request_ns"] - wall <= first - start,
                        "invalid application timestamps")
            verify(pid, task, group, use_sdk)
            stop = now()
            signal.pidfd_send_signal(fd.fileno(), signal.SIGTERM)
            require(select.select([fd], [], [], 5)[0], "stop timeout")
            require(os.waitpid(pid, 0)[1] == 0, "unclean exit")
    return dict(engine=engine, launch_ms=(launched - start) / 1e6,
                wake_http_ms=(first - wake) / 1e6, wake_ready_ms=(start - wake + elapsed) / 1e6,
                stop_ms=(now() - stop) / 1e6,
                prepare_ms=(start - wake) / 1e6,
                app_ready_ms=elapsed / 1e6, first_http_ms=(first - start) / 1e6)


def setup():
    os.umask(0o022)
    require(os.geteuid() == 0 and int(Path("/proc/self/uid_map").read_text().split()[1]) > 0,
            "run inside the rootless anchor")
    current = Path(Path("/proc/self/cgroup").read_text().strip().removeprefix("0::/"))
    require(current.name == "driver" and ".." not in current.parts, "need dedicated driver cgroup")
    parent = CGROUP / current.parent
    require(ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) == 0, "PR_SET_CHILD_SUBREAPER")
    signal.signal(signal.SIGTERM, launch.terminate)
    return parent


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("layout", type=Path)
    parser.add_argument("--workload", required=True, choices=("rust", "go", "sdk"))
    parser.add_argument("--samples", type=int, default=1000)
    parser.add_argument("--warmups", type=int, default=16)
    args = parser.parse_args()
    require(args.samples > 0 and args.warmups >= 0, "invalid count")
    parent = setup()
    profile = json.loads(launch.run(BINARY, "profile"))
    with launch.private_work("tl-") as work, resident(work, "serve") as server:
        root = work / "lower"
        for name in ["proc", "dev", "run/bench"]:
            (root / name).mkdir(parents=True)
        use_sdk = args.workload == "sdk"
        if use_sdk:
            (root / sdk.BOOTSTRAP.lstrip("/")).touch()
        program = args.workload + "-http"
        manifest, _ = launch.prepare(args.layout, root, program)
        (root / program).rename(root / "app")
        engines = ["crun", "tako-launch", "tako-resident", "tako-original"]
        print(json.dumps(dict(manifest=manifest, workload=args.workload, samples=args.samples,
                              warmups=args.warmups, engines=engines)), flush=True)
        with resident(work, "serve-original") as original:
            for i in range(-args.warmups, args.samples):
                offset = (i // 2) % len(engines)
                order = engines[offset:] + engines[:offset]
                for engine in order[::-1] if i % 2 else order:
                    launcher = original if engine == "tako-original" else server
                    row = sample(engine, work, parent, profile, launcher, use_sdk)
                    if i >= 0:
                        print(json.dumps(dict(row, sample=i), separators=(",", ":")), flush=True)
        require(not list(parent.glob("task-*")), "task cgroups after scale to zero")
        require(str(work) not in Path("/proc/self/mountinfo").read_text(), "leaked generation mount")
        print(json.dumps(dict(idle_launcher_pss_kib=launch.memory(server.pid)["app_pss_kib"])))


if __name__ == "__main__":
    main()
