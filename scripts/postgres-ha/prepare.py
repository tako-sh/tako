#!/usr/bin/env python3
"""Render a new private three-node deployment. Never overwrite an existing cluster."""
import argparse
from ipaddress import IPv6Address, IPv6Network
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess

HERE = Path(__file__).resolve().parent
PRIVATE = IPv6Network("fc00::/7")


def openssl(*args):
    subprocess.run(["openssl", *args], stderr=subprocess.PIPE, check=True)


def identity(ca, folder, name, ip):
    folder.mkdir()
    shutil.copyfile(ca / "ca.crt", folder / "ca.crt")
    openssl("req", "-new", "-newkey", "rsa:3072", "-nodes", "-subj", f"/CN={name}",
            "-keyout", folder / "node.key", "-out", ca / "leaf.csr")
    (ca / "ext").write_text(f"subjectAltName=DNS:{name},IP:{ip},IP:127.0.0.1\n")
    openssl("x509", "-req", "-in", ca / "leaf.csr", "-CA", ca / "ca.crt", "-CAkey",
            ca / "ca.key", "-days", "365", "-extfile", ca / "ext", "-out", folder / "node.crt")


def router(hosts, port, lab):
    # Direct TLS with PostgreSQL ALPN, separate mTLS HTTPS checks against Patroni.
    config = f"""global
  log stdout format raw local0
  ssl-default-server-options ssl-min-ver TLSv1.2
defaults
  mode tcp
  timeout connect 3s
  timeout check 2s
  timeout client 1h
  timeout server 1h
listen writer
  bind {"127.0.0.1" if lab else "0.0.0.0"}:{port}
  option httpchk GET /primary
  http-check expect status 200
  default-server inter 1s fall 2 rise 2 on-marked-down shutdown-sessions
"""
    sql, check = (5432, 8008) if lab else (9856, 9857)
    for i, address in enumerate(hosts, 1):
        config += (f"  server pg{i} {address}:{sql} check port {check} check-ssl check-alpn http/1.1 "
                   f"ssl alpn postgresql verify required verifyhost pg{i} "
                   "ca-file /usr/local/etc/haproxy/ca.crt crt /usr/local/etc/haproxy/client.pem\n")
    return config


def prepare(root, hosts, s3, ports=(15432, 15432, 15432), *, lab=False):
    os.umask(0o077)
    root.mkdir()
    ca = root / "authority"
    ca.mkdir()
    openssl("req", "-x509", "-newkey", "rsa:3072", "-nodes", "-days", "3650",
            "-subj", "/CN=Tako cluster", "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout", ca / "ca.key", "-out", ca / "ca.crt")
    scope = secrets.token_hex(12)
    password = secrets.token_hex(24)
    gateway = secrets.token_hex(32)
    cipher = secrets.token_hex(32)
    endpoints = list(hosts) if lab else [f"[{ip}]" for ip in hosts]
    etcd_port = 2379 if lab else 9854
    parameters = {"@SUPERUSER@": password, "@ADMIN@": secrets.token_hex(24),
                  "@REPLICATION@": secrets.token_hex(24),
                  "@ETCD@": '"' + ",".join(f"{ip}:{etcd_port}" for ip in endpoints) + '"' }
    for i, (ip, port) in enumerate(zip(hosts, ports, strict=True), 1):
        node = root / f"node{i}"
        node.mkdir()
        # Docker is confined to the disposable loopback drill.
        source = HERE / "lab" if lab else HERE
        shutil.copyfile(source / "manage.sh", node / "manage.sh")
        shutil.copyfile(HERE / "restore.sh", node / "restore.sh")
        (node / "restore.sh").chmod(0o644)
        if lab:
            shutil.copyfile(source / "compose.yml", node / "compose.yml")
            peers = ",".join(f"etcd{n}=https://{addr}:2380" for n, addr in enumerate(hosts, 1))
            images = "".join(f"{name.upper()}_IMAGE={(HERE.parents[1] / 'tako-db' / (name + '.image')).read_text().strip()}\n"
                             for name in ("postgres", "etcd", "haproxy"))
            (node / ".env").write_text(f"COMPOSE_PROJECT_NAME=tako-pg-{scope}-{i}\nNODE={i}\n"
                                       f"ADDRESS={ip}\nSCOPE={scope}\nPEERS={peers}\n{images}")
        else:
            (node / "node.json").write_text(json.dumps({
                "scope": scope, "node": i, "hosts": [str(addr) for addr in hosts]
            }) + "\n")
        (node / "server.env").write_text(
            f"TAKO_POSTGRES_URL=postgresql://postgres:{password}@127.0.0.1:{port}/postgres\n"
            f"TAKO_POSTGRES_GATEWAY_PASSWORD={gateway}\n")
        pg = node / "postgres"
        identity(ca, pg, f"pg{i}", ip)
        identity(ca, node / "etcd", f"etcd{i}", ip)
        proxy = node / "router"
        identity(ca, proxy, f"router{i}", ip)
        (proxy / "client.pem").write_bytes((proxy / "node.crt").read_bytes() + (proxy / "node.key").read_bytes())
        (proxy / "haproxy.cfg").write_text(router(endpoints, port, lab))
        config = (HERE / "patroni.yml").read_text()
        # Bind inside the network namespace. Only the runtime may publish
        # these listeners on the WireGuard address.
        if not lab:
            for default, peer in ((5432, 9856), (8008, 9857)):
                config = config.replace(f"listen: @ADDRESS@:{default}", f"listen: 0.0.0.0:{peer}")
                config = config.replace(f"connect_address: @ADDRESS@:{default}",
                                        f'connect_address: "{endpoints[i-1]}:{peer}"')
        for key, value in {**parameters, "@ADDRESS@": str(ip), "@NODE@": f"pg{i}"}.items():
            config = config.replace(key, value)
        (pg / "patroni.yml").write_text(config)
        if i == 1:
            (pg / "bootstrap.yml").write_text(config + (HERE / "bootstrap.yml").read_text())
        (pg / "pgbackrest.conf").write_text(f"""[global]
repo1-type=s3
{s3.strip()}
repo1-path=/postgres/{scope}
repo1-cipher-type=aes-256-cbc
repo1-cipher-pass={cipher}
repo1-retention-full=3
start-fast=y
process-max=2
log-level-console=info
log-level-file=off

[tako]
pg1-path=/var/lib/postgresql/19/docker
pg1-port={5432 if lab else 9856}
pg1-socket-path=/var/run/postgresql
pg1-user=postgres
""")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("addresses", type=IPv6Address, nargs=3)
    parser.add_argument("--s3", type=Path, required=True, help="Private pgBackRest repo1-s3-* options")
    args = parser.parse_args()
    if len(set(args.addresses)) != 3 or not all(ip in PRIVATE for ip in args.addresses):
        parser.error("provide three distinct Tako WireGuard IPv6 addresses")
    if args.s3.stat().st_mode & 0o077:
        parser.error("restrict the S3 options file to its owner")
    s3 = args.s3.read_text().strip()
    if not s3 or not all(line.startswith("repo1-s3-") and "=" in line for line in s3.splitlines()):
        parser.error("expected one repo1-s3-* option per line")
    prepare(args.output, args.addresses, s3)
