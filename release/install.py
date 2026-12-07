#!/usr/bin/env python3
"""Install or remove a local LiteVM package in a user prefix (Apple Silicon/APFS)."""
import argparse
import errno
import fcntl
import hashlib
import json
import lzma
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import zipfile

IMAGE = "out/image/rootfs.ext4"
MANIFEST = "package.json"
CLI = "target/release/litevm"
BINARIES = tuple("target/release/" + n for n in ("litevm", "sandbox", "krun-bridge", "mke2fs"))
# Packages before the Rust named workspace port shipped these. Accept them so
# installed versions and delivered candidates stay readable.
LEGACY_SCRIPTS = ("scripts/litevm", "scripts/session_jobs.py",
                  "scripts/session_store.py", "scripts/named_workspace.py")
LIBS = tuple("out/lib/" + n for n in ("libkrun.dylib", "libkrunfw.dylib", "libkrunfw.5.dylib",
                                      "libMoltenVK.dylib", "libepoxy.0.dylib", "libvirglrenderer.1.dylib"))
ARTIFACTS = (*BINARIES, *LIBS, IMAGE, "out/vmlinux-arm64", "out/initrd.gz", "out/image/debian-packages.tsv")
REQUIRED = {*ARTIFACTS, IMAGE + ".sha256", "out/build-manifest.json"}
SEED = "out/litevm-seed"
SEED_FILES = [f"{SEED}/{n}" for n in ("base.ext4", "workspace.ext4", "machine.json", "machine.sha256")]
# Directory ownership survives the gap between removing its last child and rmdir.
ROOT_OWNER = "org.litevm.installer.owner"
OWNER = b"LiteVM versioned installer v1\n"
# Ceiling on the unpacked image, so a hostile rootfs.ext4.xz cannot fill the disk.
MAX_IMAGE = 8 * 1024**3


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def member_path(name):
    if not name or any(part in ("", ".", "..") for part in name.split("/")):
        raise ValueError(f"invalid package path {name!r}")
    return Path(name)


def version_id(name):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", name):
        raise ValueError("invalid release version")
    return name


def read_manifest(raw):
    m = json.loads(raw)
    version_id(m["version"])
    files = m["files"]
    if m["format"] != 1 or not REQUIRED.issubset(files):
        raise ValueError("incompatible or incomplete LiteVM package")
    for name, checksum in files.items():
        member_path(name)
        if name not in REQUIRED and name not in LEGACY_SCRIPTS and not name.startswith("out/notices/"):
            raise ValueError(f"unexpected package member {name}")
        if not re.fullmatch("[a-f0-9]{64}", checksum):
            raise ValueError(f"invalid checksum for {name}")
    return m


def verify(path, checksum):
    if path.is_symlink() or not path.is_file() or digest(path) != checksum:
        raise ValueError(f"checksum mismatch: {path}")


def signed_helpers(root):
    for binary in BINARIES:
        subprocess.run(["/usr/bin/codesign", "--verify", "--strict", root / binary], check=True)
    entitlements = subprocess.check_output(["/usr/bin/codesign", "-d", "--entitlements", ":-",
                                            root / "target/release/krun-bridge"], stderr=subprocess.DEVNULL)
    if plistlib.loads(entitlements) != {"com.apple.security.hypervisor": True}:
        raise ValueError("unexpected krun-bridge entitlements")


def directory(path):
    if path.is_symlink() or not path.is_dir():
        raise ValueError(f"expected a directory at {path}")
    return path


def ensure_dir(path):
    path.mkdir(mode=0o700, exist_ok=True)
    return directory(path)


def safe_child(root, name, missing_parents=False):
    path = root / member_path(name)
    parent = path.parent
    while parent != root:
        if not missing_parents or os.path.lexists(parent):
            directory(parent)
        parent = parent.parent
    return path


