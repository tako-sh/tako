#!/usr/bin/python3
"""A single named Podman container with process-independent storage."""
import json
import sys
from pathlib import Path

args = sys.argv[1:]
root = Path(__file__).parent
record = root / "container"
id = "1" * 64
assert "private" not in " ".join(args)
if args[:2] == ["secret", "create"]:
    assert "--label=sh.tako.managed=true" in args
    secret = root / args[-2]
    assert not secret.exists()
    assert "private" in sys.stdin.read()
    secret.touch()
elif args[:2] == ["secret", "rm"]:
    for secret in args[3:]:
        (root / secret).unlink()
elif args[:3] == ["--runtime=crun", "container", "create"]:
    assert args.count("--name=test") == 1
    assert "--rm" not in args
    labels = dict(a[8:].split("=", 1) for a in args if a.startswith("--label="))
    assert labels["sh.tako.managed"] == "true"
    if labels["sh.tako.kind"] == "http":
        assert sys.stdin.read() == "TAKO_BOOTSTRAP_DATA=file:/run/tako-bootstrap.json\n"
        assert any(a.endswith("target=/run/tako-bootstrap.json,ro") for a in args)
    else:
        assert not sys.stdin.read()
        assert any(a.endswith("type=env,target=TAKO_BOOTSTRAP_DATA") for a in args)
    if record.exists():
        sys.exit("private error: duplicate container")
    record.write_text(json.dumps(dict(id=id, labels=labels, running=False, exit_code=0, pid=99, started_at=123)))
    print(id)
elif args[:2] == ["container", "ls"]:
    assert "--no-trunc" in args and "label=sh.tako.test=revision" in args
    if record.exists():
        print(id)
else:
    assert args[-1] == id
    if not record.exists():
        sys.exit("no such container")
    item = json.loads(record.read_text())
    if args[:2] == ["container", "start"]:
        item["running"] = True
        record.write_text(json.dumps(item))
    elif args[:2] == ["container", "inspect"]:
        assert "--format" in args and ".Config.Env" not in " ".join(args)
        print(json.dumps(item))
    elif args[0] == "logs":
        assert item["running"] and "--follow" in args
        print("still running")
    elif args[0] == "kill":
        assert "--signal=TERM" in args
        item.update(running=False, exit_code=42)
        record.write_text(json.dumps(item))
    elif args[0] == "wait":
        assert not item["running"]
        print(item["exit_code"])
    else:
        assert args[:2] == ["container", "rm"]
        record.unlink()
