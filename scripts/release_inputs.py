"""Build the local arm64 candidate in a fresh checkout. See release/README.md."""
import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOCK = ROOT / "release/inputs.json"
DYLIBS = {"libkrun.dylib", "libkrunfw.5.dylib", "libkrunfw.dylib", "libepoxy.0.dylib",
          "libMoltenVK.dylib", "libvirglrenderer.1.dylib"}
INITRD = {"bin/busybox", "lib/ld-musl-aarch64.so.1"}
BUILD_TOOLS = {"e2fsprogs-1.47.3.tar.gz", "libarchive-3.8.2.tar.xz"}


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def check(path, expected, label=None):
    actual = digest(path)
    if actual != expected:
        raise ValueError(f"checksum mismatch for {label or path.name}: expected {expected}, received {actual}")


def validate(m):
    required = {"vmlinux-arm64"} | {"lib/" + name for name in DYLIBS} | INITRD
    members = [name for archive in m["archives"].values() for name in archive["members"]]
    if (m["format"] != 1 or set(m["files"]) != required or sorted(members) != sorted(required)
            or set(m["builder_sources"]) != BUILD_TOOLS):
        raise ValueError("incomplete or duplicate release input")
    sources = list(m["archives"].values()) + list(m["builder_sources"].values())
    for source in sources:
        if not source["url"].startswith("https://"):
            raise ValueError("expected a public HTTPS source")
    hashes = [s["sha256"] for s in sources] + list(m["files"].values()) + [m["rootfs_sha256"]]
    if not all(re.fullmatch(r"[0-9a-f]{64}", h) for h in hashes):
        raise ValueError("invalid SHA-256 pin")
    if not re.fullmatch(r"golang@sha256:[0-9a-f]{64}", m["guest_image"]):
        raise ValueError("expected an immutable guest image")
    check(ROOT / "Cargo.lock", m["cargo_lock_sha256"])
    notices = ROOT / "release/notices"
    if set(m["notices"]) != {p.name for p in notices.iterdir() if p.is_file()} or not m["notices"]:
        raise ValueError("incomplete notice inventory")
    for name, expected in m["notices"].items():
        check(notices / name, expected)


def run(*args, **kwargs):
    print("+", " ".join(map(str, args)), file=sys.stderr, flush=True)
    subprocess.run(args, check=True, **kwargs)


def capture(*args):
    return subprocess.check_output(args, text=True).strip()


def source_file(source, cache, download):
    path = cache / source["url"].rsplit("/", 1)[1]
    if not path.exists() and download:
        with tempfile.NamedTemporaryFile(dir=cache) as tmp:
            run("curl", "-fLsS", "--retry", "2", "--output", tmp.name, source["url"])
            check(Path(tmp.name), source["sha256"], path.name)
            # Concurrent fetches can publish only bytes verified against this pin.
            try:
                os.link(tmp.name, path)
            except FileExistsError:
                pass
    check(path, source["sha256"])
    return path


def unpack(m, cache, staging):
    for source in m["archives"].values():
        path = source_file(source, cache, False)
        # APK v2 has consecutive signature, metadata and data tar archives.
        with tarfile.open(path, ignore_zeros=path.suffix == ".apk") as archive:
            for name, member in source["members"].items():
                target = staging / name
                target.parent.mkdir(parents=True, exist_ok=True)
                with archive.extractfile(member) as stream, target.open("xb") as out:
                    shutil.copyfileobj(stream, out)
                check(target, m["files"][name])


def verify_links(root):
    paths = [root / "target/release" / name for name in ("litevm", "sandbox", "krun-bridge", "mke2fs")]
    paths += [root / "out/lib" / name for name in sorted(DYLIBS)]
    evidence = {}
    for path in paths:
        lines = capture("otool", "-L", path).splitlines()[1:]
        libs = [line.strip().split(" (", 1)[0] for line in lines]
        if path.parent.name == "lib":
            libs = libs[1:]  # LC_ID_DYLIB
        for lib in libs:
            if lib.startswith(("/usr/lib/", "/System/Library/")):
                continue
            if lib.startswith("@loader_path/") and path.parent.name == "lib" and lib[13:] in DYLIBS:
                continue
            if path.name == "krun-bridge" and lib == "@rpath/libkrun.dylib":
                continue
            raise ValueError(f"{path.name}: unbundled dependency {lib}")
        evidence[path.name] = libs
    return evidence


