"""Run with python3 using nats, nats-server and restic on PATH."""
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


def run(root):
    key = root / "key"
    key.write_text(secrets.token_hex(32))
    os.environ.update(RESTIC_REPOSITORY=str(root / "repository"), RESTIC_PASSWORD_FILE=str(key),
                      RESTIC_CACHE_DIR=str(root / "cache"))
    sp.run(["restic", "init"], check=True)
    digest = hashlib.sha256(b"store/production").hexdigest()
    pairs = [("workflow", "WF_" + digest), ("replay", "CH_" + digest)]
    with broker(root / "source") as (source, cli):
        for user, name in pairs:
            cli(user, "stream", "add", name, "--subjects", "test." + user, "--storage",
                "file", "--discard", "new", "--max-bytes=8MB", "--defaults")
            cli(user, "req", "test." + user, "acknowledged")
        sp.run([sys.executable, SCRIPT, "backup", "--config", source, "--network", NETWORK], check=True)
    snapshot = json.loads(sp.check_output(["restic", "snapshots", "--json"]))[0]["id"]
    with broker(root / "target") as (target, cli):
        cmd = [sys.executable, SCRIPT, "restore", "--config", target, "--snapshot", snapshot, "--offline", "--network"]
        assert sp.run([*cmd, secrets.token_hex(16)]).returncode != 0
        sp.run([*cmd, NETWORK], check=True)
        for user, name in pairs:
            info = json.loads(cli(user, "stream", "info", name, "--json"))
            assert info["state"]["last_seq"] == 1
            assert b"acknowledged" in cli(user, "stream", "get", name, "1")
            if user == "replay":
                assert info["config"]["metadata"]["tako_recovery_id"]
        assert sp.run([*cmd, NETWORK]).returncode != 0


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        run(Path(tmp))
