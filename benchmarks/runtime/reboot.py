#!/usr/bin/env python3
"""Stage or verify a reboot on a dedicated disposable guest. Never reboot it here."""
import argparse
import http.client
import json
import os
from pathlib import Path
import socket

import launch
import lifecycle

WORK = Path.home() / "tako-reboot-test"
UNIT = "tako-reboot-test.service"
BOOT = Path("/proc/sys/kernel/random/boot_id").read_text().strip()


def control(op=b"?"):
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(20)
        stream.connect(str(WORK / "control"))
        stream.sendall(op)
        with stream.makefile("rb") as reply:
            return int(reply.readline(32))


def main(args):
    if not os.getuid():
        raise SystemExit("Use a dedicated unprivileged service account")
    before = WORK / "old.boot"
    if args.phase == "stage":
        if not args.layout:
            raise SystemExit("stage requires the path to the Go fixture OCI layout")
        WORK.mkdir(mode=0o700)
        lifecycle.setup(WORK, args.layout, Path("/usr/local/bin/tako-runtime-bench"))
        before.write_text(BOOT)
        launch.run("systemctl", "--user", "enable", "--now", UNIT)
    elif before.read_text() == BOOT:
        raise SystemExit("The guest has not rebooted")
    lifecycle.wait_for(lambda: control() == 0)
    client = http.client.HTTPConnection("127.0.0.1", 18081, timeout=35)
    try:
        client.request("GET", "/")
        reply = client.getresponse()
        if reply.status != 200 or reply.read() != b"ok":
            raise RuntimeError("fixture request failed")
    finally:
        client.close()
    pid = control()
    count = (WORK / "app.log").read_text().count('"ready_ns"')
    if pid < 2 or count != (1 if args.phase == "stage" else 2):
        raise RuntimeError("missing workload or unexpected launch count")
    print(json.dumps({"phase": args.phase, "boot": BOOT, "pid": pid,
                      "name": (WORK / "name").read_text(), "count": count}))
    if args.phase == "verify":
        if control(b"S") != 0:
            raise RuntimeError("cleanup failed")
        launch.run("systemctl", "--user", "disable", "--now", UNIT)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=["stage", "verify"])
    parser.add_argument("layout", nargs="?", type=Path)
    main(parser.parse_args())
