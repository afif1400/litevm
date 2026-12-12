# Contributing to LiteVM

LiteVM runs on Apple Silicon Macs only. You need one to build and test it.

## Set up

Follow [release/README.md](release/README.md). Its recipe downloads the kernel, guest userspace and libkrun libraries from public upstreams, builds the host tools and the guest, signs the VM helper and prepares a seed under `out/`. It needs Xcode, Docker, Git and rustup, and it refuses to build over an existing `target/` or `out/` directory.

`scripts/setup-local` is a faster path for a Mac that already holds the files listed in `assets/SHA256SUMS`. A fresh clone does not have them.

### Faster setup on the pilot Mac

Use an Apple Silicon Mac with APFS, rustup, Rust with the aarch64-unknown-linux-musl target, Xcode command-line tools, a running Docker daemon, Python 3.8+, Git with SHA-1 object-format support and mke2fs on PATH. This checkout also needs the local kernel, root filesystem and libkrun libraries whose hashes are in `assets/SHA256SUMS`. The pilot Mac stores them under `~/Library/Application Support/agent-workspace/dev-assets-v1`. They are separate from Git. The setup script accepts an alternate asset directory as its first argument.

```sh
scripts/setup-local
cargo test --locked --test vm smoke
target/release/litevm --help
```

Setup verifies the inputs, builds the Rust host (`litevm`, `sandbox`, `pool`) and guest, assembles the initramfs, builds and signs the VM helpers locally, and imports a seed on first use. Docker supplies BusyBox and musl for the initramfs at build time. Once built, every `target/release/litevm` command, including the named workspace, job and recovery verbs and the `trial` and `replay` patch checks, runs as a compiled Rust CLI with no host Python. It needs only `git` (for `run`, `trial` and `replay`), `mke2fs` (for `prepare`), and the local `sandbox`/`krun-bridge` helpers with bundled `libkrun` libraries. `scripts/litevm` execs `target/release/litevm` for every verb. It stays in Python because `tests/test_rust_cli.py` loads its `run_job` to compare against the old Python CLI. Each agent job runs in libkrun. The Rust runtime also includes a lower-level Apple Virtualization.framework backend and a pool experiment.

## Test

Run both suites from the checkout root after setup. Both start real VMs. `cargo test` runs the unit tests and the `vm` integration test in `tests/vm.rs`, which drives `target/release/litevm` and fails with a hint if the build or the seed is missing. `cargo test` does not rebuild that binary, so run `scripts/setup-local` again after changing `src/`. The tests also need `git` and `mke2fs` on `PATH`; after a source build, run `export PATH="$PWD/target/release:$PATH"` first. The Python suite keeps the installer and release-candidate tests and the comparisons against the old Python CLI.

```sh
cargo test --locked
python3 -m unittest discover -s tests
```

For quick feedback, run only the unit tests, which boot nothing, or one area of the `vm` test by name. The `recovery` tests use private stores and boot nothing either. Run plain `cargo test --locked` once before selecting the `cli` or `lifecycle` tests, because only that builds the mock helper they use.

```sh
cargo test --locked --lib --bins
cargo test --locked --test vm recovery
```

Four release-candidate tests skip themselves unless `LITEVM_CANDIDATE_DIR` points at a delivered bundle.

### What runs on GitHub

Every pull request and every push to `master` runs [.github/workflows/test.yml](.github/workflows/test.yml) on an Apple Silicon macOS runner. It runs only the tests that boot no VM and need no kernel, image or libkrun files: the Rust unit tests, the `recovery::` tests, the installer and release checks, and a syntax check of `install.sh`. The real-VM tests (`cargo test --locked` in full and `tests/test_rust_cli.py`) run only on a maintainer's Mac, so say in your pull request whether you ran them.

## Send a change

- Open an issue first for anything larger than a small fix, so the approach can be agreed before you write it.
- Keep each pull request to one change. Add or update a test that fails without it.
- Say in the pull request how you checked the change, with the command and its result.
- Do not commit build output, VM images or anything under `out/` or `target/`.

## License of contributions

LiteVM is licensed under [Apache-2.0](LICENSE). By submitting a contribution you agree to license it under the same terms, as section 5 of the license describes.

## Security problems

Do not open a public issue for a security problem. Report it privately to the maintainer through GitHub's private vulnerability reporting on this repository.
