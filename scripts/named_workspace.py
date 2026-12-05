"""Named lifecycle commands over the Rust machine controller."""
import argparse
import contextlib
import fcntl
import json
import os
from pathlib import Path
import re
import select
import shutil
import subprocess
import sys
import tempfile
import uuid

import session_jobs
import session_store as store


def name_arg(value):
    if not re.fullmatch("[a-z0-9][a-z0-9_-]{0,63}", value):
        raise argparse.ArgumentTypeError("invalid workspace name (use 1–64 lowercase ASCII letters, digits, - or _)")
    return value


def arguments(subs, seed):
    recover = subs.add_parser("recover", help="reconcile a workspace or the entire store")
    recover.add_argument("name", type=name_arg, nargs="?")
    recover.add_argument("--expire-after", type=int, default=3600, metavar="SECONDS",
                         help="retain abandoned runtime sockets for this long (default 3600)")
    recover.add_argument("--copy-image", type=Path, metavar="NEW_FILE",
                         help="export a named offline disk for inspection")
    session_jobs.arguments(subs, name_arg)
    for verb, help_text in (
        ("create", "create a stopped workspace from the local seed"),
        ("start", "boot a stopped workspace"),
        ("status", "show workspace and running instance identity"),
        ("exec", "run argv in the named guest"),
        ("stop", "flush the disk and stop the guest"),
        ("resume", "boot a fresh guest from the stopped disk"),
        ("fork", "branch a stopped workspace under a new name"),
        ("delete", "remove a stopped workspace"),
    ):
        command = subs.add_parser(verb, help=help_text)
        command.add_argument("name", type=name_arg)
        if verb == "create":
            command.add_argument("--seed", type=Path, default=seed)
        elif verb == "delete":
            command.add_argument("--workspace-id", help="guard a deletion and its retries by workspace ID")
        elif verb == "fork":
            command.add_argument("child", type=name_arg)
        elif verb == "exec":
            command.add_argument("command", nargs=argparse.REMAINDER)


