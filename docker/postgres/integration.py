"""Exercise the actual Compose example on an isolated, disposable Docker network."""

import concurrent.futures
import json
import os
import re
import secrets
import subprocess as sp
from pathlib import Path
from time import monotonic, sleep

os.chdir(Path(__file__).resolve().parent)
project = "pgtest" + secrets.token_hex(6)
image = os.getenv("IMAGE", "tako-postgres:test")
members = ("pg1", "pg2", "pg3")
psql = ("psql", "-XAtqw", "-v", "ON_ERROR_STOP=1")
dsn = (
    "host=pg1,pg2,pg3 user=postgres dbname=postgres target_session_attrs=read-write "
    "connect_timeout=2 sslmode=verify-full sslrootcert=/etc/patroni/ca.crt "
    "passfile=/etc/patroni/client.pgpass"
)
out = Path("results")
started = monotonic()
report = {"topology": "single Docker host", "passed": False, "events": []}


def log(event, **details):
    entry = {"seconds": round(monotonic() - started, 3), "event": event, **details}
    print(json.dumps(entry), flush=True)
    report["events"].append(entry)


def sanitize(text):
    return re.sub(r"[0-9a-f]{48,}", "[redacted]", text)


def docker(*args, timeout=90):
    run = sp.run(["docker", *args], check=False, text=True, capture_output=True, timeout=timeout)
    if run.returncode:
        raise RuntimeError(sanitize((run.stdout + run.stderr)[-1300:]))
    return run.stdout.strip()


def compose(*args):
    return docker("compose", "-f", "example/compose.yml", "-p", project, *args)


def container(node):
    return f"{project}-{node}-1"


def execute(node, *args, **kwargs):
    return docker("exec", container(node), *args, **kwargs)


def sql(node, statement, client=False):
    return execute(node, *psql, dsn if client else "postgres", "-c", statement, timeout=10)


def backup(node, *args):
    return execute(node, "pgbackrest", "--stanza=tako", *args, timeout=150)


def wait(fn, seconds=75):
    deadline = monotonic() + seconds
    last_error = None
    while monotonic() < deadline:
        try:
            result = fn()
            if result:
                return result
        except (RuntimeError, sp.TimeoutExpired) as error:
            last_error = error
        sleep(0.5)
    raise TimeoutError(f"waiting for {fn.__name__}") from last_error


def healthy(leader, nodes=members):
    # Probe the real management endpoint with a verified client certificate.
    status = execute(
        leader,
        "python3",
        "-c",
        """
import http.client, ssl, sys
ctx = ssl.create_default_context(cafile='/etc/patroni/ca.crt')
ctx.load_cert_chain('/etc/patroni/node.crt', '/etc/patroni/node.key')
for node in sys.argv[1:]:
    c = http.client.HTTPSConnection(node, 8008, context=ctx, timeout=2)
    c.request('GET', '/primary')
    print(c.getresponse().status)
""",
        *nodes,
    )
    assert status.splitlines() == ["200" if node == leader else "503" for node in nodes], status
    for node in nodes:
        assert sql(node, "select pg_is_in_recovery()") == ("f" if node == leader else "t")


def ready(leader, count):
    return sql(
        leader,
        """select count(*) from pg_stat_replication r
        join pg_stat_ssl s using(pid) where r.state='streaming'
        and r.sync_state='quorum' and s.ssl""",
    ) == str(count)


def commit(client, marker):
    # A dropped response may hide a committed transaction. Retry the same key.
    return (
        sql(client, f"insert into proof values ({marker}) on conflict do nothing", client=True)
        == ""
    )


def memory():
    return {node: int(execute(node, "cat", "/sys/fs/cgroup/memory.current")) for node in members}


