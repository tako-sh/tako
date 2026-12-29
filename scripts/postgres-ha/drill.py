"""Disposable Linux Docker drill for the generated three-host configs, on loopback."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess as sp
import tempfile
import time

from prepare import HERE, identity, prepare

STORE = "rclone/rclone:1.76.1@sha256:62dae32d3bf7a5d665b6bdb184ae8a154f94a4ef3481de0172d9f25768166134"
IMAGE = (HERE.parents[1] / "tako-db/postgres.image").read_text().strip()
HOSTS = ["127.93.1.1", "127.93.1.2", "127.93.1.3"]
PORTS = [19441, 19442, 19443]


def run(*args, cwd=None, timeout=180):
    return sp.check_output(args, cwd=cwd, text=True, timeout=timeout).strip()


def docker(*args):
    return run("docker", *args)


def compose(folder, *args):
    return run("docker", "compose", *args, cwd=folder)


def manage(folder, action):
    return run("sh", "manage.sh", action, cwd=folder)


def assign(root, owner):
    docker("run", "--rm", "--user", "0", "--network", "none", "--entrypoint", "sh",
           "-v", f"{root}:/out", IMAGE, "-ec",
           f"chown -R {owner} /out/node*/etcd /out/node*/postgres /out/node*/router")


def sql(node, statement):
    # Load the private URL inside Bun. Never put a connection string in argv.
    return run("bun", "-e", """
        const url = (await Bun.file("server.env").text()).split("\\n")
            .find(line => line.startsWith("TAKO_POSTGRES_URL=")).slice("TAKO_POSTGRES_URL=".length);
        const pool = new Bun.SQL(url, {tls:false,connectionTimeout:2,max:1});
        try { const rows=await pool.unsafe(process.argv[1]); console.log(Object.values(rows[0])[0]); }
        catch { process.exitCode = 1; }
        finally { await pool.close(); }
    """, statement, cwd=node, timeout=5)


def wait(predicate, seconds=90):
    start = time.monotonic()
    while time.monotonic() - start < seconds:
        try:
            if predicate() and time.monotonic() - start < seconds:
                return time.monotonic() - start
        except (sp.CalledProcessError, sp.TimeoutExpired):
            pass
        time.sleep(1)
    raise TimeoutError("Cluster did not converge")


def drill(root, stack):
    for host, port in ([("127.0.0.1", p) for p in PORTS + [19444]] +
                       [(ip, p) for ip in HOSTS for p in (2379, 2380, 5432, 8008)]):
        with socket.socket() as probe:
            probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            probe.bind((host, port))
    auth = secrets.token_hex(24)
    prepare(root, HOSTS, f"""repo1-s3-endpoint=127.0.0.1
repo1-storage-port=19444
repo1-storage-ca-file=/etc/patroni/ca.crt
repo1-s3-uri-style=path
repo1-s3-region=us-east-1
repo1-s3-bucket=tako
repo1-s3-key=tako
repo1-s3-key-secret={auth}""", PORTS, lab=True)
    store = root / "store"
    identity(root / "authority", store, "store", "127.93.1.8")
    (store / "auth").write_text("tako," + auth)
    stack.callback(assign, root, f"{os.getuid()}:{os.getgid()}")
    assign(root, "999:999")
    storage = docker("run", "-d", "--network", "host", "-v", f"{store}:/tls:ro",
                     "--tmpfs", "/data", "--entrypoint", "sh", STORE, "-ec",
                     """mkdir /data/tako
