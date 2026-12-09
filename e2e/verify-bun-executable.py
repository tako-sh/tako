"""Verify the SDK bootstraps from a compiled executable in an empty release directory."""

import json
import os
from pathlib import Path
import select
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.request
repo = Path(__file__).resolve().parents[1]
with tempfile.TemporaryDirectory(prefix="tako-proof-") as tmp:
    root = Path(tmp)
    src, release = root / "builder", root / "release"
    src.mkdir()
    release.mkdir()
    (src / "node_modules").mkdir()
    (src / "node_modules" / "tako.sh").symlink_to(repo / "sdk/javascript")
    (src / "http.ts").write_text("""
import { tako } from "tako.sh";
const seen = tako.secrets.PROOF;
export default async () => new Response(seen + ":" + await Bun.file("assets/proof.txt").text());
""")
    (src / "job.ts").write_text("""
import { tako, defineWorkflow } from "tako.sh";
const seen = tako.secrets.PROOF;
export default defineWorkflow("job", { worker: "background", handler: async () => seen });
""")
    (src / "hook.ts").write_text("""
import { tako } from "tako.sh";
const seen = tako.secrets.PROOF;
export default (argument: string) => Bun.write("hook-result", seen + ":" + argument);
""")
    (src / "lookup.ts").write_text("""
import { tako } from "tako.sh";
const seen = tako.secrets.PROOF;
export default (input: string) => seen + ":" + input;
""")
    (src / "entry.ts").write_text("""
import { startBunRelease } from "tako.sh/bun-release";
await startBunRelease({
  app: () => import("./http.ts"),
  modules: {channels: [], presence: [], stores: []},
  workflows: [{file: "job.ts", load: () => import("./job.ts")}],
  networkHandlers: [{file: "lookup.ts", load: () => import("./lookup.ts")}],
  hook: () => import("./hook.ts"),
});
""")
    (src / "assets").mkdir()
    (src / "assets/proof.txt").write_text("asset")
    started = time.monotonic()
    subprocess.run(["bun", "build", "--compile", "--no-compile-autoload-dotenv", "--no-compile-autoload-bunfig", "--target=" + ("bun-linux-arm64" if os.uname().machine == "aarch64" else "bun-linux-x64-baseline"), "--outfile=app", "entry.ts"], cwd=src, check=True)
    print("compile_seconds", round(time.monotonic() - started, 2), flush=True)
    shutil.move(src / "app", release / "app")
    shutil.move(src / "assets", release / "assets")
    shutil.rmtree(src)
    env = {"TAKO_APP_NAME": "proof", "TAKO_INTERNAL_SOCKET": str(release / "queue.sock"), "PORT": "0", "HOST": "127.0.0.1", "PATH": str(release)}
    bootstrap = json.dumps({"token": "proof-token", "secrets": {"PROOF": "binding"}}).encode()
    def spawn(role, extra_env=None, args=()):
        read_in, write_in = os.pipe()
        read_ready, write_ready = os.pipe()
        cmd = ["/bin/sh", "-c", f'exec 3<&{read_in} 4>&{write_ready}; exec "$@"', "proof", "./app", *args]
        child = subprocess.Popen(cmd, cwd=release, env=env | (extra_env or {}) | {"TAKO_RELEASE_ROLE": role},
                                 pass_fds=(read_in, write_ready))
        os.close(read_in)
        os.close(write_ready)
        os.write(write_in, bootstrap)
        os.close(write_in)
        return child, read_ready
    child, ready = spawn("http", {"TAKO_INSTANCE_ID": "proof-instance"})
    try:
        assert select.select([ready], [], [], 15)[0], "readiness timeout"
        port = int(os.read(ready, 32))
        url = f"http://127.0.0.1:{port}"
        assert urllib.request.urlopen(urllib.request.Request(url, headers={"Host":"public.example"})).read() == b"binding:asset"
        req = urllib.request.Request(url + "/status", headers={"Host":"proof.tako","x-tako-internal-token":"proof-token"})
        status = json.load(urllib.request.urlopen(req))
        assert status["status"] == "healthy" and status["instance_id"] == "proof-instance", status
        req = urllib.request.Request(
            url + "/network",
            data=json.dumps({"name": "lookup", "request": {"operation": "call", "input": "network"}}).encode(),
            headers={"Host": "proof.tako", "x-tako-internal-token": "proof-token"},
        )
        assert json.load(urllib.request.urlopen(req)) == {"status": "ok", "data": "binding:network"}
    finally:
        os.close(ready)
        child.terminate()
        child.wait(timeout=15)
    sock_path = str(release / "queue.sock")
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(sock_path)
        listener.listen()
        listener.settimeout(15)
        child, fd = spawn("worker", {"TAKO_INTERNAL_SOCKET": sock_path, "TAKO_WORKFLOW_WORKER": "background"})
        os.close(fd)
        claimed = False
        try:
            conn, _ = listener.accept()
            with conn, conn.makefile("rwb") as stream:
                conn.settimeout(15)
                while True:
                    line = stream.readline()
                    assert line
                    command = json.loads(line)
                    kind = command["command"]
                    data = None
                    if kind == "claim_run" and not claimed:
                        assert command["names"] == ["job"], command
                        claimed = True
                        data = {"id":"proof-run","worker_id":"claim-owner","name":"job","payload":{},"status":"running","attempts":1,"max_attempts":3,"run_at_ms":0,"step_state":{}}
                    if kind == "complete_run":
                        assert command["result"] == "binding", command
                    stream.write(json.dumps({"status":"ok","data":data}).encode()+b"\n")
                    stream.flush()
                    if kind == "complete_run":
                        break
        finally:
            child.kill()
            child.wait(timeout=10)
    child, fd = spawn("hook", args=("a b; $literal",))
    os.close(fd)
    assert child.wait(timeout=15) == 0
    assert (release / "hook-result").read_text() == "binding:a b; $literal"
    print("Standalone HTTP, authenticated health, network handler, workflow, hook, binding, and declared asset passed.")
