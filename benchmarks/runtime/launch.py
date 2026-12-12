#!/usr/bin/env python3
"""Rootless launch comparator for the trusted, single-file scratch fixtures only."""
import argparse
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import resource
import secrets
import select
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import time

now = time.perf_counter_ns


def run(*cmd, **kwargs):
    return subprocess.run(cmd, check=True, stdout=subprocess.PIPE, text=True,
                          timeout=60, **kwargs).stdout.strip()


def prepare(layout, root, program):
    def read(desc):
        algo, digest = desc["digest"].split(":")
        if algo != "sha256" or len(digest) != 64 or not all(x in "0123456789abcdef" for x in digest):
            raise ValueError("unexpected fixture digest")
        data = (layout / "blobs" / algo / digest).read_bytes()
        if len(data) != desc["size"] or hashlib.sha256(data).hexdigest() != digest:
            raise ValueError("corrupt fixture")
        return data

    entry, = json.loads((layout / "index.json").read_bytes())["manifests"]
    manifest = json.loads(read(entry))
    config = json.loads(read(manifest["config"]))
    layer, = manifest["layers"]
    arch = {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()]
    if (config["os"], config["architecture"], config["config"]["Entrypoint"],
        config["rootfs"]["diff_ids"]) != ("linux", arch, ["/" + program], [layer["digest"]]):
        raise ValueError("wrong benchmark image")
    with tarfile.open(mode="r:", fileobj=io.BytesIO(read(layer))) as archive:
        member, = archive.getmembers()
        if not member.isfile() or member.name != program or member.issparse():
            raise ValueError("expected one benchmark executable")
        binary = root / program
        binary.write_bytes(archive.extractfile(member).read())
        binary.chmod(0o555)
    return entry["digest"]


# The same allowlist is used for the two OCI engines and for Podman. This
# restricted workload policy is not a generic profile for user Dockerfiles.
PROFILE = {"defaultAction": "SCMP_ACT_ERRNO", "defaultErrnoRet": 38, "syscalls": [{
    "action": "SCMP_ACT_ALLOW",
    "names": """access faccessat faccessat2 stat lstat accept accept4 arch_prctl bind brk chdir clock_gettime clock_nanosleep
    clone close connect dup dup2 dup3 epoll_create1 epoll_ctl epoll_pwait epoll_wait
    eventfd2 execve exit exit_group fcntl fstat futex getcwd getdents64 getegid geteuid
    getgid getpeername getpid getppid getrandom getsockname getsockopt gettid getuid
    ioctl listen lseek madvise mmap mprotect munmap nanosleep newfstatat openat
    pipe2 poll ppoll prctl pread64 prlimit64 read readlink readlinkat recvfrom recvmsg
    restart_syscall rseq rt_sigaction rt_sigprocmask rt_sigreturn sched_getaffinity
    sched_yield sendmsg sendto set_robust_list set_tid_address setsockopt shutdown
    sigaltstack socket socketpair statx tgkill umask uname unlink unlinkat write writev""".split()
}]}
LIMIT = 128 * 1024**2
SOCKET = "/run/bench/http.sock"


def bundle(root, endpoint, program, name):
    def mapping(ident):
        return [{"hostID": ident, "containerID": 0, "size": 1}]

    return {
        "ociVersion": "1.0.2", "hostname": "bench",
        "root": {"path": str(root), "readonly": True},
        "process": {
            "user": {"uid": 0, "gid": 0}, "args": ["/" + program], "cwd": "/",
            "env": ["PATH=/", "LISTEN_UNIX=" + SOCKET, "GOMAXPROCS=1"], "noNewPrivileges": True,
            "capabilities": {k: [] for k in ("bounding", "permitted", "inheritable", "effective", "ambient")},
        },
        "mounts": [
            {"destination": "/proc", "type": "proc", "source": "proc",
             "options": ["ro", "nosuid", "nodev", "noexec"]},
            {"destination": "/dev", "type": "tmpfs", "source": "tmpfs",
             "options": ["nosuid", "noexec", "mode=755", "size=1048576"]},
            {"destination": "/run/bench", "type": "bind", "source": str(endpoint),
             "options": ["bind", "nosuid", "nodev", "noexec"]},
        ],
        "linux": {
            "namespaces": [{"type": k} for k in ("pid", "network", "ipc", "uts", "mount", "user", "cgroup")],
            "uidMappings": mapping(os.getuid()), "gidMappings": mapping(os.getgid()),
            "seccomp": PROFILE, "cgroupsPath": "user.slice:takobench:" + name,
            "resources": {"memory": {"limit": LIMIT}, "pids": {"limit": 64},
                          "cpu": {"quota": 100000, "period": 100000}},
        }
    }