def failover():
    # Stop a standby and its voter first, then put both back.
    start = monotonic()
    docker("kill", container("pg3"), container("etcd3"))
    wait(lambda: commit("pg2", 3), 60)
    assert monotonic() - start < 60
    log("standby loss", commit_seconds=round(monotonic() - start, 3))
    docker("start", container("etcd3"), container("pg3"))
    wait(lambda: ready("pg1", 2))
    healthy("pg1")

    # Measure the server and the retrying application independently.
    def promoted():
        for node in members[1:]:
            if sql(node, "select not pg_is_in_recovery()") == "t":
                return node, round(monotonic() - start, 3)

    assert commit("pg3", 4)
    start = monotonic()
    docker("kill", container("pg1"), container("etcd1"))
    with concurrent.futures.ThreadPoolExecutor() as pool:
        election = pool.submit(wait, promoted, 60)
        wait(lambda: commit("pg2", 5), 60)
        elapsed = monotonic() - start
        leader, direct = election.result()
    log("writer loss", promoted=leader, direct_seconds=direct, commit_seconds=round(elapsed, 3))
    assert elapsed < 60, "writer outage exceeded 60s"
    wait(lambda: ready(leader, 1))
    healthy(leader, members[1:])
    assert sql(leader, "select array_agg(id order by id) from proof") == "{1,2,3,4,5}"
    return leader


def recover(leader, label):
    target = sql(leader, "select clock_timestamp()")
    sleep(1)
    sql(leader, "delete from proof")
    assert sql(leader, "select count(*) from proof") == "0"
    start = monotonic()
    sql(leader, "select pg_switch_wal()")
    backup(leader, "check")
    log("archive confirmed after WAL switch", seconds_to_check=round(monotonic() - start, 3))
    start = monotonic()
    os.environ.update(BACKUP=label, TARGET=target)
    compose("up", "-d", "restore")
    wait(lambda: sql("restore", "select not pg_is_in_recovery()") == "t", 120)
    assert sql("restore", "show archive_mode") == "off"
    assert sql("restore", "select array_agg(id order by id) from proof") == "{1,2,3,4,5}"
    log(
        "PITR across promotion",
        backup=label,
        target=target,
        restore_seconds=round(monotonic() - start, 3),
    )


def strict_sync(leader):
    docker("start", container("etcd1"), container("pg1"))
    wait(lambda: ready(leader, 2))
    healthy(leader)
    wait(lambda: sql("pg1", "select count(*) from proof") == "0")
    log("former writer rejoined as streaming standby")
    standbys = [node for node in members if node != leader]
    docker("kill", *map(container, standbys))
    wait(lambda: ready(leader, 0))
    # Kill the client, never cancel the server's synchronous commit wait.
    # A timeout is an unknown outcome, not evidence of a rollback.
    start = monotonic()
    with sp.Popen(
        [
            "docker",
            "exec",
            container(leader),
            "timeout",
            "-s",
            "KILL",
            "8",
            *psql,
            dsn,
            "-c",
            "insert into proof values(6)",
        ],
        stdout=sp.PIPE,
        stderr=sp.PIPE,
    ) as client:
        wait(
            lambda: (
                sql(
                    leader,
                    "select count(*) from pg_stat_activity where "
                    "wait_event='SyncRep' and query like 'insert into proof values(6)%'",
                )
                == "1"
            ),
            6,
        )
        # uutils reports timeout (124), GNU timeout reports SIGKILL (137).
        status = client.wait(timeout=12)
        assert status in (124, 137) and monotonic() - start >= 8, f"unexpected client exit {status}"
    docker("start", container(standbys[0]))
    wait(lambda: ready(leader, 1))
    wait(lambda: commit(leader, 7))
    log("strict sync blocked without standbys and resumed with one")


