#!/bin/bash
# Run inside the pinned arm64 Go image with networking disabled.
set -euo pipefail
export LC_ALL=C TZ=UTC
cd /tmp
python3 -c 'import lzma, shutil, sys; shutil.copyfileobj(lzma.open(sys.argv[1]), sys.stdout.buffer)' /inputs/libarchive-3.8.2.tar.xz | tar xf -
cd libarchive-3.8.2
./configure --prefix=/tmp/tools --disable-bsdtar --disable-bsdcpio --disable-bsdcat --disable-bsdunzip > /tmp/config-archive.log
make -s -j4 libarchive.la
make -s install-libLTLIBRARIES install-includeHEADERS
cd /tmp
tar xf /inputs/e2fsprogs-1.47.3.tar.gz
cd e2fsprogs-1.47.3
export CPPFLAGS=-I/tmp/tools/include LDFLAGS=-L/tmp/tools/lib LD_LIBRARY_PATH=/tmp/tools/lib
./configure --disable-nls --with-libarchive=direct > /tmp/config-ext.log
make -s -j4 libs > /tmp/libs.log
make -s -j4 -C misc mke2fs > /tmp/mkfs.log

mkdir -p /tmp/guest/{dev,proc,sys,workspace,tmp,run,opt}
chmod 1777 /tmp/guest/tmp
ln -s /usr/local/go /tmp/guest/opt/go
export E2FSPROGS_FAKE_TIME=1736899200
# Docker supplies host-specific mounts in /etc. All runtime mount points are empty.
tar --sort=name --mtime=@1736899200 --format=gnu --numeric-owner \
    --exclude=etc/hosts --exclude=etc/hostname --exclude=etc/resolv.conf \
    -c -C / bin boot etc home lib media mnt root sbin srv usr var \
    -C /tmp/guest dev opt proc run sys tmp workspace |
    misc/mke2fs -q -F -t ext4 -b 4096 -m 0 -L litevm-root \
        -U 65f43f40-cdb6-4db1-a719-d2492c21bb1e \
        -E hash_seed=c28bd29f-ae3e-4e39-9ec7-015e37801931,lazy_itable_init=0 \
        -O ^has_journal -d - /output/rootfs.ext4 1152M

dpkg-query -W -f='${db:Status-Abbrev}\t${binary:Package}\t${Version}\t${source:Package}\t${source:Version}\n' |
    awk -F '\t' '$1 == "ii " {print $2 "\t" $3 "\t" $4 "\t" $5}' |
    sort > /output/debian-packages.tsv