@contextlib.contextmanager
def lock_names(root, names, shared):
    # Keep lock files across deletion and re-creation so all contenders lock the same inode.
    locks = root / ".locks"
    locks.mkdir(mode=0o700, parents=True, exist_ok=True)
    if locks.is_symlink():
        raise ValueError("invalid lock directory")
    with contextlib.ExitStack() as stack:
        held = []
        for name in sorted(set(names)):
            fd = os.open(locks / name, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
            file = stack.enter_context(os.fdopen(fd, "w"))
            held.append(file)
            try:
                fcntl.flock(file, (fcntl.LOCK_SH if shared else fcntl.LOCK_EX) | fcntl.LOCK_NB)
            except BlockingIOError:
                raise ValueError(f"workspace {name} is busy") from None
        yield [file.fileno() for file in held]


def instance_socket(instance):
    return store.runtime(instance) / "socket"


class BootFailed(RuntimeError):
    """The controller exited before reporting ready."""


def boot(sandbox, disk, lock):
    protocol = subprocess.run([sandbox, "named-start-protocol"], capture_output=True)
    if protocol.returncode or protocol.stdout != b"2\n":
        raise ValueError("incompatible sandbox for named startup; run scripts/setup-local")
    instance = uuid.uuid4().hex
    sock = instance_socket(instance)
    session = disk / ".session"
    sock.parent.mkdir(mode=0o700)
    boot_record = dict(instance=instance, owner=store.verified(disk), dir=store.identity(sock.parent))
    store.write(disk / ".prelaunch-v2", dict(instance=instance, owner=boot_record["owner"], boot=boot_record))
    session.mkdir(mode=0o700)
    store.write(session / "boot", boot_record)
    store.write(sock.parent / "owner", boot_record)
    marker = disk / "instance.json"
    store.write(marker, instance)
    with tempfile.NamedTemporaryFile(dir=disk, delete=False) as log:
        os.replace(log.name, disk / "boot.log")
        proc = subprocess.Popen([sandbox, "machine-start-ready-v2", disk, sock],
                                start_new_session=True, stdin=lock,
                                stdout=subprocess.PIPE, stderr=log)
    with proc.stdout as ready:
        # Let the controller report its 15-second handshake timeout first.
        if not select.select([ready], [], [], 20)[0]:
            raise RuntimeError("startup still pending; retry status")
        if ready.read(4) != b"RDW1":
            proc.wait()
            raise BootFailed(f"guest failed to start (see {disk / 'boot.log'})")
    return instance


def branch(sandbox, source, dest, locks):
    if os.path.lexists(dest):
        raise ValueError(f"workspace {dest.name} already exists")
    identity = uuid.uuid4().hex
    tx = store.begin(dest, dict(op="create", id=identity))
    with tempfile.NamedTemporaryFile() as grants:
        grants.write(b"{}")
        grants.flush()
        subprocess.run([sandbox, "machine-branch-named", source, tx / "disk", grants.name, identity],
                       pass_fds=locks, check=True)
    store.finish_transaction(dest)
    return identity


def record(name, identity, instance=None):
    return dict(name=name, workspace_id=identity, state="running" if instance else "stopped",
                instance_id=instance)


@contextlib.contextmanager
def disk_lease(disk, exclusive):
    """Try the controller's advisory lock; keep it during a destructive operation."""
    fd = os.open(disk, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        try:
            fcntl.flock(fd, (fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH) | fcntl.LOCK_NB)
            available = True
        except BlockingIOError:
            available = False
        yield available
    finally:
        os.close(fd)


def inspect_record(name, disk, reason, instance=None):
    return dict(name=name, state="inspection", instance_id=instance,
                disk=str(disk), reason=str(reason))


def operate(args, root, sandbox, locks, shared):
    name = args.name
    disk = root / name
    expected = getattr(args, "workspace_id", None)
    if expected and not store.HEX.fullmatch(expected):
        raise ValueError("invalid workspace ID")
    if store.transaction(disk).exists():
        if shared or getattr(args, "copy_image", None):
            raise ValueError("pending lifecycle transaction; run recover")
        with contextlib.ExitStack() as stack:
            for candidate in (disk, store.transaction(disk) / "disk"):
                if os.path.lexists(candidate) and not stack.enter_context(disk_lease(candidate, True)):
                    raise ValueError("workspace is busy (disk locked)")
            tx = store.transaction(disk)
            intent = store.read(tx / "intent") if (tx / "intent").exists() else {}
            if expected and intent and intent.get("owner", {}).get("workspace_id") != expected:
                raise ValueError("workspace ID mismatch")
            store.finish_transaction(disk)
        if args.op == "create" and intent.get("op") == "create" and disk.exists():
            return record(name, intent["id"])
        if args.op in ("recover", "delete") and not disk.exists():
            return dict(name=name, state="absent")
    if args.op == "create":
        return record(name, branch(sandbox, args.seed, disk, locks))
    if not os.path.lexists(disk):
        if (args.op == "recover" and not getattr(args, "copy_image", None)) or (args.op == "delete" and expected):
            return dict(name=name, state="absent")
        raise ValueError(f"unknown workspace {name}")
    with disk_lease(disk, not shared) as available:
        owner = store.verified(disk)
        destination = getattr(args, "copy_image", None)
        if destination:
            if not available:
                raise ValueError("workspace disk is in use")
            destination = destination.parent.resolve() / destination.name
            if any(parent.samefile(root) for parent in destination.parents):
                raise ValueError("choose a destination outside the workspace store")
            if os.path.lexists(destination):
                raise FileExistsError(f"destination already exists: {destination}")
            with tempfile.NamedTemporaryFile(dir=destination.parent) as copy:
                with (disk / "workspace.ext4").open("rb") as source:
                    shutil.copyfileobj(source, copy)
                copy.flush()
                os.fsync(copy.fileno())
                os.link(copy.name, destination)
                store.sync(destination.parent)
            return dict(name=name, copy=str(destination))
        state, instance = store.inspect(disk, available, owner)
        identity = owner["workspace_id"]
        if expected and expected != identity:
            raise ValueError("workspace ID mismatch")
        if state == "interrupted":
            if not shared:
                store.interrupted(disk, instance, getattr(args, "expire_after", 3600))
            if args.op in ("status", "recover"):
                result = inspect_record(name, disk, "interrupted instance; use recover NAME --copy-image NEW_FILE", instance)
                jobs = sorted(f"{instance}.{p.name}" for p in (disk / ".session").iterdir()
                              if store.JOB.fullmatch(p.name))
                return dict(result, workspace_id=identity, lease="available", jobs=jobs)
            if args.op in ("job-status", "job-cancel"):
                return None, None, store.archived(disk, instance, args.job_id)
            raise ValueError(f"interrupted instance; inspect {disk}")
        if state in ("clean", "prelaunch", "retiring"):
            if not shared:
                store.retire_session(disk, state, instance, owner)
            instance = None
        if args.op in ("status", "recover"):
            return record(name, identity, instance)
        if args.op == "delete" and available:
            store.begin(disk, dict(op="delete", owner=owner))
            store.finish_transaction(disk)
            return dict(name=name, workspace_id=identity, state="deleted")
        if not shared and not instance and not store.registry(disk).exists():
            store.write(store.registry(disk), owner)
    sock = instance_socket(instance) if instance else None
    if args.op in session_jobs.VERBS:
        if not instance:
            raise ValueError(f"workspace {name} is stopped")
        return session_jobs.begin(args, sock.with_name("jobs"), instance)
    if args.op in ("exec", "stop"):
        if not instance:
            raise ValueError(f"workspace {name} is stopped")
        if args.op == "exec":
            if not args.command or not args.command[0]:
                raise ValueError("provide a guest command")
            rc = subprocess.run([sandbox, "exec-stream", sock, *args.command]).returncode
            if rc:
                full = subprocess.run([sandbox, "exec", sock, "sh", "-c",
                                       "df -Pk /workspace | awk 'END {exit ($4 == 0 ? 0 : 1)}'"],
                                      capture_output=True)
                if full.returncode == 0:
                    print("litevm: workspace disk quota exhausted", file=sys.stderr)
            return rc
        subprocess.run([sandbox, "workspace-stop", sock], check=True)
        with disk_lease(disk, True) as available:
            if store.inspect(disk, available)[0] != "clean":
                raise ValueError("stop incomplete; run recover")
            store.retire_session(disk, "clean", instance, owner)
        return record(name, identity)
    if instance:
        raise ValueError(f"workspace {name} is busy (running)")
    if args.op in ("start", "resume"):
        try:
            instance = boot(sandbox, disk, locks[0])
        except BootFailed:
            # A killed client retries through operate(). On an ordinary failure,
            # retire the same proven prelaunch state before returning to the caller.
            if os.path.lexists(disk / ".prelaunch-v2"):
                with disk_lease(disk, True) as available:
                    if available:
                        state, failed_instance = store.inspect(disk, True, owner)
                        if state == "prelaunch":
                            store.retire_session(disk, state, failed_instance, owner)
            raise
        return record(name, identity, instance)
    return record(args.child, branch(sandbox, disk, root / args.child, locks))


def run(args, default_root, sandbox):
    root = Path(os.environ.get("LITEVM_WORKSPACES", default_root)).resolve()
    if args.op == "recover" and args.expire_after < 0:
        raise ValueError("expiry must be nonnegative")
    scan = args.op == "recover" and args.name is None
    if scan and getattr(args, "copy_image", None):
        raise ValueError("--copy-image requires a workspace name")
    if scan:
        root.mkdir(mode=0o700, parents=True, exist_ok=True)
        names = {p.name for p in root.iterdir() if p.is_dir() and not p.name.startswith(".")}
        names.update(p.name[:-4] for p in (root / ".locks").glob("*.txn"))
        names = sorted(n for n in names if re.fullmatch("[a-z0-9][a-z0-9_-]{0,63}", n))
    else:
        names = [args.name]
    records = []
    shared = args.op in ("exec", "status", *session_jobs.VERBS)
    for name in names:
        args.name = name
        targets = [name, args.child] if args.op == "fork" else [name]
        try:
            with lock_names(root, targets, shared) as locks:
                result = operate(args, root, sandbox, locks, shared)
        except (ValueError, OSError, KeyError, TypeError) as exc:
            if getattr(args, "copy_image", None) or args.op not in ("recover", "status") or str(exc).startswith("unknown workspace "):
                raise
            result = inspect_record(name, root / name, exc)
            if str(exc) == f"workspace {name} is busy":
                result["state"] = "busy"
        records.append(result)
    if args.op in session_jobs.VERBS:
        return session_jobs.finish(args, *result)
    if not scan and isinstance(result, int):
        return result
    print(json.dumps(records if scan else result))