def owned_root(prefix, create):
    lib = prefix / "lib"
    if create:
        ensure_dir(lib)
    elif not lib.exists():
        return None
    root = directory(lib) / "litevm"
    if not os.path.lexists(root):
        if not create:
            return None
        # Publish the marker with the directory, including on first use.
        with tempfile.TemporaryDirectory(dir=lib) as temp:
            new = Path(temp) / "new"
            new.mkdir(mode=0o700)
            (new / ".owner").write_bytes(OWNER)
            new.rename(root)
    marker = directory(root) / ".owner"
    if not os.path.lexists(marker) and marked_directory(root):
        return root
    if marker.is_symlink() or not marker.is_file() or marker.read_bytes() != OWNER:
        raise ValueError(f"unrecognized installer directory {root}")
    return root


def link_target(prefix):
    link = prefix / "bin/litevm"
    if os.path.lexists(link):
        target = os.readlink(link) if link.is_symlink() else ""
        parts = target.split("/")
        if len(parts) != 8 or parts[:4] != ["..", "lib", "litevm", "versions"] or "/".join(parts[5:]) != CLI:
            raise ValueError(f"unrelated command at {link}")
        version_id(parts[4])
        dest = prefix / "lib/litevm/versions" / parts[4]
        try:
            read_version_inventory(dest)
        except ValueError as exc:
            raise ValueError(f"unrecognized command at {link}; move it to a safe location before reinstalling") from exc
        return target


def scratch(root):
    # This private directory is reserved exclusively for installer transactions.
    path = root / ".transaction"
    if os.path.lexists(path):
        shutil.rmtree(directory(path))
    return path


def clone_image(source, destination):
    subprocess.run(["/bin/cp", "-c", source, destination], check=True)


def unpacked_image(package):
    """Yield the root image from rootfs.ext4.xz, the form a downloaded package ships it in."""
    path = package / "rootfs.ext4.xz"
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"missing root image in {package}")
    size = 0
    try:
        with lzma.open(path) as stream:
            while chunk := stream.read(1 << 20):
                size += len(chunk)
                if size > MAX_IMAGE:
                    raise ValueError(f"root image too large: {path}")
                yield chunk
    except (lzma.LZMAError, EOFError) as exc:
        raise ValueError(f"corrupt root image: {path}") from exc


def place_image(package, destination):
    plain = package / "rootfs.ext4"
    if os.path.lexists(plain):
        clone_image(plain, destination)
    else:
        with destination.open("xb") as out:
            for chunk in unpacked_image(package):
                out.write(chunk)


def verify_image(package, checksum):
    plain = package / "rootfs.ext4"
    if os.path.lexists(plain):
        return verify(plain, checksum)
    sha = hashlib.sha256()
    for chunk in unpacked_image(package):
        sha.update(chunk)
    if sha.hexdigest() != checksum:
        raise ValueError(f"checksum mismatch: {package / 'rootfs.ext4.xz'}")


def mark_directory(path):
    subprocess.run(["/usr/bin/xattr", "-w", ROOT_OWNER, OWNER.hex(), path], check=True)


def marked_directory(path):
    result = subprocess.run(["/usr/bin/xattr", "-p", ROOT_OWNER, path], capture_output=True)
    return result.returncode == 0 and result.stdout.strip() == OWNER.hex().encode()


def record(manifest, raw, state, tx, first=False):
    # Keep the original package checksum for exact comparison on reuse. Commit
    # inventory updates by rename so interruption always leaves a whole record.
    data = json.loads(raw)
    data["installation"] = dict(state, package_sha256=hashlib.sha256(raw).hexdigest())
    tmp = tx / "inventory"
    tmp.write_text(json.dumps(data))
    if first:
        os.link(tmp, manifest)
        tmp.unlink()
    else:
        tmp.replace(manifest)


def identity(path):
    st = path.lstat()
    return [st.st_dev, st.st_ino]


