"""Exercise the installed local agent CLI against a disposable checkout and real microVMs."""
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import tempfile

CLI = Path(__file__).with_name("litevm").resolve()


def test(root):
    repo = root / "source"
    repo.mkdir()

    def git(*args):
        return subprocess.check_output(["git", "-C", repo, *args])

    git("init", "-q", "--template=")
    (repo / "old.txt").write_text("committed\n")
    (repo / "delete-me").touch()
    git("add", ".")
    git("-c", "user.name=test", "-c", "user.email=test@local", "commit", "-qm", "base")
    (repo / "old.txt").write_text("private unstaged change\n")
    (repo / "private.txt").write_text("local only")
    initial_status = git("status", "--porcelain=v1")
    before_guests = set(Path("/tmp").glob("agent-vm-*"))

    def run(name, script, timeout=20):
        return subprocess.run([CLI, "run", "--repo", repo, "--timeout", str(timeout),
                               "--patch", root / name, "--", "sh", "-ec", script],
                              capture_output=True, timeout=60)

    with ThreadPoolExecutor(2) as pool:
        edited = pool.submit(run, "success.patch", """
test "$(cat old.txt)" = committed
test ! -e private.txt
test "$(id -u)" = 12345
test -z "$(git remote)"
echo edit > old.txt
rm delete-me
printf '\\000\\377' > new.bin
ln -s old.txt shortcut
""")
        failed = pool.submit(run, "failure.patch", "echo evidence >&2; exit 37")
        edit, failure = edited.result(), failed.result()
    assert edit.returncode == 0, edit.stderr
    result = json.loads(edit.stdout)
    assert result["bytes"] > 0 and result["commit"] == git("rev-parse", "HEAD").decode().strip()
    assert failure.returncode == 37 and b"evidence" in failure.stderr
    assert not (root / "failure.patch").exists()

    clean = root / "review"
    subprocess.run(["git", "clone", "-q", "--no-local", repo, clean], check=True)
    subprocess.run(["git", "-C", clean, "apply", "--index", root / "success.patch"], check=True)
    assert (clean / "new.bin").read_bytes() == bytes([0, 255])
    assert (clean / "shortcut").is_symlink() and not (clean / "delete-me").exists()
    assert subprocess.check_output(["git", "-C", clean, "write-tree"]).decode().strip() == result["tree"]
    assert run("timeout.patch", "sleep 30", timeout=1).returncode == 124
    assert not (root / "timeout.patch").exists()
    original = (root / "success.patch").read_bytes()
    assert run("success.patch", "true").returncode != 0
    assert (root / "success.patch").read_bytes() == original
    assert (repo / "old.txt").read_text() == "private unstaged change\n"
    assert initial_status == git("status", "--porcelain=v1")
    assert not (set(Path("/tmp").glob("agent-vm-*")) - before_guests)
    print("Passed concurrent success/failure, timeout, verified binary/add/delete/symlink patch, "
          "no overwrite, dirty checkout isolation and disposable workspace cleanup.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        test(Path(directory))
