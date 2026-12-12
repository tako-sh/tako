#!/usr/bin/python3 -I
"""Offline transfer from the last signed image-only Podman release.

Run as the tako account. No system files or Podman resources are modified.
Read scripts/MIGRATION.md before retiring the old systemd unit.
"""
import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import stat
import subprocess
import sys
import tempfile


def require(ok, message):
    if not ok:
        raise ValueError(message)


def digest(path):
    with path.open("rb") as stream:
        h = hashlib.sha256()
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(block)
        return h.digest()


def directory(path):
    require(path.is_absolute() and path == path.resolve(strict=True) and path.is_dir(),
            f"missing or redirected directory: {path}")
    return path


def private_directory(path):
    info = directory(path).stat()
    require(info.st_mode & 0o777 == 0o700 and info.st_uid == os.geteuid(),
            f"unsafe volume directory: {path}")
    return path


def json_file(path):
    require(path == path.resolve(strict=True) and path.is_file()
            and path.stat().st_size <= 16 * 1024 * 1024, f"invalid metadata at {path}")
    return json.loads(path.read_bytes())


def image_pin(archive, image, bundled=False):
    if not bundled:
        require(isinstance(image, str) and re.fullmatch(r"[^@$\s]+@sha256:[a-f0-9]{64}", image),
                f"mutable or unresolved registry reference in {archive}; require a digest-pinned release")
        return
    require(re.fullmatch(r"sha256:[a-f0-9]{64}", image), f"invalid image pin in {archive}")
    root = directory(archive / "images" / image[7:])
    index = json_file(root / "index.json")
    require(index["id"] == image, f"wrong retained image in {archive}")
    files = {"metadata": index["metadata_digest"]}
    for layer in index["layers"]:
        pin = layer["digest"]
        require(re.fullmatch("sha256:[a-f0-9]{64}", pin), "invalid layer digest")
        files[pin[7:]] = pin
    for name, pin in files.items():
        blob = root / name
        require(stat.S_ISREG(blob.lstat().st_mode) and "sha256:" + digest(blob).hex() == pin,
                f"damaged retained image in {archive}")


def check_release(archive):
    marker = archive / "image-release"
    require(stat.S_ISREG(marker.lstat().st_mode) and marker.stat().st_size == 3
            and marker.read_bytes() == b"oci", f"invalid image-release marker at {archive}")
    require(not os.path.lexists(archive / "pending"), f"unfinished upload at {archive}")
    doc = json_file(archive / "app.json")
    app = archive.parent.parent
    require(doc["version"] == archive.name and doc["app_name"] == app.parent.name
            and doc["environment"] == app.name, f"unexpected release identity in {archive}")
    if doc["release_kind"] == "container":
        require((doc.get("container_image_id") is None) != (doc.get("container_image") is None),
                f"ambiguous image reference in {archive}")
        if doc.get("container_image_id") is not None:
            image_pin(archive, doc["container_image_id"], True)
        else:
            image_pin(archive, doc.get("container_image"))
        return set()
    require(doc["release_kind"] == "compose" and doc.get("container_image_id") is None
            and doc.get("container_image") is None, f"unsupported release kind in {archive}")
    relative = Path(doc.get("app_dir", "")) / doc["compose"]["file"]
    require(not relative.is_absolute() and ".." not in relative.parts, "unsafe Compose file")
    model = json_file(archive / relative)
    for service in model["services"].values():
        ref = service["image"]
        match = re.fullmatch(r"tako-bundle/([a-f0-9]{64}):release", ref)
        if match:
            image_pin(archive, "sha256:" + match[1], True)
        else:
            image_pin(archive, ref)
    project = hashlib.sha256(str(app / "data/app").encode()).hexdigest()[:24]
    return {f"tako-{project}_{key}" for key in model.get("volumes") or {}}


def expected_volumes(root):
    wanted = set()
    if not os.path.lexists(root):
        return wanted
    for app in directory(root).iterdir():
        for env in directory(app).iterdir():
            directory(env)
            releases, archives = env / "releases", env / "archives"
            if os.path.lexists(releases):
                for release in directory(releases).iterdir():
                    directory(archives / release.name)
            if os.path.lexists(archives):
                for archive in directory(archives).iterdir():
                    wanted.update(check_release(directory(archive)))
    return wanted


def capture(*cmd):
    return subprocess.check_output(cmd, text=True, timeout=120).strip()


def volume_names(records, base, wanted):
    found = set()
    for item in records:
        name = item["Name"]
        labels = item.get("Labels") or {}
        project = labels.get("sh.tako.compose.project")
        if not project and not name.startswith("tako-"):
            continue
        require(project and re.fullmatch("tako-[a-f0-9]{24}", project)
                and re.fullmatch(project + "_[A-Za-z0-9_.-]+", name)
                and re.fullmatch("[a-f0-9]{24}", labels.get("sh.tako.compose.resource", "")),
                f"ambiguous ownership of {name}")
        require(item["Driver"] == "local" and not item.get("Options")
                and Path(item["Mountpoint"]) == base / name / "_data",
                f"unsupported volume driver or location for {name}")
        found.add(name)
    require(wanted <= found, f"missing named volumes: {sorted(wanted - found)}")
    return sorted(found)


