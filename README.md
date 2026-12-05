# LiteVM

Run an offline coding job against a committed Git tree in a disposable Linux microVM on Apple Silicon. Review the resulting patch on the host.

## Qualify the private Apple Silicon candidate

The [alpha.2-rc1 handoff](release/alpha.2-rc1/README.md) walks a second developer through digest verification, an isolated install, an offline fixture edit, independent Git replay and uninstall. It runs from the staged bundle. The [pilot record](release/evidence/alpha.2-rc1.md) identifies the exact bytes, measured results and remaining gates.

## Try one job

From a directory containing a Git checkout, run the following with the installed CLI. Choose a new patch path for each run.

```sh
litevm run --repo . --rev HEAD --patch /tmp/first-agent-job.patch --timeout 120 -- sh -ec 'printf "%s\n" "Hello from the guest" > agent-example.txt'
git apply --stat /tmp/first-agent-job.patch
```

The CLI returns a JSON record after the host verifies that applying the patch to the selected commit reproduces the guest result tree. Review the patch before applying it. Guest output streams to stderr. Command failure exits with the guest code; a guest deadline exits with 124. Both cases leave the requested output path free for a retry.

## Build the local alpha

Build a libkrun candidate in a fresh checkout using public checksum-pinned sources. The [build recipe and verification record](release/README.md) cover the Apple Silicon builder, guest filesystem, third-party notices and independent patch replay.

## Install the versioned local package

Use Apple Silicon macOS with APFS, Git and Python 3.11+. The installer uses the bundled filesystem formatter and checks the macOS signatures of the CLI and all three native helpers, including the bridge's hypervisor entitlement. The guest runs offline. The local package contains the qualified R1 build, its notices and the Python commands.

From this source tree, package a qualified build and save the printed SHA-256. The default qualification receipt is `release/evidence/build-b.json`. Use `--qualification FILE` for another independently verified build manifest.

```sh
python3 release/package.py --build "/path/to/qualified/build" --version alpha.1 --output "$HOME/litevm-alpha.1"
```

Copy the whole package to the destination Mac or directory. Use the trusted local installer and checksum from the builder. From any directory, install and run the example under **Try one job** in a Git checkout.

```sh
pkg="$HOME/litevm-alpha.1"
prefix="$HOME/.local"
python3 "$pkg/install.py" --prefix "$prefix" install "$pkg" --sha256 "$archive_sha256"
export PATH="$prefix/bin:$PATH"
command -v litevm
```

Set `archive_sha256` to the printed digest before running these commands. It covers `runtime.zip`, whose manifest pins the adjacent `rootfs.ext4`. Keep both files together. Same-volume APFS clones save space during packaging, installation and seed creation. Cross-volume copies require space for the entire image.

| Path under the prefix | Contents and ownership |
| --- | --- |
| `bin/litevm` | Installer's symlink to the active compiled CLI. |
| `lib/litevm/versions/VERSION` | Installed executables, scripts, image, boot assets, notices, package inventory and prepared stock seed. Reserve this directory for runtime files. |
| `lib/litevm/.owner`, `lib/litevm/.transaction` | Installer ownership marker and private staging area. Retrying cleans interrupted staging. |
| `share/litevm/workspaces` | User-owned named disks, job history and saved work. `LITEVM_WORKSPACES` still overrides this path. |

Installation serializes changes to the prefix, verifies the payload, prepares a fresh stock seed with the native CLI and switches the command by atomic rename. Repeat the command to verify and reuse a version. Install a different version ID to upgrade. Running jobs and stopped workspaces retain their original boot files. Installing a previous package selects it again. A version ID always identifies the same payload. Reuse checks the recorded seed disks and machine configuration before switching. If a stock seed is damaged, finish running jobs, stop named workspaces, uninstall, and reinstall the required versions.

Machine records contain absolute boot paths and disk identities. Keep the prefix at the same path. Upgrades retain earlier versions so compatible saved disks can resume. After uninstall, reinstall each saved workspace's originating version at its original prefix, then select the desired active version. For checkout-created seeds or workspaces, keep their original boot files in place and use `--seed` or `LITEVM_WORKSPACES` as appropriate. Prepare a fresh seed for a new boot format. Keep older saved disks with their matching runtime until an explicit migration is available.

Stop running workspaces and finish disposable jobs before removing the runtime. Keep repositories, returned patches and custom seeds outside the installer-owned paths. Uninstall removes the recognized command and runtime files tracked by installation identity. It preserves the package, custom seeds, workspace store, repositories and patches. Repeat uninstall after an interruption. Unlisted files can stay inside a version directory across reinstall. If an unrelated file occupies a required name, move it aside before installing.

```sh
python3 "$pkg/install.py" --prefix "$prefix" uninstall
```

### Recover a legacy installation

Older packages recorded runtime hashes but no file identities or checksum for the prepared workspace. Use the **new** installer for uninstall. It preserves each legacy version directory in full, including its receipt, seed disks and any replacements. Installing a different version ID alongside it still works.

