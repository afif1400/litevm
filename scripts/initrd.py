"""Build a tiny newc initramfs. Use the pinned image only for BusyBox and musl."""
import argparse
import gzip
import hashlib
import json
import io
import pathlib
import stat
import subprocess

parser = argparse.ArgumentParser()
parser.add_argument("--inputs", type=pathlib.Path, help="directory containing verified BusyBox and musl")
args = parser.parse_args()
manifest = json.loads((pathlib.Path(__file__).resolve().parents[1] / "release/inputs.json").read_text())
archive = io.BytesIO()
inode = 0

def add(name, mode, data=b"", uid=0):
    global inode
    inode += 1
    fields = [inode, mode, uid, uid, 1, 0, len(data), 0, 0, 0, 0, len(name) + 1, 0]
    archive.write(b"070701" + "".join(f"{n:08x}" for n in fields).encode())
    archive.write(name.encode() + b"\0")
    archive.write(bytes(-archive.tell() % 4))
    archive.write(data)
    archive.write(bytes(-archive.tell() % 4))

for d in ["bin","lib","dev","proc","sys","sdk","source","workspace","tmp"]:
    add(d, stat.S_IFDIR | (0o1777 if d == "tmp" else 0o755), uid=1000 if d == "workspace" else 0)
for path in ["bin/busybox", "lib/ld-musl-aarch64.so.1"]:
    if args.inputs:
        data = (args.inputs / path).read_bytes()
    else:
        data = subprocess.check_output(["docker", "run", "--rm", "--network", "none",
                                        "--platform", "linux/arm64", "--entrypoint", "/bin/cat",
                                        manifest["initrd"]["image"], "/" + path])
    if hashlib.sha256(data).hexdigest() != manifest["files"][path]:
        raise SystemExit(f"checksum mismatch for {path}")
    add(path, stat.S_IFREG | 0o755, data)
for applet in ["sh","cat","ls","echo","uname","id","mount","cp","pwd","touch","mkdir","rm","sleep","true","printf","test","wc","head"]:
    add("bin/"+applet,stat.S_IFLNK | 0o777,b"busybox")
add("lib/libc.musl-aarch64.so.1",stat.S_IFLNK | 0o777,b"ld-musl-aarch64.so.1")
add("opt",stat.S_IFLNK | 0o777,b"/sdk/opt")
add("init",stat.S_IFREG | 0o755,b"""#!/bin/sh
set -e
/bin/mount -t devtmpfs devtmpfs /dev
/bin/mount -t proc proc /proc
/bin/mount -t sysfs sysfs /sys
case "$(/bin/cat /proc/cmdline)" in
  *prototype.source=1*) /bin/mount -t virtiofs -o ro source /source ;;
esac
case "$(/bin/cat /proc/cmdline)" in
  *prototype.sdk=1*) /bin/mount -t ext4 -o ro,noload /dev/vda /sdk ;;
esac
for arg in $(/bin/cat /proc/cmdline); do
    case "$arg" in
        prototype.workspace=vd[ab])
            if [ "$prototype_boot_trace" = 1 ]; then echo '<6>bootprobe mount_begin' > /dev/kmsg; fi
            /bin/mount -t ext4 -o nodev,nosuid "/dev/${arg#*=}" /workspace
            if [ "$prototype_boot_trace" = 1 ]; then echo '<6>bootprobe mount_end' > /dev/kmsg; fi
            /bin/busybox chown 1000:1000 /workspace
            export PROTOTYPE_WORKSPACE_MOUNTED=1 ;;
    esac
done
case "$(/bin/cat /proc/cmdline)" in
  *prototype.image_root=1*)
    test "$PROTOTYPE_WORKSPACE_MOUNTED" = 1
    for d in dev proc sys workspace run tmp; do
        test -d "/sdk/$d" && test ! -L "/sdk/$d" || exit 1
    done
    /bin/mount -t tmpfs -o mode=0700,nosuid,nodev tmpfs /sdk/run
    /bin/mount -t tmpfs -o mode=1777,nosuid,nodev tmpfs /sdk/tmp
    cp /agent /sdk/run/agent
    for d in workspace dev sys proc; do /bin/mount --move "/$d" "/sdk/$d"; done
    export PROTOTYPE_IMAGE_SESSION=1
    exec /bin/busybox chroot /sdk /run/agent ;;
esac
if [ -d /sdk/var/cache/go-build ]; then
    mkdir -p /var/cache/go-build /run/go-overlay
    mount -t tmpfs -o mode=0700,nodev,nosuid tmpfs /run/go-overlay
    mkdir /run/go-overlay/upper /run/go-overlay/work
    /bin/busybox chown 1000:1000 /run/go-overlay/upper
    mount -t overlay overlay -o lowerdir=/sdk/var/cache/go-build,upperdir=/run/go-overlay/upper,workdir=/run/go-overlay/work /var/cache/go-build
    if [ -d /sdk/worktree ]; then
        mkdir /worktree /run/go-overlay/tree-upper /run/go-overlay/tree-work
        /bin/busybox chown 1000:1000 /run/go-overlay/tree-upper
        mount -t overlay overlay -o lowerdir=/sdk/worktree,upperdir=/run/go-overlay/tree-upper,workdir=/run/go-overlay/tree-work /worktree
    fi
    export GOCACHE=/var/cache/go-build
fi
if [ "$prototype_boot_trace" = 1 ]; then echo '<6>bootprobe exec_agent' > /dev/kmsg; fi
exec /agent
""")
add("agent", stat.S_IFREG | 0o755, pathlib.Path("target/aarch64-unknown-linux-musl/release/guest").read_bytes())
add("TRAILER!!!",0)
pathlib.Path("out/initrd.cpio").write_bytes(archive.getvalue())
pathlib.Path("out/initrd.gz").write_bytes(gzip.compress(archive.getvalue(),mtime=0))
