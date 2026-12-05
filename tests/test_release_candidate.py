"""Set LITEVM_CANDIDATE_DIR to check the actual delivered private bundle."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tomllib
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "release/alpha.2-rc1"
MANIFEST_SHA = "904c48acc82c2e91d081d8acd873153ddf56d7d972225eb9ac439ed2850e9419"
ASSETS = {"README.md", "edit.sh", "sample.txt", "install.py", "rootfs.ext4", "runtime.zip"}
from release import install

INSTALLER_REV = "b5731952cb8cf8b93739b66b52d4a131d982ead7"


def source_bytes(name):
    return subprocess.check_output(["git", "show", f"{INSTALLER_REV}:{name}"], cwd=ROOT)


def inventory(directory):
    return {name: digest for digest, name in
            (line.split("  ") for line in (directory / "SHA256SUMS").read_text().splitlines())}


class CandidateSources(unittest.TestCase):
    def test_trusted_manifest_lists_exact_assets_once(self):
        self.assertEqual(install.digest(SOURCE / "SHA256SUMS"), MANIFEST_SHA)
        self.assertEqual(set(inventory(SOURCE)), ASSETS)
        self.assertEqual(len((SOURCE / "SHA256SUMS").read_text().splitlines()), len(ASSETS))

    def test_documentation_fixture_and_merged_installer_are_pinned(self):
        sums = inventory(SOURCE)
        for name in ("README.md", "sample.txt", "edit.sh", "install.py"):
            with self.subTest(name=name):
                data = source_bytes("release/install.py") if name == "install.py" else (SOURCE / name).read_bytes()
                self.assertEqual(hashlib.sha256(data).hexdigest(), sums[name])


@unittest.skipUnless(os.environ.get("LITEVM_CANDIDATE_DIR"), "supply the delivered candidate")
class DeliveredCandidate(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.path = Path(os.environ["LITEVM_CANDIDATE_DIR"])
        cls.archive = zipfile.ZipFile(cls.path / "runtime.zip")
        cls.addClassCleanup(cls.archive.close)
        cls.manifest = install.read_manifest(cls.archive.read("package.json"))

    def test_delivery_matches_the_trusted_inventory(self):
        self.assertEqual(install.digest(self.path / "SHA256SUMS"), MANIFEST_SHA)
        self.assertEqual({p.name for p in self.path.iterdir()}, ASSETS | {"SHA256SUMS"})
        for name, expected in inventory(SOURCE).items():
            install.verify(self.path / name, expected)

    def test_packaged_sources_and_binary_provenance(self):
        manifest = self.archive.read("out/build-manifest.json")
        self.assertEqual(manifest, (ROOT / "release/evidence/build-b.json").read_bytes())
        build = json.loads(manifest)
        self.assertEqual(self.manifest["version"], "alpha.2")
        files = self.manifest["files"]
        for name in install.ARTIFACTS:
            self.assertEqual(files[name], build["artifacts"][name], name)
        self.assertEqual(files[install.IMAGE], inventory(SOURCE)["rootfs.ext4"])
        for name in install.LEGACY_SCRIPTS:
            self.assertEqual(files[name], hashlib.sha256(source_bytes(name)).hexdigest(), name)

    def test_archive_members_and_bytes(self):
        files = self.manifest["files"]
        self.assertCountEqual(self.archive.namelist(), (set(files) - {install.IMAGE}) | {"package.json"})
        for name, digest in files.items():
            if name != install.IMAGE:
                self.assertEqual(hashlib.sha256(self.archive.read(name)).hexdigest(), digest, name)

    def test_packaged_notice_references(self):
        for path in (ROOT / "release/notices").iterdir():
            self.assertEqual(self.archive.read("out/notices/upstream/" + path.name), path.read_bytes())
        for name in ("Rust-library.html", "e2fsprogs-NOTICE"):
            self.assertTrue(self.archive.read("out/notices/" + name))
        notices = json.loads(self.archive.read("out/notices/cargo/index.json"))
        lock = tomllib.loads(source_bytes("Cargo.lock").decode())["package"]
        self.assertCountEqual([(n["name"], n["version"]) for n in notices],
                              [(p["name"], p["version"]) for p in lock if "source" in p])
        for crate in notices:
            for name in crate["files"]:
                self.assertTrue(self.archive.read(f"out/notices/cargo/{crate['name']}-{crate['version']}/{name}"))