To reinstall the same version, finish jobs, stop named workspaces and run the uninstall command above. Move each reported legacy directory into a fresh backup directory outside the prefix. For example, if the reported version is `alpha.1` and the prefix is `$HOME/.local`, run:

```sh
backup=$(mktemp -d "$HOME/litevm-backup.XXXXXX") &&
  mv "$prefix/lib/litevm/versions/alpha.1" "$backup/"
```

If the receipt was missing or unreadable, move the reported unrecognized command aside too if it blocks installation. Leave the workspace store in place. Reinstall every saved workspace's originating package at its original prefix using the new installer and the package's trusted checksum. Select the desired active version last. Keep the backup until you have recovered any files or seed data you need.

## Build on the pilot Mac

Use an Apple Silicon Mac with APFS, rustup, Rust with the aarch64-unknown-linux-musl target, Xcode command-line tools, a running Docker daemon, Python 3.8+, Git with SHA-1 object-format support and mke2fs on PATH. This checkout also needs the local kernel, root filesystem and libkrun libraries whose hashes are in `assets/SHA256SUMS`. The pilot Mac stores them under `~/Library/Application Support/agent-workspace/dev-assets-v1`. They are separate from Git. The setup script accepts an alternate asset directory as its first argument.

```sh
scripts/setup-local
python3 scripts/litevm_smoke.py
target/release/litevm --help
```

Setup verifies the inputs, builds the Rust host (`litevm`, `sandbox`, `pool`) and guest, assembles the initramfs, builds and signs the VM helpers locally, and imports a seed on first use. Docker and Python 3 are used at build time (e.g. `scripts/initrd.py`). Once built, `target/release/litevm prepare` and `target/release/litevm run` run as a compiled Rust CLI with no host Python runtime dependency — they require only `git`, `mke2fs` (for `prepare`), and the local `sandbox`/`krun-bridge` helpers with bundled `libkrun` libraries. `scripts/litevm` routes `prepare` and `run` directly to `target/release/litevm`, while named workspace/job/recovery verbs and `scripts/patch_replay.py` remain Python-backed (and are also delegated when invoked via `target/release/litevm`). Each agent job runs in libkrun. The Rust runtime also includes a lower-level Apple Virtualization.framework backend and a pool experiment.

## Job boundaries

The local agent chooses one committed tree from a SHA-1 repository without submodules and passes an argument vector. A fresh offline guest receives a synthetic root commit containing those files. This includes any secrets committed in that tree. Untracked files, history, host remotes and host directory mounts are excluded. Each guest gets 1 vCPU, 1 GiB of RAM and a private 4 GiB writable workspace. The image contains Git, Python 3 and Go; extra dependencies must be prepared offline. Git LFS pointers are copied as committed. The local operator and stored machine configuration are trusted.

The host publishes an empty patch after a successful unchanged job, refuses to overwrite existing output and keeps the source working tree untouched. Ordinary completion, failure and deadline release the disposable workspace. Abrupt host or controller loss can leave state to clean up. Use this build for local development with reviewed inputs while the reliability and isolation work in the roadmap proceeds.

See the [product roadmap](docs/ROADMAP.md) for functionality and acceptance criteria.

## Named workspaces

After setup, use the same checkout for each command. This example creates a private writable disk, writes a file in the guest, then reads it after a fresh boot.

```sh
scripts/litevm create notes
scripts/litevm start notes
scripts/litevm status notes
scripts/litevm exec notes -- sh -ec 'echo first > note'
scripts/litevm stop notes
scripts/litevm resume notes
scripts/litevm exec notes -- cat note
scripts/litevm stop notes
scripts/litevm fork notes draft
scripts/litevm start draft
scripts/litevm exec draft -- sh -ec 'echo revised > note'
scripts/litevm stop draft
scripts/litevm delete draft
scripts/litevm delete notes
```

Names contain 1–64 lowercase ASCII letters, digits, underscores or hyphens and start with a letter or digit. Lifecycle commands print JSON. The `workspace_id` stays with the disk. Each successful `start` or `resume` returns a fresh `instance_id` after the guest is ready. `exec` runs in `/workspace`, streams guest output and returns the command's exit code. After a clean stop, files persist and processes end. Each fork gets its own ID and disk with the parent's saved files.

Fork and delete require a stopped workspace. Delete permanently removes that workspace's files. Conflicting operations report busy. Workspaces default to `out/workspaces` in this checkout. Set `LITEVM_WORKSPACES` to use another local APFS directory. Keep the absolute kernel and initrd paths in each machine record available across boots. For a stock seed outside the default location, use `create NAME --seed PATH`.

### Reconnect to a job

With a named workspace running, start a command and keep its `job_id`. Each of the following commands can run in a separate terminal. Use the same workspace store in each terminal.

