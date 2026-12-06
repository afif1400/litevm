# LiteVM vs SmolVM benchmark

A timing of LiteVM and SmolVM on one Apple Silicon Mac. Both tools boot the same root filesystem, with the same CPU, memory, user, repo, commit and command. LiteVM is timed twice: with its warm VM pool off, which is the like-for-like comparison, and with the pool on, which is the default. Reproduce it with `bench/smolvm.sh`. Raw hyperfine output is in `bench/results/`.

## Machine

| | |
| --- | --- |
| Chip | Apple M4 Pro, 14 cores |
| RAM | 48 GiB |
| macOS | 27.2 (26B5101f) |
| LiteVM | `75e9533`, release build from `scripts/setup-local` |
| SmolVM | 1.39.4, from the official Homebrew tap `smol-machines/tap` |
| hyperfine | 2.0.0 |
| Guest root filesystem | LiteVM's local `rootfs.ext4` (Ubuntu 24.04, Python 3.12.3), sha256 `a2ba81c6…f3d2bd` |
| Date | 2026-12-06, 13:00 UTC (pool off) and 13:02 UTC (pool on) |
| Load average | 5.0 to 6.3 (other apps were running) |

## Settings

| | LiteVM | SmolVM |
| --- | --- | --- |
| vCPUs | 1 | 1 (`--cpus 1`) |
| Memory | 1 GiB (guest sees 992 MiB) | 1024 MiB (`--mem 1024`, guest sees 984 MiB) |
| Network | none; guest has only `lo` | `--net` not given, so outbound access is off; guest has `lo` and `dummy0` |
| User | uid 12345 | `--user 12345:12345` |
| Working directory | `/workspace/repo` | `/workspace/repo` (`-w`) |
| Root filesystem | `rootfs.ext4` as a block device | the same `rootfs.ext4`, unpacked with `debugfs rdump` and passed as `--image DIR/` |
| Warm pool | off (`LITEVM_POOL=0`) in one pass, default (3 ready VMs) in the other | none; a plain one-shot command in both passes |

## Workloads

Each workload ran 3 warm-up runs, then 20 measured runs per tool, through `hyperfine --shell=default`. Before timing, the script checks that both tools produce the same diff for the edit and that both report `25 passed` for the tests.

The script ran twice. Each pass times both tools:

```sh
LITEVM_POOL=0 OUT=bench/results/no-pool bench/smolvm.sh
OUT=bench/results/pool bench/smolvm.sh
```

1. **cold-start**: boot, run `true`, exit.
   - LiteVM: `litevm run --repo tiny --patch NEW -- true`.
   - SmolVM: `smolvm machine run … -v tiny:/workspace/repo -- true`.
2. **one-file-edit**: `sed -i s/hello/hello,world/ greet.py` on a one-file repo, with the change returned to the host.
   - LiteVM: `litevm run` through to the verified patch.
   - SmolVM: `git clone` of the same repo, `smolvm machine run` with the clone mounted read-write, then `git add -A && git diff --cached --binary` on the host.
3. **pytest**: 25 pytest tests on a small Python project. pytest 9.0.3 is copied into the repo because both guests are offline. The pipelines are the same as for one-file-edit.
4. **ten-fresh-vms**: workload 1 ten times in a row, with a new VM for each command.
5. **ten-in-one-vm**: one VM, ten commands. Each run times the whole cycle.
   - LiteVM: `create`, `start`, `exec -- true` ×10, `stop`, `delete`.
   - SmolVM: `machine create`, `start`, `exec -- true` ×10, `stop`, `delete -f`.

## Results

Wall-clock time, 20 measured runs each. p90 is nearest-rank. The last column is LiteVM's median divided by SmolVM's: below 1 means LiteVM is faster.

### Pool off (like-for-like)

