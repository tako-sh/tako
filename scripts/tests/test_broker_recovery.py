"""Run with python3 using nats, nats-server and restic on PATH."""
from base64 import b64decode
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess as sp
import sys
import tempfile
import time

SCRIPT = Path(__file__).resolve().parents[1] / "broker-recovery.py"
NETWORK = secrets.token_hex(16)


@contextmanager
def broker(folder):
    folder.mkdir()
    token = secrets.token_hex(32)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = f"127.0.0.1:{sock.getsockname()[1]}"
    config = folder / "server.conf"
    config.write_text(f'''listen: "{addr}"
accounts {{
    KV {{ jetstream: {{ max_file: 64MB }}, users: [{{user: kv, password: "{token}"}}] }}
    WORKFLOW {{ jetstream: {{ max_file: 64MB }}, users: [{{user: workflow, password: "{token}"}}] }}
    REPLAY {{ jetstream: {{ max_file: 64MB }}, users: [{{user: replay, password: "{token}"}}] }}
}}
jetstream {{store_dir: "./store", sync_interval: always}}
''')
    config.chmod(0o600)
    process = sp.Popen(["nats-server", "-c", config], cwd=folder)

    def cli(account, *args):
        env = dict(PATH=os.environ["PATH"], NATS_PASSWORD=token, NATS_USER=account, NATS_URL="nats://" + addr)
        return sp.check_output(["nats", *args], env=env, timeout=15)

    try:
        for _ in range(100):
            if process.poll() is not None:
                raise RuntimeError("NATS startup failed")
            try:
                with socket.create_connection(("127.0.0.1", int(addr.split(":")[1])), timeout=1):
                    break
            except OSError:
                time.sleep(0.05)
        yield config, cli
    finally:
        process.terminate()
        process.wait(timeout=15)


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def namespace(cli, name, key, value):
    bucket = "T" + digest(name)
    cli("kv", "stream", "add", "KV_" + bucket, "--subjects", f"$KV.{bucket}.>",
        "--storage", "file", "--discard", "new", "--max-bytes=8MB", "--max-msgs-per-subject=1",
        "--allow-msg-ttl", "--allow-rollup", "--deny-delete", "--no-allow-direct", "--defaults")
    cli("kv", "req", f"$KV.{bucket}.{digest(key)}", json.dumps(value))


def restore(target, snapshot, network=NETWORK):
    return [sys.executable, SCRIPT, "restore", "--config", target, "--snapshot", snapshot,
            "--offline", "--network", network]


def rejected(cmd, reason):
    result = sp.run(cmd, stderr=sp.PIPE)
    assert result.returncode != 0 and reason in result.stderr, result.stderr


def run(root):
    key = root / "key"
    key.write_text(secrets.token_hex(32))
    os.environ.update(RESTIC_REPOSITORY=str(root / "repository"), RESTIC_PASSWORD_FILE=str(key),
                      RESTIC_CACHE_DIR=str(root / "cache"))
    sp.run(["restic", "init"], check=True)
    app = "store/production"
    history = {"scope": app + "@" + secrets.token_hex(16), "owners": [1, 2]}
    pairs = [("workflow", "WF"), ("replay", "CH")]
    with broker(root / "source") as (source, cli):
        scope = digest(history["scope"])
        for user, prefix in pairs:
            subject = f"tako.{prefix.lower()}.{scope}."
            flags = ["--allow-batch", "--allow-rollup"] if user == "workflow" else []
            cli(user, "stream", "add", prefix + "_" + scope, "--subjects", subject + ">", "--storage",
                "file", "--discard", "new", "--max-bytes=8MB", "--no-allow-direct", *flags, "--defaults")
            cli(user, "req", subject + "history", "acknowledged")
        namespace(cli, "@catalog", "grant/home/" + app, {"names": {"sessions": "old"}})
        namespace(cli, "kv/sessions", "key", "private")
        backup = [sys.executable, SCRIPT, "backup", "--config", source, "--network", NETWORK]
        rejected(backup, b"Missing project catalog")
        namespace(cli, "@projects", app, history)
        sp.run(backup, check=True)
    snapshot = json.loads(sp.check_output(["restic", "snapshots", "--json"]))[0]["id"]
    projects = "KV_T" + digest("@projects")
    manifest = json.loads(sp.check_output(["restic", "dump", snapshot, "/manifest.json"]))
    assert [name for name, user in manifest["streams"].items() if user == "kv"] == [projects]
    # An older manifest must be rejected before accessing any archives.
    del manifest["streams"][projects]
    lines = sp.check_output(["restic", "backup", "--stdin", "--stdin-filename", "manifest.json", "--json"],
                            input=json.dumps(manifest).encode()).splitlines()
    incomplete = json.loads(lines[-1])["snapshot_id"]
    with broker(root / "occupied") as (target, cli):
        namespace(cli, "@projects", app, {"scope": app + "@" + secrets.token_hex(16), "owners": [3]})
        rejected(restore(target, snapshot), b"Restore requires an empty destination")
        assert not json.loads(cli("workflow", "stream", "ls", "--names", "--json"))
    with broker(root / "target") as (target, cli):
        rejected(restore(target, snapshot, secrets.token_hex(16)), b"Wrong workspace snapshot")
        rejected(restore(target, incomplete), b"Snapshot lacks the project catalog")
        sp.run(restore(target, snapshot), check=True)
        assert json.loads(cli("kv", "stream", "ls", "--all", "--names", "--json")) == [projects]
        row = json.loads(cli("kv", "stream", "get", projects, "--json", "--last-for",
                             f"$KV.T{digest('@projects')}.{digest(app)}"))
        recovered = json.loads(b64decode(row["data"]))
        assert recovered == history
        # Resolve the stream names through the restored mapping, as a new server would.
        for user, prefix in pairs:
            name = prefix + "_" + digest(recovered["scope"])
            info = json.loads(cli(user, "stream", "info", name, "--json"))
            assert info["state"]["last_seq"] == 1
            assert b"acknowledged" in cli(user, "stream", "get", name, "1")
            if user == "replay":
                assert info["config"]["metadata"]["tako_recovery_id"]
        rejected(restore(target, snapshot), b"Restore requires an empty destination")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        run(Path(tmp))
