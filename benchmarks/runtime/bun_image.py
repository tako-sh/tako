#!/usr/bin/env python3
"""Build the two trusted Bun comparison fixtures on a pinned amd64 Debian layout."""
import argparse
import gzip
import hashlib
import io
import json
from pathlib import Path
import shutil
import subprocess
import sys
import time
import tarfile

BASE = "311f7a192fd9a92b165a86b32fa3aae9005b11849bfb1db2d4fd784559ee464f"


def build(base, executable, output):
    source = base / "blobs/sha256"
    objects = output / "blobs/sha256"
    objects.mkdir(parents=True)

    def read(pin):
        data = (source / pin).read_bytes()
        if hashlib.sha256(data).hexdigest() != pin:
            raise ValueError("unexpected base digest")
        return data

    def store(kind, data):
        if isinstance(data, dict):
            data = json.dumps(data, separators=(",", ":")).encode()
        pin = hashlib.sha256(data).hexdigest()
        (objects / pin).write_bytes(data)
        return {"size": len(data), "digest": "sha256:" + pin,
                "mediaType": "application/vnd.oci.image." + kind}

    manifest = json.loads(read(BASE))
    config = json.loads(read(manifest["config"]["digest"][7:]))
    for layer in manifest["layers"]:
        key = layer["digest"][7:]
        (objects / key).write_bytes(read(key))

    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w", format=tarfile.USTAR_FORMAT) as blob:
        app = tarfile.TarInfo("bun-http")
        app.size = executable.stat().st_size
        app.mode = 0o755
        with executable.open("rb") as stream:
            blob.addfile(app, stream)
        directory = tarfile.TarInfo("run/bench/")
        directory.type = tarfile.DIRTYPE
        directory.mode = 0o755
        blob.addfile(directory)
    payload = out.getvalue()
    config["rootfs"]["diff_ids"].append("sha256:" + hashlib.sha256(payload).hexdigest())
    config["config"] = {"Entrypoint": ["/bun-http"]}
    config.pop("history", None)
    manifest["config"] = store("config.v1+json", config)
    manifest["layers"].append(store("layer.v1.tar+gzip", gzip.compress(payload, 1, mtime=0)))
    entry = store("manifest.v1+json", manifest)
    (output / "index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": [entry]}))
    shutil.copyfile(base / "oci-layout", output / "oci-layout")
    print(entry["digest"])


def measure(work, pin, workload, samples, runtime):
    # The enclosing user scope charges the entire launcher, overlay consumer
    # and application. The inner measurements isolate just crun and HTTP.
    for n in range(samples):
        start = time.monotonic_ns()
        result = subprocess.run([
            "systemd-run", "--user", "--scope", "--collect", "--quiet",
            "-p", "CPUQuota=100%", "-p", "TasksMax=64", "-p", "MemoryMax=128M",
            "--", "unshare", "--map-auto", "--map-root-user", "--mount", "--net",
            "--pid", "--fork", "--kill-child", "--mount-proc", "--", str(runtime.resolve()),
            "layers", "overlay", pin, "--", sys.executable, "-B",
            str(Path(__file__).resolve().with_name("layers.py")), "--serve-bun",
        ], cwd=work, check=True, stdout=subprocess.PIPE, text=True, timeout=90)
        elapsed = (time.monotonic_ns() - start) / 1e6
        events = [json.loads(line) for line in result.stdout.splitlines() if line.startswith("{")]
        measurements, = [row for row in events if "first_http_ms" in row]
        print(json.dumps(dict(engine=workload, manifest=pin, sample=n,
                              scope_through_teardown_ms=elapsed, **measurements)), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    builder = modes.add_parser("build")
    builder.add_argument("layout", type=Path)
    builder.add_argument("binary", type=Path)
    builder.add_argument("output", type=Path)
    runner = modes.add_parser("measure")
    runner.add_argument("work", type=Path)
    runner.add_argument("pin")
    runner.add_argument("workload", choices=["minimal", "framework"])
    runner.add_argument("runtime", type=Path)
    runner.add_argument("--samples", type=int, default=10)
    args = parser.parse_args()
    if args.mode == "build":
        build(args.layout, args.binary, args.output)
    else:
        measure(args.work, args.pin, args.workload, args.samples, args.runtime)
