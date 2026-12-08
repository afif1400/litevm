<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License: Apache-2.0"></a>
  <img src="https://img.shields.io/badge/Host-macOS_Apple_Silicon-black?logo=apple" alt="Host: macOS on Apple Silicon">
  <img src="https://img.shields.io/badge/Status-alpha-orange" alt="Status: alpha">
</p>

# LiteVM

**Disposable Linux microVMs for coding agents on Apple Silicon.**
Hand an agent one commit. It works offline in its own VM, and you get back a patch the host has checked before you review it.

## Install

Run this on an Apple Silicon Mac with Git, Python 3.11 or newer and the [GitHub CLI](https://cli.github.com), logged in with `gh auth login`. The repository is private, so a plain `curl` cannot download it.

```sh
gh api -H 'Accept: application/vnd.github.raw' repos/afif1400/litevm/contents/install.sh | bash
```

It downloads the newest release (about 170 MiB), checks its checksums, installs it under `~/.local` and adds `~/.local/bin` to your PATH. To remove it, add `-s -- --uninstall` to the end of the same command. [install.sh](install.sh) lists the other options.

The programs carry a local ad-hoc signature. They are not signed with a Developer ID and not notarized. [docs/install.md](docs/install.md) covers upgrade and uninstall.

To build from source instead, you need Xcode, Docker, Git and rustup:

```sh
git clone https://github.com/afif1400/litevm.git && cd litevm
rustup toolchain install 1.93.0 --profile minimal --component rust-docs --target aarch64-unknown-linux-musl
export RUSTUP_TOOLCHAIN=1.93.0
cargo release-inputs build --cache "$HOME/Library/Caches/litevm-r1"
export PATH="$PWD/target/release:$PATH"
```

The build downloads the kernel, the guest image and libkrun from public upstreams and checks every file against a pinned SHA-256. [release/README.md](release/README.md) has the full recipe and where each input comes from.

## Quick Start

Run a command against the latest commit of any Git checkout:

```sh
litevm run --repo . --patch /tmp/job.patch -- sh -ec 'echo "Hello from the guest" > hello.txt'
git apply --stat /tmp/job.patch
```

```
{"bytes":211,"commit":"c22db44…","patch":"/tmp/job.patch","sha256":"513312b…","tree":"9dd08ba…"}
 hello.txt |    1 +
 1 file changed, 1 insertion(+)
```

Your working tree is not touched. Apply the patch yourself once you have read it.

## Disposable

Every `run` gets a fresh VM, copies in the files of one commit, runs your command and throws the VM away. Nothing carries over between jobs, and jobs can run side by side.

```sh
litevm run --repo . --rev v1.2.0 --patch /tmp/fix.patch --timeout 300 -- go test ./...
```

The exit code is your command's exit code. A job that passes the deadline exits with 124. A failed job writes no patch, so the same path is free for a retry.

## Verified

The guest reports the Git tree it ended with. The host applies the returned patch to your commit in a separate object store and publishes it only if it produces that exact tree. Additions, deletions, symlinks and binary files all go through the same check, and an existing patch file is never overwritten.

## Persistent

A named workspace is a VM disk that survives restarts. Stop it, resume it later, or fork it into an independent copy.

```sh
litevm create notes && litevm start notes
litevm exec notes -- sh -ec 'echo first > note'
litevm stop notes
litevm fork notes draft          # copy-on-write copy of the saved disk
litevm resume notes && litevm exec notes -- cat note
```

Long commands can run as jobs you reconnect to from another terminal:

```sh
litevm job-start --timeout 600 notes -- make test    # prints a job_id
litevm job-logs notes JOB_ID --follow
litevm job-cancel notes JOB_ID
```

More in [named workspaces](docs/workspaces.md), including recovery after a crash.

## Safe

Each job gets a hardware-isolated VM with its own kernel. The guest has no network, no host folders and no access to your working tree, your Git history or your remotes. It runs as a non-root user.

The guest does receive every file in the commit you choose, including any secret committed there. The person running `litevm` and the stored machine settings are trusted. This is an alpha: use it with code you have reviewed.

## How It Works

Each VM runs on [Hypervisor.framework](https://developer.apple.com/documentation/hypervisor) through [libkrun](https://github.com/smol-machines/libkrun), with a Linux 6.12 kernel from [Kata Containers](https://github.com/kata-containers/kata-containers). The guest image is Debian with Git, Python 3 and Go 1.23.

The host packs the files of your commit with Git and sends them to a small agent inside the guest. The writable disk is a copy-on-write clone of a prepared seed, so starting a job copies no image data. Memory the guest frees goes back to macOS while the VM runs.

The first `litevm run` starts a background process that keeps up to three booted VMs ready, and later runs take one instead of booting. Each VM still serves one job and is then destroyed. The process is private to your user account. It exits after 30 seconds without a job, or when the seed or the runtime files change. Set `LITEVM_POOL=0` to boot a VM for every run instead. `LITEVM_POOL_SIZE` (1 to 8) and `LITEVM_POOL_IDLE_SECS` (1 to 3600) change the defaults and are read when the process starts.

Defaults: 1 vCPU, 1 GiB of RAM and a 4 GiB workspace per VM. On one Apple Silicon Mac, a one-file job took 0.121 s from launch to verified patch when it booted its own VM and 0.046 s when a ready VM was waiting (median of 20 runs each, [benchmark](BENCHMARK.md)).

## Limits

- The guest image is fixed. Tools beyond Git, Python 3 and Go have to be prepared offline.
- There is no network access and no way to grant it yet.
- Repositories must use SHA-1 object names. Submodules are not supported, and Git LFS pointers stay pointers.
- The installer needs Python 3 on the host. The source build and every `litevm` command run without it.

## Platform Support

| Host | Guest | Status |
| --- | --- | --- |
| macOS on Apple Silicon | arm64 Linux | Tested on macOS 27.2 only |
| macOS on Intel, Linux, Windows | | Not supported |

## More

- [Build recipe and input origins](release/README.md)
- [Install a packaged build](docs/install.md): versioned install, upgrade and uninstall
- [Named workspaces](docs/workspaces.md): jobs, limits and recovery
- [Roadmap](docs/ROADMAP.md)
- [Contributing](CONTRIBUTING.md) · [Third-party notices](THIRD-PARTY-NOTICES.md)

[Apache-2.0](LICENSE)
