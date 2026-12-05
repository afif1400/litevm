//! Independent CLI processes reconnect to jobs on a real offline pilot VM.
use super::support::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{ChildStderr, ChildStdout, Command, Output, Stdio};
use std::sync::MutexGuard;
use std::thread;
use std::time::{Duration, Instant};

struct Jobs {
    root: PathBuf,
    workspaces: Vec<String>,
    _store: tempfile::TempDir,
    _vm: MutexGuard<'static, ()>,
}

impl Jobs {
    fn new() -> Self {
        let vm = vm_lock();
        let store = tempdir();
        let mut fixture = Jobs { root: store.path().to_owned(), workspaces: Vec::new(), _store: store, _vm: vm };
        fixture.workspace("one");
        fixture
    }

    fn workspace(&mut self, name: &str) {
        self.call(&["create", name], 0);
        self.workspaces.push(name.to_owned());
        self.call(&["start", name], 0);
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(cli());
        cmd.env("LITEVM_WORKSPACES", &self.root);
        cmd
    }

    fn call(&self, args: &[&str], rc: i32) -> Output {
        let r = run(self.command().args(args), Duration::from_secs(15));
        assert_eq!(code(r.status), rc, "{}", text(&r.stderr[r.stderr.len().saturating_sub(1024)..]));
        r
    }

    fn start_with(&self, script: &str, opts: &[&str]) -> String {
        let r = self.call(&[&["job-start"], opts, &["one", "--", "sh", "-ec", script]].concat(), 0);
        json(&r.stdout)["job_id"].as_str().unwrap().to_owned()
    }

    fn start(&self, script: &str) -> String {
        self.start_with(script, &[])
    }

    fn status(&self, job: &str) -> Value {
        json(&self.call(&["job-status", "one", job], 0).stdout)
    }

    fn cancel(&self, job: &str) -> Value {
        json(&self.call(&["job-cancel", "one", job], 0).stdout)
    }

    fn logs(&self, job: &str, rc: i32) -> Output {
        self.call(&["job-logs", "one", job, "--follow"], rc)
    }

    fn foreground(&self, script: &str) -> (Foreground, String) {
        let mut child = Spawned(self.command().args(["job-run", "one", "--", "sh", "-ec", script])
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
        let stdout = BufReader::new(child.0.stdout.take().unwrap());
        let mut stderr = BufReader::new(child.0.stderr.take().unwrap());
        assert!(readable(stderr.get_ref(), Duration::from_secs(5)));
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        let job = json(line.as_bytes())["job_id"].as_str().unwrap().to_owned();
        assert!(readable(stdout.get_ref(), Duration::from_secs(5)));
        (Foreground { child, stdout, stderr }, job)
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        let mut failures = Vec::new();
        for name in self.workspaces.iter().rev() {
            for verb in ["stop", "delete"] {
                match try_run(self.command().args([verb, name]), Duration::from_secs(15)) {
                    None => failures.push(format!("{verb} {name} timed out")),
                    Some(r) if code(r.status) != 0 => failures.push(format!("{verb} {name}: {}", text(&r.stderr))),
                    Some(_) => {}
                }
            }
        }
        if !thread::panicking() {
            assert!(failures.is_empty(), "{failures:?}");
        }
    }
}

struct Foreground {
    child: Spawned,
    stdout: BufReader<ChildStdout>,
    stderr: BufReader<ChildStderr>,
}

impl Foreground {
    fn readline(&mut self) -> Vec<u8> {
        let mut line = Vec::new();
        self.stdout.read_until(b'\n', &mut line).unwrap();
        line
    }

    /// `Popen.communicate(timeout=...)`
    fn communicate(mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let outputs = [drain(self.stdout), drain(self.stderr)];
        self.child.wait(timeout);
        for output in outputs {
            output.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("pipes still open");
        }
    }
}

#[test]
fn test_live_foreground_cancel() {
    let t = Jobs::new();
    let (mut p, job) = t.foreground("echo ready; sleep 30");
    assert_eq!(p.readline(), b"ready\n");
    assert_eq!(t.status(&job)["state"], "running");
    assert_eq!(t.cancel(&job)["state"], "cancelled");
    assert_eq!(p.child.wait(Duration::from_secs(3)), 137);
}

#[test]
fn test_disconnect_and_reattach() {
    let t = Jobs::new();
    let (mut p, job) = t.foreground("echo first; sleep 1; echo second");
    unsafe { libc::kill(p.child.0.id() as i32, libc::SIGTERM) };
    p.child.wait(Duration::from_secs(3));
    assert_eq!(t.status(&job)["state"], "running");
    assert_eq!(t.logs(&job, 0).stdout, b"first\nsecond\n");
}

#[test]
fn test_stream_order() {
    let t = Jobs::new();
    let job = t.start("for i in 1 2 3; do echo out$i; echo err$i >&2; sleep .1; done");
    let logs = t.logs(&job, 0);
    assert_eq!(logs.stdout, b"out1\nout2\nout3\n");
    assert_eq!(logs.stderr, b"err1\nerr2\nerr3\n");
}

#[test]
fn test_cancel_with_blocked_reader() {
    let t = Jobs::new();
    let (p, job) = t.foreground("while true; do head -c 65536 /dev/zero; done");
    // Leave stdout unread until the OS pipe fills. Independent operations must finish.
    thread::sleep(Duration::from_millis(400));
    assert!(t.status(&job)["stdout_dropped"].as_u64().unwrap() > 0);
    let start = Instant::now();
    assert_eq!(t.cancel(&job)["exit_code"], 137);
    assert_eq!(t.status(&job)["state"], "cancelled");
    assert!(start.elapsed() <= Duration::from_secs(3));
    let start = Instant::now();
    t.call(&["exec", "one", "--", "true"], 0);
    assert!(start.elapsed() <= Duration::from_secs(5));
    p.communicate(Duration::from_secs(5));
}

#[test]
fn test_control_during_ordinary_named_exec() {
    let t = Jobs::new();
    let job = t.start("sleep 30");
    let mut foreground = Spawned(t.command()
        .args(["exec", "one", "--", "sh", "-ec", "echo ready; while ! test -f release; do sleep .05; done"])
        .stdout(Stdio::piped()).spawn().unwrap());
    let mut stdout = BufReader::new(foreground.0.stdout.take().unwrap());
    // Python's try/finally: release the guest command even when a check fails.
    let checks = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert!(readable(stdout.get_ref(), Duration::from_secs(5)));
        let mut line = Vec::new();
        stdout.read_until(b'\n', &mut line).unwrap();
        assert_eq!(line, b"ready\n");
        assert_eq!(t.status(&job)["state"], "running");
        assert_eq!(t.cancel(&job)["state"], "cancelled");
    }));
    t.start("touch release");
    assert_eq!(foreground.wait(Duration::from_secs(5)), 0);
    if let Err(failed) = checks {
        std::panic::resume_unwind(failed);
    }
}