| Workload | Tool | Median | p90 | Min | Max | LiteVM ÷ SmolVM |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| cold-start | LiteVM | 0.111 s | 0.115 s | 0.106 s | 0.119 s | |
| cold-start | SmolVM | 0.119 s | 0.122 s | 0.115 s | 0.124 s | **0.94** |
| one-file-edit | LiteVM | 0.121 s | 0.124 s | 0.108 s | 0.126 s | |
| one-file-edit | SmolVM | 0.172 s | 0.176 s | 0.164 s | 0.192 s | **0.70** |
| pytest | LiteVM | 0.434 s | 0.451 s | 0.425 s | 0.462 s | |
| pytest | SmolVM | 0.828 s | 0.875 s | 0.734 s | 0.910 s | **0.52** |
| ten-fresh-vms | LiteVM | 1.156 s | 1.173 s | 1.136 s | 1.183 s | |
| ten-fresh-vms | SmolVM | 1.257 s | 1.297 s | 1.231 s | 1.342 s | **0.92** |
| ten-in-one-vm | LiteVM | 0.243 s | 0.248 s | 0.230 s | 0.261 s | |
| ten-in-one-vm | SmolVM | 0.532 s | 0.545 s | 0.517 s | 0.549 s | **0.46** |

### Pool on (default)

| Workload | Tool | Median | p90 | Min | Max | LiteVM ÷ SmolVM |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| cold-start | LiteVM | 0.039 s | 0.041 s | 0.038 s | 0.042 s | |
| cold-start | SmolVM | 0.119 s | 0.125 s | 0.116 s | 0.144 s | **0.33** |
| one-file-edit | LiteVM | 0.046 s | 0.048 s | 0.044 s | 0.049 s | |
| one-file-edit | SmolVM | 0.173 s | 0.175 s | 0.165 s | 0.180 s | **0.26** |
| pytest | LiteVM | 0.420 s | 0.431 s | 0.412 s | 0.437 s | |
| pytest | SmolVM | 0.822 s | 0.918 s | 0.658 s | 0.934 s | **0.51** |
| ten-fresh-vms | LiteVM | 0.407 s | 0.413 s | 0.389 s | 0.415 s | |
| ten-fresh-vms | SmolVM | 1.290 s | 1.319 s | 1.231 s | 1.342 s | **0.32** |
| ten-in-one-vm | LiteVM | 0.247 s | 0.264 s | 0.231 s | 0.273 s | |
| ten-in-one-vm | SmolVM | 0.584 s | 0.639 s | 0.529 s | 0.656 s | **0.42** |

### LiteVM before and after the speed work

