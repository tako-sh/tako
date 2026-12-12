#!/usr/bin/env python3
"""Run as an ordinary user with Python 3.12+. No Podman or internet required."""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


def helper(name):
    for directory in ["/usr/lib/podman", "/usr/libexec/podman", "/usr/bin"]:
        path = Path(directory, name)
        if os.access(path, os.X_OK):
            return path
    sys.exit(f"Missing {name}")


def configure(operation, ns, data, config):
    start = time.monotonic_ns()
    result = subprocess.run(
        [helper("netavark"), "--rootless=true", "--firewall-driver=nftables",
         "--config", config, "--aardvark-binary", helper("aardvark-dns"),
         operation, f"/proc/self/fd/{ns}"],
        pass_fds=(ns,), input=data, stdout=subprocess.PIPE, timeout=30,
    )
    print(operation, json.loads(data)["container_name"],
          (time.monotonic_ns() - start) // 1000, "us", flush=True)
    if result.returncode:
        sys.exit(result.stdout.decode() or f"netavark exited {result.returncode}")


@contextlib.contextmanager
def endpoint(network, host, alias, owner, config):
    name, base = f"bench{network}", f"10.120.{network}."
    data = json.dumps({
        "container_id": f"{network * 256 + host:064x}", "container_name": f"{name}-{host}",
        "networks": {name: {"interface_name": "eth0", "static_ips": [base + str(host)],
                            "aliases": [alias]}},
        "network_info": {name: {
            "id": hashlib.sha256(name.encode()).hexdigest(), "name": name,
            "network_interface": f"tkb{network}",
            "driver": "bridge", "internal": False, "dns_enabled": True, "ipv6_enabled": False,
            "options": {"isolate": "true"}, "subnets": [{"subnet": base + "0/24",
                                                         "gateway": base + "1"}],
        }},
    }).encode()
    os.unshare(os.CLONE_NEWNET)
    try:
        with open("/proc/self/ns/net", "rb", buffering=0) as namespace:
            os.setns(owner)
            ns = namespace.fileno()
            try:
                configure("setup", ns, data, config)
                yield ns
            finally:
                # A failed setup may already have attached the veth.
                configure("teardown", ns, data, config)
    finally:
        # Restore the owner even if opening the new namespace failed.
        os.setns(owner)


def resolve(ns, network, owner):
    os.setns(ns)
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as dns:
            dns.connect((f"10.120.{network}.1", 53))
            dns.settimeout(0.3)
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                dns.send(bytes.fromhex("123401000001000000000000037765620000010001"))  # web A
                try:
                    reply = dns.recv(4096)
                except (TimeoutError, ConnectionRefusedError):
                    continue
                if reply[:2] == b"\x12\x34" and reply[3] & 15 == 0 and reply[6:8] == b"\0\1":
                    if socket.inet_aton(f"10.120.{network}.2") in reply[12:]:
                        return
                time.sleep(0.01)
            sys.exit(f"Incorrect or missing web alias on network {network}")
    finally:
        os.setns(owner)


def check(web, peer, other, owner):
    resolve(peer, 1, owner)
    resolve(other, 2, owner)
    try:
        os.setns(web)
        with socket.socket() as listener:
            listener.bind(("10.120.1.2", 0))
            listener.listen()
            os.setns(peer)
            socket.create_connection(listener.getsockname(), 2).close()
            os.setns(other)
            try:
                socket.create_connection(listener.getsockname(), 1).close()
            except (TimeoutError, ConnectionRefusedError):
                return
            sys.exit("Cross-network connection succeeded")
    finally:
        os.setns(owner)


@contextlib.contextmanager
def networks():
    if os.getuid() or Path("/proc/self/uid_map").read_text().split()[1] == "0":
        sys.exit("Expected a rootless user namespace")
    os.unshare(os.CLONE_NEWNET)
    subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
    with open("/proc/self/ns/net", "rb", buffering=0) as owner_ns, tempfile.TemporaryDirectory() as config:
        owner = owner_ns.fileno()
        with (
            endpoint(1, 2, "web", owner, config) as web,
            endpoint(1, 3, "client", owner, config) as peer,
            endpoint(2, 2, "web", owner, config) as other,
        ):
            check(web, peer, other, owner)
            yield web, peer, other
        if [dev for _, dev in socket.if_nameindex() if dev != "lo"]:
            sys.exit("Leaked links in owner namespace")


if __name__ == "__main__":
    if len(sys.argv) == 1 and os.getuid() != 0:
        os.execvp("unshare", ["unshare", "--user", "--map-root-user", sys.executable, __file__, "inner"])
    if sys.argv[1:] != ["inner"]:
        sys.exit("Run as a non-root user without arguments")
    with networks():
        pass
    print("PASS scoped DNS, peer TCP, cross-network isolation, teardown")
