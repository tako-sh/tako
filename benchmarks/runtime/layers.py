#!/usr/bin/env python3
"""Rootless two-layer preparation and writable replica isolation smoke test."""
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import select
import signal
import subprocess
import sys
import tarfile
import tempfile
import time


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def archive(members):
    output = io.BytesIO()
    with tarfile.open(fileobj=output, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        for name, payload in members:
            header = tarfile.TarInfo(name)
            if name.endswith("/"):
                header.type = tarfile.DIRTYPE
                header.mode = 0o755
            elif name == "go-http":
                header.mode = 0o755
            header.size = len(payload)
            tar.addfile(header, io.BytesIO(payload))
    return output.getvalue()


def layout(image, app=None):
    objects = image / "blobs/sha256"
    objects.mkdir(parents=True)

    def store(kind, data):
        if isinstance(data, dict):
            data = json.dumps(data, separators=(",", ":")).encode()
        pin = digest(data)
        (objects / pin[7:]).write_bytes(data)
        return {"size": len(data), "digest": pin,
                "mediaType": "application/vnd.oci.image." + kind}

    base = [("keep", b"base"), ("deleted", b"gone"), ("replace", b"old"),
            ("d/old", b"gone"), ("d/sub/old", b"gone")]
    if app:
        base.extend([("go-http", app.read_bytes()), ("dev/", b""), ("proc/", b""),
                     ("run/", b""), ("run/bench/", b"")])
    a = archive(base)
    # Whiteouts after new members must not remove this layer's own data.
    b = archive([("replace", b"new"), ("d/new", b"new"),
                 (".wh.deleted", b""), (".wh.replace", b""),
                 ("d/.wh..wh..opq", b"")])
    config = store("config.v1+json", {
        "architecture": {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()],
        "config": {"Entrypoint": ["/go-http"]} if app else {},
        "os": "linux", "rootfs": {"type": "layers", "diff_ids": [digest(a), digest(b)]},
    })
    manifest = store("manifest.v1+json", {
        "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": config,
        "layers": [store("layer.v1.tar", a), store("layer.v1.tar+gzip", gzip.compress(b))],
    })
    (image / "index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": [manifest]}))
    (image / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}')
    return manifest["digest"]


def verify(root):
    expected = {"keep", "replace", "d"}
    if (root / "go-http").exists():
        expected.update({"go-http", "dev", "proc", "run"})
    assert {p.name for p in root.iterdir()} == expected
    assert (root / "keep").read_bytes() == b"base"
    assert (root / "replace").read_bytes() == b"new"
    assert {p.name for p in (root / "d").iterdir()} == {"new"}
    assert (root / "d/new").read_bytes() == b"new"


def replica(name):
    root = Path(os.environ["TAKO_BENCH_ROOTFS"])
    verify(root)
    (root / "keep").write_text(name)
    (root / "replace").unlink()
    Path(name).touch()
    other = "a" if name == "b" else "b"
    deadline = time.monotonic() + 10
    while not Path(other).exists():
        if time.monotonic() >= deadline:
            raise TimeoutError("peer overlay did not mount")
        time.sleep(.01)
    assert (root / "keep").read_text() == name and not (root / "replace").exists()
    verify(Path("prepared/rootfs"))


