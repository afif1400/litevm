"""Run named workspace CLI contracts against the prepared local VM seed."""
import concurrent.futures
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "scripts/litevm"


class Lifecycle(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.env = dict(os.environ, LITEVM_WORKSPACES=str(self.root))
        self.addCleanup(self.stop_guests)

    def stop_guests(self):
        for workspace in self.root.iterdir():
            if (workspace / "instance.json").exists():
                self.call("stop", workspace.name)

    def call(self, *args):
        return subprocess.run([CLI, *args], env=self.env, text=True, capture_output=True, timeout=30)

    def ok(self, *args):
        result = self.call(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def record(self, *args):
        return json.loads(self.ok(*args))

    def reject(self, expected, *args):
        result = self.call(*args)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(expected, result.stderr)

    def race(self, *commands):
        with concurrent.futures.ThreadPoolExecutor(len(commands)) as pool:
            return list(pool.map(lambda args: self.call(*args), commands))

    def test_names_and_transitions(self):
        for bad in ("../escape", ".", "Upper", "a/b", "a" * 65):
            self.reject("invalid workspace name", "create", bad)
        self.reject("unknown workspace", "status", "missing")
        first = self.record("create", "demo")
        self.reject("already exists", "create", "demo")
        self.reject("stopped", "exec", "demo", "--", "true")
        self.reject("stopped", "stop", "demo")
        self.assertEqual(first, self.record("status", "demo"))
        self.ok("delete", "demo")
        self.assertNotEqual(first["workspace_id"], self.record("create", "demo")["workspace_id"])

    def test_clean_boot_and_fork_isolation(self):
        initial = self.record("create", "parent")
        running = self.record("start", "parent")
        self.assertEqual(running, self.record("status", "parent"))
        self.ok("exec", "parent", "--", "sh", "-ec", "echo original > sample")
        boot = self.ok("exec", "parent", "--", "cat", "/proc/sys/kernel/random/boot_id")
        self.assertEqual(initial, self.record("stop", "parent"))
        for name in ("left", "right"):
            self.ok("fork", "parent", name)
        self.reject("already exists", "fork", "parent", "left")
        resumed = self.record("resume", "parent")
        self.assertEqual(initial["workspace_id"], resumed["workspace_id"])
        self.assertNotEqual(running["instance_id"], resumed["instance_id"])
        self.assertNotEqual(boot, self.ok("exec", "parent", "--", "cat", "/proc/sys/kernel/random/boot_id"))
        for name in ("parent", "left", "right"):
            if name != "parent":
                self.ok("start", name)
            self.assertEqual("original", self.ok("exec", name, "--", "cat", "sample"))
            self.ok("exec", name, "--", "sh", "-ec", 'echo "$1" > sample', "test", name)
            self.ok("stop", name)
        for name in ("left", "parent", "right"):
            self.ok("resume", name)
            self.assertEqual(name, self.ok("exec", name, "--", "cat", "sample"))
            self.ok("stop", name)
            self.ok("delete", name)

    def test_failed_prelaunch_and_stop_with_jobs(self):
        self.ok("create", "sibling")
        self.ok("start", "sibling")
        self.ok("exec", "sibling", "--", "sh", "-ec", "echo preserved > witness")
        profile = json.loads((ROOT / "out/litevm-seed/machine.json").read_bytes())["profile"]
        initrd = self.root / "private-initrd"
        shutil.copyfile(profile["initrd"], initrd)
        profile["initrd"] = str(initrd)
        spec, grants, seed = (self.root / name for name in ("spec", "grants", ".seed"))
        spec.write_text(json.dumps(profile))
        grants.write_text("{}")
        subprocess.run([ROOT / "target/release/sandbox", "machine-create", seed, spec, grants],
                       check=True, capture_output=True)
        initial = self.record("create", "target", "--seed", seed)
        initrd.rename(self.root / "saved")
        self.assertNotEqual(self.call("start", "target").returncode, 0)
        self.assertFalse((self.root / "target/.session").exists())
        self.assertFalse((self.root / "target/instance.json").exists())
        (self.root / "saved").rename(initrd)
        self.ok("start", "target")
        for _ in range(8):
            self.ok("job-start", "target", "--", "sleep", "60")
        self.assertEqual(self.record("stop", "target"), initial)
        self.ok("resume", "target")
        self.assertEqual(self.record("stop", "target"), initial)
        self.assertEqual(self.ok("exec", "sibling", "--", "cat", "witness"), "preserved")

    def test_controller_expires_stalled_handshake_after_client_loss(self):
        # Use the real controller with a private bridge that connects but never
        # sends its greeting. The client can disappear while it holds the lease.
        self.ok("create", "stalled")
        checkout = self.root / ".pilot"
        scripts = checkout / "scripts"
        shutil.copytree(ROOT / "scripts", scripts, ignore=shutil.ignore_patterns("__pycache__"))
        tools = checkout / "target/release"
        tools.mkdir(parents=True)
        sandbox = tools / "sandbox"
        os.link(ROOT / "target/release/sandbox", sandbox)
        bridge = tools / "krun-bridge"
        bridge.write_text(
            "#!/usr/bin/python3\n"
            "import os, socket, sys, time\n"
            "s = socket.socket(socket.AF_UNIX)\n"
            "s.connect(sys.argv[1])\n"
            "print(os.getpid(), flush=True, file=sys.stderr)\n"
            "time.sleep(120)\n"
        )
        bridge.chmod(0o700)
        log = self.root / "stalled/boot.log"
        with subprocess.Popen([scripts / "litevm", "start", "stalled"], env=self.env) as client:
            try:
                end = time.monotonic() + 8
                while not log.exists() or not log.read_text().strip().isdigit():
                    self.assertLess(time.monotonic(), end, "bridge never connected")
                    time.sleep(0.02)
                bridge_pid = int(log.read_text().strip())
            finally:
                client.kill()
        end = time.monotonic() + 20
        while self.record("status", "stalled")["state"] == "busy":
            self.assertLess(time.monotonic(), end, "stalled startup kept the lock")
            time.sleep(0.1)
        self.assertEqual(self.record("recover", "stalled", "--expire-after", "0")["state"], "inspection")
        self.assertIn("startup timed out", log.read_text())
        with self.assertRaises(ProcessLookupError):
            os.kill(bridge_pid, 0)

    def test_bridge_returns_freed_memory_unless_host_opts_out(self):
        checkout = self.root / ".pilot"
        scripts = checkout / "scripts"
        shutil.copytree(ROOT / "scripts", scripts, ignore=shutil.ignore_patterns("__pycache__"))
        tools = checkout / "target/release"
        tools.mkdir(parents=True)
        os.link(ROOT / "target/release/sandbox", tools / "sandbox")
        bridge = tools / "krun-bridge"
        bridge.write_text(
            "#!/usr/bin/python3\n"
            "import os, sys\n"
            "print('reclaim=' + os.environ.get('SMOLVM_BALLOON_RECLAIM', 'unset'), file=sys.stderr)\n"
            "sys.exit(1)\n"
        )
        bridge.chmod(0o700)
        for name, host, expected in (("default", None, "reclaim=1"), ("optout", "0", "reclaim=0")):
            self.ok("create", name)
            env = {k: v for k, v in self.env.items() if k != "SMOLVM_BALLOON_RECLAIM"}
            if host is not None:
                env["SMOLVM_BALLOON_RECLAIM"] = host
            result = subprocess.run([scripts / "litevm", "start", name], env=env,
                                    text=True, capture_output=True, timeout=30)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(expected, (self.root / name / "boot.log").read_text())

    def test_conflicting_operations(self):
        self.ok("create", "busy")
        starts = self.race(("start", "busy"), ("start", "busy"))
        self.assertEqual(sorted(r.returncode for r in starts), [0, 1])
        with subprocess.Popen([CLI, "exec", "busy", "--", "sh", "-ec",
                               "echo active; sleep 1; echo finished > value"],
                              env=self.env, text=True, stdout=subprocess.PIPE) as writer:
            self.assertEqual("active", writer.stdout.readline().strip())
            self.reject("busy", "fork", "busy", "child")
            self.reject("busy", "delete", "busy")
            self.reject("busy", "stop", "busy")
            self.assertEqual("running", self.record("status", "busy")["state"])
            self.ok("create", "other")
            self.assertEqual(0, writer.wait(timeout=10))
        self.reject("busy", "start", "busy")
        self.ok("stop", "busy")
        forks = self.race(("fork", "busy", "child"), ("fork", "busy", "child"))
        self.assertEqual(sorted(r.returncode for r in forks), [0, 1])
        deletes = self.race(("delete", "busy"), ("delete", "busy"))
        self.assertEqual(sorted(r.returncode for r in deletes), [0, 1])
        self.ok("start", "child")
        self.assertEqual("finished", self.ok("exec", "child", "--", "cat", "value"))

    def test_disposable_job_beside_named_guest(self):
        self.ok("create", "owner")
        self.ok("start", "owner")
        self.ok("exec", "owner", "--", "sh", "-ec", "echo named > marker")
        self.assertEqual(31, self.call("exec", "owner", "--", "sh", "-c", "exit 31").returncode)
        patch = self.root / "result.patch"
        result = self.record("run", "--repo", str(ROOT), "--patch", str(patch), "--", "sh", "-ec",
                             "test ! -e /workspace/marker; echo disposable > marker")
        self.assertGreater(result["bytes"], 0)
        self.assertIn("+disposable", patch.read_text())
        self.assertEqual("named", self.ok("exec", "owner", "--", "cat", "marker"))

    def test_fork_racing_parent_deletion(self):
        self.ok("create", "source")
        fork, delete = self.race(("fork", "source", "child"), ("delete", "source"))
        self.assertIn(0, (fork.returncode, delete.returncode))
        if fork.returncode == 0:
            self.ok("start", "child")
            self.ok("exec", "child", "--", "true")
        else:
            self.assertFalse((self.root / "child").exists())
        self.assertEqual(delete.returncode != 0, (self.root / "source").exists())
