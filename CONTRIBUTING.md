# Contributing to LiteVM

LiteVM runs on Apple Silicon Macs only. You need one to build and test it.

## Set up

Follow [release/README.md](release/README.md). Its recipe downloads the kernel, guest userspace and libkrun libraries from public upstreams, builds the host tools and the guest, signs the VM helper and prepares a seed under `out/`. It needs Xcode, Docker, Python 3, Git and rustup, and it refuses to build over an existing `target/` or `out/` directory.

`scripts/setup-local` is a faster path for a Mac that already holds the files listed in `assets/SHA256SUMS`. A fresh clone does not have them.

## Test

Run both suites from the checkout root after setup. The Python suite starts real VMs.

```sh
cargo test --locked
python3 -m unittest discover -s tests
```

Four release-candidate tests skip themselves unless `LITEVM_CANDIDATE_DIR` points at a delivered bundle.

## Send a change

- Open an issue first for anything larger than a small fix, so the approach can be agreed before you write it.
- Keep each pull request to one change. Add or update a test that fails without it.
- Say in the pull request how you checked the change, with the command and its result.
- Do not commit build output, VM images or anything under `out/` or `target/`.

## License of contributions

LiteVM is licensed under [Apache-2.0](LICENSE). By submitting a contribution you agree to license it under the same terms, as section 5 of the license describes.

## Security problems

Do not open a public issue for a security problem. Report it privately to the maintainer through GitHub's private vulnerability reporting on this repository.
