"""Check semantics outside timed runs. Run with one or more Linux executables."""

import http.client
import json
import os
import select
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def check(program, unix):
    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / "app.sock")
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        env = dict(os.environ, HOST="127.0.0.1", PORT=str(port), UPSTREAM_URL="")
        env["LISTEN_UNIX"] = path if unix else ""
        start = time.time_ns()
        child = subprocess.Popen([program], env=env, stdout=subprocess.PIPE)
        try:
            if not select.select([child.stdout], [], [], 5)[0]:
                raise TimeoutError("no ready event")
            ready = json.loads(child.stdout.readline())
            assert ready["pid"] == child.pid
            assert start - 1_000_000 <= ready["ready_ns"] <= time.time_ns() + 1_000_000
            for method in ("HEAD", "GET", "GET"):
                with socket.socket(socket.AF_UNIX if unix else socket.AF_INET) as client:
                    client.settimeout(3)
                    client.connect(path if unix else ("127.0.0.1", port))
                    client.sendall(
                        f"{method} / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".encode()
                    )
                    response = http.client.HTTPResponse(client, method=method)
                    response.begin()
                    assert response.status == 200
                    assert response.read() == (b"ok" if method == "GET" else b"")
                    if method == "HEAD":
                        after_head = time.time_ns()
                        time.sleep(0.01)
            child.terminate()
            output, _ = child.communicate(timeout=6)
            assert child.returncode == 0, child.returncode
            first = json.loads(output)
            assert after_head <= first["first_request_ns"] <= time.time_ns() + 1_000_000
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
        print(program, "unix" if unix else "tcp", "passed")


for command in sys.argv[1:]:
    check(command, False)
    check(command, True)
