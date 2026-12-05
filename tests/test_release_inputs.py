import copy
import hashlib
import io
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import release_inputs as release


class ReleaseInputs(unittest.TestCase):
    def setUp(self):
        self.manifest = json.loads(release.LOCK.read_text())
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def test_checked_in_inventory(self):
        release.validate(self.manifest)

    def test_each_member_is_required(self):
        for key, archive in self.manifest["archives"].items():
            for name in archive["members"]:
                with self.subTest(name=name):
                    incomplete = copy.deepcopy(self.manifest)
                    del incomplete["archives"][key]["members"][name]
                    with self.assertRaisesRegex(ValueError, "incomplete"):
                        release.validate(incomplete)

    def test_mutable_guest_tag_rejected(self):
        self.manifest["guest_image"] = "golang:latest"
        with self.assertRaisesRegex(ValueError, "immutable"):
            release.validate(self.manifest)

    def test_missing_pin_names_file(self):
        with self.assertRaisesRegex(FileNotFoundError, "busybox-1.37.0-r20.apk"):
            release.source_file(self.manifest["archives"]["busybox"], self.root, False)

    def test_changed_cache_rejected_without_replacing_it(self):
        source = self.manifest["archives"]["busybox"]
        file = self.root / source["url"].rsplit("/", 1)[1]
        file.write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "checksum mismatch for busybox"), patch.object(release, "run") as run:
            release.source_file(source, self.root, True)
        run.assert_not_called()
        self.assertEqual(file.read_bytes(), b"changed")

    def test_wrong_download_does_not_publish(self):
        def download(*args):
            Path(args[args.index("--output") + 1]).write_bytes(b"changed")

        with patch.object(release, "run", download), self.assertRaisesRegex(ValueError, "checksum mismatch"):
            release.source_file(self.manifest["archives"]["busybox"], self.root, True)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_member_pin_checked_even_when_archive_matches(self):
        path = self.root / "archive.tar"
        with tarfile.open(path, "w") as archive:
            member = tarfile.TarInfo("pkg/bin/test")
            member.size = 3
            archive.addfile(member, io.BytesIO(b"one"))
        m = {"archives": {"fixture": {"url": "https://example.org/archive.tar",
             "sha256": release.digest(path), "members": {"bin/test": member.name}}},
             "files": {"bin/test": hashlib.sha256(b"two").hexdigest()}}
        with self.assertRaisesRegex(ValueError, "checksum mismatch for test"):
            release.unpack(m, self.root, self.root / "staging")

    def test_external_host_dependency_is_rejected(self):
        with patch.object(release, "capture", return_value="helper:\n\t/opt/homebrew/lib/libextra.dylib (version)"):
            with self.assertRaisesRegex(ValueError, "unbundled dependency"):
                release.verify_links(self.root)