export RCLONE_AUTH_KEY=$(printf '"%s"' "$(cat /tls/auth)")
exec rclone serve s3 /data --config /dev/null --addr 127.0.0.1:19444 --cert /tls/node.crt --key /tls/node.key""")
    stack.callback(docker, "rm", "-f", storage)
    one, two, three = nodes = [root / f"node{i}" for i in range(1, 4)]
    for node in nodes:
        stack.callback(compose, node, "--profile", "recovery", "down", "-v", "-t", "10")
        run("env", "ETCD_STATE=new", "docker", "compose", "up", "-d", "etcd", cwd=node)
    manage(one, "seed")
    for node in (two, three):
        manage(node, "start")

    def synced():
        return sql(two, "select count(*) from pg_stat_replication where state='streaming' and sync_state='quorum'") == "2"

    wait(synced)
    assert sql(two, "select ssl from pg_stat_ssl where pid=pg_backend_pid()") == "true"
    compose(one, "exec", "-T", "postgres", "psql", "-Xqw", "-v", "ON_ERROR_STOP=1",
            "-c", "create table proof(id int primary key)")
    assert sql(two, "insert into proof values(1) returning id") == "1"
    manage(one, "full")
    manage(one, "incr")
    info = compose(one, "exec", "-T", "postgres", "pgbackrest", "--stanza=tako", "--output=json", "info")
    backups = json.loads(info)[0]["backup"]
    assert [backup["type"] for backup in backups] == ["full", "incr"]
    incremental = backups[-1]["label"]
    compose(three, "up", "-d", "--force-recreate", "postgres")
    wait(synced)
    assert sql(two, "insert into proof values(2) returning id") == "2"
    victims = compose(one, "ps", "-q").splitlines()
    assert len(victims) == 3
    docker("update", "--restart=no", *victims)
    gateway = None
    if os.environ.get("TAKO_TEST_SQL_GATEWAY") == "1":
        env = dict(os.environ)
        env.update(line.split("=", 1) for line in (two / "server.env").read_text().splitlines())
        marker = root / "gateway.ready"
        env["TAKO_TEST_FAILOVER_MARKER"] = str(marker)
        gateway = sp.Popen(["cargo", "test", "-p", "tako-db", "--test", "postgres_ha",
                            "ha_gateway", "--", "--ignored"], cwd=HERE.parents[1], env=env)
        stack.callback(lambda: gateway.kill() if gateway.poll() is None else None)

        def gateway_ready():
            if gateway.poll() is not None:
                raise RuntimeError("PostgreSQL gateway test exited before failover")
            return marker.exists()

        wait(gateway_ready, seconds=180)
    start = time.monotonic()
    docker("kill", *victims)
    wait(lambda: sql(two, "insert into proof values(3) on conflict(id) do update set id=3 returning id") == "3", 60)
    elapsed = time.monotonic() - start
    assert elapsed < 60
    if gateway is not None:
        if gateway.wait(timeout=65) != 0:
            raise RuntimeError("PostgreSQL gateway did not recover after promotion")
        print("App gateway reconnected after promotion and enforced revocation.", flush=True)
    assert sql(two, "select string_agg(id::text, ',' order by id) from proof") == "1,2,3"
    print(f"Routed commits resumed in {elapsed:.1f}s. Both synchronous commits survived.", flush=True)


    # Restore the incremental backup from the original writer through the
    # promotion. Include a committed row on each side of the recovery target.
    target = sql(two, "select clock_timestamp()::text")
    assert sql(two, "insert into proof values(4) returning id") == "4"
    for node in (two, three):
        manage(node, "check")
    run("env", f"BACKUP={incremental}", f"TARGET={target}", "docker", "compose",
        "--profile", "recovery", "up", "-d", "recovery", cwd=one)

    def recovered():
        return compose(one, "--profile", "recovery", "exec", "-T", "recovery",
                       "psql", "-XAtqw", "-v", "ON_ERROR_STOP=1", "-c",
                       "select not pg_is_in_recovery(), current_setting('archive_mode'), "
                       "current_setting('listen_addresses'), string_agg(id::text, ',' order by id) from proof") == "t|off||1,2,3"

    try:
        wait(recovered)
    except TimeoutError:
        print(compose(one, "--profile", "recovery", "logs", "--tail=25", "recovery"))
        raise
    assert sql(two, "select count(*) from proof") == "4"
    print("Isolated PITR crossed failover, excluded the later commit and left the live writer intact.", flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder, ExitStack() as cleanup:
        drill(Path(folder) / "cluster", cleanup)
