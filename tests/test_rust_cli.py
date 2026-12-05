"""Compare the compiled Rust CLI with the Python baseline and wrapper, including interruption cleanup."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
RUST_CLI = ROOT / "target/release/litevm"
SCRIPT_CLI = ROOT / "scripts/litevm"
DEFAULT_SEED = ROOT / "out/litevm-seed"
IMAGES_DIR = ROOT / "out/image"
SANDBOX_BIN = ROOT / "target/release/sandbox"
KRUN_BRIDGE = ROOT / "target/release/krun-bridge"

SEATBELT_DENY_PYTHON = (
    '(version 1)(allow default)'
    '(deny process-exec (regex #"/(python[0-9.]*|Python)$"))'
)


def make_fixture_repo(path: Path) -> str:
    path.mkdir()

    def git(*args):
        return subprocess.check_output(["git", "-C", path, *args])

    git("init", "-q", "--template=", "--object-format=sha1")
    (path / "old.txt").write_text("committed\n")
    (path / "delete-me").touch()
    git("add", ".")
    git("-c", "user.name=test", "-c", "user.email=test@local", "commit", "-qm", "base")
    (path / "old.txt").write_text("private unstaged change\n")
    (path / "private.txt").write_text("local only")
    return git("rev-parse", "HEAD").decode().strip()


def make_no_python_env(root: Path):
    """Build a minimal PATH containing only git/mke2fs plus poisoned python shims."""
    bindir = root / "no-python-bin"
    bindir.mkdir()
    marker = root / "python-invoked.marker"
    for tool in ("git", "mke2fs"):
        found = shutil.which(tool)
        assert found, f"{tool} must be on PATH for tests"
        os.symlink(found, bindir / tool)
    for py in ("python", "python3", "python3.11", "python3.12", "python3.13", "python3.14"):
        shim = bindir / py
        shim.write_text(
            "#!/bin/sh\n"
            f'echo "$0 $@" >> "{marker}"\n'
            'echo "poisoned host python shim invoked" >&2\n'
            "exit 99\n"
        )
        shim.chmod(0o755)
    env = {
        "PATH": str(bindir),
        "HOME": str(root),
        "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
    }
    return env, marker


class RustCliTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def _machine_processes_for(self, work: Path):
        ps = subprocess.check_output(["/bin/ps", "-axo", "pid,pgid,command"]).decode(errors="replace")
        needle = f"/{work.name}/"
        return [
            line.strip()
            for line in ps.splitlines()
            if needle in line and ("machine-start" in line or "krun-bridge" in line)
        ]

    def _baseline_cli(self):
        baseline_commit = "661cf34f905cdbe5132d09aaba25cccd3b91d775"
        check = subprocess.run(
            ["git", "-C", ROOT, "cat-file", "-e", f"{baseline_commit}:scripts/litevm"],
            capture_output=True,
        )
        if check.returncode != 0:
            self.skipTest("baseline commit not available in this checkout")
        base_dir = self.root / "baseline-checkout"
        if not (base_dir / "scripts/litevm").exists():
            (base_dir / "scripts").mkdir(parents=True, exist_ok=True)
            for name in ("litevm", "offline_profile.py", "named_workspace.py", "session_jobs.py", "session_store.py"):
                content = subprocess.check_output(
                    ["git", "-C", ROOT, "show", f"{baseline_commit}:scripts/{name}"]
                )
                dst = base_dir / "scripts" / name
                dst.write_bytes(content)
                if name == "litevm":
                    dst.chmod(0o755)
            os.symlink(ROOT / "target", base_dir / "target")
            os.symlink(ROOT / "out", base_dir / "out")
        return base_dir / "scripts/litevm"

    def test_sigint_cleanup_baseline_parity_startup_and_sibling_isolation(self):
        baseline_cli = self._baseline_cli()
        no_py_env, _marker = make_no_python_env(self.root)
        repo = self.root / "repo"
        make_fixture_repo(repo)
        before_guests = set(Path("/tmp").glob("agent-vm-*"))

        def run_sigint_case(label, cli, *, send_to_pgrp, no_python=False):
            before = set(Path("/tmp").glob("agent-vm-*"))
            patch = self.root / f"{label}.patch"
            err_file = self.root / f"{label}.stderr"
            out_file = self.root / f"{label}.stdout"
            cmd = [
                *(["/usr/bin/sandbox-exec", "-p", SEATBELT_DENY_PYTHON] if no_python else []),
                str(cli),
                "run",
                "--repo",
                str(repo),
                "--timeout",
                "40",
                "--patch",
                str(patch),
                "--",
                "sh",
                "-ec",
                "printf 'interrupt-ready\\n' >&2; sleep 30",
            ]
            with out_file.open("wb") as out, err_file.open("wb") as err:
                proc = subprocess.Popen(
                    cmd,
                    env=no_py_env if no_python else None,
                    stdout=out,
                    stderr=err,
                    start_new_session=True,
                )
                owned = None
                try:
                    deadline = time.monotonic() + 15
                    while b"interrupt-ready" not in err_file.read_bytes():
                        self.assertIsNone(proc.poll(), err_file.read_bytes().decode(errors="replace"))
                        self.assertLess(time.monotonic(), deadline, "guest did not become ready")
                        time.sleep(0.05)
                    new_dirs = set(Path("/tmp").glob("agent-vm-*")) - before
                    self.assertEqual(len(new_dirs), 1)
                    owned = next(iter(new_dirs))
                    if send_to_pgrp:
                        os.killpg(proc.pid, signal.SIGINT)
                    else:
                        proc.send_signal(signal.SIGINT)
                    rc = proc.wait(timeout=15)
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
            self.assertEqual(rc, -signal.SIGINT, f"{label} expected -SIGINT, got {rc}")
            self.assertEqual(out_file.read_bytes(), b"")
            self.assertFalse(patch.exists(), f"{label} published unintended patch")
            self.assertFalse(owned.exists(), f"{label} leaked temp workspace {owned}")
            self.assertFalse((owned / "socket").exists(), f"{label} leaked socket")
            self.assertEqual(self._machine_processes_for(owned), [], f"{label} leaked machine processes")

        # 1. Interactive Ctrl+C (pgrp SIGINT) matches Python baseline termination & cleanup.
        run_sigint_case("baseline-pgrp", baseline_cli, send_to_pgrp=True, no_python=False)
        run_sigint_case("rust-pgrp", RUST_CLI, send_to_pgrp=True, no_python=True)

        # 2. Direct SIGINT to client process only (not process group) on native binary and wrapper.
        run_sigint_case("rust-direct", RUST_CLI, send_to_pgrp=False, no_python=True)
        run_sigint_case("wrapper-direct", SCRIPT_CLI, send_to_pgrp=False, no_python=False)

        # 3. SIGINT during startup (as soon as disposable workdir appears, before guest readiness).
        startup_before = set(Path("/tmp").glob("agent-vm-*"))
        startup_patch = self.root / "startup-sigint.patch"
        startup_proc = subprocess.Popen(
            [
                "/usr/bin/sandbox-exec",
                "-p",
                SEATBELT_DENY_PYTHON,
                str(RUST_CLI),
                "run",
                "--repo",
                str(repo),
                "--timeout",
                "40",
                "--patch",
                str(startup_patch),
                "--",
                "sh",
                "-ec",
                "sleep 30",
            ],
            env=no_py_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        startup_owned = None
        try:
            deadline = time.monotonic() + 15
            while not (set(Path("/tmp").glob("agent-vm-*")) - startup_before):
                self.assertIsNone(startup_proc.poll())
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.01)
            startup_owned = next(iter(set(Path("/tmp").glob("agent-vm-*")) - startup_before))
            # Wait briefly until machine-start has spawned or socket appears, then interrupt.
            os.killpg(startup_proc.pid, signal.SIGINT)
            startup_rc = startup_proc.wait(timeout=15)
        finally:
            if startup_proc.poll() is None:
                startup_proc.kill()
                startup_proc.wait()
            startup_proc.stdout.close()
            startup_proc.stderr.close()
        self.assertEqual(startup_rc, -signal.SIGINT)
        self.assertFalse(startup_patch.exists())
        self.assertFalse(startup_owned.exists())
        self.assertEqual(self._machine_processes_for(startup_owned), [])

        # 4. Sibling isolation: interrupting one real VM must leave a concurrent sibling intact.
        iso_before = set(Path("/tmp").glob("agent-vm-*"))
        sib_patch = self.root / "sibling.patch"
        vic_patch = self.root / "victim.patch"
        sib_out = self.root / "sibling.stdout"
        sib_err = self.root / "sibling.stderr"
        vic_out = self.root / "victim.stdout"
        vic_err = self.root / "victim.stderr"

        with (
            sib_out.open("wb") as so,
            sib_err.open("wb") as se,
            vic_out.open("wb") as vo,
            vic_err.open("wb") as ve,
        ):
            sibling = subprocess.Popen(
                [
                    str(RUST_CLI),
                    "run",
                    "--repo",
                    str(repo),
                    "--timeout",
                    "40",
                    "--patch",
                    str(sib_patch),
                    "--",
                    "sh",
                    "-ec",
                    "printf 'sibling-ready\\n' >&2; sleep 2; echo sibling-ok > old.txt",
                ],
                stdout=so,
                stderr=se,
                start_new_session=True,
            )
            victim = subprocess.Popen(
                [
                    str(RUST_CLI),
                    "run",
                    "--repo",
                    str(repo),
                    "--timeout",
                    "40",
                    "--patch",
                    str(vic_patch),
                    "--",
                    "sh",
                    "-ec",
                    "printf 'victim-ready\\n' >&2; sleep 30",
                ],
                stdout=vo,
                stderr=ve,
                start_new_session=True,
            )
            try:
                deadline = time.monotonic() + 20
                while (
                    b"sibling-ready" not in sib_err.read_bytes()
                    or b"victim-ready" not in vic_err.read_bytes()
                ):
                    self.assertIsNone(sibling.poll(), sib_err.read_bytes().decode(errors="replace"))
                    self.assertIsNone(victim.poll(), vic_err.read_bytes().decode(errors="replace"))
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.05)
                active = set(Path("/tmp").glob("agent-vm-*")) - iso_before
                self.assertEqual(len(active), 2)
                os.killpg(victim.pid, signal.SIGINT)
                vic_rc = victim.wait(timeout=15)
                sib_rc = sibling.wait(timeout=30)
            finally:
                for p in (victim, sibling):
                    if p.poll() is None:
                        p.kill()
                        p.wait()

        self.assertEqual(vic_rc, -signal.SIGINT)
        self.assertEqual(vic_out.read_bytes(), b"")
        self.assertFalse(vic_patch.exists())
        self.assertEqual(sib_rc, 0, sib_err.read_bytes().decode(errors="replace"))
        self.assertTrue(sib_patch.is_file())
        sib_rec = json.loads(sib_out.read_bytes())
        self.assertGreater(sib_rec["bytes"], 0)
        self.assertFalse(set(Path("/tmp").glob("agent-vm-*")) - before_guests)
        for work in active:
            self.assertEqual(self._machine_processes_for(work), [])

    def test_parity_against_master_python_baseline(self):
        baseline_cli = self._baseline_cli()

        repo = self.root / "parity-repo"
        make_fixture_repo(repo)
        before_guests = set(Path("/tmp").glob("agent-vm-*"))

        edit_script = (
            "echo parity-edit > old.txt\n"
            "rm delete-me\n"
            "printf '\\000\\377\\042' > bin.dat\n"
            "ln -s old.txt link.txt\n"
        )

        # Compare prepare JSON fields
        py_seed = self.root / "py-seed"
        rs_seed = self.root / "rs-seed"
        py_prep = subprocess.run(
            [str(baseline_cli), "prepare", "--images", str(IMAGES_DIR), "--seed", str(py_seed)],
            capture_output=True,
            timeout=120,
        )
        rs_prep = subprocess.run(
            [str(RUST_CLI), "prepare", "--images", str(IMAGES_DIR), "--seed", str(rs_seed)],
            capture_output=True,
            timeout=120,
        )
        self.assertEqual(py_prep.returncode, 0, py_prep.stderr)
        self.assertEqual(rs_prep.returncode, 0, rs_prep.stderr)
        self.assertEqual(set(json.loads(py_prep.stdout)), set(json.loads(rs_prep.stdout)))
        self.assertEqual(json.loads(rs_prep.stdout), {"seed": str(rs_seed.resolve())})

        def run_case(cli, seed, patch, script, timeout=20):
            return subprocess.run(
                [
                    str(cli),
                    "run",
                    "--seed",
                    str(seed),
                    "--repo",
                    str(repo),
                    "--rev",
                    "HEAD",
                    "--timeout",
                    str(timeout),
                    "--patch",
                    str(patch),
                    "--",
                    "sh",
                    "-ec",
                    script,
                ],
                capture_output=True,
                timeout=60,
            )

        # Compare success (edit)
        py_edit_p, rs_edit_p = self.root / "py-edit.patch", self.root / "rs-edit.patch"
        py_edit = run_case(baseline_cli, py_seed, py_edit_p, edit_script)
        rs_edit = run_case(RUST_CLI, rs_seed, rs_edit_p, edit_script)
        self.assertEqual(py_edit.returncode, 0, py_edit.stderr)
        self.assertEqual(rs_edit.returncode, 0, rs_edit.stderr)
        py_j, rs_j = json.loads(py_edit.stdout), json.loads(rs_edit.stdout)
        self.assertEqual(set(py_j), set(rs_j))
        for k in ("commit", "tree", "sha256", "bytes"):
            self.assertEqual(py_j[k], rs_j[k], f"field {k} diverged")
        self.assertEqual(py_edit_p.read_bytes(), rs_edit_p.read_bytes())

        # Compare unchanged/empty patch
        py_emp_p, rs_emp_p = self.root / "py-empty.patch", self.root / "rs-empty.patch"
        py_emp = run_case(baseline_cli, py_seed, py_emp_p, "true")
        rs_emp = run_case(RUST_CLI, rs_seed, rs_emp_p, "true")
        self.assertEqual(py_emp.returncode, rs_emp.returncode)
        py_ej, rs_ej = json.loads(py_emp.stdout), json.loads(rs_emp.stdout)
        for k in ("commit", "tree", "sha256", "bytes"):
            self.assertEqual(py_ej[k], rs_ej[k])

        # Compare failure exit code & no patch
        py_fail = run_case(baseline_cli, py_seed, self.root / "py-fail.patch", "echo err >&2; exit 37")
        rs_fail = run_case(RUST_CLI, rs_seed, self.root / "rs-fail.patch", "echo err >&2; exit 37")
        self.assertEqual(py_fail.returncode, 37)
        self.assertEqual(rs_fail.returncode, 37)
        self.assertEqual(py_fail.stdout, rs_fail.stdout)
        self.assertIn(b"err", rs_fail.stderr)
        self.assertFalse((self.root / "rs-fail.patch").exists())

        # Compare timeout exit code 124 & no patch
        py_to = run_case(baseline_cli, py_seed, self.root / "py-to.patch", "sleep 30", timeout=1)
        rs_to = run_case(RUST_CLI, rs_seed, self.root / "rs-to.patch", "sleep 30", timeout=1)
        self.assertEqual(py_to.returncode, 124)
        self.assertEqual(rs_to.returncode, 124)
        self.assertEqual(py_to.stdout, rs_to.stdout)
        self.assertFalse((self.root / "rs-to.patch").exists())

        # Compare no-overwrite
        py_ov = run_case(baseline_cli, py_seed, py_edit_p, "true")
        rs_ov = run_case(RUST_CLI, rs_seed, rs_edit_p, "true")
        self.assertEqual(py_ov.returncode, 1)
        self.assertEqual(rs_ov.returncode, 1)
        self.assertEqual(py_edit_p.read_bytes(), rs_edit_p.read_bytes())

        self.assertFalse(set(Path("/tmp").glob("agent-vm-*")) - before_guests)

    def test_argparse_parity_against_master_baseline_and_wrapper(self):
        baseline_cli = self._baseline_cli()
        no_py_env, _marker = make_no_python_env(self.root)
        repo = self.root / "argparse-repo"
        make_fixture_repo(repo)
        before_guests = set(Path("/tmp").glob("agent-vm-*"))

        def invoke(cli, argv, *, cwd, no_python=False):
            cmd = [
                *(["/usr/bin/sandbox-exec", "-p", SEATBELT_DENY_PYTHON] if no_python else []),
                str(cli),
                *argv,
            ]
            return subprocess.run(
                cmd,
                cwd=cwd,
                env=no_py_env if no_python else None,
                capture_output=True,
                timeout=60,
            )

        targets = [
            ("baseline", baseline_cli, False),
            ("rust", RUST_CLI, True),
            ("wrapper", SCRIPT_CLI, False),
        ]

        # 1. Error/help parity cases where no file may be created in cwd.
        parity_cases = [
            ("top-help-abbrev", ["--h"], 0),
            ("prep-help-abbrev", ["prepare", "--h"], 0),
            ("run-help-abbrev", ["run", "--h"], 0),
            ("top-help-attached", ["--help=1"], 2),
            ("run-help-attached", ["run", "--help=1"], 2),
            ("missing-patch-help", ["run", "--repo", str(repo), "--patch", "--help", "--", "true"], 2),
            ("missing-patch-short-h", ["run", "--repo", str(repo), "--patch", "-h", "--", "true"], 2),
            ("missing-patch-dashdash", ["run", "--repo", str(repo), "--patch", "--", "true"], 2),
            ("missing-patch-optlike", ["run", "--repo", str(repo), "--patch", "-x", "--", "true"], 2),
            ("missing-patch-ambig", ["run", "--repo", str(repo), "--patch", "--r", "--", "true"], 2),
            ("missing-images-help", ["prepare", "--images", "--help"], 2),
            ("missing-images-seed", ["prepare", "--images", "--seed", str(DEFAULT_SEED)], 2),
            ("ambig-r", ["run", "--r", str(repo), "--patch", "out.patch", "--", "true"], 2),
            ("ambig-re", ["run", "--re", str(repo), "--patch", "out.patch", "--", "true"], 2),
            ("ambig-re-eq", ["run", f"--re={repo}", "--patch=out.patch", "--", "true"], 2),
            ("ambig-eq", ["run", "--repo", str(repo), "--patch", "out.patch", "--="], 2),
            ("timeout-optlike", ["run", "--repo", str(repo), "--patch", "out.patch", "--timeout", "-abc", "--", "true"], 2),
            ("timeout-float", ["run", "--repo", str(repo), "--patch", "out.patch", "--timeout", "-1.5", "--", "true"], 2),
            ("timeout-neg", ["run", "--repo", str(repo), "--patch", "out.patch", "--timeout", "-1", "--", "true"], 1),
            ("timeout-neg-eq", ["run", "--repo", str(repo), "--patch", "out.patch", "--timeout=-1", "--", "true"], 1),
            ("rev-optlike", ["run", "--repo", str(repo), "--patch", "out.patch", "--rev", "-foo", "--", "true"], 2),
            ("rev-attached-missing-commit", ["run", "--repo", str(repo), "--patch", "out.patch", "--rev=-foo", "--", "true"], 1),
            ("prep-trailing-dashdash", ["prepare", "--images", str(IMAGES_DIR), "--"], 2),
            ("run-dashdash-before-opts", ["run", "--repo", str(repo), "--", "--patch", "out.patch", "true"], 2),
            ("top-dashdash-help", ["--", "--help"], 2),
            ("run-unknown-before-help", ["run", "--unknown", "-h"], 0),
            ("run-ambig-before-help", ["run", "--r", "--help"], 2),
        ]

        for case_name, argv, expected_rc in parity_cases:
            for label, cli, no_py in targets:
                cwd = self.root / f"case-{case_name}-{label}"
                cwd.mkdir()
                res = invoke(cli, argv, cwd=cwd, no_python=no_py)
                self.assertEqual(
                    res.returncode,
                    expected_rc,
                    f"{case_name} ({label}): expected rc {expected_rc}, got {res.returncode}, stderr={res.stderr!r}",
                )
                self.assertEqual(
                    list(cwd.iterdir()),
                    [],
                    f"{case_name} ({label}) unexpectedly created files in cwd: {list(cwd.iterdir())}",
                )

        # 2. Valid runs with abbreviations, attached option-like patch path, top-level `--`,
        #    and option-like/ambiguous tokens in the guest command remainder.
        for label, cli, no_py in targets:
            cwd = self.root / f"valid-abbrev-{label}"
            cwd.mkdir()
            res = invoke(
                cli,
                [
                    "run",
                    "--rep",
                    str(repo),
                    "--pa",
                    "abbrev.patch",
                    "--se",
                    str(DEFAULT_SEED),
                    "--time",
                    "25",
                    "--",
                    "true",
                ],
                cwd=cwd,
                no_python=no_py,
            )
            self.assertEqual(res.returncode, 0, f"abbrev ({label}): {res.stderr!r}")
            self.assertEqual(json.loads(res.stdout)["bytes"], 0)
            self.assertEqual((cwd / "abbrev.patch").read_bytes(), b"")

            cwd_attached = self.root / f"valid-attached-{label}"
            cwd_attached.mkdir()
            res_att = invoke(
                cli,
                [
                    "--",
                    "run",
                    f"--rep={repo}",
                    "--pa=--help",
                    f"--se={DEFAULT_SEED}",
                    "sh",
                    "-ec",
                    'printf "args=%s|%s|%s\\n" "$1" "$2" "$3" >&2',
                    "guest",
                    "--help",
                    "--r",
                    "--repo",
                ],
                cwd=cwd_attached,
                no_python=no_py,
            )
            self.assertEqual(res_att.returncode, 0, f"attached ({label}): {res_att.stderr!r}")
            self.assertIn(b"args=--help|--r|--repo", res_att.stderr)
            self.assertTrue((cwd_attached / "--help").is_file())
            self.assertEqual(
                json.loads(res_att.stdout)["patch"],
                str(cwd_attached.resolve() / "--help"),
            )

        # 3. Programmatic wrapper run_job handles option-like patch paths safely.
        import argparse as _argparse
        import runpy as _runpy
        vm = _runpy.run_path(str(SCRIPT_CLI))
        prog_cwd = self.root / "prog-wrapper"
        prog_cwd.mkdir()
        prog_patch = prog_cwd / "--prog.patch"
        job = _argparse.Namespace(
            repo=repo,
            rev="HEAD",
            patch=prog_patch,
            timeout=25,
            seed=DEFAULT_SEED,
            command=["--", "true"],
        )
        status, rec = vm["run_job"](job)
        self.assertEqual(status, 0)
        self.assertEqual(rec["patch"], str(prog_patch))
        self.assertTrue(prog_patch.is_file())

        self.assertFalse(set(Path("/tmp").glob("agent-vm-*")) - before_guests)

    def test_timeout_python_int_spelling_parity(self):
        # tests/vm/cli.rs checks the compiled CLI against the same cases.
        baseline_cli = self._baseline_cli()
        repo = self.root / "timeout-repo"
        make_fixture_repo(repo)
        before_guests = set(Path("/tmp").glob("agent-vm-*"))

        def invoke(cli, argv, *, cwd):
            return subprocess.run([str(cli), *argv], cwd=cwd, capture_output=True, timeout=60)

        targets = [("baseline", baseline_cli), ("wrapper", SCRIPT_CLI)]

        # Distinguish argparse invalid-int (exit 2) from valid-int out-of-range (exit 1).
        error_cases = [
            ("leading-underscore", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "_10", "--", "true"], 2),
            ("trailing-underscore", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "10_", "--", "true"], 2),
            ("double-underscore", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "1__0", "--", "true"], 2),
            ("sign-underscore", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "+_10", "--", "true"], 2),
            ("space-after-plus", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "+ 10", "--", "true"], 2),
            ("space-after-minus", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "- 10", "--", "true"], 2),
            ("neg-unicode-float", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "-.５", "--", "true"], 2),
            ("superscript-two", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "²", "--", "true"], 2),
            ("circled-one", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "①", "--", "true"], 2),
            ("hex-literal", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "0x10", "--", "true"], 2),
            ("over-digit-limit", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "9" * 4301, "--", "true"], 2),
            ("zero-underscore", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "0_0", "--", "true"], 1),
            ("neg-zero-underscore", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "-0_0", "--", "true"], 1),
            ("neg-underscore", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "-1_000", "--", "true"], 1),
            ("neg-fullwidth", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "-３０", "--", "true"], 1),
            ("above-max-underscore", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "2_147_484", "--", "true"], 1),
            ("above-max-fullwidth", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "２_１４７_４８４", "--", "true"], 1),
            ("huge-valid-int", ["run", "--repo", str(repo), "--patch", "p", "--timeout", "9" * 40, "--", "true"], 1),
        ]

        for case_name, argv, expected_rc in error_cases:
            for label, cli in targets:
                cwd = self.root / f"to-err-{case_name}-{label}"
                cwd.mkdir()
                res = invoke(cli, argv, cwd=cwd)
                self.assertEqual(
                    res.returncode,
                    expected_rc,
                    f"{case_name} ({label}): expected {expected_rc}, got {res.returncode}, stderr={res.stderr!r}",
                )
                self.assertEqual(list(cwd.iterdir()), [])

        # Valid Python int spellings execute real guests and publish matching empty patches.
        valid_cases = [
            ("underscore", ["--timeout", "1_000"]),
            ("fullwidth", ["--timeout", "３０"]),
            ("ws-sign-arabic-underscore", ["--timeout", " \t+٣_٠\u3000"]),
            ("attached-fullwidth", ["--timeout=３０"]),
        ]
        for case_name, timeout_args in valid_cases:
            for label, cli in targets:
                cwd = self.root / f"to-ok-{case_name}-{label}"
                cwd.mkdir()
                res = invoke(
                    cli,
                    [
                        "run",
                        "--repo",
                        str(repo),
                        "--seed",
                        str(DEFAULT_SEED),
                        "--patch",
                        "ok.patch",
                        *timeout_args,
                        "--",
                        "true",
                    ],
                    cwd=cwd,
                )
                self.assertEqual(res.returncode, 0, f"{case_name} ({label}): {res.stderr!r}")
                self.assertEqual(json.loads(res.stdout)["bytes"], 0)
                self.assertEqual((cwd / "ok.patch").read_bytes(), b"")

        self.assertFalse(set(Path("/tmp").glob("agent-vm-*")) - before_guests)

    def test_programmatic_run_job_and_replay_interruption_cleanup(self):
        baseline_cli = self._baseline_cli()
        repo = self.root / "prog-int-repo"
        make_fixture_repo(repo)
        before_guests = set(Path("/tmp").glob("agent-vm-*"))

        api_script = (
            "import argparse, os, runpy, signal, sys\n"
            "from pathlib import Path\n"
            "mode, script, repo, seed, patch = sys.argv[1:6]\n"
            "if mode == 'sigterm':\n"
            "    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))\n"
            "sys.path.insert(0, str(Path(script).parent))\n"
            "ns = runpy.run_path(script)\n"
            "job = argparse.Namespace(repo=Path(repo), rev='HEAD', seed=Path(seed),\n"
            "    patch=Path(patch), profile=None, timeout=35,\n"
            "    command=['--', 'sh', '-ec', 'printf \"api-ready\\\\n\" >&2; sleep 25'])\n"
            "if mode == 'catch':\n"
            "    try:\n"
            "        ns['run_job'](job)\n"
            "    except KeyboardInterrupt:\n"
            "        try:\n"
            "            os.waitpid(-1, os.WNOHANG)\n"
            "            raise AssertionError('child was not reaped before unwinding')\n"
            "        except ChildProcessError:\n"
            "            pass\n"
            "        print('caught-and-reaped', flush=True)\n"
            "        raise SystemExit(0)\n"
            "    raise SystemExit(99)\n"
            "status, _ = ns['run_job'](job)\n"
            "raise SystemExit(status)\n"
        )

        def run_api_case(label, mode, script, sig, *, send_to_pgrp, expected_rc):
            before = set(Path("/tmp").glob("agent-vm-*"))
            patch = self.root / f"{label}.patch"
            out_file = self.root / f"{label}.stdout"
            err_file = self.root / f"{label}.stderr"
            with out_file.open("wb") as out, err_file.open("wb") as err:
                proc = subprocess.Popen(
                    [sys.executable, "-c", api_script, mode, str(script), str(repo), str(DEFAULT_SEED), str(patch)],
                    stdout=out,
                    stderr=err,
                    start_new_session=True,
                )
                owned = None
                try:
                    deadline = time.monotonic() + 20
                    while b"api-ready" not in err_file.read_bytes():
                        self.assertIsNone(proc.poll(), err_file.read_bytes().decode(errors="replace"))
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(0.05)
                    new_dirs = set(Path("/tmp").glob("agent-vm-*")) - before
                    self.assertEqual(len(new_dirs), 1)
                    owned = next(iter(new_dirs))
                    if send_to_pgrp:
                        os.killpg(proc.pid, sig)
                    else:
                        os.kill(proc.pid, sig)
                    rc = proc.wait(timeout=15)
                finally:
                    if proc.poll() is None:
                        os.killpg(proc.pid, signal.SIGKILL)
                        proc.wait(timeout=5)
            self.assertEqual(rc, expected_rc, f"{label}: expected {expected_rc}, got {rc}, err={err_file.read_bytes()!r}")
            self.assertFalse(patch.exists(), f"{label} published unintended patch")
            self.assertFalse(owned.exists(), f"{label} leaked temp workspace {owned}")
            self.assertFalse((owned / "socket").exists(), f"{label} leaked socket")
            self.assertEqual(self._machine_processes_for(owned), [], f"{label} leaked VM processes")
            return out_file.read_bytes()

        # 1. Direct and process-group SIGINT match baseline cleanup and exit status.
        run_api_case("base-direct", "default", baseline_cli, signal.SIGINT, send_to_pgrp=False, expected_rc=-signal.SIGINT)
        run_api_case("cand-direct", "default", SCRIPT_CLI, signal.SIGINT, send_to_pgrp=False, expected_rc=-signal.SIGINT)
        run_api_case("base-group", "default", baseline_cli, signal.SIGINT, send_to_pgrp=True, expected_rc=-signal.SIGINT)
        run_api_case("cand-group", "default", SCRIPT_CLI, signal.SIGINT, send_to_pgrp=True, expected_rc=-signal.SIGINT)

        # 2. Direct SIGTERM with caller handler exits 143 and cleans up VM/socket/tempdir.
        run_api_case("cand-sigterm", "sigterm", SCRIPT_CLI, signal.SIGTERM, send_to_pgrp=False, expected_rc=143)

        # 3. Caller catching KeyboardInterrupt receives it after native cleanup & reaping complete.
        caught_out = run_api_case("cand-catch", "catch", SCRIPT_CLI, signal.SIGINT, send_to_pgrp=False, expected_rc=0)
        self.assertIn(b"caught-and-reaped", caught_out)

        # 4. Sibling isolation: direct SIGINT to programmatic caller leaves concurrent sibling intact.
        iso_before = set(Path("/tmp").glob("agent-vm-*"))
        sib_patch = self.root / "api-sib.patch"
        vic_patch = self.root / "api-vic.patch"
        sib_out, sib_err = self.root / "api-sib.stdout", self.root / "api-sib.stderr"
        vic_out, vic_err = self.root / "api-vic.stdout", self.root / "api-vic.stderr"
        with (
            sib_out.open("wb") as so,
            sib_err.open("wb") as se,
            vic_out.open("wb") as vo,
            vic_err.open("wb") as ve,
        ):
            sibling = subprocess.Popen(
                [
                    str(RUST_CLI),
                    "run",
                    "--repo",
                    str(repo),
                    "--seed",
                    str(DEFAULT_SEED),
                    "--timeout",
                    "40",
                    "--patch",
                    str(sib_patch),
                    "--",
                    "sh",
                    "-ec",
                    "printf 'sib-ready\\n' >&2; sleep 2; echo api-sib-ok > old.txt",
                ],
                stdout=so,
                stderr=se,
                start_new_session=True,
            )
            victim = subprocess.Popen(
                [sys.executable, "-c", api_script, "default", str(SCRIPT_CLI), str(repo), str(DEFAULT_SEED), str(vic_patch)],
                stdout=vo,
                stderr=ve,
                start_new_session=True,
            )
            try:
                deadline = time.monotonic() + 20
                while b"sib-ready" not in sib_err.read_bytes() or b"api-ready" not in vic_err.read_bytes():
                    self.assertIsNone(sibling.poll())
                    self.assertIsNone(victim.poll())
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.05)
                active = set(Path("/tmp").glob("agent-vm-*")) - iso_before
                self.assertEqual(len(active), 2)
                os.kill(victim.pid, signal.SIGINT)
                vic_rc = victim.wait(timeout=15)
                sib_rc = sibling.wait(timeout=30)
            finally:
                for p in (victim, sibling):
                    if p.poll() is None:
                        os.killpg(p.pid, signal.SIGKILL)
                        p.wait(timeout=5)
        self.assertEqual(vic_rc, -signal.SIGINT)
        self.assertFalse(vic_patch.exists())
        self.assertEqual(sib_rc, 0, sib_err.read_bytes().decode(errors="replace"))
        self.assertTrue(sib_patch.is_file())
        self.assertGreater(json.loads(sib_out.read_bytes())["bytes"], 0)
        for work in active:
            self.assertFalse(work.exists())
            self.assertEqual(self._machine_processes_for(work), [])

        # 5. patch_replay.record() direct SIGINT forwards interruption and cleans up child VM.
        replay_dir = self.root / "replay-record"
        replay_dir.mkdir()
        replay_patch = replay_dir / "rec.patch"
        replay_driver = (
            "from pathlib import Path\n"
            "import sys\n"
            "sys.path.insert(0, sys.argv[1])\n"
            "import patch_replay\n"
            "patch_replay.record(Path(sys.argv[2]), 'rec', [\n"
            "    sys.argv[3], 'run', '--repo', sys.argv[4], '--seed', sys.argv[5],\n"
            "    '--timeout', '35', '--patch', sys.argv[6], '--',\n"
            "    'sh', '-ec', 'sleep 25',\n"
            "])\n"
        )
        rec_before = set(Path("/tmp").glob("agent-vm-*"))
        rec_proc = subprocess.Popen(
            [
                sys.executable,
                "-c",
                replay_driver,
                str(ROOT / "scripts"),
                str(replay_dir),
                str(SCRIPT_CLI),
                str(repo),
                str(DEFAULT_SEED),
                str(replay_patch),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        rec_owned = None
        try:
            deadline = time.monotonic() + 20
            while True:
                new_dirs = set(Path("/tmp").glob("agent-vm-*")) - rec_before
                if len(new_dirs) == 1 and (next(iter(new_dirs)) / "socket").is_socket():
                    rec_owned = next(iter(new_dirs))
                    break
                self.assertIsNone(rec_proc.poll())
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.05)
            os.kill(rec_proc.pid, signal.SIGINT)
            rec_rc = rec_proc.wait(timeout=15)
        finally:
            if rec_proc.poll() is None:
                os.killpg(rec_proc.pid, signal.SIGKILL)
                rec_proc.wait(timeout=5)
            rec_proc.stdout.close()
            rec_proc.stderr.close()
        self.assertEqual(rec_rc, -signal.SIGINT)
        self.assertFalse(replay_patch.exists())
        self.assertFalse(rec_owned.exists())
        self.assertEqual(self._machine_processes_for(rec_owned), [])

        self.assertFalse(set(Path("/tmp").glob("agent-vm-*")) - before_guests)


if __name__ == "__main__":
    unittest.main()
