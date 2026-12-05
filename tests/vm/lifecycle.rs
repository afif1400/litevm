//! Named workspace CLI contracts against the prepared local VM seed.
use super::support::*;
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::MutexGuard;
use std::thread;
use std::time::{Duration, Instant};

struct Lifecycle {
    root: PathBuf,
    _store: tempfile::TempDir,
    _vm: MutexGuard<'static, ()>,
}

impl Lifecycle {
    fn new() -> Self {
        let vm = vm_lock();
        let store = tempdir();
        Lifecycle { root: store.path().to_owned(), _store: store, _vm: vm }
    }

    fn command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("LITEVM_WORKSPACES", &self.root);
        cmd
    }

    fn call(&self, args: &[&str]) -> Output {
        run(self.command(&cli()).args(args), Duration::from_secs(30))
    }

    fn ok(&self, args: &[&str]) -> String {
        let result = self.call(args);
        assert_eq!(code(result.status), 0, "{}", text(&result.stderr));
        text(&result.stdout).trim().to_owned()
    }

    fn record(&self, args: &[&str]) -> Value {
        json(self.ok(args).as_bytes())
    }

    fn reject(&self, expected: &str, args: &[&str]) {
        let result = self.call(args);
        assert_ne!(code(result.status), 0);
        assert!(text(&result.stderr).contains(expected), "{expected:?} not in {}", text(&result.stderr));
    }

    fn race(&self, commands: &[&[&str]]) -> Vec<Output> {
        thread::scope(|s| {
            let calls: Vec<_> = commands.iter().map(|args| s.spawn(|| self.call(args))).collect();
            calls.into_iter().map(|c| c.join().unwrap()).collect()
        })
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        for workspace in fs::read_dir(&self.root).unwrap() {
            let workspace = workspace.unwrap().path();
            if workspace.join("instance.json").exists() {
                let name = workspace.file_name().unwrap().to_str().unwrap().to_owned();
                let _ = try_run(self.command(&cli()).args(["stop", &name]), Duration::from_secs(30));
            }
        }
    }
}

fn codes(results: &[Output]) -> Vec<i32> {
    let mut codes: Vec<i32> = results.iter().map(|r| code(r.status)).collect();
    codes.sort();
    codes
}

#[test]
fn test_names_and_transitions() {
    let t = Lifecycle::new();
    let long = "a".repeat(65);
    for bad in ["../escape", ".", "Upper", "a/b", &long] {
        t.reject("invalid workspace name", &["create", bad]);
    }
    t.reject("unknown workspace", &["status", "missing"]);
    let first = t.record(&["create", "demo"]);
    t.reject("already exists", &["create", "demo"]);
    t.reject("stopped", &["exec", "demo", "--", "true"]);
    t.reject("stopped", &["stop", "demo"]);
    assert_eq!(first, t.record(&["status", "demo"]));
    t.ok(&["delete", "demo"]);
    assert_ne!(field(&first, "workspace_id"), field(&t.record(&["create", "demo"]), "workspace_id"));
}

#[test]
fn test_clean_boot_and_fork_isolation() {
    let t = Lifecycle::new();
    let initial = t.record(&["create", "parent"]);
    let running = t.record(&["start", "parent"]);
    assert_eq!(running, t.record(&["status", "parent"]));
    t.ok(&["exec", "parent", "--", "sh", "-ec", "echo original > sample"]);
    let boot = t.ok(&["exec", "parent", "--", "cat", "/proc/sys/kernel/random/boot_id"]);
    assert_eq!(initial, t.record(&["stop", "parent"]));
    for name in ["left", "right"] {
        t.ok(&["fork", "parent", name]);
    }
    t.reject("already exists", &["fork", "parent", "left"]);
    let resumed = t.record(&["resume", "parent"]);
    assert_eq!(field(&initial, "workspace_id"), field(&resumed, "workspace_id"));
    assert_ne!(field(&running, "instance_id"), field(&resumed, "instance_id"));
    assert_ne!(boot, t.ok(&["exec", "parent", "--", "cat", "/proc/sys/kernel/random/boot_id"]));
    for name in ["parent", "left", "right"] {
        if name != "parent" {
            t.ok(&["start", name]);
        }
        assert_eq!("original", t.ok(&["exec", name, "--", "cat", "sample"]));
        t.ok(&["exec", name, "--", "sh", "-ec", "echo \"$1\" > sample", "test", name]);
        t.ok(&["stop", name]);
    }
    for name in ["left", "parent", "right"] {
        t.ok(&["resume", name]);
        assert_eq!(name, t.ok(&["exec", name, "--", "cat", "sample"]));
        t.ok(&["stop", name]);
        t.ok(&["delete", name]);
    }
}

