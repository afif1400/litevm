"""Reconnect independent CLI processes to jobs on a real offline pilot VM."""
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from named_cli import CLI


class SessionJobs(unittest.TestCase):
    def setUp(self):
        store = tempfile.TemporaryDirectory()
        self.addCleanup(store.cleanup)
        self.env = dict(os.environ, LITEVM_WORKSPACES=store.name)
        self.workspace("one")

    def workspace(self, name):
        self.call("create", name)
        self.addCleanup(self.call, "delete", name)
        self.call("start", name)
        self.addCleanup(self.call, "stop", name)

    def call(self, *args, rc=0):
        r = subprocess.run([CLI, *args], env=self.env, capture_output=True, timeout=15)
        self.assertEqual(r.returncode, rc, r.stderr[-1024:])
        return r

    def start(self, script, *opts):
        r = self.call("job-start", *opts, "one", "--", "sh", "-ec", script)
        return json.loads(r.stdout)["job_id"]

    def status(self, job):
        return json.loads(self.call("job-status", "one", job).stdout)

    def cancel(self, job):
        return json.loads(self.call("job-cancel", "one", job).stdout)

    def logs(self, job, rc):
        return self.call("job-logs", "one", job, "--follow", rc=rc)

    def foreground(self, script):
        process = subprocess.Popen([CLI, "job-run", "one", "--", "sh", "-ec", script],
                                   env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(process.stderr.close)
        self.addCleanup(process.stdout.close)
        self.addCleanup(process.wait, 5)
        self.addCleanup(process.kill)
        self.assertTrue(select.select([process.stderr], [], [], 5)[0])
        job = json.loads(process.stderr.readline())["job_id"]
        self.assertTrue(select.select([process.stdout], [], [], 5)[0])
        return process, job

    def test_live_foreground_cancel(self):
        p, job = self.foreground("echo ready; sleep 30")
        self.assertEqual(p.stdout.readline(), b"ready\n")
        self.assertEqual(self.status(job)["state"], "running")
        self.assertEqual(self.cancel(job)["state"], "cancelled")
        self.assertEqual(p.wait(3), 137)

    def test_disconnect_and_reattach(self):
        p, job = self.foreground("echo first; sleep 1; echo second")
        p.terminate()
        p.wait(3)
        self.assertEqual(self.status(job)["state"], "running")
        self.assertEqual(self.logs(job, 0).stdout, b"first\nsecond\n")

    def test_stream_order(self):
        job = self.start("for i in 1 2 3; do echo out$i; echo err$i >&2; sleep .1; done")
        logs = self.logs(job, 0)
        self.assertEqual(logs.stdout, b"out1\nout2\nout3\n")
        self.assertEqual(logs.stderr, b"err1\nerr2\nerr3\n")

    def test_cancel_with_blocked_reader(self):
        p, job = self.foreground("while true; do head -c 65536 /dev/zero; done")
        # Leave stdout unread until the OS pipe fills. Independent operations must finish.
        time.sleep(.4)
        self.assertGreater(self.status(job)["stdout_dropped"], 0)
        start = time.monotonic()
        self.assertEqual(self.cancel(job)["exit_code"], 137)
        self.assertEqual(self.status(job)["state"], "cancelled")
        self.assertLessEqual(time.monotonic() - start, 3)
        start = time.monotonic()
        self.call("exec", "one", "--", "true")
        self.assertLessEqual(time.monotonic() - start, 5)
        p.communicate(timeout=5)

    def test_control_during_ordinary_named_exec(self):
        job = self.start("sleep 30")
        with subprocess.Popen([CLI, "exec", "one", "--", "sh", "-ec",
                               "echo ready; while ! test -f release; do sleep .05; done"],
                              env=self.env, stdout=subprocess.PIPE) as foreground:
            try:
                self.assertTrue(select.select([foreground.stdout], [], [], 5)[0])
                self.assertEqual(foreground.stdout.readline(), b"ready\n")
                self.assertEqual(self.status(job)["state"], "running")
                self.assertEqual(self.cancel(job)["state"], "cancelled")
            finally:
                self.start("touch release")
                self.assertEqual(foreground.wait(timeout=5), 0)

    def test_cancel_setsid_writer(self):
        script = ("import os,time\nif os.fork()==0:\n os.setsid()\n name='child'\n"
                  "else:\n name='parent'\nwhile True:\n"
                  " with open(name,'a') as f: f.write('x')\n time.sleep(.02)")
        r = self.call("job-start", "one", "--", "python3", "-c", script)
        job = json.loads(r.stdout)["job_id"]
        self.call("exec", "one", "--", "sh", "-ec",
                  "until test -s child && test -s parent; do sleep .02; done")
        self.assertEqual(self.cancel(job)["state"], "cancelled")
        def counts():
            return self.call("exec", "one", "--", "wc", "-c", "child", "parent").stdout
        first = counts()
        time.sleep(.3)
        self.assertEqual(first, counts())

    def test_sibling_survives(self):
        target = self.start("sleep 30")
        sibling = self.start("sleep .4; echo finished > sibling; exit 17")
        self.assertEqual(self.cancel(target)["state"], "cancelled")
        self.logs(sibling, 17)
        self.assertEqual(self.call("exec", "one", "--", "cat", "sibling").stdout, b"finished\n")

    def test_completed_reconnect_and_timeout(self):
        for code in (0, 124, 137):
            job = self.start(f"echo result; exit {code}")
            self.logs(job, code)
            self.assertEqual(self.status(job)["state"], "exited")
            self.assertEqual(self.logs(job, code).stdout, b"result\n")
        job = self.start("sleep 30", "--timeout", "1")
        self.logs(job, 124)
        self.assertEqual(self.status(job)["state"], "timed_out")

    def test_bounded_logs(self):
        job = self.start("head -c 90000 /dev/zero; printf end; head -c 70000 /dev/zero >&2")
        self.logs(job, 0)
        state = self.status(job)
        self.assertEqual(state["stdout_dropped"], 90003 - 65536)
        self.assertEqual(state["stderr_dropped"], 70000 - 65536)
        r = self.call("job-logs", "one", job)
        self.assertEqual(r.stdout, bytes(65533) + b"end")
        self.assertIn(b"stdout truncated", r.stderr)
        self.assertIn(b"stderr truncated", r.stderr)
        self.assertEqual(r.stderr.count(b"\0"), 65536)

    def test_cancel_exit_race(self):
        for delay in (".01", ".05", ".09", ".15"):
            job = self.start(f"sleep {delay}; exit 37")
            final = self.cancel(job)
            self.assertIn((final["state"], final["exit_code"]), {("cancelled", 137), ("exited", 37)})
            self.assertEqual(self.status(job), final)
            self.assertEqual(self.cancel(job), final)

    def test_identity_boundary(self):
        job = self.start("sleep 30")
        bad = job.split(".")[0] + ".missing"
        self.assertIn(b"unknown job ID", self.call("job-cancel", "one", bad, rc=1).stderr)
        self.workspace("two")
        self.assertIn(b"unknown job ID", self.call("job-status", "two", job, rc=1).stderr)
        self.assertEqual(self.status(job)["state"], "running")
        self.call("stop", "one")
        self.call("resume", "one")
        self.assertIn(b"unknown job ID", self.call("job-status", "one", job, rc=1).stderr)