def serve(work, bun=False):
    import launch

    root = Path(os.environ["TAKO_BENCH_ROOTFS"])
    if not bun:
        verify(root)
    endpoint = work / "endpoint"
    endpoint.mkdir()
    (work / "states").mkdir()
    name = "layer-fixture"
    spec = launch.bundle(root, endpoint, "bun-http" if bun else "go-http", name)
    if bun:
        # The compiled fixture uses newer epoll, thread and file operations.
        policy = spec["linux"]["seccomp"]["syscalls"][0]["names"]
        policy.extend(["epoll_pwait2", "close_range", "open", "sysinfo", "getrusage"])
    # unshare already supplied a private, mapped user namespace, and the
    # enclosing user scope enforces the budget across crun and the app.
    policy = spec["linux"]
    for key in ["uidMappings", "gidMappings", "resources", "cgroupsPath"]:
        del policy[key]
    policy["namespaces"].remove({"type": "user"})
    (work / "config.json").write_text(json.dumps(spec))
    runtime = [launch.crun_override() or "crun", "--root", str(work / "states"),
               "--cgroup-manager=disabled"]
    pidfile = work / "pid"
    try:
        start = time.monotonic_ns()
        with subprocess.Popen([*runtime, "run", "-d", "--pid-file", str(pidfile),
                               "-b", str(work), name]) as child:
            with os.fdopen(os.pidfd_open(child.pid), "rb", 0) as fd:
                if not select.select([fd], [], [], 30)[0]:
                    child.kill()
                    raise TimeoutError("crun launch")
            if child.wait():
                raise RuntimeError("crun run failed")
        launched = time.monotonic_ns()
        pid = int(pidfile.read_text())
        with os.fdopen(os.pidfd_open(pid), "rb", 0) as pidfd:
            deadline = time.monotonic() + 15
            while True:
                try:
                    launch.request(endpoint / "http.sock", pid)
                    break
                except (FileNotFoundError, ConnectionRefusedError):
                    if time.monotonic() >= deadline or select.select([pidfd], [], [], .01)[0]:
                        raise
            first = time.monotonic_ns()
            launch.request(endpoint / "http.sock", pid)
            warm = time.monotonic_ns()
            actual = launch.memory(pid)
            if (actual["memory_limit"] != str(launch.LIMIT) or actual["pids_limit"] != "64"
                    or actual["cpu_limit"] != "100000 100000"):
                raise RuntimeError(f"missing scope limits: {actual}")
            print(json.dumps({"run_ms": (launched - start) / 1e6,
                              "first_http_ms": (first - start) / 1e6,
                              "warm_http_ms": (warm - first) / 1e6,
                              **actual}), flush=True)
            signal.pidfd_send_signal(pidfd.fileno(), signal.SIGTERM)
            if not select.select([pidfd], [], [], 10)[0]:
                raise RuntimeError("fixture failed to stop")
    finally:
        if (work / "states" / name).exists():
            launch.run(*runtime, "delete", "--force", name)
    print("Verified HTTP through crun on the prepared overlay with enforced cgroup limits")


def exercise(binary, app=None):
    if os.geteuid() == 0 or not __debug__:
        raise SystemExit("run as a non-root user with Python assertions enabled")
    with tempfile.TemporaryDirectory(prefix="tako-layers-", dir=Path.home()) as directory:
        work = Path(directory)
        pin = layout(work / "image", Path(app) if app else None)
        cmd = ["unshare", "--user", "--map-root-user", "--mount", "--net", "--pid",
               "--fork", "--kill-child", "--mount-proc", "--", str(Path(binary).resolve()), "layers"]
        subprocess.run([*cmd, "prepare", "image", pin], cwd=work, check=True, timeout=160)
        verify(work / "prepared/rootfs")
        procs = []
        try:
            for name in ("a", "b"):
                procs.append(subprocess.Popen(
                    [*cmd, "overlay", pin, "--", sys.executable,
                     str(Path(__file__).resolve()), "--replica", name], cwd=work))
            statuses = [p.wait(timeout=30) for p in procs]
        finally:
            for proc in procs:
                if proc.poll() is None:
                    proc.kill()
            for proc in procs:
                proc.wait()
        assert statuses == [0, 0], statuses
        if app:
            subprocess.run(["systemd-run", "--user", "--scope", "--collect", "--quiet",
                            "-p", "CPUQuota=100%", "-p", "TasksMax=64", "-p", "MemoryMax=128M",
                            "--", *cmd, "overlay", pin, "--", sys.executable,
                            str(Path(__file__).resolve()), "--serve"], cwd=work,
                           check=True, timeout=60)
        verify(work / "prepared/rootfs")
        assert not list(work.glob("instance-*"))
        print("Verified plain and gzip layers, late whiteouts, two isolated overlays and cleanup")


if __name__ == "__main__":
    if sys.argv[1] == "--replica":
        replica(sys.argv[2])
    elif sys.argv[1] in ("--serve", "--serve-bun"):
        with tempfile.TemporaryDirectory(prefix="trial-", dir=Path.cwd()) as trial:
            serve(Path(trial), sys.argv[1] == "--serve-bun")
    else:
        exercise(*sys.argv[1:])
