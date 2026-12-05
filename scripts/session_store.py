"""Crash reconciliation for a trusted, local named workspace store."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import struct
import stat
import tempfile
import time

HEX = re.compile("[a-f0-9]{32}")
JOB = re.compile("[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}")


def identity(path):
    st = path.lstat()
    return [st.st_dev, st.st_ino]


def write(path, value):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
        try:
            tmp.write(json.dumps(value).encode())
            tmp.flush()
            os.fsync(tmp.fileno())
            os.replace(tmp.name, path)
            sync(path.parent)
        finally:
            Path(tmp.name).unlink(missing_ok=True)


def sync(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def small_file(path):
    if not stat.S_ISREG(path.lstat().st_mode) or path.stat().st_size > 131072:
        raise ValueError(f"invalid metadata {path}")
    return path.read_bytes()


def read(path):
    return json.loads(small_file(path))


def binding(disk):
    if not stat.S_ISDIR(disk.lstat().st_mode):
        raise ValueError("invalid workspace directory")
    machine = disk / "machine.json"
    raw = small_file(machine)
    m = json.loads(raw)
    digest = hashlib.sha256(raw).hexdigest()
    if not isinstance(m, dict) or not isinstance(m.get("profile"), dict):
        raise ValueError("invalid machine profile")
    key = m.get("workspace_id")
    if not isinstance(key, str) or not HEX.fullmatch(key):
        raise ValueError("unknown workspace identity")
    image = disk / "workspace.ext4"
    if (small_file(disk / "machine.sha256") != digest.encode()
            or not stat.S_ISREG(image.lstat().st_mode)
            or image.stat().st_size != m["profile"].get("workspace_mib", 64) * 1048576):
        raise ValueError("disk or machine checksum mismatch")
    return dict(workspace_id=key, directory=identity(disk), disk=identity(image), checksum=digest)


def registry(disk):
    return disk.parent / ".locks" / (disk.name + ".owner")


def verified(disk):
    owner = binding(disk)
    path = registry(disk)
    if os.path.lexists(path) and read(path) != owner:
        raise ValueError("workspace ownership changed")
    return owner


def transaction(disk):
    return disk.parent / ".locks" / (disk.name + ".txn")


def private_temp(path, pattern):
    meta = path.lstat()
    return (re.fullmatch(pattern, path.name) and stat.S_ISREG(meta.st_mode)
            and meta.st_uid == os.getuid() and meta.st_nlink == 1
            and meta.st_mode & 0o077 == 0)


def begin(disk, data):
    tx = transaction(disk)
    tx.mkdir(mode=0o700)
    write(tx / "intent", data)
    sync(tx.parent)
    return tx


def finish_transaction(disk):
    tx = transaction(disk)
    if not stat.S_ISDIR(tx.lstat().st_mode):
        raise ValueError("invalid transaction directory")
    if not os.path.lexists(tx / "intent"):
        entries = list(tx.iterdir())
        if entries:
            if len(entries) != 1 or not private_temp(entries[0], r"tmp[a-z0-9_]{8}"):
                raise ValueError("unrecognized unpublished transaction")
            entries[0].unlink()
        # Death immediately before intent publication, or immediately after retirement.
        tx.rmdir()
        sync(tx.parent)
        return
    intent = read(tx / "intent")
    if intent["op"] == "create":
        staged = tx / "disk"
        if staged.exists():
            if os.path.lexists(disk) or binding(staged)["workspace_id"] != intent["id"]:
                raise ValueError("conflicting create transaction")
            staged.rename(disk)
            sync(disk.parent)
        if disk.exists():
            owner = binding(disk)
            if owner["workspace_id"] != intent["id"]:
                raise ValueError("conflicting workspace identity")
            write(registry(disk), owner)
    elif intent["op"] == "delete":
        tomb = tx / "disk"
        if os.path.lexists(disk):
            if tomb.exists() or verified(disk) != intent["owner"]:
                raise ValueError("conflicting delete transaction")
            disk.rename(tomb)
            sync(disk.parent)
            sync(tx)
        if os.path.lexists(tomb):
            if identity(tomb) != intent["owner"]["directory"]:
                raise ValueError("unrecognized deletion target")
            shutil.rmtree(tomb)
        sync(tx)
        registry(disk).unlink(missing_ok=True)
        sync(tx.parent)
    else:
        raise ValueError("invalid transaction")
    if set(tx.iterdir()) != {tx / "intent"}:
        raise ValueError(f"incomplete transaction retained at {tx}")
    (tx / "intent").unlink()
    tx.rmdir()
    sync(tx.parent)


def runtime(instance):
    if not isinstance(instance, str) or not HEX.fullmatch(instance):
        raise ValueError("invalid instance identity")
    return Path("/tmp") / ("litevm-" + instance)


def inspect(disk, available, owner=None):
    owner = owner or verified(disk)
    marker = disk / "instance.json"
    session = disk / ".session"
    if os.path.lexists(disk / ".prelaunch"):
        raise ValueError("ambiguous legacy startup; use recover NAME --copy-image NEW_FILE")
    for phase in ("retiring", "prelaunch"):
        proof = disk / (".prelaunch-v2" if phase == "prelaunch" else ".retiring")
        if available and os.path.lexists(proof):
            record = read(proof)
            if record["owner"] != owner:
                raise ValueError("session ownership changed")
            instance = record["instance"]
            runtime(instance)
            if record["boot"]["owner"] != owner or record["boot"]["instance"] != instance:
                raise ValueError("boot ownership mismatch")
            if os.path.lexists(marker) and read(marker) != instance:
                raise ValueError("instance ownership mismatch")
            if os.path.lexists(session):
                if not stat.S_ISDIR(session.lstat().st_mode):
                    raise ValueError("invalid session directory")
                if phase == "retiring" and identity(session) != record["session"]:
                    raise ValueError("retired session changed")
                if os.path.lexists(session / "boot") and read(session / "boot") != record["boot"]:
                    raise ValueError("boot record changed")
                if phase == "prelaunch" and any(
                    p.name != "boot" and not private_temp(p, r"tmp[a-z0-9_]{8}")
                    for p in session.iterdir()
                ):
                    raise ValueError("unexpected prelaunch session contents")
            return phase, instance
    if not os.path.lexists(marker) and not os.path.lexists(session):
        if not available:
            raise ValueError("unexpected disk lease")
        return "stopped", None
    if session.is_symlink():
        raise ValueError("unexpected session link")
    boot = read(session / "boot")
    instance = read(marker) if os.path.lexists(marker) else boot["instance"]
    directory = runtime(instance)
    if boot["instance"] != instance or boot["owner"] != owner:
        raise ValueError("instance ownership mismatch")
    if available:
        return ("clean" if (session / "clean").exists() and read(session / "clean") is True
                else "interrupted"), instance
    ready = read(session / "ready")
    if identity(directory) != boot["dir"] or ready["dir"] != boot["dir"] or read(directory / "owner") != boot:
        raise ValueError("instance directory changed")
    sockets = ready["sockets"]
    if not isinstance(sockets, dict) or "socket" not in sockets:
        raise ValueError("missing controller socket")
    for name, node in sockets.items():
        if name not in ("socket", "jobs", "socket.vsock"):
            raise ValueError("unexpected socket")
        path = directory / name
        if not stat.S_ISSOCK(path.lstat().st_mode) or identity(path) != node:
            raise ValueError("instance socket changed")
    # A held lease plus stale socket files is insufficient. Check the process
    # actually listening on the socket without sending a guest command.
    with socket.socket(socket.AF_UNIX) as probe:
        probe.settimeout(.25)
        probe.connect(str(directory / ("jobs" if "jobs" in sockets else "socket")))
        pid, = struct.unpack("i", probe.getsockopt(0, 2, 4))  # Darwin LOCAL_PEERPID
        if pid != ready["controller_pid"]:
            raise ValueError("controller peer changed")
    return "running", instance


def clear_runtime(session, instance, boot=None):
    directory = runtime(instance)
    boot = boot or read(session / "boot")
    if not os.path.lexists(directory) or identity(directory) != boot["dir"]:
        return
    proof = directory / "owner"
    if not proof.is_file() or read(proof) != boot:
        return
    ready = read(session / "ready") if (session / "ready").exists() else {}
    for name, node in ready.get("sockets", {}).items():
        if name in ("socket", "jobs", "socket.vsock"):
            path = directory / name
            if os.path.lexists(path) and stat.S_ISSOCK(path.lstat().st_mode) and identity(path) == node:
                path.unlink()
    if set(directory.iterdir()) == {proof}:
        proof.unlink()
        directory.rmdir()


def interrupted(disk, instance, expiry):
    session = disk / ".session"
    stamp = session / "interrupted"
    if not stamp.exists():
        write(stamp, time.time())
    pending = session / "pending"
    if os.path.lexists(pending):
        submission = read(pending)
        job = submission["id"]
        if not JOB.fullmatch(job):
            raise ValueError("unrecognized pending job")
        if not (session / job).exists():
            write(session / job, dict(submission, state="interrupted", admission="unconfirmed"))
        pending.unlink()
    for path in session.iterdir():
        if JOB.fullmatch(path.name):
            state = read(path)
            if state["state"] == "running":
                state.update(state="interrupted", exit_code=None)
                write(path, state)
    if time.time() - read(stamp) >= expiry:
        clear_runtime(session, instance)


def archived(disk, instance, job_id):
    prefix, _, job = job_id.partition(".")
    if prefix != instance or not JOB.fullmatch(job) or not (disk / ".session" / job).is_file():
        raise ValueError("unknown job ID for this workspace instance")
    state = read(disk / ".session" / job)
    if state.pop("id") != job:
        raise ValueError("invalid job record")
    if state["state"] == "running":
        state.update(state="interrupted", exit_code=None)
    return dict(state, job_id=job_id)


def clear_session(disk):
    session = disk / ".session"
    entries = list(session.iterdir())
    if any(not (p.name in ("ready", "boot", "clean", "pending", "interrupted") or JOB.fullmatch(p.name)
                or private_temp(p, r"(?:\.tmp[A-Za-z0-9]{6}|tmp[a-z0-9_]{8})"))
           or not stat.S_ISREG(p.lstat().st_mode) for p in entries):
        raise ValueError(f"unrecognized session files at {session}")
    for path in entries:
        path.unlink()
    session.rmdir()

def retire_session(disk, state, instance, owner):
    session = disk / ".session"
    prelaunch = state == "prelaunch"
    proof = disk / (".prelaunch-v2" if prelaunch else ".retiring")
    if state == "clean":
        write(proof, dict(instance=instance, owner=owner, session=identity(session),
                          boot=read(session / "boot")))
    record = read(proof)
    clear_runtime(session, instance, record["boot"])
    (disk / "instance.json").unlink(missing_ok=True)
    if session.exists():
        clear_session(disk)
    sync(disk)
    proof.unlink()
    sync(disk)
