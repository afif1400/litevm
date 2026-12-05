# LiteVM alpha.2-rc1 · private Mac qualification

This candidate pairs the alpha.2 runtime (qualified build source `d4fde0e943396200c9016bd74b8796e0a6ec9818`) with the installer from `b5731952cb8cf8b93739b66b52d4a131d982ead7`. The installer validates runtime ownership during removal and prepares the stock seed on the destination Mac. This trial covers a disposable offline edit of the included one-file fixture. Keep the bundle private pending review of notices, corresponding source and release approval.

## Host and limits

Use a native Apple Silicon Mac with Hypervisor.framework available, local APFS storage, Git with SHA-1 repository support, Python 3.11+ and several GiB of free space. The pilot ran macOS 27.2 build 26B5101f. Use that build for the independent run. Other macOS versions have no qualification record. The local helpers use ad-hoc signatures. A public download and Gatekeeper installation are pending. All commands run as your regular user in one shell. Keep the handoff, install and review directories on the same APFS volume for efficient disk clones.

The guest has 1 vCPU, 1 GiB RAM and a private 4 GiB writable workspace. It receives committed files including any committed secrets. Use reviewed code. Submodules are unsupported and LFS pointers stay pointers. The guest has loopback networking only. The operator and host are trusted. A deadline returns 124 and a failed command returns its exit code. Both leave the patch path available. This trial uses the stock seed and needs no project checkout, Docker, private assets or credentials.

## Check the delivery

Open a terminal in the delivered directory. Obtain the expected SHA-256 of SHA256SUMS independently from the person handing you the candidate. Replace the placeholder below with those 64 hex digits. Run each block in order and stop on any error. The first block starts a fresh shell so a failed check exits the trial.

```sh
/bin/sh
```

```sh
set -eu
pkg=$(pwd -P)
expected='PASTE_TRUSTED_SHA256_HERE'
printf '%s  SHA256SUMS\n' "$expected" | shasum -a 256 -c -
shasum -a 256 -c SHA256SUMS
```

## Install outside a checkout

```sh
trial=$(mktemp -d "$HOME/litevm-trial.XXXXXX")
prefix="$trial/prefix"
cd "$trial"
archive_sha=$(awk '$2=="runtime.zip" {print $1}' "$pkg/SHA256SUMS")
python3 "$pkg/install.py" --prefix "$prefix" install "$pkg" --sha256 "$archive_sha"
export PATH="$prefix/bin:$PATH"
command -v litevm
test "$(command -v litevm)" = "$prefix/bin/litevm"
test "$(readlink "$prefix/bin/litevm")" = "../lib/litevm/versions/alpha.2/target/release/litevm"
```

## Return and independently replay a patch

```sh
git init -q --template= --object-format=sha1 fixture
cp "$pkg/sample.txt" fixture/
git -C fixture add sample.txt
git -C fixture -c commit.gpgSign=false -c user.name=LiteVM -c user.email=fixture@local commit -qm base
base=$(git -C fixture rev-parse HEAD)
time litevm run --repo "$trial/fixture" --rev "$base" --timeout 120 --patch "$trial/result.patch" -- sh -ec "$(cat "$pkg/edit.sh")" > receipt.json
cat receipt.json
git clone -q --no-local fixture review
git -C review checkout -q --detach "$base"
git -C review apply --stat "$trial/result.patch"
git -C review apply --index "$trial/result.patch"
tree=$(git -C review write-tree)
test "$tree" = "$(python3 -c 'import json; print(json.load(open("receipt.json"))["tree"])')"
test "$tree" = e6bbc143e8a213e2b437a090ea1e703a4cbe3827
test "$(cat review/sample.txt)" = "verified offline"
test -z "$(git -C fixture status --porcelain)"
printf 'Verified replay tree %s\n' "$tree"
```

For a repeat timing before removal, rerun the timed command with a fresh patch and receipt filename. Keep both times, receipts, and patches.

## Remove the runtime or withdraw this first release

If the candidate is withdrawn, stop using it. Finish jobs and stop any named workspaces before uninstalling. Use the verified installer from the same bundle. Keep your source tree, replay and patches outside the prefix. A withdrawal of this first release has no previously approved fallback.

```sh
python3 "$pkg/install.py" --prefix "$prefix" uninstall
test ! -e "$prefix/bin/litevm"
test ! -L "$prefix/bin/litevm"
test ! -e "$prefix/lib/litevm/versions/alpha.2"
test -s result.patch
test "$(git -C fixture rev-parse HEAD)" = "$base"
test "$(git -C review write-tree)" = "$tree"
printf 'Runtime removed. Review files retained at %s\n' "$trial"
```

Keep the host model, macOS version/build, manifest digest, resolved CLI path, install output, timings, receipts, replay tree and uninstall result with your verdict. The second developer records these on their own Mac. Public ownership, license, supported host matrix, signing channel and publication require owner approval.
