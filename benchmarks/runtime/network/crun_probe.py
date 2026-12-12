#!/usr/bin/env python3
"""Direct crun networking smoke test for the trusted Go benchmark image."""
import argparse
import contextlib
import http.client
import json
import os
from pathlib import Path
import secrets
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time

import probe

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import launch


def request(address, expected=200):
    deadline = time.monotonic() + 20
    while True:
        conn = http.client.HTTPConnection(address, 3000, timeout=6)
        try:
            conn.request("GET", "/")
            response = conn.getresponse()
            body = response.read(4096).strip()
            if response.status != expected or (expected == 200 and body != b"ok"):
                raise RuntimeError(f"{address} returned {response.status} {body!r}")
            print(address, response.status, body, flush=True)
            return body
        except ConnectionRefusedError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.01)
        finally:
            conn.close()


@contextlib.contextmanager
def task(work, ns, ident, gateway, upstream=None):
    name = "tn" + secrets.token_hex(6)
    directory = work / name
    root = directory / "rootfs"
    for subdir in ("dev", "proc", "etc"):
        (root / subdir).mkdir(parents=True)
    # The only shared input is the verified binary. No host data or runtime
    # sockets are mounted, and each task runs as a different subordinate UID.
    shutil.copy(work / "go-http", root / "go-http")
    (root / "etc/resolv.conf").write_text(f"nameserver {gateway}\n")
    spec = launch.bundle(root, directory, "go-http", name)
    spec["mounts"] = [m for m in spec["mounts"] if m["type"] != "bind"]
    process = spec["process"]
    process["env"] = ["HOST=0.0.0.0", "PORT=3000", "GOMAXPROCS=1", "GODEBUG=netdns=go"]
    if upstream:
        process["env"].append(f"UPSTREAM_URL=http://{upstream}:3000/")
    process["user"] = {"uid": 1000, "gid": 1000}
    linux = spec["linux"]
    for key in ("uidMappings", "gidMappings"):
        linux[key].append({"hostID": ident, "containerID": 1000, "size": 1})
    network = next(n for n in linux["namespaces"] if n["type"] == "network")
    network["path"] = f"/proc/{os.getpid()}/fd/{ns}"
    (directory / "config.json").write_text(json.dumps(spec))
    oci = launch.oci_command("crun", work)
    pidfile = directory / "pid"
    try:
        subprocess.run([*oci, "run", "--detach", "--pid-file", pidfile, "-b", directory, name],
                       check=True, timeout=60)
        pid = int(pidfile.read_text())
        with os.fdopen(os.pidfd_open(pid), "rb", 0) as handle:
            if Path(f"/proc/{pid}").stat().st_uid != ident:
                raise RuntimeError(f"unexpected uid for {name}")
            try:
                yield
            finally:
                launch.run(*oci, "delete", "--force", name)
                if not select.select([handle], [], [], 5)[0]:
                    raise RuntimeError(f"{name} remained alive after deletion")
    finally:
        if (work / "states" / name).exists():
            launch.run(*oci, "delete", "--force", name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("layout", type=Path)
    parser.add_argument("--inner", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not args.inner:
        if os.getuid() == 0:
            sys.exit("Run as a non-root user")
        os.execvp("unshare", ["unshare", "--map-auto", "--map-root-user",
                              sys.executable, __file__, "--inner", str(args.layout)])
    signal.signal(signal.SIGTERM, launch.terminate)
    os.umask(0o022)
    with probe.networks() as (web, peer, other), tempfile.TemporaryDirectory(dir=Path.home()) as tmp:
        work = Path(tmp)
        (work / "states").mkdir()
        manifest, image_id = launch.prepare(args.layout, work, "go-http")
        print(json.dumps({"manifest": manifest, "image_id": image_id}), flush=True)
        with task(work, web, 1, "10.120.1.1"):
            request("10.120.1.2")
            with (
                task(work, peer, 2, "10.120.1.1", "web"),
                task(work, other, 3, "10.120.2.1", "10.120.1.2"),
            ):
                request("10.120.1.3")
                denial = request("10.120.2.2", 502)
                if b"10.120.1.2:3000" not in denial or not any(
                    reason in denial for reason in (b"timeout", b"deadline exceeded", b"connection refused")
                ):
                    raise RuntimeError(f"unexpected failure: {denial!r}")
                request("10.120.1.3")
        # crun retains these runtime-wide caches across task deletion.
        leftover = set(os.listdir(work / "states")) - {".cache", ".empty-directory"}
        if leftover:
            sys.exit(f"Leaked crun state: {sorted(leftover)}")
    print("PASS direct crun DNS, HTTP, cross-network denial, teardown")


if __name__ == "__main__":
    main()
