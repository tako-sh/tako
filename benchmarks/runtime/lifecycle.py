#!/usr/bin/env python3
"""Exercise the fixed Go workload through independent systemd user services."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import errno
import http.client
import json
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

import launch

now = time.monotonic_ns


def wait_for(check, seconds=30):
    last_error = None
    deadline = now() + seconds * 10**9
    while now() < deadline:
        try:
            result = check()
            if result:
                return result
        except (FileNotFoundError, ConnectionRefusedError, ConnectionResetError) as error:
            last_error = error
        time.sleep(.005)
    raise TimeoutError(str(check)) from last_error


def setup(work, layout, runtime):
    start = now()
    name = "tb" + secrets.token_hex(5)
    (work / "name").write_text(name)
    for part in ["states", "endpoint"]:
        (work / part).mkdir()
    # Bootstrap from our own trusted build. Production must get this digest
    # from the signed release, never from an untrusted index alone.
    manifest = json.loads((layout / "index.json").read_bytes())["manifests"][0]["digest"]
    launch.run(str(runtime.resolve()), "prepare", str(layout.resolve()), manifest, cwd=work)
    spec = launch.bundle(work / "rootfs", work / "endpoint", "go-http", name)
    (work / "config.json").write_text(json.dumps(spec))
    print(json.dumps({"manifest": manifest, "prepare_ms": (now()-start)/1e6}), flush=True)
    return name


def main(args):
    if os.geteuid() == 0:
        raise SystemExit("run as a rootless user")
    signal.signal(signal.SIGTERM, launch.terminate)
    work = Path(tempfile.mkdtemp(prefix="tako-lab-", dir=Path.home()))
    print(f"working directory: {work}", file=sys.stderr, flush=True)
    try:
        name = setup(work, args.layout, args.runtime)
    except BaseException:
        shutil.rmtree(work)
        raise
    ctl = ["systemctl", "--user"]
    service = name + "-runtime"
    proxy = name + "-proxy"
    run = launch.run

    def start(unit, program, *argv):
        run("systemd-run", "--quiet", "--user", "--collect", "--service-type=exec",
            "--unit", unit, "--working-directory", str(work),
            "--setenv=TAKO_BENCH_BACKEND_PORT=" + ("0" if unit == service and args.proxy else "18081"), "--setenv=TAKO_BENCH_PROXY_PORT=18080",
            "--setenv=PATH=" + os.environ["PATH"], str(program.resolve()), *argv)

    def control(cmd=b"?"):
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(20)
            sock.connect(str(work / "control"))
            sock.sendall(cmd)
            with sock.makefile("rb") as response:
                return int(response.readline())

    def request():
        t = now()
        con = http.client.HTTPConnection("127.0.0.1", 18080 if args.proxy else 18081, timeout=30)
        try:
            con.request("GET", "/", headers={"Host": "bench.localhost", "Connection": "close"})
            resp = con.getresponse()
            if resp.status != 200 or resp.read() != b"ok":
                raise RuntimeError(f"HTTP response {resp.status}")
            return (now()-t)/1e6
        finally:
            con.close()

    def listen():
        with socket.create_connection(("127.0.0.1", 18080), timeout=1):
            return True

    def start_proxy():
        start(proxy, args.proxy, "--ignored", "--exact",
              "proxy::server::runtime_benchmark::serve", "--nocapture")
        wait_for(listen)

    def identity(pid):
        if pid < 2:
            raise RuntimeError("missing workload")
        return (pid, (Path("/proc") / str(pid) / "stat").read_text().split()[21])

    def pss():
        pid = int(run(*ctl, "show", service, "--property=MainPID", "--value"))
        return launch.memory(pid)["app_pss_kib"]

    def verify(condition, reason):
        if not condition:
            raise RuntimeError(reason)

    try:
        start(service, args.runtime)
        wait_for(lambda: control() == 0)
        if args.proxy:
            start_proxy()
        print(json.dumps({"sleeping_supervisor_pss_kib": pss(), "proxy": bool(args.proxy)}), flush=True)
        for n in range(args.samples):
            first = request()
            pid = control()
            row = {"sample": n, "first_http_ms": first, "warm_http_ms": request(),
                   "running_supervisor_pss_kib": pss(), **launch.memory(pid)}
            start_stop = now()
            verify(control(b"S") == 0 and not Path(f"/proc/{pid}").exists(), "scale to zero failed")
            row["stop_cleanup_ms"] = (now()-start_stop)/1e6
            print(json.dumps(row), flush=True)
        with ThreadPoolExecutor(8) as pool:
            together = list(pool.map(lambda _: request(), range(8)))
        pid = control()
        before = identity(pid)
        starts = sum('"ready_ns"' in line for line in (work / "app.log").read_text().splitlines())
        verify(starts == args.samples + 1, "overlapping requests launched duplicate tasks")
        print(json.dumps({"concurrent_ms": together, "identity": before}), flush=True)
        if args.proxy:
            run(*ctl, "stop", proxy)
            start_proxy()
            request()
            verify(identity(control()) == before, "proxy restart replaced workload")
        run(*ctl, "stop", service)
        verify(identity(pid) == before, "stopping supervisor stopped application")
        ts = now()
        start(service, args.runtime)
        wait_for(lambda: control() == pid)
        adoption = (now()-ts)/1e6
        request()
        verify(identity(control()) == before, "runtime restart replaced workload")
        print(json.dumps({"adoption_ms": adoption, "identity": before,
                          "adopted_waitid": errno.errorcode.get(control(b"W"), "waitable")}), flush=True)

        # Also exercise ungraceful loss. Wait for systemd to collect the old
        # unit before reusing its name. Neither path signals the application.
        run(*ctl, "kill", "--signal=KILL", "--kill-whom=main", service)
        wait_for(lambda: run(*ctl, "show", service, "--property=LoadState", "--value") == "not-found")
        verify(identity(pid) == before, "supervisor crash stopped application")
        ts = now()
        start(service, args.runtime)
        wait_for(lambda: control() == pid)
        crash_adoption = (now()-ts)/1e6
        request()
        verify(identity(control()) == before, "supervisor crash replaced workload")
        print(json.dumps({"crash_adoption_ms": crash_adoption, "identity": before,
                          "adopted_waitid": errno.errorcode.get(control(b"W"), "waitable")}), flush=True)
        with os.fdopen(os.pidfd_open(pid), "rb", 0) as fd:
            verify(identity(control()) == before and identity(pid) == before, "task changed before crash test")
            signal.pidfd_send_signal(fd.fileno(), signal.SIGKILL)
            wait_for(lambda: control() == 0)
        request()
        verify(identity(control()) != before, "dead application was not replaced")
        replacement = control()
        group = (Path("/proc") / str(replacement) / "cgroup").read_text().split("::")[1].strip()
        cg = Path("/sys/fs/cgroup") / group.lstrip("/")
        verify(control(b"S") == 0, "scale to zero failed after crash")
        wait_for(lambda: not cg.exists(), 10)
        # crun keeps runtime-wide caches outside its per-task directories.
        leftover = set(os.listdir(work / "states")) - {".cache", ".empty-directory"}
        verify(not leftover and not (work / "endpoint/http.sock").exists(), "leaked task state")
        print("PASS scale to zero, concurrent activation, service restart, adoption and crash recovery",
              file=sys.stderr, flush=True)
    except BaseException:
        subprocess.run(["journalctl", "--user", "-u", service, "-u", proxy, "-n", "20", "--no-pager"], stdout=sys.stderr)
        raise
    finally:
        # Do not discard OCI state on an incomplete stop. It may be needed
        # to inspect the task. Still attempt cleanup of every other resource.
        errors = []
        for unit in [proxy, service]:
            try:
                if run(*ctl, "show", unit, "--property=LoadState", "--value") != "not-found":
                    run(*ctl, "stop", unit)
            except (OSError, subprocess.SubprocessError) as exc:
                errors.append(exc)
        if (work / "states" / name).exists():
            try:
                run("crun", "--root", str(work / "states"), "--systemd-cgroup", "delete", "--force", name)
            except (OSError, subprocess.SubprocessError) as exc:
                errors.append(exc)
        if errors:
            raise ExceptionGroup(f"cleanup incomplete, inspect {work}", errors)
        shutil.rmtree(work)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("layout", type=Path)
    parser.add_argument("runtime", type=Path)
    parser.add_argument("--proxy", type=Path, help="tako-server test executable")
    parser.add_argument("--samples", type=int, default=5)
    main(parser.parse_args())