def inventory(root):
    # lstat every member, never dereference a link inside an application's data.
    root = directory(root)
    rows = {}
    links = {}
    pending = [root]
    while pending:
        path = pending.pop()
        info = path.lstat()
        mode = info.st_mode
        if stat.S_ISDIR(mode):
            require(not path.is_mount(), f"unexpected mounted directory at {path}")
            pending.extend(path.iterdir())
            content = None
        elif stat.S_ISREG(mode):
            ident = (info.st_dev, info.st_ino)
            links.setdefault(ident, []).append(path.relative_to(root))
            content = digest(path)
        elif stat.S_ISLNK(mode):
            content = os.readlink(path)
        else:
            raise ValueError(f"unsupported file type at {path}")
        attrs = {key: os.getxattr(path, key, follow_symlinks=False)
                 for key in os.listxattr(path, follow_symlinks=False)}
        rows[path.relative_to(root)] = (mode, info.st_uid, info.st_gid, info.st_mtime_ns,
                                        info.st_nlink, attrs, content)
    for names in links.values():
        require(len(names) == rows[names[0]][4], "hard link outside the volume")
    return rows, {frozenset(names) for names in links.values() if len(names) > 1}


def transfer(base, runtime, names, apply):
    dest = runtime / "volumes"
    existing = os.path.lexists(dest)
    if os.path.lexists(runtime):
        private_directory(runtime)
    if existing:
        require(sorted(p.name for p in private_directory(dest).iterdir()) == names,
                "existing destination differs from the Podman volume set")
    if apply and not existing:
        runtime.mkdir(mode=0o700, exist_ok=True)
        private_directory(runtime)
    with tempfile.TemporaryDirectory(dir=runtime if apply else None) as tmp:
        stage = Path(tmp)
        for name in names:
            src = base / name / "_data"
            original = inventory(src)
            if existing or apply:
                parent = (dest if existing else stage) / name
                target = parent / "_data"
                if not existing:
                    parent.mkdir(mode=0o700)
                    subprocess.run(["cp", "-a", "--reflink=auto", "--sparse=always", "--",
                                    src, target], check=True)
                private_directory(parent)
                require(original == inventory(target) == inventory(src),
                        f"contents or metadata changed for {name}")
            print(f"Verified {name}", flush=True)
        if apply and not existing:
            # Atomic publication of the entire validated tree. A concurrent
            # destination creator wins, even if its directory is empty.
            libc = ctypes.CDLL(None, use_errno=True)
            if libc.renameat2(-100, os.fsencode(stage), -100, os.fsencode(dest), 1):
                raise OSError(ctypes.get_errno(), "cannot publish volumes")
            fd = os.open(runtime, os.O_RDONLY | os.O_DIRECTORY)
            try:
                if libc.syncfs(fd):
                    raise OSError(ctypes.get_errno(), "cannot sync migrated volumes")
            finally:
                os.close(fd)


def mappings(prefix):
    return [capture(*prefix, "cat", f"/proc/self/{key}_map").split() for key in ("uid", "gid")]


def offline():
    for unit in ["tako-server", "tako-server-standby", "tako-podman-runtime"]:
        state = capture("systemctl", "show", unit, "--property=ActiveState", "--value")
        require(state == "inactive", f"stop {unit}.service first")
    require(not capture("podman", "ps", "--quiet"), "stop all containers owned by tako first")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true", help="publish verified copies")
    args = parser.parse_args()
    user = pwd.getpwnam("tako")
    require(os.geteuid() == user.pw_uid != 0, "run as the unprivileged tako user")
    home = directory(Path(user.pw_dir))
    base = home / ".local/share/containers/storage/volumes"
    runtime = home / ".local/share/tako-runtime"
    offline()
    wanted = expected_volumes(Path("/opt/tako/apps"))
    refs = capture("podman", "volume", "ls", "--quiet").split()
    records = [json.loads(capture("podman", "volume", "inspect", "--", name))[0] for name in refs]
    names = volume_names(records, base, wanted)
    if names:
        directory(base)
        directory(runtime.parent)
        if os.path.lexists(runtime):
            private_directory(runtime)
        old = mappings(["podman", "unshare"])
        helper = Path("/usr/local/libexec/tako/userns/unshare")
        new = mappings([str(helper) if helper.exists() else "unshare", "--map-auto", "--map-root-user"])
        require(old == new, "the old and new subordinate UID/GID maps differ")
        # Keep file operations inside the service account's user namespace.
        worker = ("import runpy, sys, json, pathlib; "
                  "m = runpy.run_path(sys.argv[1]); base, root, names, apply = json.load(sys.stdin); "
                  "m['transfer'](pathlib.Path(base), pathlib.Path(root), names, apply)")
        subprocess.run(["podman", "unshare", "/usr/bin/python3", "-I", "-c", worker,
                        Path(__file__).resolve()], check=True, text=True,
                       input=json.dumps([str(base), str(runtime), names, args.apply]))
    offline()
    print(f"{'Migration verified' if args.apply else 'Dry run complete'}: {len(names)} named volumes")


if __name__ == "__main__":
    main()
