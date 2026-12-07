import hashlib
import json
import lzma
import os
import shutil
import tempfile
from unittest.mock import patch
import zipfile

import importlib.util
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("installer", ROOT / "release/install.py")
installer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(installer)


class PackagePaths(unittest.TestCase):
    def test_package_paths_cannot_escape(self):
        for name in ("/tmp/unowned", "../workspaces", "out/../bin", "out//lib", ""):
            with self.subTest(name=name), self.assertRaises(ValueError):
                installer.member_path(name)


class InstallTests(unittest.TestCase):
    """Use tiny fixture payloads. Real codesign, ext4 import and boot run in the Mac lane."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.prefix = self.base / "prefix with spaces"
        self.prefix.mkdir()
        self.lock = os.open(self.prefix, os.O_RDONLY)
        self.addCleanup(os.close, self.lock)
        self.link = self.prefix / "bin/litevm"
        self.signature = self.enterContext(patch.object(installer, "signed_helpers"))
        self.enterContext(patch.object(installer, "clone_image", shutil.copyfile))

    def package(self, version, cli=None, legacy=False):
        pkg = Path(tempfile.mkdtemp(dir=self.base))
        files = {n: n.encode() for n in (*installer.REQUIRED, *(installer.LEGACY_SCRIPTS if legacy else ()))}
        files[installer.CLI] = cli or b"""#!/usr/bin/env python3
import hashlib, json, os, shutil, sys
from pathlib import Path
seed = Path(sys.argv[5])
seed.mkdir()
image = Path(sys.argv[3]) / 'rootfs.ext4'
dest = image.parents[2]
base = seed / 'base.ext4'
shutil.copyfile(image, base)
base.chmod(0o400)
st = base.stat()
sec, ns = divmod(st.st_ctime_ns, 10**9)
machine = dict(profile={'workspace_mib': 1}, imported_image=dict(device=st.st_dev, inode=st.st_ino,
               bytes=st.st_size, ctime=sec, ctime_ns=ns))
for field, path, key in [('kernel', dest/'out/vmlinux-arm64', 'kernel_sha256'),
                         ('initrd', dest/'out/initrd.gz', 'initrd_sha256'),
                         ('image_disk', image, 'image_sha256')]:
    machine['profile'][field] = str(path)
    machine[key] = hashlib.sha256(path.read_bytes()).hexdigest()
machine['profile']['image_disk_sha256'] = machine['image_sha256']
raw = json.dumps(machine).encode()
(seed / 'machine.json').write_bytes(raw)
(seed / 'machine.sha256').write_text(hashlib.sha256(raw).hexdigest())
with (seed / 'workspace.ext4').open('wb') as disk:
    disk.truncate(1024**2)
    disk.seek(1080)
    disk.write(bytes.fromhex('53ef'))
