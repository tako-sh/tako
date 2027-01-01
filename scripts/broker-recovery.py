#!/usr/bin/env python3
"""Operator snapshot and offline recovery for a single Tako broker.

Use the installed NATS client for JetStream and restic for authenticated remote
storage. KV has its own backup lifecycle. Never rewind its access grants here.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import time

ACCOUNTS = {"WF": "workflow", "CH": "replay"}
HEALTH = "WF_" + hashlib.sha256(b"@broker/health").hexdigest()
# Bus::namespace("@projects") maps deployments to the random scopes hashed
# into stream names. It is the only KV stream in a history snapshot.
PROJECTS = "KV_T" + hashlib.sha256(b"@projects").hexdigest()
RECOVERY = "tako_recovery_id"


def check(ok, message):
    if not ok:
        raise SystemExit(message)


def restic(root, *args):
    subprocess.run(["restic", *args], cwd=root, check=True, timeout=7200)


class Broker:
    def __init__(self, path, network):
        check(not path.stat().st_mode & 0o077, "Broker configuration must be private")
        config = path.read_text()
        self.url = "nats://" + re.search(r'^listen: "([^"]+)"', config, re.M)[1]
        self.passwords = dict(re.findall(r'user: (workflow|replay|kv), password: "([a-f0-9]{64})"', config))
        check(set(self.passwords) == {*ACCOUNTS.values(), "kv"}, "Missing broker accounts")
        cluster = re.search(r'^ name: "([^"]+)"', config, re.M)
        self.cluster = cluster[1] if cluster else None
        if self.cluster:
            check(self.cluster.startswith("T" + network + "B0G"), "Unexpected cluster")
        self.identity = hashlib.sha256(self.passwords["workflow"].encode()).hexdigest()

    def cli(self, user, *args, read=False):
        env = dict(PATH=os.environ["PATH"], NATS_URL=self.url, NATS_USER=user,
                   NATS_PASSWORD=self.passwords[user])
        result = subprocess.run(["nats", "--timeout", "10m", *args], env=env,
                                stdout=subprocess.PIPE if read else None,
                                timeout=660, check=True)
        if read:
            return json.loads(result.stdout)

    def streams(self):
        result = {}
        for prefix, user in ACCOUNTS.items():
            names = self.cli(user, "stream", "ls", "--names", "--json", read=True)
            for name in names or []:
                check(re.fullmatch(prefix + "_[0-9a-f]{64}", name), "Unexpected stream")
                if name != HEALTH:
                    result[name] = user
        # The NATS CLI hides KV streams unless --all is supplied.
        names = self.cli("kv", "stream", "ls", "--all", "--names", "--json", read=True)
        if PROJECTS in (names or []):
            result[PROJECTS] = "kv"
        return result

    def project_revision(self):
        return self.cli("kv", "stream", "info", PROJECTS, "--json", read=True)["state"]["last_seq"]


def validate(broker, root, name, user):
    if user == "kv":
        check(name == PROJECTS, "Unexpected KV stream in history snapshot")
        subject = f"$KV.{name[3:]}.>"
    else:
        check(re.fullmatch(r"(WF|CH)_[0-9a-f]{64}", name) and name != HEALTH
              and ACCOUNTS[name[:2]] == user, "Invalid snapshot manifest")
        subject = f"tako.{name[:2].lower()}.{name[3:]}.>"
    folder = root / name
    broker.cli(user, "backup", "validate", folder, "--no-progress")
    backup = json.loads((folder / "backup.json").read_text())
    config = backup["config"]
    check(config["name"] == name and config["subjects"] == [subject] and config["storage"] == "file"
          and config["discard"] == "new" and config["retention"] == "limits",
          "Invalid stream configuration")
    if user == "kv":
        check(config["max_msgs_per_subject"] == 1 and config.get("allow_msg_ttl")
              and backup["state"]["messages"] > 0, "Invalid project catalog")
    return backup


def snapshot(broker, root, network):
    streams = broker.streams()
    check(streams.keys() - {PROJECTS}, "No workflow or replay streams found")
    check(PROJECTS in streams, "Missing project catalog")
    revision = broker.project_revision()
    for name, user in streams.items():
        broker.cli(user, "backup", "stream", name, root / name, "--check",
                   "--consumers", "--no-progress")
        plan = validate(broker, root, name, user)
        if name == PROJECTS:
            check(plan["state"]["last_seq"] == revision, "Project catalog changed. Retry the snapshot.")
    check(broker.streams() == streams and broker.project_revision() == revision,
          "Streams or project catalog changed during backup. Retry the snapshot.")
    manifest = {"network": network, "streams": streams, "source": broker.identity}
    (root / "manifest.json").write_text(json.dumps(manifest))
    restic(root, "backup", "--tag", "tako-broker-" + network, ".")


def restore(broker, root, network, snapshot_id):
    check(re.fullmatch("[0-9a-f]{8,64}", snapshot_id), "Provide an explicit restic snapshot ID")
    check(not broker.streams(), "Restore requires an empty destination")
    restic(root, "restore", snapshot_id, "--target", str(root), "--verify")
    manifest = json.loads((root / "manifest.json").read_text())
    check(manifest["network"] == network, "Wrong workspace snapshot")
    check(manifest["source"] != broker.identity, "Fence the old broker and issue new credentials")
    streams = manifest["streams"]
    check(streams.get(PROJECTS) == "kv", "Snapshot lacks the project catalog. Take a new backup.")
    check(len(streams) > 1, "No workflow or replay streams in snapshot")
    # Validate every archive before restoring even the first one.
    plans = {name: validate(broker, root, name, user) for name, user in streams.items()}
    replicas = 3 if broker.cluster else 1
    # Do not expose any project mapping until both kinds of history have converged.
    for name in sorted(streams, key=lambda name: name == PROJECTS):
        user = streams[name]
        plan = plans[name]
        config = plan["config"]
        config["num_replicas"] = replicas
        config.pop("placement", None)
        if user == "replay":
            # Cursors issued after this snapshot must never alias replayed events.
            config["metadata"] = {**(config.get("metadata") or {}), RECOVERY: secrets.token_hex(16)}
        override = root / "stream.json"
        override.write_text(json.dumps(config))
        placement = ["--cluster", broker.cluster] if broker.cluster else []
        broker.cli(user, "backup", "restore", "stream", root / name,
                   "--config", override, "--replicas", str(replicas), *placement, "--no-progress")
        deadline = time.monotonic() + 60
        while True:
            info = broker.cli(user, "stream", "info", name, "--json", read=True)
            followers = info.get("cluster", {}).get("replicas", [])
            if len(followers) == replicas - 1 and all(
                    f.get("current") and not f.get("offline") and not f.get("lag") for f in followers):
                break
            check(time.monotonic() < deadline, "Restored replicas did not converge")
            time.sleep(1)
        check(info["config"]["num_replicas"] == replicas and
              all(info["state"][key] == plan["state"][key]
                  for key in ("messages", "first_seq", "last_seq")), "Stream state mismatch")
        if user == "replay":
            check(info["config"]["metadata"][RECOVERY] == config["metadata"][RECOVERY],
                  "Failed to rotate replay cursors")
    check(broker.streams() == streams, "Unexpected destination streams")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["backup", "restore"])
    parser.add_argument("--network", required=True)
    parser.add_argument("--config", required=True, type=Path)
    parser.add_argument("--snapshot")
    parser.add_argument("--offline", action="store_true", help="All writers and workers are stopped")
    args = parser.parse_args()
    check(re.fullmatch("[0-9a-f]{32}", args.network), "Expected a network ID")
    check(os.getenv("RESTIC_REPOSITORY") and os.getenv("RESTIC_PASSWORD_FILE"),
          "Set RESTIC_REPOSITORY and RESTIC_PASSWORD_FILE")
    os.umask(0o077)
    broker = Broker(args.config, args.network)
    with tempfile.TemporaryDirectory(prefix="tako-broker-") as tmp:
        if args.action == "backup":
            snapshot(broker, Path(tmp), args.network)
        else:
            check(args.offline and args.snapshot, "Restore requires --offline and --snapshot")
            restore(broker, Path(tmp), args.network, args.snapshot)


if __name__ == "__main__":
    main()
