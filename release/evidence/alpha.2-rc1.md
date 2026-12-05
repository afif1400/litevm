# Private alpha.2-rc1 pilot record

The candidate identifier is the SHA-256 of the seven-file bundle's [checksum list](../alpha.2-rc1/SHA256SUMS), `904c48acc82c2e91d081d8acd873153ddf56d7d972225eb9ac439ed2850e9419`. Six named files are covered directly. The seventh is SHA256SUMS itself. Compare its digest independently before running the [operator README](../alpha.2-rc1/README.md).

The runtime ZIP and companion image came from the previously qualified PP-8 alpha.2 package. The ZIP contains the exact [build B receipt](build-b.json) for compiled source `d4fde0e943396200c9016bd74b8796e0a6ec9818`. Its inventory pins the companion image. The packaged host scripts and profile match trunk `b5731952cb8cf8b93739b66b52d4a131d982ead7`. This candidate adds the installer from that merged trunk, the README and the two-file fixture. Runtime version resolution uses the verified installer's symlink into versions/alpha.2.

## Reassemble or verify the handoff

Start in a checkout of this qualification revision. Set `pp8` to the verified alpha.2 package directory and `bundle` to a fresh destination on local APFS. Creating a new directory prevents mixing deliverables from different candidates.

```sh
set -eu
mkdir -m 700 "$bundle"
cp -c "$pp8/runtime.zip" "$pp8/rootfs.ext4" "$bundle/"
git show b5731952cb8cf8b93739b66b52d4a131d982ead7:release/install.py > "$bundle/install.py"
cp release/alpha.2-rc1/* "$bundle/"
LITEVM_CANDIDATE_DIR="$bundle" python3 -m unittest discover -s tests -p test_release_candidate.py -v
```

The delivered bundle is read-only inside a private directory. Pilot verification used a separate APFS copy and a fresh temporary home and prefix. Six candidate tests passed against both the stage and the copy, including the inventory, all ZIP bytes, build references and notice references. Eighteen installer regression tests passed. Presence checks cover shipped notice files. Redistribution and corresponding-source review remain open.

## Pilot results

One Apple Silicon Mac (Mac16,8), macOS 27.2 (26B5101f), APFS, Python 3.14.3. The trunk baseline used a fresh install made with the merged installer and PP-8 runtime before any tracked edits. The measurements time the CLI process from launch through exit, including host patch verification. Setup and independent replay are outside those timings. Each replay used a separate clone. All fixture runs exited zero, returned 207 bytes and produced patch SHA-256 `2d592091c45bdc0e51a9c7ee204f0c77b89d493172baed13bfe2ce5254779fe3` and Git tree `e6bbc143e8a213e2b437a090ea1e703a4cbe3827`.

| Pilot path | First run (s) | Subsequent runs (s) | Subsequent median (s) |
| --- | ---: | --- | ---: |
| Trunk before implementation | 0.370 | 0.356, 0.361, 0.357 | 0.357 |
| Trunk in alternating pairs | 0.355 | 0.374, 0.377, 0.376, 0.363, 0.374, 0.375 | 0.3745 |
| Candidate in alternating pairs | 0.369 | 0.381, 0.386, 0.370, 0.383, 0.373, 0.375 | 0.3780 |

The paired median increased by 0.9%. The README job took 0.369 s against its 120 s guest deadline. Its shell checks verified the incoming manifest, CLI path, version, unchanged source, independent replay, runtime removal and retained patch. The withdrawal rehearsal used the same removal procedure.

A guest deadline returned 124 and an explicit guest failure returned 23. Both left the requested patch path absent. Two concurrent jobs wrote distinct contents at the same path, overlapped for 2.431 s and independently replayed to their respective receipts. The source retained its original contents.

## Acceptance still required

A second developer must obtain the same bytes and trusted digest, follow the README unaided on a second supported Mac, record first and repeat timings, verify the replay and uninstall. Keep their transcript, receipt, patch and host details separate. No remote download has been exercised. Afif reviews the operator experience, independent verification at the branch head and merge separately. Public owner, license, notice and corresponding-source review, support and signing policy, destination and approval to publish the qualified bytes are pending.