def installation_state(m):
    state = m.get("installation")
    if state is None:
        return None
    # An incomplete journal supplies no authority to remove a version. Check it
    # before unlinking the command or acting on even the first identity.
    files = state["files"]
    expected = set(m["files"])
    complete = expected.union(SEED_FILES)
    if (type(state["pending"]) is not bool
            or set(files) not in (expected, complete)
            or not isinstance(state["keep"], list)
            or not all(isinstance(p, str) for p in state["keep"])
            or not re.fullmatch(r"[a-f0-9]{64}", state["package_sha256"])
            or not all(isinstance(pair, list) and len(pair) == 2 and
                       all(type(i) is int for i in pair) for pair in files.values())):
        raise ValueError("invalid installation inventory")
    if not state["pending"] and (set(files) != complete or not all(
            re.fullmatch(r"[a-f0-9]{64}", state["seed"][k]) for k in ("machine", "workspace"))):
        raise ValueError("incomplete installation inventory")
    return state


def read_version_inventory(dest):
    manifest = directory(dest) / MANIFEST
    if manifest.is_symlink() or not manifest.is_file():
        raise ValueError(f"missing or invalid inventory at {dest}")
    try:
        package = read_manifest(manifest.read_bytes())
        if dest.name != package["version"]:
            raise ValueError("version mismatch")
        return package, installation_state(package)
    except (ValueError, KeyError, TypeError, AttributeError, OSError) as exc:
        raise ValueError(f"invalid version inventory at {dest}: {exc}") from exc


def image_identity(path):
    st = path.lstat()
    if st.st_mode != (stat.S_IFREG | 0o400):
        raise ValueError(f"invalid imported image permissions: {path}")
    sec, ns = divmod(st.st_ctime_ns, 10**9)
    return dict(device=st.st_dev, inode=st.st_ino, bytes=st.st_size, ctime=sec, ctime_ns=ns)


def inspect_seed(seed, dest, files):
    directory(seed)
    for name in SEED_FILES:
        path = seed / Path(name).name
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"missing or invalid seed file: {path}")
    machine = seed / "machine.json"
    machine_sha = (seed / "machine.sha256").read_text()
    verify(machine, machine_sha)
    config = json.loads(machine.read_bytes())
    profile = config["profile"]
    for field, name, checksum in (("kernel", "out/vmlinux-arm64", "kernel_sha256"),
                                  ("initrd", "out/initrd.gz", "initrd_sha256"),
                                  ("image_disk", IMAGE, "image_sha256")):
        if profile[field] != str(dest / name) or config[checksum] != files[name]:
            raise ValueError(f"incorrect seed {field} at {seed}")
    base = seed / "base.ext4"
    if profile["image_disk_sha256"] != files[IMAGE] or config["imported_image"] != image_identity(base):
        raise ValueError(f"incorrect imported image identity at {seed}")
    verify(base, files[IMAGE])
    workspace = seed / "workspace.ext4"
    if workspace.stat().st_size != profile["workspace_mib"] * 1024**2:
        raise ValueError(f"incorrect workspace size at {seed}")
    with workspace.open("rb") as stream:
        stream.seek(1080)
        if stream.read(2) != bytes.fromhex("53ef"):
            raise ValueError(f"invalid ext4 workspace at {seed}")
    return dict(machine=machine_sha, workspace=digest(workspace))


