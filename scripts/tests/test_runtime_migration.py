"""Offline volume cutover tests, independent of the production launcher."""
import hashlib
import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
import unittest


migration = runpy.run_path(str(Path(__file__).resolve().parents[1] / "migrate-podman-volumes.py"))


@unittest.skipUnless(sys.platform == "linux", "Linux host migration")
class VolumeMigrationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.base = self.root / "old"
        self.runtime = self.root / "runtime"
        self.data = self.base / "vol" / "_data"
        self.data.mkdir(parents=True)

    def transfer(self, apply=True):
        migration["transfer"](self.base, self.runtime, ["vol"], apply)

    def test_atomic_copy_including_links_and_rerun(self):
        original = self.data / "data"
        original.write_bytes(b"durable")
        os.link(original, self.data / "alias")
        (self.data / "relative").symlink_to("data")
        original.chmod(0o640)
        self.transfer(False)
        self.assertFalse(self.runtime.exists())
        self.transfer()
        dest = self.runtime / "volumes/vol/_data"
        self.assertEqual((dest / "relative").read_bytes(), b"durable")
        self.assertTrue((dest / "data").samefile(dest / "alias"))
        self.assertFalse((dest / "data").samefile(original))
        self.assertEqual((dest / "data").stat().st_mode & 0o777, 0o640)
        self.transfer()
        (dest / "alias").write_text("after cutover")
        with self.assertRaisesRegex(ValueError, "changed"):
            self.transfer()
        self.assertEqual(original.read_bytes(), b"durable")
        self.assertEqual((dest / "alias").read_text(), "after cutover")

    def test_special_files_and_redirected_volume_roots_fail_closed(self):
        os.mkfifo(self.data / "pipe")
        with self.assertRaisesRegex(ValueError, "file type"):
            self.transfer()
        self.assertFalse((self.runtime / "volumes").exists())
        self.data.rename(self.data.parent / "other")
        self.data.symlink_to("other")
        with self.assertRaisesRegex(ValueError, "redirected"):
            self.transfer()
        self.assertFalse((self.runtime / "volumes").exists())

    def test_missing_wrong_owner_or_external_volume(self):
        project = "tako-" + "d" * 24
        name = project + "_store"
        item = dict(Name=name, Driver="local", Mountpoint=str(self.base / name / "_data"),
                    Labels={"sh.tako.compose.project": project, "sh.tako.compose.resource": "a" * 24})
        volumes = migration["volume_names"]
        self.assertEqual(volumes([item], self.base, {name}), [name])
        for records in [[], [dict(item, Labels={})], [dict(item, Driver="remote")],
                        [dict(item, Mountpoint="/tmp")], [dict(item, Options={"device": "tmpfs"})]]:
            with self.assertRaises(ValueError):
                volumes(records, self.base, {name})

    def test_all_retained_releases_checked_including_old_compose_versions(self):
        env = self.root / "apps/project/production"
        archive = env / "archives/v1"
        (archive / "app").mkdir(parents=True)
        config = dict(version="v1", app_name="project", environment="production",
                      release_kind="compose", app_dir="app", compose={"file": "compose.yaml"})
        (archive / "image-release").write_bytes(b"oci")
        (archive / "app.json").write_text(json.dumps(config))
        model = archive / "app/compose.yaml"
        services = {"db": {"image": "db:latest"}}
        model.write_text(json.dumps(dict(services=services, volumes={"persistent": {}})))
        with self.assertRaisesRegex(ValueError, "mutable"):
            migration["expected_volumes"](self.root / "apps")
        services["db"]["image"] = "db@sha256:" + "a" * 64
        model.write_text(json.dumps(dict(services=services, volumes={"persistent": {}})))
        key = hashlib.sha256(str(env / "data/app").encode()).hexdigest()[:24]
        self.assertEqual(migration["expected_volumes"](self.root / "apps"),
                         {f"tako-{key}_persistent"})

    def test_unsafe_or_redirected_destination_is_not_adopted(self):
        self.runtime.mkdir()
        self.runtime.chmod(0o755)
        with self.assertRaisesRegex(ValueError, "unsafe volume directory"):
            self.transfer()
        self.runtime.chmod(0o700)
        (self.runtime / "volumes").symlink_to(self.base)
        with self.assertRaisesRegex(ValueError, "redirected"):
            self.transfer()

    def test_ambiguous_release_or_unfinished_upload_fails_closed(self):
        archive = self.root / "apps/project/production/archives/v2"
        archive.mkdir(parents=True)
        config = dict(version="v2", app_name="project", environment="production",
                      release_kind="container", container_image_id="sha256:" + "f" * 64,
                      container_image="example:latest")
        (archive / "app.json").write_text(json.dumps(config))
        (archive / "image-release").write_bytes(b"oci")
        with self.assertRaisesRegex(ValueError, "ambiguous image"):
            migration["check_release"](archive)
        (archive / "pending").symlink_to("missing")
        with self.assertRaisesRegex(ValueError, "unfinished upload"):
            migration["check_release"](archive)

    def test_corrupt_retained_layer_stops_migration(self):
        pin = lambda b: "sha256:" + hashlib.sha256(b).hexdigest()
        config = pin(b"config")
        image = self.root / "images" / config[7:]
        image.mkdir(parents=True)
        blob = image / pin(b"bytes")[7:]
        blob.write_bytes(b"bytes")
        (image / "metadata").write_bytes(b"index")
        (image / "index.json").write_text(json.dumps(dict(
            id=config, metadata_digest=pin(b"index"), layers=[dict(digest=pin(b"bytes"))])))
        migration["image_pin"](self.root, config, True)
        blob.write_bytes(b"other")
        with self.assertRaisesRegex(ValueError, "damaged"):
            migration["image_pin"](self.root, config, True)
