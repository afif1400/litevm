# Third-party notices

LiteVM's own source is licensed under [Apache-2.0](LICENSE). This file lists the third-party software it builds on.

## In this repository

The repository contains no third-party source code. The files under [release/notices](release/notices) are copies of upstream license texts, kept for the release bundle.

## Rust crates

The host tools and the guest agent link the crates pinned in [Cargo.lock](Cargo.lock). The direct dependencies are `serde`, `serde_json`, `sha2`, `tempfile` and `libc`. [release/evidence/cargo-notices.json](release/evidence/cargo-notices.json) lists all 32 locked crates with their versions, licenses and notice files. Each one offers MIT, Apache-2.0 or the Unlicense; one also carries Unicode-3.0 terms for its data tables.

## Runtime components a release bundle carries

A source checkout does not include these. The release build downloads them from public upstreams or builds them, and a release bundle redistributes them.

| Component | License | Text |
| --- | --- | --- |
| libkrun (SmolVM fork) | Apache-2.0 | [libkrun-LICENSE](release/notices/libkrun-LICENSE) |
| libkrunfw | LGPL-2.1-only | [libkrunfw-LGPL-2.1](release/notices/libkrunfw-LGPL-2.1) |
| Linux kernel (the Kata Containers build used at boot, and the one inside libkrunfw) | GPL-2.0-only | [Linux-GPL-2.0](release/notices/Linux-GPL-2.0) |
| virglrenderer | MIT | [virglrenderer-COPYING](release/notices/virglrenderer-COPYING) |
| libepoxy | MIT | [libepoxy-COPYING](release/notices/libepoxy-COPYING) |
| MoltenVK | Apache-2.0 | [MoltenVK-LICENSE](release/notices/MoltenVK-LICENSE) |
| BusyBox | GPL-2.0 | [BusyBox-LICENSE](release/notices/BusyBox-LICENSE) |
| musl | MIT | [musl-COPYRIGHT](release/notices/musl-COPYRIGHT) |
| e2fsprogs (`mke2fs`) | GPL-2.0 for the program; LGPL-2.0, BSD and MIT for its libraries | collected into `out/notices` by the build |
| libarchive (build tool, not shipped) | BSD | [libarchive-COPYING](release/notices/libarchive-COPYING) |

[SmolVM's notice](release/notices/SmolVM.md) covers the prebuilt libraries taken from the SmolVM archive. The guest filesystem is built from the Docker Official Image `golang:1.23.5-bookworm`; its Debian packages and Go keep their own copyright files inside the image, and [release/evidence/debian-packages.tsv](release/evidence/debian-packages.tsv) lists them.

[release/README.md](release/README.md) records where each component comes from, with versions and checksums.

## Open item

No binary release has been published. Before one is, the bundle needs a corresponding-source and notice review for the GPL and LGPL components above.
