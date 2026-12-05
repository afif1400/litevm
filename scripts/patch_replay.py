"""Verify an offline edit against an independent Git index and a fresh guest."""
import argparse
import hashlib
import json
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import time

CLI = Path(__file__).with_name("litevm").resolve()
vm = runpy.run_path(str(CLI))


def stage_replay(repo, base, patch, receipt, review):
    """Create a new detached checkout and commit the tree attested by LiteVM."""
    def git(*args, **kwargs):
        started = time.monotonic()
        result = vm["local_git"](review, *args, stdout=subprocess.PIPE, **kwargs)
        event = dict(argv=list(map(str, result.args)), seconds=time.monotonic() - started,
                     stdout=result.stdout.decode(), exit=result.returncode)
        with (review.parent / "stage.jsonl").open("a") as log:
            log.write(json.dumps(event) + "\n")
        return result.stdout.strip().decode()

    data = patch.read_bytes()
    if not data or receipt["commit"] != base:
        raise ValueError("nonempty patch against the selected base required")
    if len(data) != receipt["bytes"] or hashlib.sha256(data).hexdigest() != receipt["sha256"]:
        raise ValueError("patch digest or size mismatch")
    review.mkdir()
    git("clone", "-q", "--no-local", "--no-checkout", "--template=", "--", repo.resolve(), ".")
    git("checkout", "-q", "--detach", base)
    git("apply", "--index", "--binary", "-", input=data)
    if git("write-tree") != receipt["tree"]:
        raise ValueError("staged tree differs from the guest receipt")
    git("-c", "user.name=LiteVM replay", "-c", "user.email=replay@local",
        "commit", "-qm", "Verify guest patch")
    return git("rev-parse", "HEAD")


def require_red(code, stderr, expected, published):
    if code != 1 or not expected.strip() or expected not in stderr.splitlines() or published:
        raise ValueError("original guest did not reach the expected assertion")


def verify(args):
    receipt = json.loads(args.receipt.read_bytes())
    base = vm["resolve_commit"](args.repo, args.rev)
    review = args.out / "review"
    commit = stage_replay(args.repo, base, args.patch, receipt, review)
    empty_patch = args.out / "replay.patch"
    job = argparse.Namespace(repo=review, rev=commit, patch=empty_patch,
                             timeout=args.timeout, seed=args.seed, command=args.command)
    status, replay = vm["run_job"](job, replay_base=base)
    if status:
        raise ValueError(f"committed replay assertion failed with exit {status}")
    if (replay["commit"] != commit or replay["tree"] != receipt["tree"]
            or replay["bytes"] != 0 or empty_patch.read_bytes() != b""):
        raise ValueError("fresh guest changed the committed replay")
    return replay


def record(out, name, command):
    argv = list(map(str, command))
    started = time.monotonic()
    result = vm["_run_child"](argv, capture_stdout=True, capture_stderr=True)
    (out / (name + ".stderr")).write_bytes(result.stderr)
    (out / (name + ".stdout")).write_bytes(result.stdout)
    (out / (name + ".json")).write_text(json.dumps(dict(
        argv=argv, seconds=time.monotonic() - started, exit=result.returncode), indent=2))
    return result


def trial(args):
    base = vm["resolve_commit"](args.repo, args.rev)
    common = ["--repo", args.repo.resolve(), "--rev", base, "--seed", args.seed.resolve(),
              "--timeout", str(args.timeout)]
    run = [CLI, "run", *common]
    test = args.command
    red_patch = args.out / "red.patch"
    red = record(args.out, "red", [*run, "--patch", red_patch, "--", *test])
    require_red(red.returncode, red.stderr.decode(errors="replace"), args.assertion,
                red_patch.exists())
    patch = args.out / "edit.patch"
    green = record(args.out, "green", [*run, "--patch", patch, "--", "sh", "-ec",
                   'sh -ec "$1"; shift; exec "$@"', "edit", args.edit.read_text(), *test])
    if green.returncode:
        raise ValueError(f"edited guest failed with exit {green.returncode}")
    replay = record(args.out, "replay", [sys.executable, __file__, "verify", *common,
                    "--out", args.out / "independent", "--patch", patch,
                    "--receipt", args.out / "green.stdout", "--", *test])
    if replay.returncode:
        raise ValueError(f"independent replay failed (see {args.out / 'replay.stderr'})")
    return dict(base=base, green=json.loads(green.stdout), replay=json.loads(replay.stdout))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="action", required=True)
    for name in ("trial", "verify"):
        op = subs.add_parser(name)
        op.add_argument("--repo", required=True, type=Path)
        op.add_argument("--rev", required=True)
        op.add_argument("--seed", required=True, type=Path)
        op.add_argument("--timeout", type=int, default=120)
        op.add_argument("--out", required=True, type=Path, help="new private evidence directory")
        if name == "trial":
            op.add_argument("--assertion", required=True, help="exact expected stderr line")
            op.add_argument("--edit", required=True, type=Path, help="shell script to run in the guest")
        else:
            op.add_argument("--patch", required=True, type=Path)
            op.add_argument("--receipt", required=True, type=Path)
        op.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.command[:1] == ["--"]:
        args.command.pop(0)
    if not args.command:
        parser.error("supply the guest assertion command after --")
    args.out = args.out.resolve()
    args.out.mkdir(mode=0o700)
    result = trial(args) if args.action == "trial" else verify(args)
    (args.out / "result.json").write_text(json.dumps(result, indent=2))
    print(json.dumps(result))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    try:
        main()
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
