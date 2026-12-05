"""Exercise recovery boundaries on private sparse disks without booting a VM."""
import contextlib
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import named_workspace as cli
import session_store as store


class Recovery(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / ".locks").mkdir()
        self.disk = self.root / "target"
        self.machine(self.disk)
        self.owner = store.binding(self.disk)
        store.write(store.registry(self.disk), self.owner)
        self.instance = uuid.uuid4().hex
        self.runtime = store.runtime(self.instance)
        self.runtime.mkdir(mode=0o700)
        self.addCleanup(self.remove_runtime)

    def remove_runtime(self):
        if self.runtime.exists():
            (self.runtime / "owner").unlink(missing_ok=True)
            self.runtime.rmdir()

    def machine(self, path):
        path.mkdir()
        machine = dict(workspace_id=uuid.uuid4().hex, profile=dict(workspace_mib=64))
        raw = json.dumps(machine).encode()
        (path / "machine.json").write_bytes(raw)
        (path / "machine.sha256").write_text(hashlib.sha256(raw).hexdigest())
        with (path / "workspace.ext4").open("wb") as f:
            f.truncate(64 << 20)

    def recover(self, **kwargs):
        args = SimpleNamespace(op="recover", name="target", expire_after=3600, **kwargs)
        output = io.StringIO()
        with patch.dict(os.environ, LITEVM_WORKSPACES=str(self.root)), contextlib.redirect_stdout(output):
            cli.run(args, self.root, None)
        return json.loads(output.getvalue())

    def boot(self):
        session = self.disk / ".session"
        session.mkdir()
        store.write(session / "boot", dict(owner=self.owner, instance=self.instance,
                                           dir=store.identity(self.runtime)))
        store.write(self.runtime / "owner", store.read(session / "boot"))
        store.write(self.disk / "instance.json", self.instance)
        return session

    def test_incompatible_controller_leaves_stopped_workspace_intact(self):
        before = set(self.disk.iterdir())
        with self.assertRaisesRegex(ValueError, "incompatible sandbox"):
            cli.boot("/usr/bin/false", self.disk, None)
        self.assertEqual(set(self.disk.iterdir()), before)
        self.assertEqual(self.recover()["state"], "stopped")

    def test_export_preserves_existing_destination(self):
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "copy.ext4"
            dest.write_bytes(b"keep")
            with self.assertRaises(FileExistsError):
                self.recover(copy_image=dest)
            self.assertEqual(dest.read_bytes(), b"keep")

    def test_export_requires_a_workspace(self):
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "copy.ext4"
            args = SimpleNamespace(op="recover", name="absent", expire_after=3600, copy_image=dest)
            with patch.dict(os.environ, LITEVM_WORKSPACES=str(self.root)):
                with self.assertRaisesRegex(ValueError, "unknown workspace"):
                    cli.run(args, self.root, None)
            self.assertFalse(dest.exists())

    def test_export_rejects_case_alias_of_store(self):
        alias = self.root.with_name(self.root.name.upper()) / self.disk.name
        if not alias.exists():
            self.skipTest("case-sensitive filesystem")
        with self.assertRaisesRegex(ValueError, "outside the workspace store"):
            self.recover(copy_image=alias / "copy.ext4")
        self.assertFalse((self.disk / "copy.ext4").exists())

    def test_interrupted_start_no_ready(self):
        self.boot()
        self.assertEqual(self.recover()["state"], "inspection")
        self.assertTrue((self.disk / "workspace.ext4").is_file())

    def test_interrupted_stop_after_flush(self):
        session = self.boot()
        store.write(session / "clean", True)
        self.assertEqual(self.recover()["state"], "stopped")
        self.assertEqual(self.recover()["state"], "stopped")

    def test_unpublished_intent_retry(self):
        for disk in [self.disk, self.root / "new"]:
            tx = store.transaction(disk)
            tx.mkdir()
            with tempfile.NamedTemporaryFile(dir=tx, delete=False) as pending:
                pending.write(b'{"op":')
            store.finish_transaction(disk)
            self.assertFalse(tx.exists())
        self.assertEqual(store.binding(self.disk), self.owner)

    def test_unknown_unpublished_transaction(self):
        tx = store.transaction(self.disk)
        tx.mkdir()
        (tx / "tmp12345678").symlink_to(self.disk / "machine.json")
        self.assertEqual(self.recover()["state"], "inspection")
        self.assertTrue((tx / "tmp12345678").is_symlink())

    def test_prelaunch_before_boot_publication(self):
        session = self.boot()
        boot = store.read(session / "boot")
        store.write(self.disk / ".prelaunch-v2", dict(boot=boot, owner=self.owner, instance=self.instance))
        (session / "boot").unlink()
        self.assertEqual(self.recover()["state"], "stopped")
        self.assertEqual(self.recover()["state"], "stopped")

    def test_legacy_proof_remains_ambiguous(self):
        session = self.boot()
        boot = store.read(session / "boot")
        store.write(self.disk / ".prelaunch", dict(boot=boot, owner=self.owner, instance=self.instance))
        for _ in range(2):
            self.assertEqual(self.recover()["state"], "inspection")
            self.assertTrue((self.disk / ".prelaunch").is_file())

    def test_retry_partial_retirement(self):
        session = self.boot()
        store.write(session / "clean", True)
        with patch.object(store, "clear_session", side_effect=OSError("interrupted")):
            self.recover()
        (session / "boot").unlink()
        (session / "clean").unlink()
        tmp = session / ".tmp123abc"
        tmp.touch(mode=0o600)
        self.assertEqual(self.recover()["state"], "stopped")
        self.assertEqual(self.recover()["state"], "stopped")

    def test_interrupted_create_published(self):
        self.disk.rename(self.root / "original")
        tx = store.begin(self.disk, dict(op="create", id=self.owner["workspace_id"]))
        (self.root / "original").rename(tx / "disk")
        self.assertEqual(self.recover()["workspace_id"], self.owner["workspace_id"])
        self.assertEqual(self.recover()["state"], "stopped")

    def test_partial_create(self):
        target = self.root / "new"
        tx = store.begin(target, dict(op="create", id=uuid.uuid4().hex))
        (tx / ".machine-unfinished").mkdir()
        with self.assertRaisesRegex(ValueError, "incomplete transaction"):
            store.finish_transaction(target)
        self.assertFalse(target.exists())
        self.assertTrue((tx / ".machine-unfinished").is_dir())

    def test_interrupted_delete_after_rename(self):
        tx = store.begin(self.disk, dict(op="delete", owner=self.owner))
        self.disk.rename(tx / "disk")
        self.assertEqual(self.recover()["state"], "absent")
        self.assertEqual(self.recover()["state"], "absent")
        self.assertFalse(tx.exists())

    def test_delete_conflicting_replacement(self):
        tx = store.begin(self.disk, dict(op="delete", owner=self.owner))
        self.disk.rename(tx / "disk")
        self.machine(self.disk)
        self.assertEqual(self.recover()["state"], "inspection")
        self.assertTrue((self.disk / "workspace.ext4").exists())
        self.assertTrue((tx / "disk/workspace.ext4").exists())

    def test_unknown_disk(self):
        (self.disk / "workspace.ext4").rename(self.disk / "saved")
        (self.disk / "workspace.ext4").touch()
        self.assertEqual(self.recover()["state"], "inspection")
        self.assertTrue((self.disk / "saved").exists())

    def test_legacy_stopped_and_unproved_instance(self):
        store.registry(self.disk).unlink()
        self.assertEqual(self.recover()["state"], "stopped")
        store.write(self.disk / "instance.json", self.instance)
        self.assertEqual(self.recover()["state"], "inspection")

    def test_held_lease(self):
        self.boot()
        fd = os.open(self.disk, os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            self.assertEqual(self.recover()["state"], "inspection")
            self.assertFalse((self.disk / ".session/interrupted").exists())
        finally:
            os.close(fd)

    def test_expiry_only_owned_runtime(self):
        session = self.boot()
        other = self.runtime / "user-file"
        other.touch()
        try:
            store.interrupted(self.disk, self.instance, 0)
            self.assertTrue(other.exists())
            other.unlink()
            store.interrupted(self.disk, self.instance, 0)
            self.assertFalse(self.runtime.exists())
            self.assertTrue((session / "interrupted").exists())
        finally:
            other.unlink(missing_ok=True)

    def test_quota_and_outcome_retention(self):
        session = self.boot()
        for i in range(64):
            job = str(uuid.uuid4())
            store.write(session / job, dict(id=job, state="running" if i else "exited",
                                             exit_code=None if i else 19))
        first = self.recover()
        self.assertEqual(len(first["jobs"]), 64)
        self.assertEqual(first, self.recover())
        outcomes = [store.archived(self.disk, self.instance, j) for j in first["jobs"]]
        self.assertEqual(sum(j["state"] == "interrupted" for j in outcomes), 63)
        self.assertIn(19, [j["exit_code"] for j in outcomes])

    def test_guarded_delete_rejects_reused_name(self):
        args = SimpleNamespace(op="delete", name="target", workspace_id=self.owner["workspace_id"])
        with patch.dict(os.environ, LITEVM_WORKSPACES=str(self.root)), contextlib.redirect_stdout(io.StringIO()):
            cli.run(args, self.root, None)
            cli.run(args, self.root, None)
            self.machine(self.disk)
            with self.assertRaisesRegex(ValueError, "workspace ID mismatch"):
                cli.run(args, self.root, None)
        self.assertTrue((self.disk / "workspace.ext4").exists())

    def test_replaced_runtime_proof(self):
        session = self.boot()
        store.write(self.runtime / "owner", {"different": "owner"})
        store.interrupted(self.disk, self.instance, 0)
        self.assertTrue(self.runtime.is_dir())
        self.assertTrue((session / "interrupted").exists())

    def test_unconfirmed_submission(self):
        session = self.boot()
        job = str(uuid.uuid4())
        store.write(session / "pending", dict(id=job, state="running", exit_code=None))
        self.assertEqual(self.recover()["jobs"], [self.instance + "." + job])
        self.assertEqual(store.read(session / job)["admission"], "unconfirmed")