"""
        (pkg / "rootfs.ext4").write_bytes(files[installer.IMAGE])
        hashes = {n: hashlib.sha256(data).hexdigest() for n, data in files.items()}
        with zipfile.ZipFile(pkg / "runtime.zip", "w") as z:
            for name, data in files.items():
                if name != installer.IMAGE:
                    z.writestr(name, data)
            z.writestr(installer.MANIFEST, json.dumps(dict(format=1, version=version, files=hashes)))
        return pkg, installer.digest(pkg / "runtime.zip")

    def install(self, pkg):
        installer.install(self.prefix, *pkg, self.lock)

    def test_repeat_reuses_one_seed_and_checks_signatures(self):
        pkg = self.package("v1")
        self.install(pkg)
        binary = self.link.resolve()
        seed = binary.parents[2] / installer.SEED / "machine.json"
        inode = seed.stat().st_ino
        self.install(pkg)
        self.assertEqual(seed.stat().st_ino, inode)
        self.assertEqual(self.link.resolve(), binary)
        self.assertEqual(self.signature.call_count, 2)

    def test_interrupt_at_activation_then_retry(self):
        self.install(self.package("v1"))
        old = self.link.resolve()
        new = self.package("v2")
        replace = os.replace
        def interrupt(src, dst):
            if dst == self.link:
                raise KeyboardInterrupt
            return replace(src, dst)
        with patch.object(os, "replace", interrupt), self.assertRaises(KeyboardInterrupt):
            self.install(new)
        self.assertEqual(self.link.resolve(), old)
        self.install(new)
        self.assertNotEqual(self.link.resolve(), old)
        self.assertTrue(old.is_file())

    def test_reject_corrupt_archive_image_and_redefined_version(self):
        self.install(self.package("v1"))
        original = self.link.resolve()
        pkg, sha = self.package("v2")
        with self.assertRaisesRegex(ValueError, "checksum"):
            self.install((pkg, "0" * 64))
        (pkg / "rootfs.ext4").write_bytes(b"bad")
        with self.assertRaisesRegex(ValueError, "checksum"):
            self.install((pkg, sha))
        with self.assertRaisesRegex(ValueError, "another payload"):
            self.install(self.package("v1", b"x"))
        self.assertEqual(self.link.resolve(), original)

    def test_compressed_image_installs_and_reverifies(self):
        pkg, sha = self.package("v1")
        image = (pkg / "rootfs.ext4").read_bytes()
        (pkg / "rootfs.ext4").unlink()
        (pkg / "rootfs.ext4.xz").write_bytes(lzma.compress(image))
        self.install((pkg, sha))
        installed = self.link.resolve().parents[2] / installer.IMAGE
        self.assertEqual(installed.read_bytes(), image)
        self.install((pkg, sha))
        (pkg / "rootfs.ext4.xz").write_bytes(lzma.compress(b"bad"))
        with self.assertRaisesRegex(ValueError, "checksum"):
            self.install((pkg, sha))

    def test_reject_missing_corrupt_and_oversized_compressed_image(self):
        pkg, sha = self.package("v1")
        image = (pkg / "rootfs.ext4").read_bytes()
        (pkg / "rootfs.ext4").unlink()
        with self.assertRaisesRegex(ValueError, "missing root image"):
            self.install((pkg, sha))
        (pkg / "rootfs.ext4.xz").write_bytes(lzma.compress(image)[:-8])
        with self.assertRaisesRegex(ValueError, "corrupt root image"):
            self.install((pkg, sha))
        (pkg / "rootfs.ext4.xz").write_bytes(lzma.compress(image))
        with patch.object(installer, "MAX_IMAGE", len(image) - 1), \
                self.assertRaisesRegex(ValueError, "too large"):
            self.install((pkg, sha))
        self.assertFalse(os.path.lexists(self.link))
        self.install((pkg, sha))

    def test_failed_signature_or_seed_preserves_active_version(self):
        self.install(self.package("v1"))
        original = self.link.resolve()
        with patch.object(installer, "signed_helpers", side_effect=ValueError), self.assertRaises(ValueError):
            self.install(self.package("bad-signature"))
        with self.assertRaises(installer.subprocess.CalledProcessError):
            self.install(self.package("bad-seed", b"#!/bin/sh\nexit 1\n"))
        self.assertEqual(self.link.resolve(), original)
        installer.uninstall(self.prefix)

    def test_uninstall_preserves_neighbors_and_reinstall_works(self):
        pkg = self.package("v1")
        self.install(pkg)
        other = self.link.with_name("another-tool")
        work = self.prefix / "share/litevm/workspaces/a/disk"
        work.parent.mkdir(parents=True)
        for path in (work, other):
            path.write_bytes(b"keep")
        installer.uninstall(self.prefix)
        installer.uninstall(self.prefix)
        self.assertFalse(os.path.lexists(self.link))
        self.assertFalse((self.prefix / "lib/litevm").exists())
        self.install(pkg)
        self.assertTrue(self.link.is_file())
        for path in (work, other):
            self.assertEqual(path.read_bytes(), b"keep")

    def test_uninstall_leaves_replaced_command(self):
        self.install(self.package("v1"))
        self.link.unlink()
        self.link.write_text("replacement")
        installer.uninstall(self.prefix)
        self.assertEqual(self.link.read_text(), "replacement")

    def test_upgrade_from_package_with_python_scripts(self):
        self.install(self.package("v1", legacy=True))
        legacy = self.link.resolve().parents[2]
        self.assertTrue(os.access(legacy / installer.LEGACY_SCRIPTS[0], os.X_OK))
        self.install(self.package("v2"))
        self.assertFalse((self.link.resolve().parents[2] / "scripts").exists())
        installer.uninstall(self.prefix)
        self.assertFalse(legacy.exists())
        self.assertFalse(os.path.lexists(self.link))

    def test_rejects_incomplete_manifest(self):
        pkg, sha = self.package("v1")
        with zipfile.ZipFile(pkg / "runtime.zip", "w") as z:
            z.writestr(installer.MANIFEST, json.dumps(dict(format=1, version="v1", files={})))
        with self.assertRaisesRegex(ValueError, "incomplete"):
            self.install((pkg, installer.digest(pkg / "runtime.zip")))
        self.assertFalse(os.path.lexists(self.link))

    def test_uninstall_preserves_unlisted_file_inside_version(self):
        self.install(self.package("v1"))
        saved = self.link.resolve().with_name("review.patch")
        saved.write_bytes(b"keep")
        installer.uninstall(self.prefix)
        installer.uninstall(self.prefix)
        self.assertEqual(saved.read_bytes(), b"keep")

    def test_incomplete_or_corrupt_seed_preserves_active_sibling(self):
        one, two = self.package("v1"), self.package("v2")
        self.install(two)
        seed = self.link.resolve().parents[2] / installer.SEED
        self.install(one)
        active = self.link.resolve()
        disk = seed / "workspace.ext4"
        with disk.open("r+b") as f:
            f.write(b"corrupted")
        with self.assertRaisesRegex(ValueError, "unverified"):
            self.install(two)
        (seed / "base.ext4").unlink()
        with self.assertRaisesRegex(ValueError, "base.ext4"):
            self.install(two)
        self.assertEqual(self.link.resolve(), active)

    def test_machine_inputs_and_import_identity_are_verified(self):
        one, two = self.package("v1"), self.package("v2")
        self.install(two)
        seed = self.link.resolve().parents[2] / installer.SEED
        self.install(one)
        active = self.link.resolve()
        record = seed / "machine.json"
        original = record.read_bytes()
        machine = json.loads(original)
        machine["profile"]["kernel"] = "/wrong/kernel"
        record.write_text(json.dumps(machine))
        checksum = seed / "machine.sha256"
        checksum.write_text(installer.digest(record))
        with self.assertRaisesRegex(ValueError, "kernel"):
            self.install(two)
        record.write_bytes(original)
        checksum.write_text(installer.digest(record))
        base = seed / "base.ext4"
        replacement = seed / "replacement"
        shutil.copy2(base, replacement)
        replacement.replace(base)
        with self.assertRaisesRegex(ValueError, "imported image"):
            self.install(two)
        self.assertEqual(active, self.link.resolve())

    def legacy_version(self, pkg):
        self.install(pkg)
        dest = self.link.resolve().parents[2]
        # c34f679 published the archive manifest verbatim and did not mark the directory.
        installer.subprocess.run(["/usr/bin/xattr", "-d", installer.ROOT_OWNER, dest], check=True)
        with zipfile.ZipFile(pkg[0] / "runtime.zip") as z:
            (dest / installer.MANIFEST).write_bytes(z.read(installer.MANIFEST))
        return dest

    def test_legacy_uninstall_retry_preserves_collisions_and_seed(self):
        pkg = self.package("v1")
        dest = self.legacy_version(pkg)
        seed = dest / installer.SEED
        saved = dest / "user.patch"
        saved.write_bytes(b"saved patch")
        formatter = dest / "target/release/mke2fs"
        replacement = self.base / "replacement"
        replacement.write_bytes(b"user replacement")
        replacement.replace(formatter)
        (seed / "base.ext4").unlink()
        config = seed / "machine.json"
        config.unlink()
        config.symlink_to(saved)
        disk = seed / "workspace.ext4"
        with disk.open("r+b") as stream:
            stream.write(b"saved guest data")
        paths = [saved, formatter, disk, seed / "machine.sha256", dest / installer.MANIFEST]
        stamps = [(installer.identity(p), installer.digest(p)) for p in paths]
        self.install(self.package("v2"))
        active = self.link.resolve()
        with self.assertRaisesRegex(ValueError, "move the entire directory"):
            self.install(pkg)
        self.assertEqual(self.link.resolve(), active)
        unlink = Path.unlink
        def interrupt(path, *args, **kwargs):
            unlink(path, *args, **kwargs)
            if path == self.link:
                raise KeyboardInterrupt
        with patch.object(Path, "unlink", interrupt), self.assertRaises(KeyboardInterrupt):
            installer.uninstall(self.prefix)
        installer.uninstall(self.prefix)
        installer.uninstall(self.prefix)
        with self.assertRaisesRegex(ValueError, "move the entire directory"):
            self.install(pkg)
        self.assertFalse(os.path.lexists(self.link))
        self.assertEqual(stamps, [(installer.identity(p), installer.digest(p)) for p in paths])
        self.assertEqual(config.readlink(), saved)
        self.assertFalse((seed / "base.ext4").exists())
        dest.rename(self.base / "saved-version")
        self.install(pkg)
        self.assertEqual(self.link.resolve(), dest / installer.CLI)

    def test_legacy_missing_and_replaced_inventory_preserved(self):
        pkg = self.package("v1")
        dest = self.legacy_version(pkg)
        receipt = dest / installer.MANIFEST
        legacy = json.loads(receipt.read_bytes())
        receipt.unlink()
        for kind in ("missing", "symlink", "incomplete", "unreadable"):
            with self.subTest(kind=kind):
                if kind == "symlink":
                    receipt.symlink_to(dest / installer.CLI)
                elif kind == "incomplete":
                    receipt.unlink()
                    receipt.write_text(json.dumps(dict(legacy, installation={"files": {}, "keep": []})))
                elif kind == "unreadable":
                    receipt.write_text("personal notes")
                installer.uninstall(self.prefix)
                self.assertTrue(self.link.is_symlink())
                self.assertTrue((dest / installer.SEED / "workspace.ext4").is_file())
        self.assertEqual(receipt.read_text(), "personal notes")

    def test_upgrade_preserves_command_with_unrecognized_active_inventory(self):
        dest = self.legacy_version(self.package("v1"))
        new = self.package("v2")
        receipt = dest / installer.MANIFEST
        legacy = json.loads(receipt.read_bytes())
        user_command = dest / installer.CLI
        user_command.unlink()
        user_command.write_bytes(b"user command")
        original_link = self.link.readlink()
        for raw in (b"personal notes", json.dumps(dict(legacy, version="v2")).encode(),
                    json.dumps(dict(legacy, installation={})).encode()):
            with self.subTest(raw=raw[:20]):
                receipt.write_bytes(raw)
                installer.uninstall(self.prefix)
                with self.assertRaisesRegex(ValueError, "unrecognized command"):
                    self.install(new)
                self.assertEqual(self.link.readlink(), original_link)
                self.assertEqual(user_command.read_bytes(), b"user command")
                self.assertEqual(receipt.read_bytes(), raw)
                self.assertFalse((dest.parent / "v2").exists())

    def test_incomplete_fresh_seed_never_activates(self):
        self.install(self.package("v1"))
        active = self.link.resolve()
        new = self.package("v2", b'#!/bin/sh\nmkdir "$5"\n')
        with self.assertRaisesRegex(ValueError, "seed file"):
            self.install(new)
        self.assertEqual(self.link.resolve(), active)

    def test_uninstall_interruptions_are_restartable(self):
        pkg = self.package("v1")
        for boundary in ("base.ext4", "package.json", ".owner"):
            with self.subTest(boundary=boundary):
                self.install(pkg)
                unlink = Path.unlink
                def interrupt(path, *args, **kwargs):
                    unlink(path, *args, **kwargs)
                    if path.name == boundary:
                        raise KeyboardInterrupt
                with patch.object(Path, "unlink", interrupt), self.assertRaises(KeyboardInterrupt):
                    installer.uninstall(self.prefix)
                installer.uninstall(self.prefix)
                self.assertFalse((self.prefix / "lib/litevm").exists())

    def test_overlay_retries_preserve_unrelated_files_and_refuse_collision(self):
        pkg = self.package("v1")
        self.install(pkg)
        dest = self.link.resolve().parents[2]
        keep = dest / installer.SEED / "notes"
        keep.write_text("saved")
        installer.uninstall(self.prefix)
        collision = dest / installer.SEED / "machine.json"
        collision.write_text("mine")
        with self.assertRaisesRegex(ValueError, "unrelated file"):
            self.install(pkg)
        installer.uninstall(self.prefix)
        self.assertEqual(collision.read_text(), "mine")
        collision.unlink()
        link = os.link
        def interrupt(src, dst, **kw):
            link(src, dst, **kw)
            if dst.name == "base.ext4":
                raise KeyboardInterrupt
        with patch.object(os, "link", interrupt), self.assertRaises(KeyboardInterrupt):
            self.install(pkg)
        self.install(pkg)
        self.install(pkg)
        installer.uninstall(self.prefix)
        self.assertEqual(keep.read_text(), "saved")

    def test_refuses_foreign_command_and_symlinked_parent(self):
        bindir = self.prefix / "bin"
        bindir.symlink_to(self.base)
        with self.assertRaisesRegex(ValueError, "directory"):
            self.install(self.package("v1"))
        bindir.unlink()
        bindir.mkdir()
        self.link.write_text("mine")
        with self.assertRaisesRegex(ValueError, "unrelated"):
            self.install(self.package("v1"))
        self.assertEqual(self.link.read_text(), "mine")
