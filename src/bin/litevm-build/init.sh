#!/bin/sh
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
