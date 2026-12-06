#!/bin/bash
# Like-for-like benchmark of LiteVM against SmolVM on one Apple Silicon Mac.
# Method, results and caveats: BENCHMARK.md.
#
# Usage: bench/smolvm.sh            (3 warm-up + 20 measured runs per workload)
#   LITEVM_ROOT  checkout holding target/release/litevm and out/ (default: this checkout)
#   WARMUP, RUNS hyperfine warm-up and measured runs (default 3 and 20)
#   OUT          where raw JSON and the summary go (default: bench/results)
#   LITEVM_POOL  set to 0 to time LiteVM without its warm VM pool
# Needs: hyperfine, smolvm, git, python3 with pytest installed (copied into the
# test project so neither guest needs network), and debugfs from e2fsprogs.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
LITEVM_ROOT=$(cd "${LITEVM_ROOT:-$root}" && pwd)
WARMUP=${WARMUP:-3}
RUNS=${RUNS:-20}
OUT=${OUT:-$here/results}
DEBUGFS=${DEBUGFS:-/opt/homebrew/opt/e2fsprogs/sbin/debugfs}

litevm=$LITEVM_ROOT/target/release/litevm
seed=$LITEVM_ROOT/out/litevm-seed
ext4=$(readlink -f "$LITEVM_ROOT/out/image/rootfs.ext4")
for tool in hyperfine smolvm git python3 "$DEBUGFS" "$litevm"; do
    command -v "$tool" > /dev/null || { echo "missing: $tool" >&2; exit 1; }
done
test -d "$seed" || { echo "missing seed: $seed (run scripts/setup-local)" >&2; exit 1; }

work=$(mktemp -d "${TMPDIR:-/tmp}/litevm-bench.XXXXXX")
mkdir -p "$OUT"
echo "work dir: $work"

# --- Same guest files for both tools -------------------------------------
# SmolVM boots an unpacked copy of the exact ext4 root filesystem LiteVM boots.
mkdir "$work/rootfs"
"$DEBUGFS" -R "rdump / $work/rootfs" "$ext4" 2> /dev/null || true
test -x "$work/rootfs/usr/bin/python3" || { echo "rootfs unpack failed" >&2; exit 1; }

commit_repo() {
    git -C "$1" init -q
    git -C "$1" add -A
    git -C "$1" -c user.name=bench -c user.email=bench@example.invalid \
        commit -q -m fixture --date=2026-01-01T00:00:00Z
}

# Tiny repo for the cold start, the one-file edit and the ten-command runs.
mkdir "$work/tiny"
printf 'def greet():\n    return "hello"\n' > "$work/tiny/greet.py"
commit_repo "$work/tiny"

# Small real pytest suite. pytest is copied in because both guests are offline.
mkdir -p "$work/pyproj/tests" "$work/pyproj/vendor"
site=$(python3 -c 'import os, pytest; print(os.path.dirname(os.path.dirname(pytest.__file__)))')
for pkg in pytest _pytest pluggy iniconfig packaging pygments py.py; do
    rsync -a --exclude __pycache__ "$site/$pkg" "$work/pyproj/vendor/"
done
cat > "$work/pyproj/calc.py" << 'EOF'
def add(a, b):
    return a + b


def fib(n):
    a, b = 0, 1
    for _ in range(n):
        a, b = b, a + b
    return a
EOF
cat > "$work/pyproj/tests/test_calc.py" << 'EOF'
import pytest

from calc import add, fib


@pytest.mark.parametrize("a,b", [(i, i * 2) for i in range(20)])
def test_add(a, b):
    assert add(a, b) == a + b


@pytest.mark.parametrize("n,want", [(0, 0), (1, 1), (2, 1), (10, 55), (20, 6765)])
def test_fib(n, want):
    assert fib(n) == want
EOF
commit_repo "$work/pyproj"

# --- Commands ---------------------------------------------------------------
# Both tools: 1 vCPU, 1024 MiB, no network, uid 12345, repo at /workspace/repo.
EDIT='sed -i s/hello/hello,world/ greet.py'
TEST='env PYTHONPATH=.:vendor PYTHONDONTWRITEBYTECODE=1 python3 -m pytest -q -p no:cacheprovider tests'
SMOL="smolvm machine run --cpus 1 --mem 1024 --image $work/rootfs/ --user 12345:12345 -w /workspace/repo"

# LiteVM: one-shot job from a commit to a verified patch.
lite() {  # lite REPO CMD [PATCH]; each timed run publishes to a new patch path
    echo "$litevm run --seed $seed --repo $work/$1 --patch ${3:-\"\$(mktemp -u $work/p.XXXXXX)\"} -- $2 2>> $work/litevm.stderr"
}

# SmolVM: the closest equivalent job. Fresh clone of the same commit, mounted
# read-write, then the change is read back on the host as a binary diff.
cat > "$work/smol-job" << EOF
#!/bin/bash
set -euo pipefail
d=\$(mktemp -d $work/s.XXXXXX)
git clone -q "$work/\$1" "\$d/repo"
shift
$SMOL -v "\$d/repo:/workspace/repo" -- "\$@"
git -C "\$d/repo" add -A
git -C "\$d/repo" diff --cached --binary > "\$d/patch"
EOF
chmod +x "$work/smol-job"