LiteVM medians. "Before" is `81ad71a`, measured with the same script on 2026-12-05 (`bench/results/before/`). The speed work is [#6](https://github.com/afif1400/litevm/pull/6).

| Workload | Before | Pool off | Pool on | Before ÷ pool off | Before ÷ pool on |
| --- | ---: | ---: | ---: | ---: | ---: |
| cold-start | 0.395 s | 0.111 s | 0.039 s | 3.6 | 10.2 |
| one-file-edit | 0.412 s | 0.121 s | 0.046 s | 3.4 | 9.0 |
| pytest | 0.967 s | 0.434 s | 0.420 s | 2.2 | 2.3 |
| ten-fresh-vms | 3.886 s | 1.156 s | 0.407 s | 3.4 | 9.5 |
| ten-in-one-vm | 0.326 s | 0.243 s | 0.247 s | 1.3 | 1.3 |

### What the numbers say

- **Pool off: LiteVM has the lower median on all five workloads.** SmolVM takes 1.42× as long on the one-file edit, 1.91× on the pytest run and 2.19× on ten commands in one VM. On the bare cold start and on ten fresh VMs the gap is 7% and 9%, and the two tools' ranges overlap on the cold start.
- **Pool on: one-shot jobs with nothing to compute take 0.04 to 0.05 s.** SmolVM takes 3.0× to 3.8× as long on cold start, one-file edit and ten fresh VMs. This is not a like-for-like row; see the first caveat.
- **The pool barely changes the pytest run.** It saved 0.014 s there, against about 0.07 s on the other one-shot workloads. The reason was not investigated.
- **The pool does not apply to named workspaces.** ten-in-one-vm is the same in both passes (0.243 s and 0.247 s).

## Caveats

- **The pool-on rows are not like-for-like.** With the pool on, a background process boots VMs ahead of time, so the boot happens before the timer starts and its CPU time is not counted. Each job still gets a VM no other job has used. SmolVM ran as a plain one-shot command in both passes. The runs were back to back, so a ready VM was always waiting. A run that finds no pool boots its own VM and starts the pool, and the pool exits after 30 s without a job. That first-run cost was not measured separately.
- **LiteVM `run` does extra work that SmolVM has no equivalent for.** Every `litevm run` row includes a Git snapshot of the commit, transfer over vsock, a tree hash in the guest and host-side verification of the patch. LiteVM has no bare "boot and run" one-shot command, so cold-start uses `litevm run -- true`.
- **The SmolVM job pipeline is ours.** SmolVM has no verified-patch feature. The SmolVM rows for edit and pytest time a host `git clone`, the run with that clone mounted read-write, and a host `git diff`. SmolVM's changes land straight in the host clone, so no separate check exists.
- **Same files, different kernels and delivery.** Both boot the same filesystem contents, but LiteVM uses its own kernel (6.12.28, from Kata) on an ext4 block device. SmolVM uses its bundled kernel (6.18.60) and serves the unpacked directory over virtiofs. Unpacking as a normal user drops file ownership: inside SmolVM, system files show uid 501 instead of 0. The guest init and agent also differ.
- **SmolVM's registry check is excluded.** With a registry image instead of a local directory, SmolVM checks the registry on every run by default. In three earlier runs that took 1.23–1.36 s for `true`, against 0.17 s with `--seed-digest-ttl`. A local directory needs no registry, so the table excludes that cost.
- **The network setup differs.** Neither guest has outbound network, but SmolVM's has a `dummy0` interface and LiteVM's has only loopback.
- **Memory is not compared.** hyperfine sees the SmolVM client process (about 17 MiB) but not its VM, so its memory column would be misleading. The memory held by LiteVM's idle pool VMs was not measured.
- **The tools were not interleaved.** hyperfine runs all LiteVM runs for a workload, then all SmolVM runs. The Mac was not idle, with a load average of 5.0 to 6.3 on 14 cores. SmolVM's ten-in-one-vm median moved from 0.532 s to 0.584 s between the two passes, two minutes apart, which shows the size of the run-to-run noise.
- **One LiteVM failure in an earlier attempt.** On `81ad71a`, in the first full attempt, one LiteVM one-file-edit run (iteration 3) exited 1, and its error was not captured. Afterwards, 99 repeat runs, 30 of them right after bursts of SmolVM runs, had no failures. The cause is unknown. hyperfine stops at a failed run, and both passes on `75e9533` completed.
- **One machine.** Each figure comes from 20 runs on one Mac. The "before" column was measured a day earlier than the other two.
- **The guest image is not the release image.** It is the local development root filesystem (Ubuntu 24.04), not the Debian-based image the release recipe builds.
- **Local paths are replaced in the raw files.** In the `command` strings of the JSON files, the checkout path reads `$LITEVM_ROOT` and the temporary work directory reads `$WORK`. The timings are untouched.

## Earlier claims

- **0.36 to 0.38 s launch to verified patch** (`README.md` before [#6](https://github.com/afif1400/litevm/pull/6)). The one-file-edit median was 0.412 s on `81ad71a` in this benchmark. On `75e9533` it is 0.121 s with the pool off and 0.046 s with it on, and the README now quotes those two figures.
- **1.70× faster than SmolVM** (`docs/ROADMAP.md`). This came from a research harness timing an early prototype on a prepared Go workload against SmolVM 1.37.7, and was the best of four runs (1.70, 1.23, 1.24, 1.05). It is a different workload from the ones here. On `81ad71a`, SmolVM 1.39.4 was 1.17× to 3.23× faster than LiteVM on the one-shot workloads. On `75e9533` with the pool off, LiteVM has the lower median on all five workloads, by 7% to 2.19×.