```sh
job_id=$(scripts/litevm job-start --timeout 60 notes -- sh -c 'echo started; sleep 30; echo done' |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["job_id"])')
echo "$job_id"
scripts/litevm job-status notes "$job_id"
scripts/litevm job-logs notes "$job_id" --follow
scripts/litevm job-cancel notes "$job_id"
```

Copy the ID to the other terminal before running `job-cancel`. For foreground use, `job-run` accepts the same options as `job-start`. It prints the initial JSON record to stderr, streams guest stdout and stderr separately, and returns the guest exit code. Closing the reader leaves the job running. A second client can follow it with `job-logs --follow`, which also returns the terminal code. Without `--follow`, `job-logs` prints a snapshot and returns zero on a successful read.

`job-status` and `job-cancel` return JSON. While a job runs, its state is `running` and its exit code is null. A completed command reports `exited` with its original code. A guest deadline reports `timed_out` (124), cancellation reports `cancelled` (137), and a supervisor failure reports `failed` (125). Cancellation waits for the job's PID namespace to finish, including descendants that changed process session. Repeated cancellation returns the recorded outcome.

Each stream keeps its latest 65,536 bytes. Status includes total and dropped byte counts per stream. A reader that misses bytes receives a truncation message on stderr. Order is preserved within each stream. An instance retains up to 64 jobs, including completed ones. Stop and resume to start a fresh job history. A clean stop expires job IDs. These commands require a current libkrun guest seed on the pilot Mac.

### Recover after an interruption

Run `scripts/litevm recover` at startup to reconcile the store, or `scripts/litevm recover notes` for one name. Both return JSON. Each named command also checks the target's disk and instance before using it. A busy entry can be retried. Recovery has no background sweeper.

After controller loss, `recover` lists retained job IDs and the path to the disk. Use `job-status NAME JOB_ID` to read the last confirmed outcome. An `interrupted` job has a null exit code. The guest may have finished between its last report and the loss of the controller. With a current seed the controller journals submissions before dispatch, saves outcomes before acknowledging clients and samples outstanding jobs every 250 ms. A submission whose acceptance was never confirmed carries `admission: unconfirmed`. Older job-capable seeds retain acknowledged results only. Killing a CLI reader leaves the controller and VM running.

The guest disk quota comes from the seed profile (4 GiB by default, including filesystem overhead). Each instance admits 64 jobs including completed jobs and retains the latest 65,536 bytes of each stream per job in guest memory. Controller loss ends access to those streams. The host keeps one small status receipt per admitted job plus at most one pending submission. Interrupted byte counts are the last persisted observation. Receipts remain with a disk marked for inspection.

A new start records the workspace, disk and runtime directory identities. The kernel holds the disk lease while the controller or its VM bridge owns the disk. Recovery checks the live socket peer. A failed start can be retried when the controller proves the VM never launched. After launch, automatic reuse requires a confirmed clean shutdown. Stopped legacy workspaces acquire ownership metadata on their next mutation. For a running legacy workspace without ownership evidence, stop it cleanly with the CLI that launched it. An `inspection` result preserves the files at the reported path for offline inspection. Recovery never mounts or repairs an uncertain disk.

Interrupting the startup client leaves an already launched guest booting independently. Run `scripts/litevm status notes` and retry while busy. The controller gives the guest 15 seconds after launch to become ready. If the guest stalls, the controller stops it and leaves the disk available for inspection. When running, use `exec` or `stop` normally. If stopped, retry `start`. Named startup checks the host sandbox protocol before recording prelaunch proof. Rebuild incompatible binaries with `scripts/setup-local`. Old unversioned prelaunch records are ambiguous even after rebuilding.

If the controller or host crashes after handing off the disk, or a legacy launch is ambiguous, keep the original. On a verified offline workspace, `scripts/litevm recover notes --copy-image /tmp/notes-recovery.ext4` exports the disk to a new file outside the store under an exclusive lease. Use ext4 tools on the copy to inspect or repair it and extract files into a fresh workspace. Unflushed guest writes may be missing. Existing destinations are preserved.

Recovery finishes an interrupted publication or deletion when it can prove ownership. Incomplete staging and conflicting identities are reported for inspection. For a deletion that may be retried after a lost response, use `scripts/litevm delete notes --workspace-id ID` with the ID from create or status. The retry succeeds if the name is absent and rejects a replacement with a different ID.

Abandoned sockets are eligible for removal one hour after recovery first records the interruption. Pass `recover --expire-after SECONDS` to change the eligibility threshold for that invocation. Zero makes owned sockets immediately eligible. The runtime directory and individual sockets must still match their ownership records. Disks have no automatic expiry. Workspaces use local APFS and assume a trusted operator with exclusive administrative control of the store.

## License

LiteVM is licensed under [Apache-2.0](LICENSE). [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) lists the software it builds on, and [CONTRIBUTING.md](CONTRIBUTING.md) explains how to send a change.
