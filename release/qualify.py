"""Interleave reference edits on two prepared checkouts and independently replay each patch."""
import argparse
import hashlib
import json
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

EDIT = """set -eu
test "$(id -u)" = 12345
test -z "$(git remote)"
test "$(awk -F: 'NR>2 {gsub(/ /,"",$1); print $1}' /proc/net/dev)" = lo
git --version >&2
python3 --version >&2
go version >&2
echo verified > result.txt"""


def git(directory, *args):
    return subprocess.check_output(["git", "-C", directory, *args], text=True).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    records = []
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp) / "fixture"
        repo.mkdir()
        git(repo, "init", "-q", "--template=", "--object-format=sha1")
        (repo / "base.txt").write_text("original\n")
        git(repo, "add", ".")
        git(repo, "-c", "user.name=LiteVM", "-c", "user.email=fixture@local", "commit", "-qm", "base")
        base = git(repo, "rev-parse", "HEAD")
        for i in range(7):  # one warm-up and six pairs
            for label, checkout in [("baseline", args.baseline), ("candidate", args.candidate)]:
                trial = output / f"{label}-{i}"
                trial.mkdir()
                patch = trial / "result.patch"
                cli = checkout.resolve() / "target/release/litevm"
                cmd = [str(cli), "run", "--repo", str(repo), "--rev", base, "--timeout", "120",
                       "--patch", str(patch), "--", "sh", "-ec", EDIT]
                start = time.monotonic()
                proc = subprocess.run(cmd, capture_output=True, timeout=145)
                elapsed = time.monotonic() - start
                (trial / "stdout").write_bytes(proc.stdout)
                (trial / "stderr").write_bytes(proc.stderr)
                (trial / "argv.json").write_text(json.dumps(cmd, indent=2))
                proc.check_returncode()
                result = json.loads(proc.stdout)
                review = Path(tmp) / trial.name
                subprocess.run(["git", "clone", "-q", "--no-local", str(repo), review], check=True)
                git(review, "checkout", "--detach", "-q", base)
                git(review, "apply", "--index", patch)
                tree = git(review, "write-tree")
                if tree != result["tree"] or (review / "result.txt").read_text() != "verified\n":
                    raise ValueError(f"{trial}: independent replay differs")
                records.append(dict(label=label, run=i, seconds=round(elapsed, 3), tree=tree,
                                    patch_sha256=hashlib.sha256(patch.read_bytes()).hexdigest(),
                                    tools=proc.stderr.decode().strip()))
    medians = {label: statistics.median(r["seconds"] for r in records if r["label"] == label and r["run"])
               for label in ("baseline", "candidate")}
    (output / "results.json").write_text(json.dumps(dict(base=base, input_bytes=9, command=EDIT,
        samples=records, medians=medians), indent=2) + "\n")
    print(json.dumps(medians))


if __name__ == "__main__":
    main()