def install_new(z, raw, files, package, tx, dest, lock):
    stage = tx / "payload"
    stage.mkdir()
    for name, checksum in files.items():
        path = stage / name
        path.parent.mkdir(parents=True, exist_ok=True)
        if name == IMAGE:
            place_image(package, path)
        else:
            with z.open(name) as src, path.open("xb") as dst:
                shutil.copyfileobj(src, dst)
        verify(path, checksum)
        path.chmod(0o555 if name in (*BINARIES, LEGACY_SCRIPTS[0]) else 0o444)
    signed_helpers(stage)

    # Publish the ownership journal first. A retry can identify partial links
    # even if another process has since replaced a file at the same path.
    names = [*files, *SEED_FILES, MANIFEST]
    kept = set()
    for name in names:
        path = safe_child(dest, name, missing_parents=True)
        if os.path.lexists(path):
            raise ValueError(f"unrelated file at {path}")
        kept.update(str(p.relative_to(dest)) for p in path.parents
                    if p.is_relative_to(dest) and p.exists())
    dest.mkdir(exist_ok=True)
    if "." not in kept:
        mark_directory(dest)
    state = dict(pending=True, files={n: identity(stage / n) for n in files}, keep=sorted(kept))
    manifest = dest / MANIFEST
    record(manifest, raw, state, tx, first=True)
    for name in files:
        path = dest / name
        path.parent.mkdir(parents=True, exist_ok=True)
        os.link(stage / name, path)

    seed = tx / "seed"
    subprocess.run([dest / CLI, "prepare", "--images", dest / "out/image", "--seed", seed],
                   check=True, pass_fds=(lock,), stdout=subprocess.DEVNULL)
    checksums = inspect_seed(seed, dest, files)
    state["files"].update({n: identity(seed / Path(n).name) for n in SEED_FILES})
    record(manifest, raw, state, tx)
    final_seed = dest / SEED
    if os.path.lexists(final_seed):
        # Linking an imported image changes its ctime. Bind the native record
        # to the published inode after dropping the staging link.
        directory(final_seed)
        for name in ("base.ext4", "workspace.ext4"):
            os.link(seed / name, final_seed / name)
            (seed / name).unlink()
        machine = seed / "machine.json"
        config = json.loads(machine.read_bytes())
        config["imported_image"] = image_identity(final_seed / "base.ext4")
        machine.write_text(json.dumps(config))
        checksums["machine"] = digest(machine)
        (seed / "machine.sha256").write_text(checksums["machine"])
        for name in ("machine.json", "machine.sha256"):
            os.link(seed / name, final_seed / name)
    else:
        seed.rename(final_seed)
    state.update(pending=False, seed=checksums)
    record(manifest, raw, state, tx)


def migration_help(dest):
    return (f"move the entire directory {dest} to an unused backup location outside the prefix, "
            f"then reinstall version {dest.name} at its original prefix")


def install(prefix, package, expected, lock):
    archive = package / "runtime.zip"
    verify(archive, expected)
    with zipfile.ZipFile(archive) as z:
        raw = z.read(MANIFEST)
        m = read_manifest(raw)
        files = m["files"]
        members = (set(files) - {IMAGE}) | {MANIFEST}
        if set(z.namelist()) != members or len(z.infolist()) != len(members):
            raise ValueError("archive inventory mismatch")
        root = owned_root(prefix, True)
        versions = ensure_dir(root / "versions")
        ensure_dir(prefix / "bin")
        active = link_target(prefix)
        tx = scratch(root)
        tx.mkdir(mode=0o700)
        version = m["version"]
        dest = versions / version
        target = f"../lib/litevm/versions/{version}/{CLI}"
        try:
            if os.path.lexists(dest):
                directory(dest)
            manifest = dest / MANIFEST
            if os.path.lexists(manifest):
                if manifest.is_symlink() or not manifest.is_file():
                    raise ValueError(f"version {version} already names another payload")
                try:
                    installed, state = read_version_inventory(dest)
                except ValueError as exc:
                    raise ValueError(f"unrecognized inventory at {dest}; run uninstall, " + migration_help(dest)) from exc
                installed.pop("installation", None)
                if state is None:
                    raise ValueError(f"legacy version at {dest}; stop jobs and workspaces, run uninstall, "
                                     + migration_help(dest))
                if installed != m or state["package_sha256"] != hashlib.sha256(raw).hexdigest():
                    raise ValueError(f"version {version} already names another payload")
                if state["pending"]:
                    remove_version(dest, m, state)
            if manifest.exists():
                verify_image(package, files[IMAGE])
                for name, checksum in files.items():
                    verify(safe_child(dest, name), checksum)
                signed_helpers(dest)
                checksums = inspect_seed(dest / SEED, dest, files)
                if state["seed"] != checksums:
                    raise ValueError(f"unverified stock seed for {version}; uninstall and reinstall")
            else:
                install_new(z, raw, files, package, tx, dest, lock)
            if link_target(prefix) != active:
                raise ValueError("active command changed during installation")
            if active is None:
                (prefix / "bin/litevm").symlink_to(target)
            elif active != target:
                switch = tx / "command"
                switch.symlink_to(target)
                os.replace(switch, prefix / "bin/litevm")
        finally:
            shutil.rmtree(tx)
    print(f"LiteVM {version} installed at {prefix / 'bin/litevm'}")


