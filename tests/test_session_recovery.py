"""Exercise recovery boundaries on private sparse disks without booting a VM."""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))
from named_cli import pilot_cli, CLI


def identity(path):
    st = path.lstat()
    return [st.st_dev, st.st_ino]


def write(path, value):
    path.write_text(json.dumps(value))


def read(path):
    return json.loads(path.read_bytes())


def binding(disk):
    raw = (disk / "machine.json").read_bytes()
    return dict(workspace_id=json.loads(raw)["workspace_id"], directory=identity(disk),
                disk=identity(disk / "workspace.ext4"), checksum=hashlib.sha256(raw).hexdigest())


class Recovery(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / ".locks").mkdir()
        self.env = dict(os.environ, LITEVM_WORKSPACES=str(self.root))
        self.disk = self.root / "target"
        self.machine(self.disk)
        self.owner = binding(self.disk)
        write(self.registry(self.disk), self.owner)
        self.instance = uuid.uuid4().hex
        self.runtime = Path("/tmp") / ("litevm-" + self.instance)
        self.runtime.mkdir(mode=0o700)
        self.addCleanup(self.remove_runtime)

    def remove_runtime(self):
        if self.runtime.exists():
            (self.runtime / "owner").unlink(missing_ok=True)
            self.runtime.rmdir()

    def registry(self, disk):
        return self.root / ".locks" / (disk.name + ".owner")

    def transaction(self, disk, intent=None):
        tx = self.root / ".locks" / (disk.name + ".txn")
        tx.mkdir(mode=0o700)
        if intent is not None:
            write(tx / "intent", intent)
        return tx

    def machine(self, path):
        path.mkdir()
        machine = dict(workspace_id=uuid.uuid4().hex, profile=dict(workspace_mib=64))
        raw = json.dumps(machine).encode()
        (path / "machine.json").write_bytes(raw)
        (path / "machine.sha256").write_text(hashlib.sha256(raw).hexdigest())
        with (path / "workspace.ext4").open("wb") as f:
            f.truncate(64 << 20)

    def call(self, *args, cli=CLI):
        return subprocess.run([cli, *args], env=self.env, capture_output=True, text=True, timeout=30)

    def ok(self, *args):
        result = self.call(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def reject(self, expected, *args, cli=CLI):
        result = self.call(*args, cli=cli)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(expected, result.stderr)

    def recover(self, *options, name="target"):
        return self.ok("recover", name, "--expire-after", "3600", *options)

    def boot(self):
        session = self.disk / ".session"
        session.mkdir()
        write(session / "boot", dict(owner=self.owner, instance=self.instance, dir=identity(self.runtime)))
        write(self.runtime / "owner", read(session / "boot"))
        write(self.disk / "instance.json", self.instance)
        return session

    def test_incompatible_controller_leaves_stopped_workspace_intact(self):
        checkout = self.root / ".pilot"
        cli = pilot_cli(checkout)
        sandbox = checkout / "target/release/sandbox"
        sandbox.write_text("#!/bin/sh\nexit 1\n")
        sandbox.chmod(0o700)
        before = set(self.disk.iterdir())
        self.reject("incompatible sandbox", "start", "target", cli=cli)
        self.assertEqual(set(self.disk.iterdir()), before)
        self.assertEqual(self.recover()["state"], "stopped")

    def test_export_preserves_existing_destination(self):
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "copy.ext4"
            dest.write_bytes(b"keep")
            self.reject("destination already exists", "recover", "target", "--copy-image", str(dest))
            self.assertEqual(dest.read_bytes(), b"keep")

    def test_export_requires_a_workspace(self):
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "copy.ext4"
            self.reject("unknown workspace", "recover", "absent", "--copy-image", str(dest))
            self.assertFalse(dest.exists())

    def test_export_rejects_case_alias_of_store(self):
        alias = self.root.with_name(self.root.name.upper()) / self.disk.name
        if not alias.exists():
            self.skipTest("case-sensitive filesystem")
        self.reject("outside the workspace store", "recover", "target", "--copy-image", str(alias / "copy.ext4"))
        self.assertFalse((self.disk / "copy.ext4").exists())

    def test_interrupted_start_no_ready(self):
        self.boot()
        self.assertEqual(self.recover()["state"], "inspection")
        self.assertTrue((self.disk / "workspace.ext4").is_file())

    def test_interrupted_stop_after_flush(self):
        session = self.boot()
        write(session / "clean", True)
        self.assertEqual(self.recover()["state"], "stopped")
        self.assertEqual(self.recover()["state"], "stopped")

    def test_unpublished_intent_retry(self):
        for disk, state in [(self.disk, "stopped"), (self.root / "new", "absent")]:
            tx = self.transaction(disk)
            with tempfile.NamedTemporaryFile(dir=tx, delete=False) as pending:
                pending.write(b'{"op":')
            self.assertEqual(self.recover(name=disk.name)["state"], state)
            self.assertFalse(tx.exists())
        self.assertEqual(binding(self.disk), self.owner)

    def test_unknown_unpublished_transaction(self):
        tx = self.transaction(self.disk)
        (tx / "tmp12345678").symlink_to(self.disk / "machine.json")
        self.assertEqual(self.recover()["state"], "inspection")
        self.assertTrue((tx / "tmp12345678").is_symlink())

    def test_prelaunch_before_boot_publication(self):
        session = self.boot()
        boot = read(session / "boot")
        write(self.disk / ".prelaunch-v2", dict(boot=boot, owner=self.owner, instance=self.instance))
        (session / "boot").unlink()
        self.assertEqual(self.recover()["state"], "stopped")
        self.assertEqual(self.recover()["state"], "stopped")

    def test_legacy_proof_remains_ambiguous(self):
        session = self.boot()
        boot = read(session / "boot")
        write(self.disk / ".prelaunch", dict(boot=boot, owner=self.owner, instance=self.instance))
        for _ in range(2):
            self.assertEqual(self.recover()["state"], "inspection")
            self.assertTrue((self.disk / ".prelaunch").is_file())

    def test_retry_partial_retirement(self):
        # State left by a clean-stop retirement that died while clearing the session.
        session = self.boot()
        boot = read(session / "boot")
        write(self.disk / ".retiring", dict(instance=self.instance, owner=self.owner,
                                            session=identity(session), boot=boot))
        (self.runtime / "owner").unlink()
        self.runtime.rmdir()
        (self.disk / "instance.json").unlink()
        (session / "boot").unlink()
        tmp = session / ".tmp123abc"
        tmp.touch(mode=0o600)
        self.assertEqual(self.recover()["state"], "stopped")
        self.assertEqual(self.recover()["state"], "stopped")

    def test_retry_reads_the_retirement_proof_the_cli_wrote(self):
        session = self.boot()
        write(session / "clean", True)
        stray = session / "stray"
        stray.write_text("x")
        self.assertEqual(self.recover()["state"], "inspection")
        self.assertTrue((self.disk / ".retiring").is_file())
        stray.unlink()
        self.assertEqual(self.recover()["state"], "stopped")
        self.assertFalse((self.disk / ".retiring").exists())
        self.assertFalse(session.exists())

    def test_malformed_ready_record_is_not_retired(self):
        session = self.boot()
        write(session / "clean", True)
        write(session / "ready", dict(sockets=[]))
        self.assertEqual(self.recover()["state"], "inspection")
        self.assertTrue(session.is_dir())

    def test_interrupted_create_published(self):
        tx = self.transaction(self.disk, dict(op="create", id=self.owner["workspace_id"]))
        self.disk.rename(tx / "disk")
        self.assertEqual(self.recover()["workspace_id"], self.owner["workspace_id"])
        self.assertEqual(self.recover()["state"], "stopped")

    def test_partial_create(self):
        target = self.root / "new"
        tx = self.transaction(target, dict(op="create", id=uuid.uuid4().hex))
        (tx / ".machine-unfinished").mkdir()
        result = self.recover(name="new")
        self.assertEqual(result["state"], "inspection")
        self.assertIn("incomplete transaction", result["reason"])
        self.assertFalse(target.exists())
        self.assertTrue((tx / ".machine-unfinished").is_dir())

    def test_interrupted_delete_after_rename(self):
        tx = self.transaction(self.disk, dict(op="delete", owner=self.owner))
        self.disk.rename(tx / "disk")
        self.assertEqual(self.recover()["state"], "absent")
        self.assertEqual(self.recover()["state"], "absent")
        self.assertFalse(tx.exists())

    def test_delete_conflicting_replacement(self):
        tx = self.transaction(self.disk, dict(op="delete", owner=self.owner))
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
        self.registry(self.disk).unlink()
        self.assertEqual(self.recover()["state"], "stopped")
        write(self.disk / "instance.json", self.instance)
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
            self.ok("recover", "target", "--expire-after", "0")
            self.assertTrue(other.exists())
            other.unlink()
            self.ok("recover", "target", "--expire-after", "0")
            self.assertFalse(self.runtime.exists())
            self.assertTrue((session / "interrupted").exists())
        finally:
            other.unlink(missing_ok=True)

    def test_quota_and_outcome_retention(self):
        session = self.boot()
        for i in range(64):
            job = str(uuid.uuid4())
            write(session / job, dict(id=job, state="running" if i else "exited",
                                      exit_code=None if i else 19))
        first = self.recover()
        self.assertEqual(len(first["jobs"]), 64)
        self.assertEqual(first, self.recover())
        outcomes = [self.ok("job-status", "target", j) for j in first["jobs"]]
        self.assertEqual(sum(j["state"] == "interrupted" for j in outcomes), 63)
        self.assertIn(19, [j["exit_code"] for j in outcomes])

    def test_guarded_delete_rejects_reused_name(self):
        guard = ("delete", "target", "--workspace-id", self.owner["workspace_id"])
        self.assertEqual(self.ok(*guard)["state"], "deleted")
        self.assertEqual(self.ok(*guard)["state"], "absent")
        self.machine(self.disk)
        self.reject("workspace ID mismatch", *guard)
        self.assertTrue((self.disk / "workspace.ext4").exists())

    def test_replaced_runtime_proof(self):
        session = self.boot()
        write(self.runtime / "owner", {"different": "owner"})
        self.ok("recover", "target", "--expire-after", "0")
        self.assertTrue(self.runtime.is_dir())
        self.assertTrue((session / "interrupted").exists())

    def test_unconfirmed_submission(self):
        session = self.boot()
        job = str(uuid.uuid4())
        write(session / "pending", dict(id=job, state="running", exit_code=None))
        self.assertEqual(self.recover()["jobs"], [self.instance + "." + job])
        self.assertEqual(read(session / job)["admission"], "unconfirmed")