def test():
    compose("run", "--rm", "--no-deps", "prepare")
    os.environ["TAKO_PG_CONFIG"] = "bootstrap.yml"
    compose("up", "--wait", "--wait-timeout", "75", "store", "etcd1", "etcd2", "etcd3", "pg1")
    del os.environ["TAKO_PG_CONFIG"]
    healthy("pg1", ("pg1",))
    backup("pg1", "stanza-create")
    system_id = sql("pg1", "select system_identifier from pg_control_system()")
    # Recreate the seed on its existing disk without bootstrap authority.
    compose("up", "-d", "pg1", "pg2", "pg3")
    wait(lambda: ready("pg1", 2))
    assert sql("pg1", "select system_identifier from pg_control_system()") == system_id
    healthy("pg1")
    assert execute("pg1", "id", "-un") == "postgres"
    assert (
        sql(
            "pg1", "show fsync;show full_page_writes;show synchronous_commit;show data_checksums"
        ).splitlines()
        == ["on"] * 4
    )
    assert sql("pg1", "select xml_is_well_formed_document('<tako/>')") == "t"
    assert "archive-get" in sql("pg2", "show restore_command")
    sql("pg1", "create extension pg_stat_statements;create table proof(id integer primary key)")
    assert commit("pg2", 1)
    lsn = sql("pg1", "select pg_current_wal_flush_lsn()")
    wait(
        lambda: sql("pg1", f"select bool_or(flush_lsn >= '{lsn}') from pg_stat_replication") == "t"
    )
    (out / "packages.tsv").write_text(
        execute("pg1", "dpkg-query", "-W", "-f", "${Package}\\t${Version}\\t${Architecture}\\n")
        + "\n"
    )
    log(
        "ready",
        versions=[
            execute("pg1", *cmd.split())
            for cmd in ("postgres --version", "patroni --version", "pgbackrest version")
        ],
        sync=sql("pg1", "show synchronous_standby_names"),
        idle_bytes=memory(),
        image=docker("image", "inspect", "--format", "{{.Architecture}} {{.Size}}", image),
    )
    with sp.Popen(
        [
            "docker",
            "exec",
            "-i",
            container("pg1"),
            "pgbench",
            "-n",
            "-c",
            "4",
            "-T",
            "6",
            "-R",
            "100",
            "-f",
            "-",
            "postgres",
        ],
        stdin=sp.PIPE,
        stdout=sp.PIPE,
        stderr=sp.PIPE,
    ) as load:
        load.stdin.write(b"select count(*) from proof;\n")
        load.stdin.close()
        sleep(3)
        usage = memory()
        assert load.poll() is None and load.wait(timeout=15) == 0, load.stderr.read()
    assert (
        int(
            sql(
                "pg1",
                "select sum(calls) from pg_stat_statements where query like "
                "'%count(*) from proof%'",
            )
        )
        >= 100
    )
    log("four clients at 100 reads/s", memory_bytes=usage)
    compose("stop", "pg3")
    assert docker("inspect", "-f", "{{.State.ExitCode}}", container("pg3")) == "0"
    compose("start", "pg3")
    wait(lambda: ready("pg1", 2))
    backup("pg1", "check")
    backup("pg1", "--type=full", "backup")
    assert commit("pg2", 2)
    sleep(1.1)
    backup("pg1", "--type=incr", "backup")
    chain = json.loads(backup("pg1", "--output=json", "info"))[0]["backup"]
    assert [b["type"] for b in chain] == ["full", "incr"] and chain[1]["prior"] == chain[0]["label"]
    backup("pg1", "verify")
    log("verified full and incremental backups", labels=[b["label"] for b in chain])
    leader = failover()
    recover(leader, chain[1]["label"])
    strict_sync(leader)
    report["passed"] = True


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with Python assertions enabled")
    out.mkdir(exist_ok=True)
    (out / "cluster.log").unlink(missing_ok=True)
    try:
        test()
    except Exception:
        (out / "cluster.log").write_text(sanitize(compose("logs", "--no-color", "--tail", "60")))
        raise
    finally:
        (out / "results.json").write_text(json.dumps(report, indent=2) + "\n")
        compose("--profile", "tools", "down", "-v", "--timeout", "25", "--remove-orphans")
