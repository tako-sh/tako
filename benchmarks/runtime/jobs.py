#!/usr/bin/env python3
"""Kill the job supervisor and recover a success or failure without replay."""
import argparse
import json
import os
from pathlib import Path
import secrets
import re
import shutil
import signal
import subprocess
import sys
import tempfile

import launch
from lifecycle import wait_for


def verify(ok, message):
    if not ok:
        raise RuntimeError(message)


def watching(waiter):
    # Confirm the replacement is subscribed before releasing the hook. Taking
    # the directory lock here could race its own nonblocking lock acquisition.
    verify(waiter.poll() is None, "job observer exited before release")
    return any("inotify wd:" in fd.read_text()
               for fd in Path(f"/proc/{waiter.pid}/fdinfo").iterdir())


def exercise(layout, runtime, code):
    work = Path(tempfile.mkdtemp(prefix="tako-job-", dir=Path.home()))
    name = "tb" + secrets.token_hex(5)
    owner = name + "-supervisor"
    ctl = ["systemctl", "--user"]
    units = [owner]
    endpoint = work / "endpoint"
    command = [str(runtime.resolve()), "job"]
    waiter = None

    def gone(unit):
        return launch.run(*ctl, "show", unit, "--property=LoadState", "--value") == "not-found"

    try:
        for folder in ["states", "rootfs", "endpoint"]:
            (work / folder).mkdir()
        (work / "name").write_text(name)
        launch.prepare(layout, work / "rootfs", "release-job")
        config = launch.bundle(work / "rootfs", endpoint, "release-job", name)
        config["process"]["args"].append(str(code))
        (work / "config.json").write_text(json.dumps(config))
        launch.run("systemd-run", "--user", "--quiet", "--collect", "--service-type=exec",
                   "--working-directory", str(work), "--unit", owner,
                   "--setenv=PATH=" + os.environ["PATH"], *command)
        wait_for(lambda: (work / "job.claim").exists())
        attempt = (work / "job.claim").read_text()
        units.append(attempt)
        starts = endpoint / "attempts"
        wait_for(lambda: starts.read_text().strip())
        launch.run(*ctl, "kill", "--signal=KILL", "--kill-whom=main", owner)
        wait_for(lambda: gone(owner))
        verify(not gone(attempt), "supervisor loss killed the release hook")
        result = work / "job.result"
        if code == 0:
            # Recover while the hook is still running.
            waiter = subprocess.Popen(command, cwd=work, stdout=subprocess.PIPE, text=True)
            wait_for(lambda: watching(waiter))
            verify(not result.exists(), "job completed before release")
        (endpoint / "release").touch()
        wait_for(result.exists)
        wait_for(lambda: gone(attempt))
        if waiter is None:
            # Recover after the user manager has already collected the unit.
            waiter = subprocess.Popen(command, cwd=work, stdout=subprocess.PIPE, text=True)
        stdout, _ = waiter.communicate(timeout=30)
        receipt = json.loads(result.read_bytes())
        verify(waiter.returncode == code and receipt["exit_code"] == code
               and receipt["attempt"] == attempt and json.loads(stdout) == receipt,
               f"incorrect recorded outcome {receipt}")
        repeated = subprocess.run(command, cwd=work, capture_output=True, timeout=10)
        verify(repeated.returncode == code and json.loads(repeated.stdout) == receipt,
               "recovery did not return the same result")
        # Simulate loss of the outcome after dispatch. Missing information
        # must never turn into a success or a fresh execution.
        result.rename(work / "saved.result")
        unknown = subprocess.run(command, cwd=work, capture_output=True, timeout=10)
        verify(unknown.returncode != 0 and b"refusing to replay" in unknown.stderr,
               f"unknown outcome was not rejected: {unknown}")
        verify(starts.read_text().splitlines() == [str(code)], "hook replayed")
        verify(not (work / "states" / name).exists(), "runtime state leaked")
        print(json.dumps({"exit_code": code, "attempts": 1,
                          "recovered": "while-running" if code == 0 else "after-collection",
                          "missing_receipt_rejected": True}), flush=True)
    except BaseException:
        print(f"job benchmark failed in {work}", file=sys.stderr)
        subprocess.run(["journalctl", "--user", "--no-pager", "-n", "30",
                        *[f"--unit={unit}" for unit in units]], stdout=sys.stderr)
        raise
    finally:
        if waiter is not None and waiter.poll() is None:
            waiter.kill()
            waiter.wait()
        errors = []

        def stop(unit):
            try:
                if not gone(unit):
                    launch.run(*ctl, "stop", unit)
            except (OSError, subprocess.SubprocessError) as error:
                errors.append(error)

        # The observer can be canceled between dispatch and the first read
        # of the claim. Quiesce it, then look up the exact hook unit again.
        stop(owner)
        try:
            claim = work / "job.claim"
            if claim.exists():
                attempt = claim.read_text()
                if not re.fullmatch(re.escape(name) + r"-[0-9a-f]{32}", attempt):
                    raise ValueError("invalid job claim")
                stop(attempt)
        except (OSError, ValueError) as error:
            errors.append(error)
        if (work / "states" / name).exists():
            try:
                launch.run("crun", "--root", str(work / "states"), "--systemd-cgroup",
                           "delete", "--force", name)
            except (OSError, subprocess.SubprocessError) as error:
                errors.append(error)
        if errors:
            raise ExceptionGroup(f"cleanup incomplete, inspect {work}", errors)
        shutil.rmtree(work)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("layout", type=Path)
    parser.add_argument("runtime", type=Path)
    args = parser.parse_args()
    if os.geteuid() == 0:
        raise SystemExit("run as a rootless user")
    signal.signal(signal.SIGTERM, launch.terminate)
    for expected in [0, 42]:
        exercise(args.layout, args.runtime, expected)
