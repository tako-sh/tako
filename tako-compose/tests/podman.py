#!/usr/bin/python3
"""A single-service Podman CLI fixture, isolated to its executable directory."""
import json
import os
import platform
import sys
from pathlib import Path

root = Path(__file__).parent
args = sys.argv[1:]
assert "TOKEN" not in os.environ
if Path(__file__).name == "systemd-run":
    assert "TAKO_PODMAN_USER_SCOPE" not in os.environ
    assert args == ["--user", "--scope", "--quiet", "--collect", "--",
                    "podman", "container", "start", "--", "b" * 64]
    if (root / "deny-scope").exists():
        sys.exit("user scope unavailable")
    with (root / "scopes").open("a") as scopes:
        print(args[-1], file=scopes)
    os.execvp("podman", args[5:])
with (root / "events").open("a") as events:
    print(*args, file=events)
image = "a" * 64
container = "b" * 64
record = root / "container"
secret = root / "secret"
network = root / "network"
volume = root / "volume"
if args[:2] == ["--runtime=crun", "info"]:
    print("false" if (root / "rootful").exists() else "true")
elif args[0] == "pull":
    assert args[-1] == "docker://docker.io/library/busybox:1.37"
    print(image)
elif args[:2] == ["image", "inspect"]:
    arch = {"aarch64": "arm64", "x86_64": "amd64"}.get(platform.machine(), platform.machine())
    print(json.dumps(dict(Id=image, Config={}, RootFS={"Type": "layers", "Layers": []},
                          Os="linux", Architecture=arch)))
elif args[:2] == ["image", "tag"]:
    assert args[-2] == image and args[-1].startswith("localhost/tako-compose/")
elif args[0] in ("volume", "network"):
    path = root / args[0]
    if args[1] == "create":
        if args[0] == "network":
            assert "--opt=isolate=true" in args
        labels = dict(args[i + 1].split("=", 1) for i, v in enumerate(args) if v == "--label")
        assert "--ignore" in args and args[-1].startswith(labels["sh.tako.compose.project"])
        path.write_text(json.dumps({"name": args[-1], "labels": labels, "Labels": labels}))
    elif args[1] == "inspect":
        print("[" + path.read_text() + "]")
    elif args[:2] == ["network", "ls"]:
        print(json.loads(path.read_text())["name"])
    else:
        assert args[:2] == ["network", "rm"] and args[-1] == json.loads(path.read_text())["name"]
        path.unlink()
elif args[:2] == ["secret", "create"]:
    assert sys.stdin.read() == "sensitive$literal"
    secret.write_text(args[-2])
elif args[:2] == ["secret", "ls"]:
    if secret.exists():
        print(secret.read_text())
elif args[:2] == ["secret", "rm"]:
    assert args[-1] == secret.read_text()
    secret.unlink()
elif args[:3] == ["--runtime=crun", "container", "create"]:
    assert args[-3:] == [image, "sleep", "3600"]
    assert "--stop-timeout=180" in args
    assert "--pull=never" in args and "--env-file=/dev/stdin" in args
    assert set(sys.stdin.read().splitlines()) == {"TOKEN=sensitive$literal", "TAKO_COMPOSE_SERVICE=worker"}
    labels = dict(v[8:].split("=", 1) for v in args if v.startswith("--label="))
    assert "--network=" + json.loads(network.read_text())["name"] + ":alias=worker" in args
    mount = {"Name": json.loads(volume.read_text())["name"], "Type": "volume", "RW": True}
    record.write_text(json.dumps(dict(id=container, labels=labels, state="created", mounts=[mount], stop_timeout=180)))
    print(container)
elif args[:2] == ["container", "ls"]:
    assert any(v.startswith("label=sh.tako.compose.project=") for v in args)
    if record.exists():
        print(container)
elif args[0] == "container":
    assert args[-1] == container
    state = json.loads(record.read_text())
    if args[1] == "inspect":
        if (root / "port").exists():
            state["ports"] = {"8080/tcp": [{"HostIp": "127.0.0.1", "HostPort": (root / "port").read_text()}]}
        assert "Config.Env" not in args[-2] and ".State.Health" in args[-2]
        assert ".Config.StopTimeout" in args[-2]
        print(json.dumps(state))
    elif args[1] in ("start", "stop"):
        assert secret.exists()
        assert "--time" not in args
        state["state"] = "running" if args[1] == "start" else "exited"
        record.write_text(json.dumps(state))
    else:
        assert args[1] == "rm" and "--volumes" not in args
        record.unlink()
elif args[0] == "logs":
    assert args[-1] == container
    print("fixture-log")
else:
    raise AssertionError(args)