#[test]
fn test_failed_prelaunch_and_stop_with_jobs() {
    let t = Lifecycle::new();
    t.ok(&["create", "sibling"]);
    t.ok(&["start", "sibling"]);
    t.ok(&["exec", "sibling", "--", "sh", "-ec", "echo preserved > witness"]);
    let mut profile = json(&fs::read(seed().join("machine.json")).unwrap())["profile"].take();
    let initrd = t.root.join("private-initrd");
    fs::copy(profile["initrd"].as_str().unwrap(), &initrd).unwrap();
    profile["initrd"] = initrd.to_str().unwrap().into();
    let (spec, grants, seed) = (t.root.join("spec"), t.root.join("grants"), t.root.join(".seed"));
    fs::write(&spec, serde_json::to_vec(&profile).unwrap()).unwrap();
    fs::write(&grants, "{}").unwrap();
    let created = run(Command::new(release("sandbox")).arg("machine-create").args([&seed, &spec, &grants]),
                      Duration::from_secs(120));
    assert!(created.status.success(), "{}", text(&created.stderr));
    let initial = t.record(&["create", "target", "--seed", seed.to_str().unwrap()]);
    fs::rename(&initrd, t.root.join("saved")).unwrap();
    assert_ne!(code(t.call(&["start", "target"]).status), 0);
    assert!(!t.root.join("target/.session").exists());
    assert!(!t.root.join("target/instance.json").exists());
    fs::rename(t.root.join("saved"), &initrd).unwrap();
    t.ok(&["start", "target"]);
    for _ in 0..8 {
        t.ok(&["job-start", "target", "--", "sleep", "60"]);
    }
    assert_eq!(t.record(&["stop", "target"]), initial);
    t.ok(&["resume", "target"]);
    assert_eq!(t.record(&["stop", "target"]), initial);
    assert_eq!(t.ok(&["exec", "sibling", "--", "cat", "witness"]), "preserved");
}

