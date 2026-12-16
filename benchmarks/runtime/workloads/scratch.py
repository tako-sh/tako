"""Package one trusted, static benchmark program identically for OCI and Podman."""

import hashlib
import io
import json
import sys
import tarfile
from pathlib import Path


def encoded(data):
    return json.dumps(data, sort_keys=True, separators=(",", ":")).encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def archive(members):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        for name, content, mode in members:
            info = tarfile.TarInfo(name)  # uid, gid, mtime all zero
            info.mode = mode
            info.size = len(content)
            tar.addfile(info, io.BytesIO(content))
    return data.getvalue()


def build(out, name, arch):
    app = "release-job" if name == "job" else f"{name}-http"
    tag = f"localhost/tako-bench-{name}:latest"
    binary = (out / app).read_bytes()
    layout = out / f"{name}-oci"
    objects = layout / "blobs" / "sha256"
    objects.mkdir(parents=True, exist_ok=True)

    def store(kind, data):
        sha = digest(data)
        (objects / sha).write_bytes(data)
        return {
            "mediaType": "application/vnd.oci.image." + kind,
            "digest": "sha256:" + sha,
            "size": len(data),
        }

    platform = {"os": "linux", "architecture": arch}
    layer = archive([(app, binary, 0o755)])
    desc = store("layer.v1.tar", layer)
    config = encoded({
        **platform,
        "config": {"Entrypoint": ["/" + app], "ExposedPorts": {"3000/tcp": {}}},
        "rootfs": {"type": "layers", "diff_ids": [desc["digest"]]},
        "history": [{"created_by": f"COPY {app} /{app}"}],
    })
    manifest = encoded({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": store("config.v1+json", config),
        "layers": [desc],
    })
    entry = store("manifest.v1+json", manifest)
    entry["platform"] = platform
    entry["annotations"] = {"org.opencontainers.image.ref.name": "latest"}
    (layout / "oci-layout").write_bytes(encoded({"imageLayoutVersion": "1.0.0"}))
    index = layout / "index.json"
    index.write_bytes(encoded({"schemaVersion": 2, "manifests": [entry]}))

    docker = out / f"{name}-image.tar"
    config_name = digest(config) + ".json"
    layer_name = digest(layer) + "/layer.tar"
    docker_manifest = [{"Config": config_name, "Layers": [layer_name], "RepoTags": [tag]}]
    docker.write_bytes(archive([
        ("manifest.json", encoded(docker_manifest), 0o644),
        (config_name, config, 0o644),
        (layer_name, layer, 0o644),
    ]))

    def read(ref):
        sha = ref["digest"].split(":")[1]
        data = (objects / sha).read_bytes()
        if digest(data) != sha or len(data) != ref["size"]:
            raise ValueError(f"corrupt OCI object {sha}")
        return data

    if name in ("sdk", "proc"):
        # Tako's import format has a fixed member order, independent of
        # Docker-save names. It shares the exact same config and layer.
        transport = [{"Config": "config.json", "RepoTags": [], "Layers": ["layers/0.tar"]}]
        (out / f"{name}-tako.tar").write_bytes(archive([
            ("manifest.json", encoded(transport), 0o644), ("config.json", config, 0o644),
            ("layers/0.tar", layer, 0o644)]))
        (out / f"{name}-config-id").write_text("sha256:" + digest(config))

    # Verify on-disk identities before using these files for timed comparisons.
    image = json.loads(read(json.loads(index.read_bytes())["manifests"][0]))
    stored = read(image["layers"][0])
    metadata = read(image["config"])
    if json.loads(metadata)["rootfs"]["diff_ids"] != ["sha256:" + digest(stored)]:
        raise ValueError("OCI layer mismatch")
    with tarfile.open(docker) as tar:
        info = json.load(tar.extractfile("manifest.json"))[0]
        if (tar.extractfile(info["Config"]).read() != metadata
                or tar.extractfile(info["Layers"][0]).read() != stored):
            raise ValueError("Docker and OCI images differ")
    with tarfile.open(fileobj=io.BytesIO(stored)) as tar:
        if tar.getnames() != [app] or tar.extractfile(app).read() != binary:
            raise ValueError("native and container programs differ")
    print(json.dumps({"image": tag, "config": digest(metadata), "binary": digest(binary)}))


if __name__ == "__main__":
    build(Path(sys.argv[1]), sys.argv[2], sys.argv[3])