def remove_empty(path):
    try:
        path.rmdir()
    except OSError as e:
        if e.errno not in (errno.ENOTEMPTY, errno.ENOENT):
            raise


def remove_version(dest, m, state):
    manifest = dest / MANIFEST
    dirs = {dest}
    names = [*m["files"], *SEED_FILES]
    paths = [safe_child(dest, name, missing_parents=True) for name in names]
    for name, path in zip(names, paths):
        dirs.update(p for p in path.parents if p.is_relative_to(dest))
        if os.path.lexists(path) and state["files"].get(name) == identity(path):
            path.unlink()
    keep = set(state["keep"])
    for path in sorted(dirs - {dest}, key=lambda p: -len(p.parts)):
        if str(path.relative_to(dest)) not in keep:
            remove_empty(path)
    # Keep the inventory until every owned child has been processed.
    manifest.unlink()
    if "." not in keep:
        remove_empty(dest)


def uninstall(prefix):
    root = owned_root(prefix, False)
    if root is None:
        return
    versions = root / "versions"
    entries = []
    if versions.exists():
        for dest in directory(versions).iterdir():
            manifest = dest / MANIFEST
            if dest.is_symlink() or manifest.is_symlink() or not manifest.is_file():
                if not (dest.is_dir() and not dest.is_symlink() and marked_directory(dest)):
                    print(f"Preserved unrecognized entry {dest}. If it blocks reinstall, " + migration_help(dest))
                continue
            try:
                m, state = read_version_inventory(dest)
            except ValueError as exc:
                print(f"Preserved unreadable inventory at {dest} ({exc}); " + migration_help(dest))
                continue
            entries.append((dest, m, state))
    if os.path.lexists(prefix / "bin"):
        directory(prefix / "bin")
        link = prefix / "bin/litevm"
        owned_targets = {f"../lib/litevm/versions/{dest.name}/{CLI}" for dest, _, _ in entries}
        if link.is_symlink() and os.readlink(link) in owned_targets:
            link.unlink()
        elif link.is_symlink():
            print(f"Preserved unrecognized command {link}. If it blocks reinstall, move it to a safe location.")
    scratch(root)
    for dest, m, state in entries:
        if state is None:
            # A legacy receipt records neither file identities nor a stock workspace checksum.
            print(f"Preserved legacy version {dest}. To reinstall, " + migration_help(dest))
        else:
            remove_version(dest, m, state)
    # A stop just after the final manifest unlink can leave an empty version.
    if versions.exists():
        for dest in versions.iterdir():
            if dest.is_dir() and not dest.is_symlink() and marked_directory(dest):
                remove_empty(dest)
    remove_empty(versions)
    marker = root / ".owner"
    if set(root.iterdir()) <= {marker}:
        mark_directory(root)
        marker.unlink(missing_ok=True)
        remove_empty(root)
    print("Uninstall complete. User workspaces and patches are preserved.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", type=Path, default=Path.home() / ".local")
    subs = parser.add_subparsers(dest="action", required=True)
    add = subs.add_parser("install")
    add.add_argument("package", type=Path)
    add.add_argument("--sha256", required=True, help="trusted SHA-256 of runtime.zip")
    subs.add_parser("uninstall")
    args = parser.parse_args()
    prefix = args.prefix.expanduser().resolve()
    if args.action == "install":
        if (platform.system(), platform.machine()) != ("Darwin", "arm64"):
            parser.error("requires Apple Silicon macOS")
        prefix.mkdir(mode=0o700, parents=True, exist_ok=True)
    elif not prefix.exists():
        return
    fd = os.open(prefix, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        if args.action == "install":
            install(prefix, args.package.resolve(), args.sha256, fd)
        else:
            uninstall(prefix)
    finally:
        os.close(fd)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, zipfile.BadZipFile, subprocess.CalledProcessError) as exc:
        sys.exit(f"litevm installer: {exc}")