def request(path):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(2)
        sock.connect(str(path))
        sock.sendall(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        stream = sock.makefile("rb")
        with stream:
            data = stream.read()
        if b" 200 " not in data or not data.endswith(b"ok"):
            raise ValueError(data[:200])


def memory(pid):
    proc = Path("/proc") / str(pid)
    try:
        pss = next(int(l.split()[1]) for l in (proc / "smaps_rollup").read_text().splitlines()
                   if l.startswith("Pss:"))
    except (PermissionError, FileNotFoundError):
        pss = None
    cg = Path("/sys/fs/cgroup") / (proc / "cgroup").read_text().strip().split("::")[1].lstrip("/")
    return {"app_pss_kib": pss, "cgroup_bytes": int((cg / "memory.current").read_text()),
            "memory_limit": (cg / "memory.max").read_text().strip(),
            "cpu_limit": (cg / "cpu.max").read_text().strip(),
            "pids_limit": (cg / "pids.max").read_text().strip()}


def children_cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return (usage.ru_utime + usage.ru_stime) * 1000


def podman_args(name, work, endpoint, tag):
    return ["--pull=never", "--name", name, "--read-only", "--cap-drop=all",
            "--security-opt=no-new-privileges", "--security-opt=seccomp=" + str(work / "profile.json"),
            "--log-driver=k8s-file", "--memory=128m", "--pids-limit=64", "--cpus=1",
            "--network=none", "-v", f"{endpoint}:/run/bench:rw,nosuid,nodev,noexec",
            "-e", "LISTEN_UNIX=" + SOCKET, "-e", "GOMAXPROCS=1", tag]


def sample(engine, work, root, program, tag, iteration):
    name = "tb" + secrets.token_hex(5)
    task = work / name
    task.mkdir()
    endpoint = task / "endpoint"
    endpoint.mkdir()
    path = endpoint / "http.sock"
    pidfile = task / "pid"
    oci = [engine, "--root", str(work / "states"), "--systemd-cgroup"]
    podman = engine.startswith("podman")
    legacy = engine == "podman-cli"
    args = podman_args(name, work, endpoint, tag)
    row = {"engine": engine, "sample": iteration}
    handles = []
    start_cpu = children_cpu()
    with (task / "stdout").open("wb") as log, contextlib.ExitStack() as cleanup:
        def phase(key, *cmd, **kw):
            ts = now()
            result = run(*cmd, **kw)
            row[key + "_ms"] = (now() - ts) / 1e6
            return result

        start = now()
        wall = time.time_ns()
        if engine == "native":
            app = subprocess.Popen([root / program], stdout=log,
                                   env={"LISTEN_UNIX": str(path), "GOMAXPROCS": "1"})
            cleanup.callback(app.wait, timeout=15)
            cleanup.callback(app.terminate)
            pid = app.pid
        elif podman:
            if legacy:
                phase("image_check", "podman", "image", "exists", tag)
                cid = phase("create", "podman", "create", *args)
                cleanup.callback(run, "podman", "rm", "-f", "-t", "3", cid)
                phase("start", "systemd-run", "--user", "--scope", "--collect", "--quiet",
                      "--", "podman", "start", cid)
                pid = int(phase("inspect", "podman", "inspect", "--format", "{{.State.Pid}}", cid))
                for cmd in [["wait"], ["logs", "--follow"]]:
                    handles.append(subprocess.Popen(["podman", *cmd, cid], stdout=subprocess.DEVNULL))
            else:
                cid = phase("run", "podman", "run", "-d", "--pidfile", str(pidfile), *args)
                cleanup.callback(run, "podman", "rm", "-f", "-t", "3", cid)
                pid = int(pidfile.read_text())
        else:
            ts = now()
            (task / "config.json").write_text(json.dumps(bundle(root, endpoint, program, name)))
            row["config_ms"] = (now() - ts) / 1e6
            cleanup.callback(run, *oci, "delete", "--force", name)
            ts = now()
            # wait(timeout) on Python <3.15 polls in steps of up to 50 ms.
            with subprocess.Popen([*oci, "run", "-d", "--pid-file", str(pidfile),
                                   "-b", str(task), name], stdout=log) as launcher:
                with os.fdopen(os.pidfd_open(launcher.pid), "rb", 0) as fd:
                    if not select.select([fd], [], [], 60)[0]:
                        launcher.kill()
                        raise TimeoutError(engine)
                if launcher.wait():
                    raise RuntimeError(engine + " launch failed")
            row["run_ms"] = (now() - ts) / 1e6
            pid = int(pidfile.read_text())
        launched = now()
        row["launch_ms"] = (launched - start) / 1e6
        row["reaped_launch_cpu_ms"] = children_cpu() - start_cpu
        retries = 0
        while True:
            try:
                request(path)
                break
            except (FileNotFoundError, ConnectionRefusedError):
                if now() - start > 60e9:
                    raise TimeoutError(str(path))
                time.sleep(min(0.001 * 2**min(retries, 5), 0.032))
                retries += 1
        row["first_http_ms"] = (now() - start) / 1e6
        row["retries"] = retries
        ts = now()
        request(path)
        row["warm_http_ms"] = (now() - ts) / 1e6
        time.sleep(0.3)
        lines = run("podman", "logs", cid) if podman else (task / "stdout").read_text()
        ready = next(json.loads(line)["ready_ns"] for line in lines.splitlines() if '"ready_ns"' in line)
        row["app_ready_ms"] = (ready - wall) / 1e6
        row["ready_to_response_ms"] = row["first_http_ms"] - row["app_ready_ms"]
        row.update(memory(pid))
        if engine != "native" and (
            row["memory_limit"] != str(LIMIT) or row["pids_limit"] != "64"
            or row["cpu_limit"] != "100000 100000"
        ):
            raise RuntimeError(f"resource limits not applied: {row}")
        row["observer_pss_kib"] = [memory(h.pid)["app_pss_kib"] for h in handles]
        ts = now()
        if engine != "native":
            with os.fdopen(os.pidfd_open(pid), "rb", buffering=0) as fd:
                signal.pidfd_send_signal(fd.fileno(), signal.SIGTERM)
                if not select.select([fd], [], [], 10)[0]:
                    raise TimeoutError("shutdown")
        cleanup.close()
        for process in handles:
            process.wait(timeout=15)
        row["stop_cleanup_ms"] = (now() - ts) / 1e6
    return row


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("layout", type=Path)
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--workload", choices=["go", "rust"], default="go")
    parser.add_argument("--engines", nargs="+", choices=["native","crun","youki","podman-cli","podman-run"],
                        default=["native", "crun", "youki", "podman-cli", "podman-run"])
    args = parser.parse_args()
    if os.getuid() == 0:
        sys.exit("run as a rootless user")
    with tempfile.TemporaryDirectory(prefix="tbr-", dir=Path.home()) as d:
        work = Path(d)
        root = work / "rootfs"
        ts = now()
        for subdir in ("dev", "proc", "run/bench"):
            (root / subdir).mkdir(parents=True)
        (work / "states").mkdir()
        (work / "profile.json").write_text(json.dumps(PROFILE))
        binary = args.workload + "-http"
        manifest = prepare(args.layout, root, binary)
        print(json.dumps({"kernel": platform.release(), "machine": platform.machine(),
                          "manifest": manifest, "prepare_ms": (now() - ts) / 1e6}), flush=True)
        for n in range(args.samples):
            for engine in args.engines:
                row = sample(engine, work, root, binary, f"localhost/tako-bench-{args.workload}:latest", n)
                print(json.dumps(row), flush=True)


if __name__ == "__main__":
    main()
