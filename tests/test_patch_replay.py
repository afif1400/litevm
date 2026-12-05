"""Exercise patch handoff against real Git indexes and disposable checkouts."""
import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from patch_replay import stage_replay


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, "-c", "user.name=Fixture",
                                   "-c", "user.email=fixture@local", *args]).strip().decode()


class Replay(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.repo = root / "source"
        self.repo.mkdir()
        self.review = root / "review"
        self.patch = root / "edit.patch"
        git(self.repo, "init", "-q")
        path = self.repo / "file"
        path.write_text("base\n")
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-qm", "base")
        self.base = git(self.repo, "rev-parse", "HEAD")
        path.write_text("edited\n")
        git(self.repo, "add", ".")
        data = subprocess.check_output(["git", "-C", self.repo, "diff", "--cached", "--binary"])
        self.patch.write_bytes(data)
        self.receipt = dict(commit=self.base, tree=git(self.repo, "write-tree"),
                            sha256=hashlib.sha256(data).hexdigest(), bytes=len(data))
        path.write_text("private unstaged edit\n")

    def stage(self):
        return stage_replay(self.repo, self.base, self.patch, self.receipt, self.review)

    def test_committed_replay_contains_only_the_published_patch(self):
        head = self.stage()
        self.assertEqual(git(self.review, "show", head + ":file"), "edited")
        self.assertEqual(git(self.review, "rev-parse", head + "^"), self.base)
        self.assertEqual(git(self.repo, "status", "--porcelain").strip(), "MM file")
        self.assertEqual((self.repo / "file").read_text(), "private unstaged edit\n")

    def test_receipt_from_another_base_is_rejected(self):
        self.receipt["commit"] = "0" * 40
        with self.assertRaisesRegex(ValueError, "base"):
            self.stage()

    def test_changed_patch_bytes_are_rejected(self):
        self.patch.write_bytes(self.patch.read_bytes().replace(b"edited", b"forged"))
        with self.assertRaisesRegex(ValueError, "digest"):
            self.stage()

    def test_unstaged_only_tree_is_rejected(self):
        self.receipt["tree"] = git(self.repo, "rev-parse", "HEAD^{tree}")
        with self.assertRaisesRegex(ValueError, "staged tree"):
            self.stage()

    def test_unrelated_red_failure_does_not_start_the_edit(self):
        from patch_replay import require_red
        with self.assertRaisesRegex(ValueError, "expected assertion"):
            require_red(1, "different error", "AssertionError: expected groups", False)

    def test_unpublished_edits_cannot_create_a_replay(self):
        self.patch.write_bytes(b"")
        with self.assertRaisesRegex(ValueError, "nonempty patch"):
            self.stage()
        self.assertFalse(self.review.exists())

    def test_conflicting_patch_fails_without_changing_input(self):
        data = self.patch.read_bytes().replace(b"-base\n", b"-different base\n")
        self.patch.write_bytes(data)
        self.receipt.update(bytes=len(data), sha256=hashlib.sha256(data).hexdigest())
        with self.assertRaises(subprocess.CalledProcessError):
            self.stage()
        self.assertEqual((self.repo / "file").read_text(), "private unstaged edit\n")
