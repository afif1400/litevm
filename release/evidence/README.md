# R1 verification on Apple Silicon

The pilot control started at `6a6f8c50809d186a0880c4518885971813eccee6`. The implementation under test is `d4fde0e943396200c9016bd74b8796e0a6ec9818`. The evidence commit adds records and documentation. Both builds ran on one Mac with distinct checkouts, fresh target directories, empty temporary Cargo homes and fresh Linux builder containers. They shared the verified public archive cache, the content-addressed Docker layer store, Xcode and the installed Rust toolchain.

| Check | Observed result |
| --- | --- |
| Clean acquisition | A preliminary fresh checkout fetched all six archives into an empty cache and all 32 crates into an empty registry. The public Docker image was first pulled by arm64 manifest digest (293,316,379 compressed layer bytes). The timed preliminary build reused that image and spent 40.27 s on input acquisition. |
| Private bundle unavailable | Both final builds ran under a macOS sandbox profile denying reads of the pilot asset directory. A direct listing under that profile failed with “Operation not permitted”. The Linux filesystem builder received two public source archives, its build script and an empty output directory. It ran with networking disabled. |
| Changed download | Appending one byte to the real BusyBox APK produced a checksum error before out/ or target/ existed. The expected and actual hashes are in [the diagnostic](corrupt-input.txt). |
| Source unavailable | In a new checkout with the BusyBox APK absent and HTTPS routed to a closed localhost port, the builder reported the full pinned Alpine URL and curl exit 7. It left out/ and target/ absent and the valid cache and prior build usable. |
| Host and guest closure | Each build inspected all four host executables and all six library names with otool. The manifests retain every install name. Codesign verified the local bridge. The guest inventory records 205 dpkg binary/source versions, the separately installed Go toolchain, the Alpine initramfs inputs and the Rust agent. |
| Repeat build | All **16** immutable artifact SHA-256 values matched across the two builds, including the 1,207,959,552-byte ext4 file, both initramfs forms, guest agent, host formatter and signed bridge. Build A took 7.73 s for acquisition and 57.89 s for construction. Build B took 3.46 s and 56.80 s. Both reused the six verified archives. [Build A](build-a.json) · [Build B](build-b.json) |
| Offline boot and independent replay | For every run the guest saw only loopback in /proc/net/dev, UID 12345 and no Git remote. Git, Python and Go all ran. A separate fresh Git clone applied the emitted patch with `git apply --index`. Its tree matched the guest receipt and contained the expected file. [Returned patch](reference.patch) · [samples and command](paired-jobs.json) |
| Concurrent jobs | The normal smoke entry point passed on both builds. It ran concurrent success/failure jobs on separate writable disks, checked the binary/add/delete/symlink patch in a fresh clone, timed out another job and verified dirty-source isolation and cleanup. [Smoke output](smoke.txt) |
| Performance | One warm-up per configuration, then six interleaved pairs against the same nine-byte committed fixture. Median CLI start through verified patch publication was 0.3965 s on the pilot and 0.409 s on the candidate (+3.2%). Every sample completed inside the 120 s deadline. The images and guest tool versions differ. These timings describe this host and job. |
| Unit | The baseline discovered zero release-input cases. The implementation discovered and passed eight. All 16 locked Rust tests passed. |

The [build commands and diagnostics](commands.txt) include the actual command log and Rust test counts. The live evidence consists of machine-readable receipts, patch bytes and command results. The independent reviewer can repeat the checks at the delivered head. Separate-machine verification, independent reviewer screenshots and public distribution approval are outstanding.

## Re-run

Use a fresh checkout per build. On the pilot host, the sandbox check can be run with the following commands. Replace the placeholder path with the actual pilot asset directory. Place the profile outside the checkout.

```sh
cat > "$TMPDIR/litevm-deny.sb" <<'PROFILE'
(version 1)
(allow default)
(deny file-read* (subpath "/absolute/path/to/dev-assets-v1"))
PROFILE
sandbox-exec -f "$TMPDIR/litevm-deny.sb" ls /absolute/path/to/dev-assets-v1
sandbox-exec -f "$TMPDIR/litevm-deny.sb" python3 scripts/release_inputs.py build --cache "$CACHE"
python3 scripts/litevm_smoke.py
python3 -m unittest discover -s tests -p test_release_inputs.py
cargo test --locked
```

The first command under sandbox-exec should fail. Both builds must pass. Compare the immutable artifact maps with the command below.

```sh
python3 - "$BUILD_A/out/build-manifest.json" "$BUILD_B/out/build-manifest.json" <<'PY'
import json, sys
from pathlib import Path
a, b = [json.loads(Path(p).read_text())["artifacts"] for p in sys.argv[1:]]
if a != b:
    raise SystemExit("artifact mismatch")
print(len(a), "matching artifacts")
PY
```

For the paired comparison only, use `scripts/setup-local` in a separate checkout at the pilot baseline to create its own development seed. The release builder never reads from that checkout. Each qualifier run requires a new output directory. It saves the argv, stdout, stderr and patch bytes for each sample.

```sh
python3 release/qualify.py "$BASELINE_CHECKOUT" "$CANDIDATE_CHECKOUT" "$FRESH_RESULTS"
```
