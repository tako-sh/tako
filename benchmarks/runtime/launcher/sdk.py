"""Drive the unmodified Go end-to-end fixture over its own private loopback."""
import fcntl
import http.client
import json
import os
import select
import socket
import struct
import time

BOOTSTRAP = "/run/tako-bootstrap.json"
ENV = ["PATH=/", "GOMAXPROCS=1", "HOST=127.0.0.1", "PORT=3000", "TAKO_APP_NAME=bench",
       "TAKO_BOOTSTRAP_DATA=file:" + BOOTSTRAP]


def loopback():
    # SIOCSIFFLAGS, IFF_UP. Called only inside the brand new task netns.
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as control:
        fcntl.ioctl(control, 0x8914, struct.pack("16sH22x", b"lo", 1))


def request(path, host, token=None):
    conn = http.client.HTTPConnection("127.0.0.1", 3000, timeout=2)
    headers = {"Host": host, "Connection": "close"}
    if token is not None:
        headers["x-tako-internal-token"] = token
    try:
        conn.request("GET", path, headers=headers)
        response = conn.getresponse()
        return response.status, response.getheader("x-tako-internal-token"), response.read()
    finally:
        conn.close()


def probe(task, pidfd, token, start):
    with open("/proc/self/ns/net", "rb") as old, open(task / "net", "rb") as net:
        os.setns(net.fileno(), os.CLONE_NEWNET)
        try:
            while True:
                try:
                    status, echoed, data = request("/status", "bench.tako", token)
                    break
                except ConnectionRefusedError:
                    if time.monotonic_ns() - start >= 5_000_000_000 or select.select([pidfd], [], [], .0001)[0]:
                        raise RuntimeError("SDK readiness timeout or premature exit")
            payload = json.loads(data)
            if status != 200 or echoed != token or payload["status"] != "healthy" or payload["pid"] != 1:
                raise RuntimeError("failed authenticated SDK readiness")
            ready = time.monotonic_ns()
            status, _, data = request("/", "localhost")
            if status != 200 or b"<h1>Tako Go app</h1>" not in data:
                raise RuntimeError("unexpected public response")
            first = time.monotonic_ns()
            if request("/status", "bench.tako", "wrong")[0] != 401:
                raise RuntimeError("SDK accepted incorrect credentials")
            return ready - start, first
        finally:
            os.setns(old.fileno(), os.CLONE_NEWNET)