def cargo_notices(dest):
    metadata = json.loads(capture("cargo", "metadata", "--locked", "--format-version=1"))
    records = []
    for pkg in metadata["packages"]:
        if not pkg["source"]:
            continue
        src = Path(pkg["manifest_path"]).parent
        folder = dest / (pkg["name"] + "-" + pkg["version"])
        folder.mkdir(parents=True)
        paths = [p for p in src.rglob("*") if p.is_file() and
                 p.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE"))]
        for p in paths:
            to = folder / p.relative_to(src)
            to.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(p, to)
        records.append({"name": pkg["name"], "version": pkg["version"], "license": pkg["license"],
                        "files": sorted(str(p.relative_to(src)) for p in paths)})
    (dest / "index.json").write_text(json.dumps(records, indent=2) + "\n")


def build(m, cache):
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        raise ValueError("requires Apple Silicon macOS")
    if m["rustc_commit"] not in capture("rustc", "-Vv").split():
        raise ValueError("requires rustc 1.93.0 from the official Rust distribution")
    if capture("xcrun", "--sdk", "macosx", "--show-sdk-version") != m["sdk_version"] or (
            capture("xcodebuild", "-version").splitlines()[-1] != "Build version " + m["xcode_build"]):
        raise ValueError(f"requires Xcode build {m['xcode_build']} with macOS SDK {m['sdk_version']}")
    if Path("out").exists() or Path("target").exists():
        raise ValueError("build requires a fresh checkout with no out/ or target/")
    if os.environ.get("CARGO_TARGET_DIR"):
        raise ValueError("unset CARGO_TARGET_DIR for the checkout-relative runtime layout")
    start = time.monotonic()
    cache.mkdir(parents=True, exist_ok=True)
    for source in list(m["archives"].values()) + list(m["builder_sources"].values()):
        source_file(source, cache, True)
    run("docker", "pull", "--platform", "linux/arm64", m["guest_image"])
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).absolute()
    rust_env = dict(os.environ, RUSTC_WRAPPER=str(ROOT / "release/rustc.sh"),
                    LITEVM_SRC=str(ROOT), LITEVM_CARGO_HOME=str(cargo_home),
                    LITEVM_CARGO_REAL=str(cargo_home.resolve()))
    run("cargo", "fetch", "--locked")
    fetched = time.monotonic()
    with tempfile.TemporaryDirectory() as folder:
        stage = Path(folder)
        unpack(m, cache, stage)
        out = Path("out")
        image = out / "image"
        image.mkdir(parents=True)
        shutil.copytree(stage / "lib", out / "lib", ignore=shutil.ignore_patterns("ld-musl-*"))
        shutil.copyfile(stage / "vmlinux-arm64", out / "vmlinux-arm64")
        docker_args = ["docker", "run", "--rm", "--pull", "never", "--platform", "linux/arm64",
                       "--network", "none", "--read-only", "--tmpfs", "/tmp:exec,size=650m"]
        for name in sorted(BUILD_TOOLS):
            docker_args += ["-v", f"{cache / name}:/inputs/{name}:ro"]
        run(*docker_args, "-v", f"{ROOT}/release/rootfs.sh:/build.sh:ro", "-v",
            f"{image.resolve()}:/output", m["guest_image"], "bash", "/build.sh")
        check(image / "rootfs.ext4", m["rootfs_sha256"])
        (image / "rootfs.ext4.sha256").write_text(m["rootfs_sha256"] + "\n")
        run("cargo", "build", "--release", "--frozen", "--bin", "litevm", "--bin", "sandbox", env=rust_env)
        run("cargo", "build", "--release", "--frozen", "--target", "aarch64-unknown-linux-musl", "--bin", "guest", env=rust_env)
        # Use the pinned Python and zlib for the archive header and compressed bytes.
        run("docker", "run", "--rm", "--pull", "never", "--platform", "linux/arm64",
            "--network", "none", "--read-only", "-v", f"{ROOT}:/src:ro",
            "-v", f"{stage}:/inputs:ro", "-v", f"{out.resolve()}:/src/out",
            "-w", "/src", m["guest_image"], "python3", "scripts/initrd.py", "--inputs", "/inputs")
        bins = ROOT / "target/release"
        run("rustc", "--edition=2021", "-O", "libkrun/bridge.rs", "-L", f"native={ROOT}/out/lib",
            "-C", "link-arg=-Wl,-rpath,@executable_path/../../out/lib", "-o", bins / "krun-bridge")
        run("codesign", "--force", "-s", "-", "--entitlements", "libkrun/hv.plist", bins / "krun-bridge")
        run("codesign", "--verify", "--strict", bins / "krun-bridge")
        run("tar", "-xf", cache / "e2fsprogs-1.47.3.tar.gz", "-C", stage)
        src = stage / "e2fsprogs-1.47.3"
        conf_env = dict(os.environ, CFLAGS="-O2 -g0", ZERO_AR_DATE="1", SOURCE_DATE_EPOCH="1736899200")
        run("./configure", "--disable-nls", "--without-libarchive", "--disable-fuse2fs", cwd=src, env=conf_env)
        run("make", "-s", "-j4", "libs", cwd=src, env=conf_env)
        run("make", "-s", "-j4", "-C", "misc", "mke2fs", cwd=src, env=conf_env)
        shutil.copy2(src / "misc/mke2fs", bins / "mke2fs")
        cargo_notices(out / "notices/cargo")
        shutil.copytree(ROOT / "release/notices", out / "notices/upstream")
        shutil.copyfile(src / "NOTICE", out / "notices/e2fsprogs-NOTICE")
        rust_docs = Path(capture("rustc", "--print", "sysroot")) / "share/doc/rust"
        shutil.copyfile(rust_docs / "COPYRIGHT-library.html", out / "notices/Rust-library.html")
        links = verify_links(ROOT)
        run(bins / "litevm", "prepare", "--images", image, env=os.environ.copy())
        artifacts = [bins / x for x in ("litevm", "sandbox", "krun-bridge", "mke2fs")]
        artifacts += list((out / "lib").glob("*")) + [out / "vmlinux-arm64", out / "initrd.gz",
                     out / "initrd.cpio", image / "rootfs.ext4", image / "debian-packages.tsv",
                     Path("target/aarch64-unknown-linux-musl/release/guest")]
        receipt = dict(source=capture("git", "rev-parse", "HEAD"), inputs_sha256=digest(LOCK),
                       acquisition_seconds=round(fetched-start, 2), build_seconds=round(time.monotonic()-fetched, 2),
                       rustc=capture("rustc", "-Vv"), sdk=m["sdk_version"], macos=capture("sw_vers"),
                       clang=capture("xcrun", "clang", "--version"), python=sys.version,
                       docker=capture("docker", "version", "--format", "{{.Server.Version}}"),
                       dependencies=links, artifacts={str(p.resolve().relative_to(ROOT)): digest(p) for p in artifacts})
        (out / "build-manifest.json").write_text(json.dumps(receipt, indent=2) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("validate", "verify", "build"))
    parser.add_argument("--cache", type=Path)
    args = parser.parse_args()
    os.chdir(ROOT)
    m = json.loads(LOCK.read_text())
    validate(m)
    if args.action != "validate" and args.cache is None:
        parser.error("--cache is required")
    if args.action == "verify":
        with tempfile.TemporaryDirectory() as stage:
            unpack(m, args.cache, Path(stage))
            for source in m["builder_sources"].values():
                source_file(source, args.cache, False)
    if args.action == "build":
        # Cargo may reuse unpacked registry sources without hashing the source tree.
        # A fresh Cargo home makes the package checksums in Cargo.lock authoritative.
        with tempfile.TemporaryDirectory(prefix="litevm-cargo-") as registry:
            os.environ["CARGO_HOME"] = str(Path(registry).resolve())
            build(m, args.cache.resolve())


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, tarfile.TarError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