# Ten commands in one VM: create, start, ten execs, stop, delete.
export LITEVM_WORKSPACES=$work/workspaces
mkdir "$LITEVM_WORKSPACES"
cat > "$work/lite-ten" << EOF
#!/bin/bash
set -euo pipefail
n=b\$(od -An -N4 -tx4 /dev/urandom | tr -d ' ')
$litevm create "\$n" --seed $seed > /dev/null
$litevm start "\$n" > /dev/null
for i in 1 2 3 4 5 6 7 8 9 10; do $litevm exec "\$n" -- true; done
$litevm stop "\$n" > /dev/null
$litevm delete "\$n" > /dev/null
EOF
cat > "$work/smol-ten" << EOF
#!/bin/bash
set -euo pipefail
n=b\$(od -An -N4 -tx4 /dev/urandom | tr -d ' ')
smolvm machine create --name "\$n" --image $work/rootfs/ --cpus 1 --mem 1024 > /dev/null
smolvm machine start --name "\$n" > /dev/null
for i in 1 2 3 4 5 6 7 8 9 10; do smolvm machine exec --name "\$n" --user 12345:12345 -- true; done
smolvm machine stop --name "\$n" > /dev/null
smolvm machine delete --name "\$n" -f > /dev/null
EOF
chmod +x "$work/lite-ten" "$work/smol-ten"

# --- Check both tools do the same work before timing anything ---------------
echo "checking outputs..."
eval "$(lite tiny "$EDIT" "$work/check.patch")" > /dev/null
"$work/smol-job" tiny $EDIT
smol_patch=$(ls -t "$work"/s.*/patch | head -1)
grep -q '^+    return "hello,world"$' "$work/check.patch"
diff <(grep '^[-+] ' "$work/check.patch") <(grep '^[-+] ' "$smol_patch")
eval "$(lite pyproj "$TEST" "$work/check-test.patch")" > /dev/null  # guest output goes to litevm.stderr
grep -q "25 passed" "$work/litevm.stderr"
test ! -s "$work/check-test.patch"
smol_out=$("$work/smol-job" pyproj $TEST 2>&1)
grep -q '25 passed' <<< "$smol_out"
echo "both tools produce the same edit and pass the same 25 tests"

# --- Timed runs -------------------------------------------------------------
{
    echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "chip: $(sysctl -n machdep.cpu.brand_string), $(sysctl -n hw.ncpu) cores"
    echo "ram: $(( $(sysctl -n hw.memsize) / 1073741824 )) GiB"
    echo "macos: $(sw_vers -productVersion) ($(sw_vers -buildVersion))"
    echo "litevm: $(git -C "$LITEVM_ROOT" rev-parse --short HEAD)"
    echo "smolvm: $(smolvm --version)"
    echo "hyperfine: $(hyperfine --version)"
    echo "guest rootfs sha256: $(shasum -a 256 "$ext4" | cut -d' ' -f1)"
    echo "load before: $(sysctl -n vm.loadavg)"
} > "$OUT/machine.txt"

hf() {  # hf NAME LITEVM_CMD SMOLVM_CMD
    hyperfine --shell=default --warmup "$WARMUP" --runs "$RUNS" --export-json "$OUT/$1.json" \
        -n litevm "$2" -n smolvm "$3"
}
hf cold-start "$(lite tiny true)" "$SMOL -v $work/tiny:/workspace/repo -- true"
hf one-file-edit "$(lite tiny "$EDIT")" "$work/smol-job tiny $EDIT"
hf pytest "$(lite pyproj "$TEST")" "$work/smol-job pyproj $TEST"
hf ten-fresh-vms "for i in 1 2 3 4 5 6 7 8 9 10; do $(lite tiny true); done" \
    "for i in 1 2 3 4 5 6 7 8 9 10; do $SMOL -v $work/tiny:/workspace/repo -- true; done"
hf ten-in-one-vm "$work/lite-ten" "$work/smol-ten"

echo "load after: $(sysctl -n vm.loadavg)" >> "$OUT/machine.txt"

# --- Summary: median, p90, min, max per workload ----------------------------
python3 - "$OUT" > "$OUT/summary.md" << 'EOF'
import json, math, statistics, sys
out = sys.argv[1]
print("| Workload | Tool | Median | p90 | Min | Max | Runs | LiteVM/SmolVM (median) |")
print("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |")
for name in ["cold-start", "one-file-edit", "pytest", "ten-fresh-vms", "ten-in-one-vm"]:
    medians = {}
    for r in json.load(open(f"{out}/{name}.json"))["results"]:
        t = sorted(m["time_wall_clock"]["value"] for m in r["measurements"])
        p90 = t[math.ceil(0.9 * len(t)) - 1]  # nearest rank
        medians[r["name"]] = med = statistics.median(t)
        cells = [f"{x:.3f} s" for x in (med, p90, t[0], t[-1])]
        ratio = f"{medians['litevm'] / med:.2f}" if r["name"] == "smolvm" else ""
        print(f"| {name} | {r['name']} | " + " | ".join(cells) + f" | {len(t)} | {ratio} |")
EOF
cat "$OUT/summary.md"
echo "raw results: $OUT (work dir $work is left for inspection)"
