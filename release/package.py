#!/usr/bin/env python3
"""Package a qualified local R1 build. Emit the checksum to use for installation."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import zipfile

import install

ROOT = Path(__file__).resolve().parents[1]


def package(build, version, output, qualification):
    install.version_id(version)
    manifest = build / "out/build-manifest.json"
    install.verify(manifest, install.digest(qualification))
    artifacts = json.loads(qualification.read_bytes())["artifacts"]
    files = {name: build / name for name in install.ARTIFACTS}
    files.update({name: ROOT / name for name in install.SCRIPTS})
    files["out/build-manifest.json"] = manifest
    files[install.IMAGE + ".sha256"] = build / (install.IMAGE + ".sha256")
    for notice in (build / "out/notices").rglob("*"):
        if notice.is_file():
            files[notice.relative_to(build).as_posix()] = notice
    if output.exists():
        raise ValueError(f"output already exists: {output}")
    with tempfile.TemporaryDirectory(dir=output.parent) as temp:
        stage = Path(temp) / "package"
        stage.mkdir()
        archive = stage / "runtime.zip"
        with zipfile.ZipFile(archive, "x", compression=zipfile.ZIP_DEFLATED, compresslevel=1) as z:
            hashes = {}
            for name, source in sorted(files.items()):
                if name == install.IMAGE:
                    image = stage / "rootfs.ext4"
                    subprocess.run(["/bin/cp", "-c", source, image], check=True)
                    hashes[name] = install.digest(image)
                else:
                    data = source.read_bytes()
                    hashes[name] = hashlib.sha256(data).hexdigest()
                    # Stable archive timestamps allow rebuilding an identical release.
                    z.writestr(zipfile.ZipInfo(name), data, compress_type=zipfile.ZIP_DEFLATED,
                               compresslevel=1)
                if name in install.ARTIFACTS and hashes[name] != artifacts[name]:
                    raise ValueError(f"unqualified artifact: {name}")
            if files[install.IMAGE + ".sha256"].read_text().strip() != hashes[install.IMAGE]:
                raise ValueError("unexpected root image checksum file")
            raw = json.dumps(dict(format=1, version=version, files=hashes), sort_keys=True)
            install.read_manifest(raw)
            z.writestr(zipfile.ZipInfo(install.MANIFEST), raw)
        shutil.copyfile(ROOT / "release/install.py", stage / "install.py")
        stage.rename(output)
    print(install.digest(output / "runtime.zip"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build", required=True, type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--qualification", type=Path, default=ROOT / "release/evidence/build-b.json",
                        help="trusted build-manifest receipt (default: qualified R1 build B)")
    args = parser.parse_args()
    package(args.build, args.version, args.output, args.qualification)