#[test]
fn test_controller_expires_stalled_handshake_after_client_loss() {
    // Use the real controller with a private bridge that connects but never
    // sends its greeting. The client can disappear while it holds the lease.
    let t = Lifecycle::new();
    t.ok(&["create", "stalled"]);
    let checkout = t.root.join(".pilot");
    let cli = pilot_cli(&checkout);
    let tools = checkout.join("target/release");
    fs::hard_link(release("sandbox"), tools.join("sandbox")).unwrap();
    write_exec(&tools.join("krun-bridge"), "#!/bin/sh\necho $$ >&2\nnc -U \"$1\"\nsleep 120\n", 0o700);
    let log = t.root.join("stalled/boot.log");
    let pid = |log: &Path| fs::read_to_string(log).ok().map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    let bridge_pid: i32 = {
        let _client = Spawned(t.command(&cli).args(["start", "stalled"]).spawn().unwrap());
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(pid) = pid(&log) {
                break pid.parse().unwrap();
            }
            assert!(Instant::now() < end, "bridge never connected");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let end = Instant::now() + Duration::from_secs(20);
    while t.record(&["status", "stalled"])["state"] == "busy" {
        assert!(Instant::now() < end, "stalled startup kept the lock");
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(t.record(&["recover", "stalled", "--expire-after", "0"])["state"], "inspection");
    assert!(fs::read_to_string(&log).unwrap().contains("startup timed out"));
    assert_eq!(unsafe { libc::kill(bridge_pid, 0) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
}

#[test]
fn test_bridge_returns_freed_memory_unless_host_opts_out() {
    let t = Lifecycle::new();
    let checkout = t.root.join(".pilot");
    let cli = pilot_cli(&checkout);
    let tools = checkout.join("target/release");
    fs::hard_link(release("sandbox"), tools.join("sandbox")).unwrap();
    write_exec(&tools.join("krun-bridge"),
               "#!/bin/sh\necho \"reclaim=${SMOLVM_BALLOON_RECLAIM-unset}\" >&2\nexit 1\n", 0o700);
    for (name, host, expected) in [("default", None, "reclaim=1"), ("optout", Some("0"), "reclaim=0")] {
        t.ok(&["create", name]);
        let mut cmd = t.command(&cli);
        cmd.env_remove("SMOLVM_BALLOON_RECLAIM").args(["start", name]);
        if let Some(host) = host {
            cmd.env("SMOLVM_BALLOON_RECLAIM", host);
        }
        let result = run(&mut cmd, Duration::from_secs(30));
        assert_ne!(code(result.status), 0);
        let log = fs::read_to_string(t.root.join(name).join("boot.log")).unwrap();
        assert!(log.contains(expected), "{expected:?} not in {log:?}");
    }
}

#[test]
fn test_conflicting_operations() {
    let t = Lifecycle::new();
    t.ok(&["create", "busy"]);
    assert_eq!(codes(&t.race(&[&["start", "busy"], &["start", "busy"]])), [0, 1]);
    {
        let mut writer = Spawned(t.command(&cli())
            .args(["exec", "busy", "--", "sh", "-ec", "echo active; sleep 1; echo finished > value"])
            .stdout(Stdio::piped()).spawn().unwrap());
        let stdout = writer.0.stdout.take().unwrap();
        assert!(readable(&stdout, Duration::from_secs(30)), "writer printed nothing");
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        assert_eq!("active", line.trim());
        t.reject("busy", &["fork", "busy", "child"]);
        t.reject("busy", &["delete", "busy"]);
        t.reject("busy", &["stop", "busy"]);
        assert_eq!("running", t.record(&["status", "busy"])["state"]);
        t.ok(&["create", "other"]);
        assert_eq!(0, writer.wait(Duration::from_secs(10)));
    }
    t.reject("busy", &["start", "busy"]);
    t.ok(&["stop", "busy"]);
    assert_eq!(codes(&t.race(&[&["fork", "busy", "child"], &["fork", "busy", "child"]])), [0, 1]);
    assert_eq!(codes(&t.race(&[&["delete", "busy"], &["delete", "busy"]])), [0, 1]);
    t.ok(&["start", "child"]);
    assert_eq!("finished", t.ok(&["exec", "child", "--", "cat", "value"]));
}

#[test]
fn test_disposable_job_beside_named_guest() {
    let t = Lifecycle::new();
    t.ok(&["create", "owner"]);
    t.ok(&["start", "owner"]);
    t.ok(&["exec", "owner", "--", "sh", "-ec", "echo named > marker"]);
    assert_eq!(31, code(t.call(&["exec", "owner", "--", "sh", "-c", "exit 31"]).status));
    let patch = t.root.join("result.patch");
    let result = t.record(&["run", "--repo", root().to_str().unwrap(), "--patch", patch.to_str().unwrap(),
                            "--", "sh", "-ec", "test ! -e /workspace/marker; echo disposable > marker"]);
    assert!(result["bytes"].as_u64().unwrap() > 0);
    assert!(fs::read_to_string(&patch).unwrap().contains("+disposable"));
    assert_eq!("named", t.ok(&["exec", "owner", "--", "cat", "marker"]));
}

#[test]
fn test_fork_racing_parent_deletion() {
    let t = Lifecycle::new();
    t.ok(&["create", "source"]);
    let results = t.race(&[&["fork", "source", "child"], &["delete", "source"]]);
    let (fork, delete) = (code(results[0].status), code(results[1].status));
    assert!(fork == 0 || delete == 0);
    if fork == 0 {
        t.ok(&["start", "child"]);
        t.ok(&["exec", "child", "--", "true"]);
    } else {
        assert!(!t.root.join("child").exists());
    }
    assert_eq!(delete != 0, t.root.join("source").exists());
}