#[test]
fn test_cancel_setsid_writer() {
    let t = Jobs::new();
    let script = "import os,time\nif os.fork()==0:\n os.setsid()\n name='child'\nelse:\n name='parent'\nwhile True:\n with open(name,'a') as f: f.write('x')\n time.sleep(.02)";
    let r = t.call(&["job-start", "one", "--", "python3", "-c", script], 0);
    let job = json(&r.stdout)["job_id"].as_str().unwrap().to_owned();
    t.call(&["exec", "one", "--", "sh", "-ec", "until test -s child && test -s parent; do sleep .02; done"], 0);
    assert_eq!(t.cancel(&job)["state"], "cancelled");
    let counts = || t.call(&["exec", "one", "--", "wc", "-c", "child", "parent"], 0).stdout;
    let first = counts();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(first, counts());
}

#[test]
fn test_sibling_survives() {
    let t = Jobs::new();
    let target = t.start("sleep 30");
    let sibling = t.start("sleep .4; echo finished > sibling; exit 17");
    assert_eq!(t.cancel(&target)["state"], "cancelled");
    t.logs(&sibling, 17);
    assert_eq!(t.call(&["exec", "one", "--", "cat", "sibling"], 0).stdout, b"finished\n");
}

#[test]
fn test_completed_reconnect_and_timeout() {
    let t = Jobs::new();
    for code in [0, 124, 137] {
        let job = t.start(&format!("echo result; exit {code}"));
        t.logs(&job, code);
        assert_eq!(t.status(&job)["state"], "exited");
        assert_eq!(t.logs(&job, code).stdout, b"result\n");
    }
    let job = t.start_with("sleep 30", &["--timeout", "1"]);
    t.logs(&job, 124);
    assert_eq!(t.status(&job)["state"], "timed_out");
}

#[test]
fn test_bounded_logs() {
    let t = Jobs::new();
    let job = t.start("head -c 90000 /dev/zero; printf end; head -c 70000 /dev/zero >&2");
    t.logs(&job, 0);
    let state = t.status(&job);
    assert_eq!(state["stdout_dropped"], 90003 - 65536);
    assert_eq!(state["stderr_dropped"], 70000 - 65536);
    let r = t.call(&["job-logs", "one", &job], 0);
    assert_eq!(r.stdout, [vec![0; 65533], b"end".to_vec()].concat());
    assert!(text(&r.stderr).contains("stdout truncated"));
    assert!(text(&r.stderr).contains("stderr truncated"));
    assert_eq!(r.stderr.iter().filter(|b| **b == 0).count(), 65536);
}

#[test]
fn test_cancel_exit_race() {
    let t = Jobs::new();
    for delay in [".01", ".05", ".09", ".15"] {
        let job = t.start(&format!("sleep {delay}; exit 37"));
        let fin = t.cancel(&job);
        let outcome = (fin["state"].clone(), fin["exit_code"].clone());
        assert!(outcome == (json!("cancelled"), json!(137)) || outcome == (json!("exited"), json!(37)), "{fin}");
        assert_eq!(t.status(&job), fin);
        assert_eq!(t.cancel(&job), fin);
    }
}

#[test]
fn test_identity_boundary() {
    let mut t = Jobs::new();
    let job = t.start("sleep 30");
    let bad = format!("{}.missing", job.split('.').next().unwrap());
    assert!(text(&t.call(&["job-cancel", "one", &bad], 1).stderr).contains("unknown job ID"));
    t.workspace("two");
    assert!(text(&t.call(&["job-status", "two", &job], 1).stderr).contains("unknown job ID"));
    assert_eq!(t.status(&job)["state"], "running");
    t.call(&["stop", "one"], 0);
    t.call(&["resume", "one"], 0);
    assert!(text(&t.call(&["job-status", "one", &job], 1).stderr).contains("unknown job ID"));
}
