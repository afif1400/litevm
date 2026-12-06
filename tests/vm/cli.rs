//! The compiled prepare/run CLI: no-Python runtime, integrity and cleanup.
use super::support::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn machine_processes_for(work: &Path) -> Vec<String> {
    let ps = run(Command::new("/bin/ps").args(["-axo", "pid,pgid,command"]), secs(30));
    assert!(ps.status.success(), "ps failed: {}", text(&ps.stderr));
    let needle = format!("/{}/", work.file_name().unwrap().to_string_lossy());
    text(&ps.stdout).lines()
        .filter(|l| l.contains(&needle) && (l.contains("machine-start") || l.contains("krun-bridge")))
        .map(|l| l.trim().to_owned()).collect()
}

fn no_new_guests(before: &BTreeSet<PathBuf>) {
    assert_eq!(new_guests(before), Vec::<PathBuf>::new());
}

#[test]
fn test_compiled_cli_prepare_run_and_replay_without_host_python() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let nopy = NoPython::new(root);
    let repo = root.join("repo");
    let commit = make_fixture_repo(&repo);
    let before_guests = guests();

    // Confirm poisoned PATH blocks scripts/litevm and seatbelt blocks /usr/bin/python3.
    let blocked_script = run(nopy.command(root_path("scripts/litevm")).args(["run", "--help"]), secs(15));
    assert_ne!(code(blocked_script.status), 0);
    let blocked_abs = run(nopy.seatbelt("/usr/bin/python3").arg("-V"), secs(15));
    assert_ne!(code(blocked_abs.status), 0);
    let _ = fs::remove_file(&nopy.marker);

    let seed = root.join("rust-seed");
    let images = root_path("out/image");
    let prepare = || {
        let mut cmd = nopy.seatbelt(cli());
        cmd.args(["prepare", "--images", s(&images), "--seed", s(&seed)]);
        cmd
    };
    let prep = run(&mut prepare(), secs(120));
    assert_eq!(code(prep.status), 0, "{}", text(&prep.stderr));
    assert_eq!(json(&prep.stdout), json!({"seed": s(&fs::canonicalize(&seed).unwrap())}));

    // Second prepare to the same seed must fail without overwriting.
    let machine_before = fs::read(seed.join("machine.json")).unwrap();
    let prep_dup = run(&mut prepare(), secs(60));
    assert_ne!(code(prep_dup.status), 0);
    assert_eq!(fs::read(seed.join("machine.json")).unwrap(), machine_before);

    let patch = root.join("no-python.patch");
    let script = "test \"$(cat old.txt)\" = committed\ntest ! -e private.txt\ntest \"$(id -u)\" = 12345\n\
                  echo \"no-python-rust-edit\" > old.txt\nrm delete-me\nprintf '\\000\\377\\001' > bin.dat\nln -s old.txt link.txt\n";
    let r = run(nopy.seatbelt(cli()).args(["run", "--seed", s(&seed), "--repo", s(&repo), "--rev", "HEAD",
                                           "--timeout", "30", "--patch", s(&patch), "--", "sh", "-ec", script]), secs(90));
    assert_eq!(code(r.status), 0, "{}", text(&r.stderr));
    assert!(!nopy.marker.exists(), "poisoned host python shim was unexpectedly invoked");
    let result = json(&r.stdout);
    let keys: BTreeSet<&str> = result.as_object().unwrap().keys().map(|k| k.as_str()).collect();
    assert_eq!(keys, BTreeSet::from(["commit", "tree", "patch", "sha256", "bytes"]));
    assert_eq!(result["commit"], commit);
    assert_eq!(result["patch"], s(&patch));
    let patch_bytes = fs::read(&patch).unwrap();
    assert_eq!(result["bytes"], patch_bytes.len());
    assert_eq!(result["sha256"], sha256_hex(&patch_bytes));
    assert!(result["bytes"].as_u64().unwrap() > 0);

    // Independently replay the returned patch and confirm the exact tree.
    let clean = root.join("replay");
    let cloned = run(Command::new("git").args(["clone", "-q", "--no-local", s(&repo), s(&clean)]), secs(60));
    assert!(cloned.status.success(), "{}", text(&cloned.stderr));
    git(&clean, &["apply", "--index", s(&patch)]);
    assert_eq!(text(&git(&clean, &["write-tree"])).trim(), result["tree"]);
    assert_eq!(fs::read_to_string(clean.join("old.txt")).unwrap(), "no-python-rust-edit\n");
    assert_eq!(fs::read(clean.join("bin.dat")).unwrap(), b"\x00\xff\x01");
    assert!(clean.join("link.txt").is_symlink());
    assert!(!clean.join("delete-me").exists());
    assert_eq!(fs::read_to_string(repo.join("old.txt")).unwrap(), "private unstaged change\n");
    assert_eq!(fs::read_to_string(repo.join("private.txt")).unwrap(), "local only");
    no_new_guests(&before_guests);
}

fn root_path(relative: &str) -> PathBuf {
    root().join(relative)
}

#[test]
fn test_named_lifecycle_without_host_python() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let mut nopy = NoPython::new(tmp.path());
    nopy.env.push(("LITEVM_WORKSPACES", tmp.path().join("workspaces").into_os_string()));
    let call = |args: &[&str]| -> Vec<u8> {
        let r = run(nopy.seatbelt(cli()).args(args), secs(60));
        assert_eq!(code(r.status), 0, "{}", text(&r.stderr));
        r.stdout
    };
    let value = |args: &[&str]| -> Value { json(&call(args)) };

    let created = value(&["create", "nopy"]);
    struct Stop<'a>(&'a NoPython);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = try_run(self.0.command(cli()).args(["stop", "nopy"]), secs(60));
        }
    }
    let _stop = Stop(&nopy);
    let running = value(&["start", "nopy"]);
    assert_eq!(running["state"], "running");
    assert_eq!(call(&["exec", "nopy", "--", "sh", "-ec", "echo kept > note; cat note"]), b"kept\n");
    let job = value(&["job-start", "nopy", "--", "sleep", "30"])["job_id"].as_str().unwrap().to_owned();
    assert_eq!(value(&["job-cancel", "nopy", &job])["state"], "cancelled");
    assert_eq!(value(&["stop", "nopy"]), created);
    let resumed = value(&["resume", "nopy"]);
    assert_ne!(field(&resumed, "instance_id"), field(&running, "instance_id"));
    assert_eq!(call(&["exec", "nopy", "--", "cat", "note"]), b"kept\n");
    call(&["stop", "nopy"]);
    let forked = value(&["fork", "nopy", "copy"]);
    assert_eq!(value(&["recover"]), json!([forked, created]));
    for name in ["copy", "nopy"] {
        assert_eq!(value(&["delete", name])["state"], "deleted");
    }
    assert!(!nopy.marker.exists(), "poisoned host python shim was unexpectedly invoked");
}

#[test]
fn test_baseline_scenarios_empty_patch_concurrency_timeout_no_overwrite_and_dangling_symlink() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let repo = root.join("repo");
    let commit = make_fixture_repo(&repo);
    let base_tree = text(&git(&repo, &["rev-parse", "HEAD^{tree}"])).trim().to_owned();
    let before_guests = guests();
    let invoke = |patch: &Path, script: &str, timeout: u32| -> Output {
        run(Command::new(cli()).args(["run", "--repo", s(&repo), "--timeout", &timeout.to_string(),
                                      "--patch", s(patch), "--", "sh", "-ec", script]), secs(60))
    };

    // Concurrent success, unchanged/empty patch, and failure.
    let (r_edit, r_empty, r_fail) = thread::scope(|sc| {
        let edit = sc.spawn(|| invoke(&root.join("edit.patch"),
                                      "echo updated > old.txt; rm delete-me; printf '\\000\\377' > bin; ln -s old.txt sym", 20));
        let empty = sc.spawn(|| invoke(&root.join("empty.patch"), "echo noop", 20));
        let fail = sc.spawn(|| invoke(&root.join("fail.patch"), "echo boom >&2; exit 42", 20));
        (edit.join().unwrap(), empty.join().unwrap(), fail.join().unwrap())
    });
    assert_eq!(code(r_edit.status), 0, "{}", text(&r_edit.stderr));
    assert_eq!(code(r_empty.status), 0, "{}", text(&r_empty.stderr));
    assert_eq!(code(r_fail.status), 42);
    assert!(text(&r_fail.stderr).contains("boom"));
    assert_eq!(r_fail.stdout, b"");
    assert!(!root.join("fail.patch").exists());

    let empty_json = json(&r_empty.stdout);
    assert_eq!(empty_json["commit"], commit);
    assert_eq!(empty_json["tree"], base_tree);
    assert_eq!(empty_json["bytes"], 0);
    assert_eq!(empty_json["sha256"], sha256_hex(b""));
    assert_eq!(fs::read(root.join("empty.patch")).unwrap(), b"");
    assert!(text(&r_empty.stderr).contains("noop"));

    // Timeout returns 124 and leaves the patch path absent.
    let r_timeout = invoke(&root.join("timeout.patch"), "sleep 30", 1);
    assert_eq!(code(r_timeout.status), 124);
    assert_eq!(r_timeout.stdout, b"");
    assert!(!root.join("timeout.patch").exists());

    // An existing file and a dangling symlink are never overwritten.
    let original = fs::read(root.join("edit.patch")).unwrap();
    assert_eq!(code(invoke(&root.join("edit.patch"), "true", 20).status), 1);
    assert_eq!(fs::read(root.join("edit.patch")).unwrap(), original);
    let dangling = root.join("dangling.patch");
    std::os::unix::fs::symlink(root.join("does-not-exist"), &dangling).unwrap();
    assert_eq!(code(invoke(&dangling, "true", 20).status), 1);
    assert!(dangling.is_symlink());
    assert!(!root.join("does-not-exist").exists());

    // Invocation without the `--` separator and with `--flag=value` works identically.
    let r_nosep = run(Command::new(cli()).arg("run").arg(format!("--repo={}", s(&repo)))
        .arg(format!("--patch={}", s(&root.join("nosep.patch")))).args(["sh", "-ec", "echo ok > extra.txt"]), secs(60));
    assert_eq!(code(r_nosep.status), 0, "{}", text(&r_nosep.stderr));
    assert!(json(&r_nosep.stdout)["bytes"].as_u64().unwrap() > 0);

    // Argument validation: invalid timeout, empty command, unknown option.
    let x = root.join("x");
    let validate = |args: &[&str]| code(run(Command::new(cli()).args(["run", "--repo", s(&repo), "--patch", s(&x)]).args(args), secs(60)).status);
    assert_eq!(validate(&["--timeout", "0", "--", "true"]), 1);
    assert_eq!(validate(&["--timeout", "-1", "--", "true"]), 1);
    assert_eq!(validate(&["--"]), 1);
    assert_eq!(validate(&["--profile", "bad", "--", "true"]), 2);
    no_new_guests(&before_guests);
}

#[test]
fn test_real_vm_rejects_malformed_guest_git_diff_and_cleans_up() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let repo = tmp.path().join("repo");
    make_fixture_repo(&repo);
    let before_guests = guests();
    let patch = tmp.path().join("malformed.patch");
    // Benign integrity test: guest sets diff.noprefix=true so git diff omits a/ and b/ prefixes.
    // Host independent `git apply --cached` must reject it and publish nothing.
    let r = run(Command::new(cli()).args(["run", "--repo", s(&repo), "--timeout", "30", "--patch", s(&patch),
                                          "--", "sh", "-ec", "git config diff.noprefix true; echo tampered > old.txt"]), secs(60));
    assert_ne!(code(r.status), 0);
    assert_eq!(r.stdout, b"");
    assert!(!patch.exists());
    assert_eq!(fs::read_to_string(repo.join("old.txt")).unwrap(), "private unstaged change\n");
    no_new_guests(&before_guests);
}

#[test]
fn test_mock_sandbox_rejects_forged_tree_and_traversal_patches() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let checkout = root.join("mock-checkout");
    let tools = checkout.join("target/release");
    fs::create_dir_all(&tools).unwrap();
    fs::create_dir(checkout.join("out")).unwrap();
    fs::copy(cli(), tools.join("litevm")).unwrap();
    fs::create_dir(checkout.join("out/litevm-seed")).unwrap();
    fs::copy(mock_sandbox(), tools.join("sandbox")).unwrap();
    let repo = root.join("repo");
    make_fixture_repo(&repo);
    let before_guests = guests();

    for (mode, expect) in [
        ("wrong_tree", "does not reproduce guest tree"),
        ("empty_mismatch", "does not reproduce guest tree"),
        ("bad_hex", "does not reproduce guest tree"),
        ("traversal", ""),
    ] {
        let patch = root.join(format!("{mode}.patch"));
        let r = run(Command::new(tools.join("litevm")).args(["run", "--repo", s(&repo), "--patch", s(&patch), "--", "true"])
            .env("MOCK_MODE", mode), secs(30));
        assert_ne!(code(r.status), 0, "mode {mode} unexpectedly succeeded");
        assert_eq!(r.stdout, b"");
        assert!(!patch.exists(), "mode {mode} published a patch");
        if !expect.is_empty() {
            assert!(text(&r.stderr).contains(expect), "{mode}: {}", text(&r.stderr));
        }
    }
    no_new_guests(&before_guests);
}

#[test]
fn test_sigterm_cleans_up_temp_workspace_and_exits_143() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let repo = tmp.path().join("repo");
    make_fixture_repo(&repo);
    let before_guests = guests();
    let patch = tmp.path().join("killed.patch");
    let mut proc = Spawned(Command::new(cli())
        .args(["run", "--repo", s(&repo), "--timeout", "30", "--patch", s(&patch), "--", "sh", "-ec", "echo started >&2; sleep 30"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    let mut stderr = proc.0.stderr.take().unwrap();
    let deadline = Instant::now() + secs(15);
    let mut seen = Vec::new();
    while !text(&seen).contains("started") {
        assert!(Instant::now() < deadline, "guest did not start in time");
        assert!(readable(&stderr, deadline.saturating_duration_since(Instant::now())), "guest did not start in time");
        let mut chunk = [0; 1024];
        let n = stderr.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        seen.extend_from_slice(&chunk[..n]);
    }
    let new_dirs = new_guests(&before_guests);
    assert_eq!(new_dirs.len(), 1);
    let owned = &new_dirs[0];
    unsafe { libc::kill(proc.0.id() as i32, libc::SIGTERM) };
    let rc = proc.wait(secs(15));
    assert_eq!(rc, 143);
    assert!(!patch.exists());
    assert!(!owned.exists());
    assert_eq!(machine_processes_for(owned), Vec::<String>::new());
    no_new_guests(&before_guests);
}

#[test]
fn test_submodule_checkout_rejected() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let sub = tmp.path().join("sub");
    make_fixture_repo(&sub);
    let repo = tmp.path().join("parent");
    make_fixture_repo(&repo);
    git(&repo, &["-c", "protocol.file.allow=always", "submodule", "-q", "add", s(&sub), "child"]);
    git(&repo, &["-c", "user.name=t", "-c", "user.email=t@local", "commit", "-qm", "sub"]);
    let r = run(Command::new(cli()).args(["run", "--repo", s(&repo), "--patch", s(&tmp.path().join("sub.patch")), "--", "true"]), secs(30));
    assert_eq!(code(r.status), 1);
    assert!(text(&r.stderr).contains("submodule checkouts are unsupported"));
}

/// The compiled-CLI row of the Python test of the same name, which keeps the baseline and wrapper rows.
#[test]
fn test_timeout_python_int_spelling_parity() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let nopy = NoPython::new(root);
    let repo = root.join("timeout-repo");
    make_fixture_repo(&repo);
    let before_guests = guests();
    let invoke = |args: &[&str], cwd: &Path| run(nopy.seatbelt(cli()).args(args).current_dir(cwd), secs(60));

    let nines_4301 = "9".repeat(4301);
    let nines_40 = "9".repeat(40);
    // Distinguish an invalid int (exit 2) from a valid int out of range (exit 1).
    let error_cases: [(&str, &str, i32); 18] = [
        ("leading-underscore", "_10", 2),
        ("trailing-underscore", "10_", 2),
        ("double-underscore", "1__0", 2),
        ("sign-underscore", "+_10", 2),
        ("space-after-plus", "+ 10", 2),
        ("space-after-minus", "- 10", 2),
        ("neg-unicode-float", "-.５", 2),
        ("superscript-two", "²", 2),
        ("circled-one", "①", 2),
        ("hex-literal", "0x10", 2),
        ("over-digit-limit", &nines_4301, 2),
        ("zero-underscore", "0_0", 1),
        ("neg-zero-underscore", "-0_0", 1),
        ("neg-underscore", "-1_000", 1),
        ("neg-fullwidth", "-３０", 1),
        ("above-max-underscore", "2_147_484", 1),
        ("above-max-fullwidth", "２_１４７_４８４", 1),
        ("huge-valid-int", &nines_40, 1),
    ];
    for (case, timeout, expected) in error_cases {
        let cwd = root.join(format!("to-err-{case}-rust"));
        fs::create_dir(&cwd).unwrap();
        let res = invoke(&["run", "--repo", s(&repo), "--patch", "p", "--timeout", timeout, "--", "true"], &cwd);
        assert_eq!(code(res.status), expected, "{case}: stderr={}", text(&res.stderr));
        assert_eq!(fs::read_dir(&cwd).unwrap().count(), 0);
    }

    // Valid Python int spellings execute real guests and publish matching empty patches.
    let seed = seed();
    let valid_cases: [(&str, &[&str]); 4] = [
        ("underscore", &["--timeout", "1_000"]),
        ("fullwidth", &["--timeout", "３０"]),
        ("ws-sign-arabic-underscore", &["--timeout", " \t+٣_٠\u{3000}"]),
        ("attached-fullwidth", &["--timeout=３０"]),
    ];
    for (case, timeout_args) in valid_cases {
        let cwd = root.join(format!("to-ok-{case}-rust"));
        fs::create_dir(&cwd).unwrap();
        let args = [&["run", "--repo", s(&repo), "--seed", s(&seed), "--patch", "ok.patch"], timeout_args, &["--", "true"]].concat();
        let res = invoke(&args, &cwd);
        assert_eq!(code(res.status), 0, "{case}: {}", text(&res.stderr));
        assert_eq!(json(&res.stdout)["bytes"], 0);
        assert_eq!(fs::read(cwd.join("ok.patch")).unwrap(), b"");
    }
    no_new_guests(&before_guests);
}

const NOT_FIXED: &str = "AssertionError: old.txt is not fixed";

fn trial(root: &Path, repo: &Path, out: &Path, assertion: &str, check: &str) -> Command {
    let edit = root.join("edit.sh");
    fs::write(&edit, "echo fixed > old.txt\n").unwrap();
    let mut cmd = Command::new(cli());
    cmd.args(["trial", "--repo", s(repo), "--seed", s(&seed()), "--timeout", "30", "--out", s(out),
              "--assertion", assertion, "--edit", s(&edit), "--", "sh", "-ec", check]);
    cmd
}

#[test]
fn test_trial_turns_the_check_green_and_replays_the_patch() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let repo = root.join("repo");
    let commit = make_fixture_repo(&repo);
    let before = guests();
    let check = format!("test \"$(cat old.txt)\" = fixed || {{ echo '{NOT_FIXED}' >&2; exit 1; }}");

    let out = root.join("evidence");
    let r = run(&mut trial(root, &repo, &out, NOT_FIXED, &check), secs(300));
    assert_eq!(code(r.status), 0, "{}", text(&r.stderr));
    let result = json(&r.stdout);
    assert_eq!(result["base"], commit);
    assert!(result["green"]["bytes"].as_u64().unwrap() > 0);
    assert_eq!(result["replay"]["bytes"], 0);
    assert_eq!(result["replay"]["tree"], result["green"]["tree"]);
    assert_eq!(json(&fs::read(out.join("result.json")).unwrap()), result);
    for name in ["red", "green", "replay"] {
        assert!(json(&fs::read(out.join(format!("{name}.json"))).unwrap())["argv"].is_array(), "{name}");
    }
    assert!(text(&fs::read(out.join("red.stderr")).unwrap()).lines().any(|l| l == NOT_FIXED));
    assert!(!out.join("red.patch").exists());

    // The replay commit is the published patch on top of the base, outside the source checkout.
    let review = out.join("independent/review");
    assert_eq!(text(&git(&review, &["rev-parse", "HEAD^"])).trim(), commit);
    assert_eq!(text(&git(&review, &["show", "HEAD:old.txt"])), "fixed\n");
    assert_eq!(fs::read_to_string(repo.join("old.txt")).unwrap(), "private unstaged change\n");

    // A replay whose check changes the committed tree fails.
    let dirty = root.join("dirty");
    let r = run(Command::new(cli()).args(["replay", "--repo", s(&repo), "--seed", s(&seed()), "--timeout", "30",
        "--out", s(&dirty), "--patch", s(&out.join("edit.patch")), "--receipt", s(&out.join("green.stdout")),
        "--", "sh", "-ec", "echo extra > extra.txt"]), secs(120));
    assert_eq!(code(r.status), 1);
    assert!(text(&r.stderr).contains("fresh guest changed the committed replay"), "{}", text(&r.stderr));
    assert!(!dirty.join("result.json").exists());

    // A red run that fails for another reason stops before the edit.
    let other = root.join("other");
    let r = run(&mut trial(root, &repo, &other, "AssertionError: something else", &check), secs(120));
    assert_eq!(code(r.status), 1);
    assert!(text(&r.stderr).contains("original guest did not reach the expected assertion"), "{}", text(&r.stderr));
    assert!(!other.join("green.json").exists());
    no_new_guests(&before);
}

#[test]
fn test_interrupted_trial_stops_its_guest() {
    use std::os::unix::process::CommandExt;
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let repo = root.join("repo");
    make_fixture_repo(&repo);
    let before = guests();
    let out = root.join("evidence");
    let mut cmd = trial(root, &repo, &out, NOT_FIXED, "sleep 25");
    // Its own process group, so only `litevm trial` gets the signal and must pass it on.
    let mut proc = Spawned(cmd.process_group(0).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());

    let deadline = Instant::now() + secs(30);
    let owned = loop {
        if let [work] = &new_guests(&before)[..] {
            if work.join("socket").exists() {
                break work.clone();
            }
        }
        assert!(proc.0.try_wait().unwrap().is_none(), "trial exited before its guest started");
        assert!(Instant::now() < deadline, "no guest started");
        thread::sleep(Duration::from_millis(50));
    };
    unsafe { libc::kill(proc.0.id() as i32, libc::SIGINT) };
    assert_eq!(proc.wait(secs(20)), -libc::SIGINT);
    assert!(!out.join("red.patch").exists());
    assert!(!owned.exists(), "leaked {}", owned.display());
    assert_eq!(machine_processes_for(&owned), Vec::<String>::new());
    no_new_guests(&before);
}

fn pool_status(sock: &Path) -> Option<String> {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(sock).ok()?;
    let timeout = Some(Duration::from_secs(2));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    litevm::write_frame(&mut stream, b"status").ok()?;
    let reply = litevm::read_frame(&mut stream).ok()?;
    String::from_utf8(reply).ok()
}

fn pool_shutdown(sock: &Path) -> bool {
    use std::os::unix::net::UnixStream;
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return false;
    };
    let timeout = Some(Duration::from_secs(5));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    litevm::write_frame(&mut stream, b"shutdown").is_ok() && litevm::read_frame(&mut stream).is_ok()
}

fn pool_field(status: &str, key: &str) -> Option<u64> {
    let prefix = format!("{key}=");
    status
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix(&prefix)?.parse::<u64>().ok())
}

fn pool_daemon_pids_for(pool_dir: &Path) -> Vec<i32> {
    let ps = run(Command::new("/bin/ps").args(["-axo", "pid=,command="]), secs(30));
    assert!(ps.status.success(), "ps failed: {}", text(&ps.stderr));
    let needle = s(pool_dir);
    text(&ps.stdout)
        .lines()
        .filter(|l| l.contains("pool-serve") && l.contains(needle))
        .filter_map(|l| l.split_whitespace().next()?.parse::<i32>().ok())
        .collect()
}

/// Drain a child's stderr continuously in a background thread and signal when `marker` appears,
/// so the OS pipe buffer never fills or trips the relay's 5-second write timeout.
fn watch_stderr_for(
    mut stream: std::process::ChildStderr,
    marker: &'static str,
) -> (std::sync::mpsc::Receiver<()>, thread::JoinHandle<Vec<u8>>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = thread::spawn(move || {
        let mut all = Vec::new();
        let mut buf = [0u8; 512];
        let mut signaled = false;
        while let Ok(n) = stream.read(&mut buf) {
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n]);
            if !signaled && String::from_utf8_lossy(&all).contains(marker) {
                let _ = tx.send(());
                signaled = true;
            }
        }
        all
    });
    (rx, handle)
}

#[test]
fn test_warm_pool_single_use_isolation_cold_fallback_and_cleanup() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let repo = root.join("repo");
    make_fixture_repo(&repo);
    let before = guests();
    let sandbox_bin = release("sandbox");
    let seed_dir = seed();

    struct PoolStop(PathBuf, PathBuf);
    impl Drop for PoolStop {
        fn drop(&mut self) {
            let _ = try_run(Command::new(&self.0).args(["pool-stop", s(&self.1)]), secs(10));
        }
    }
    let _stop = PoolStop(sandbox_bin.clone(), seed_dir.clone());
    let _ = run(Command::new(&sandbox_bin).args(["pool-stop", s(&seed_dir)]), secs(15));
    let pool_dir = litevm::pool_dir_for(&sandbox_bin, &seed_dir).expect("valid seed pool dir");
    assert!(!pool_dir.exists());

    // 1. LITEVM_POOL=0 stays cold and does not start a background pool.
    let cold_patch = root.join("cold.patch");
    let r = run(
        Command::new(cli())
            .env("LITEVM_POOL", "0")
            .args(["run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&cold_patch), "--", "true"]),
        secs(60),
    );
    assert_eq!(code(r.status), 0, "{}", text(&r.stderr));
    assert!(!pool_dir.exists(), "LITEVM_POOL=0 should not create a pool");

    // 2. Default run auto-starts the pool; wait until one warm VM is idle.
    let p1 = root.join("warm1.patch");
    let r1 = run(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .env("LITEVM_POOL_IDLE_SECS", "15")
            .args([
                "run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&p1),
                "--", "sh", "-ec", "echo leak > /workspace/leak-check; echo edit1 > old.txt",
            ]),
        secs(60),
    );
    assert_eq!(code(r1.status), 0, "{}", text(&r1.stderr));
    assert!(json(&r1.stdout)["bytes"].as_u64().unwrap() > 0);

    let pool_sock = pool_dir.join("p.sock");
    let wait_idle = || -> String {
        let deadline = Instant::now() + secs(15);
        while Instant::now() < deadline {
            if let Some(st) = pool_status(&pool_sock) {
                if st.contains("idle=1") && st.contains("active=0") {
                    return st;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("warm pool did not reach idle=1: {:?}", pool_status(&pool_sock));
    };
    let status_before = wait_idle();
    let releases_before = pool_field(&status_before, "releases").expect("releases field in status");
    assert_eq!(releases_before, 0, "unexpected status before warm claim: {status_before}");

    // 3. Second run claims the pre-booted VM, runs end-to-end on it (proved by explicit
    // `release` incrementing `releases`), and must see a clean single-use workspace.
    let p2 = root.join("warm2.patch");
    let r2 = run(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .args([
                "run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&p2),
                "--", "sh", "-ec", "test ! -e /workspace/leak-check && test \"$(cat old.txt)\" = committed",
            ]),
        secs(60),
    );
    assert_eq!(code(r2.status), 0, "{}", text(&r2.stderr));
    assert_eq!(json(&r2.stdout)["bytes"], 0);
    let status_after = wait_idle();
    let releases_after = pool_field(&status_after, "releases").expect("releases field in status");
    assert_eq!(
        releases_after,
        releases_before + 1,
        "second run did not complete on a pooled warm VM (no explicit release): {status_after}"
    );

    // 4. Explicit pool-stop tears down idle VMs and removes the pool directory.
    let stop_out = run(Command::new(&sandbox_bin).args(["pool-stop", s(&seed_dir)]), secs(15));
    assert_eq!(code(stop_out.status), 0, "{}", text(&stop_out.stderr));
    assert!(!pool_dir.exists(), "pool directory remained after pool-stop");
    assert_eq!(machine_processes_for(&pool_dir), Vec::<String>::new());

    // 5. Removing a seed's machine.sha256 causes its pool daemon to auto-exit cleanly.
    let temp_seed = root.join("temp-seed");
    let prep = run(
        Command::new(cli()).args(["prepare", "--images", s(&root_path("out/image")), "--seed", s(&temp_seed)]),
        secs(120),
    );
    assert_eq!(code(prep.status), 0, "{}", text(&prep.stderr));
    let temp_pool_dir = litevm::pool_dir_for(&sandbox_bin, &temp_seed).expect("temp seed pool dir");
    let _temp_stop = PoolStop(sandbox_bin.clone(), temp_seed.clone());
    let p3 = root.join("temp.patch");
    let r3 = run(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .env("LITEVM_POOL_IDLE_SECS", "30")
            .args(["run", "--seed", s(&temp_seed), "--repo", s(&repo), "--patch", s(&p3), "--", "true"]),
        secs(60),
    );
    assert_eq!(code(r3.status), 0, "{}", text(&r3.stderr));
    let temp_sock = temp_pool_dir.join("p.sock");
    let deadline = Instant::now() + secs(15);
    while pool_status(&temp_sock).is_none() {
        assert!(Instant::now() < deadline, "temp pool did not start");
        thread::sleep(Duration::from_millis(20));
    }
    fs::remove_file(temp_seed.join("machine.sha256")).unwrap();
    let exit_deadline = Instant::now() + secs(10);
    while temp_pool_dir.exists() {
        assert!(Instant::now() < exit_deadline, "pool did not auto-exit after seed invalidation");
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(machine_processes_for(&temp_pool_dir), Vec::<String>::new());
    no_new_guests(&before);
}

#[test]
fn test_pool_daemon_sigkill_does_not_cross_jobs() {
    use std::os::unix::process::CommandExt;
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let repo = root.join("repo");
    make_fixture_repo(&repo);
    let before = guests();
    let sandbox_bin = release("sandbox");
    let seed_dir = seed();
    let pool_dir = litevm::pool_dir_for(&sandbox_bin, &seed_dir).expect("valid seed pool dir");
    let pool_sock = pool_dir.join("p.sock");

    // Declared first so it drops last: stops the pool and force-reaps any surviving daemon
    // or pool directory even if an assertion fails partway through.
    struct PoolCleanup {
        sandbox: PathBuf,
        seed: PathBuf,
        pool_dir: PathBuf,
    }
    impl Drop for PoolCleanup {
        fn drop(&mut self) {
            let _ = try_run(Command::new(&self.sandbox).args(["pool-stop", s(&self.seed)]), secs(10));
            for pid in pool_daemon_pids_for(&self.pool_dir) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            let deadline = Instant::now() + secs(3);
            while Instant::now() < deadline && !machine_processes_for(&self.pool_dir).is_empty() {
                thread::sleep(Duration::from_millis(20));
            }
            let _ = fs::remove_dir_all(&self.pool_dir);
        }
    }
    let _cleanup = PoolCleanup {
        sandbox: sandbox_bin.clone(),
        seed: seed_dir.clone(),
        pool_dir: pool_dir.clone(),
    };
    let _ = run(Command::new(&sandbox_bin).args(["pool-stop", s(&seed_dir)]), secs(15));

    let wait_idle = || -> String {
        let deadline = Instant::now() + secs(15);
        while Instant::now() < deadline {
            if let Some(st) = pool_status(&pool_sock) {
                if st.contains("idle=1") && st.contains("active=0") {
                    return st;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("pool did not reach idle=1: {:?}", pool_status(&pool_sock));
    };

    // 1. Warm up daemon 1 to idle=1.
    let warmup_patch = root.join("warmup.patch");
    let warmup = run(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .env("LITEVM_POOL_IDLE_SECS", "30")
            .args(["run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&warmup_patch), "--", "true"]),
        secs(60),
    );
    assert_eq!(code(warmup.status), 0, "{}", text(&warmup.stderr));
    wait_idle();
    let daemon1_pids = pool_daemon_pids_for(&pool_dir);
    assert_eq!(daemon1_pids.len(), 1, "expected one pool-serve daemon, found {daemon1_pids:?}");
    let daemon1_pid = daemon1_pids[0];

    struct ResumeOnDrop(libc::pid_t, bool);
    impl Drop for ResumeOnDrop {
        fn drop(&mut self) {
            if self.1 {
                unsafe { libc::kill(self.0, libc::SIGCONT) };
            }
        }
    }

    // 2. Start job 1 (stderr continuously drained) and pause it once it enters the warm VM.
    let p1 = root.join("job1.patch");
    let mut job1 = Spawned(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .env("LITEVM_POOL_IDLE_SECS", "30")
            .args([
                "run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&p1),
                "--", "sh", "-ec", "echo JOB1_STARTED >&2; sleep 60; echo job1 > old.txt",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (job1_rx, job1_err_handle) = watch_stderr_for(job1.0.stderr.take().unwrap(), "JOB1_STARTED\n");
    job1_rx.recv_timeout(secs(15)).expect("job 1 did not start in warm VM");
    let st1 = pool_status(&pool_sock).expect("daemon 1 status while job 1 active");
    assert_eq!(pool_field(&st1, "active"), Some(1), "job 1 did not claim daemon 1 VM: {st1}");
    let mut job1_paused = ResumeOnDrop(job1.0.id() as libc::pid_t, true);
    unsafe { libc::kill(job1_paused.0, libc::SIGSTOP) };

    // 3. SIGKILL daemon 1 while job 1 is paused mid-job. Watchdog kills daemon 1's VM.
    unsafe { libc::kill(daemon1_pid, libc::SIGKILL) };
    let kill_deadline = Instant::now() + secs(5);
    while Instant::now() < kill_deadline {
        if machine_processes_for(&pool_dir).is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        machine_processes_for(&pool_dir),
        Vec::<String>::new(),
        "warm VM survived pool-serve SIGKILL"
    );
    assert!(job1.0.try_wait().unwrap().is_none(), "job 1 should still be alive mid-job");

    // 4. While job 1 is still alive mid-job, start replacement daemon 2 and wait until it
    // boots a warm VM (`idle=1 active=0`).
    let mut d2_cmd = Command::new(&sandbox_bin);
    d2_cmd
        .env("LITEVM_POOL_SIZE", "1")
        .env("LITEVM_POOL_IDLE_SECS", "30")
        .args(["pool-serve", s(&pool_dir), s(&seed_dir)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        d2_cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut daemon2 = Spawned(d2_cmd.spawn().unwrap());
    wait_idle();

    // 5. Start job 2 (stderr continuously drained so sandbox's 5 s relay write timeout cannot
    // trip under load) and pause it once it enters daemon 2's warm VM while job 1 is still live.
    let p2 = root.join("job2.patch");
    let mut job2 = Spawned(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .env("LITEVM_POOL_IDLE_SECS", "30")
            .args([
                "run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&p2),
                "--", "sh", "-ec", "echo JOB2_STARTED >&2; sleep 0.5; echo job2 > old.txt",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (job2_rx, job2_err_handle) = watch_stderr_for(job2.0.stderr.take().unwrap(), "JOB2_STARTED\n");
    job2_rx.recv_timeout(secs(15)).expect("job 2 did not start in daemon 2 warm VM");
    let mut job2_paused = ResumeOnDrop(job2.0.id() as libc::pid_t, true);
    unsafe { libc::kill(job2_paused.0, libc::SIGSTOP) };
    let st2 = pool_status(&pool_sock).expect("daemon 2 status while job 2 active");
    assert_eq!(pool_field(&st2, "active"), Some(1), "job 2 did not claim daemon 2 warm VM: {st2}");
    assert!(job1.0.try_wait().unwrap().is_none(), "job 1 exited before true overlap with job 2");

    // 6. Resume job 1 while job 2 is mid-job in daemon 2's warm VM: job 1 must fail without
    // publishing a patch and without disturbing job 2's active VM.
    job1_paused.1 = false;
    unsafe { libc::kill(job1_paused.0, libc::SIGCONT) };
    let job1_code = job1.wait(secs(15));
    let _ = job1_err_handle.join();
    assert_ne!(job1_code, 0, "job 1 unexpectedly succeeded after losing daemon 1");
    assert!(!p1.exists(), "job 1 published a patch after losing its VM lease");
    let st2_still = pool_status(&pool_sock).expect("daemon 2 status after job 1 exited");
    assert_eq!(pool_field(&st2_still, "active"), Some(1), "job 1 disturbed job 2's warm VM: {st2_still}");

    // 7. Resume job 2: it must complete on daemon 2's warm VM (`releases=1`) with only its own edit.
    job2_paused.1 = false;
    unsafe { libc::kill(job2_paused.0, libc::SIGCONT) };
    let job2_code = job2.wait(secs(30));
    let job2_err = job2_err_handle.join().unwrap_or_default();
    assert_eq!(job2_code, 0, "job 2 failed: {}", text(&job2_err));
    let p2_text = fs::read_to_string(&p2).unwrap();
    assert!(p2_text.contains("+job2"), "job 2 patch missing expected edit: {p2_text}");
    assert!(!p2_text.contains("job1"), "job 2 patch contaminated by job 1: {p2_text}");
    let st2_done = wait_idle();
    assert_eq!(
        pool_field(&st2_done, "releases"),
        Some(1),
        "job 2 did not complete on daemon 2's warm VM: {st2_done}"
    );

    let stop_out = run(Command::new(&sandbox_bin).args(["pool-stop", s(&seed_dir)]), secs(15));
    assert_eq!(code(stop_out.status), 0, "{}", text(&stop_out.stderr));
    assert_eq!(daemon2.wait(secs(10)), 0);
    assert!(!pool_dir.exists());
    assert_eq!(machine_processes_for(&pool_dir), Vec::<String>::new());
    no_new_guests(&before);
}

#[test]
fn test_pool_serve_directory_guards_and_empty_recovery() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let _vm = vm_lock();
    let tmp = tempdir();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let sandbox_bin = release("sandbox");
    let seed_dir = seed();

    // 1. Foreign-owned directory (root-owned /var/empty) is refused.
    let foreign_root = Path::new("/var/empty");
    let out_root = run(
        Command::new(&sandbox_bin).args(["pool-serve", s(foreign_root), s(&seed_dir)]),
        secs(10),
    );
    assert_ne!(code(out_root.status), 0, "pool-serve should refuse foreign-owned directory");

    // 2. World-writable parent (/tmp) is refused without touching the target directory.
    let tmp_bad = PathBuf::from(format!("/tmp/lp-test-{}", &uuid_hex()[..8]));
    fs::create_dir(&tmp_bad).unwrap();
    fs::set_permissions(&tmp_bad, fs::Permissions::from_mode(0o700)).unwrap();
    let tmp_keep = tmp_bad.join("keep.txt");
    fs::write(&tmp_keep, b"untouched").unwrap();
    let out_parent = run(
        Command::new(&sandbox_bin).args(["pool-serve", s(&tmp_bad), s(&seed_dir)]),
        secs(10),
    );
    let keep_after = fs::read(&tmp_keep).ok();
    let _ = fs::remove_dir_all(&tmp_bad);
    assert_ne!(code(out_parent.status), 0, "pool-serve should refuse world-writable parent /tmp");
    assert_eq!(keep_after.as_deref(), Some(b"untouched".as_slice()));

    // 3. Self-owned directory with loose permissions (0755) is refused and untouched.
    let loose = tmp.path().join("l");
    assert!(litevm::pool_dir_fits_unix_socket(&loose));
    fs::create_dir(&loose).unwrap();
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
    let loose_keep = loose.join("keep.txt");
    fs::write(&loose_keep, b"stay").unwrap();
    let out_loose = run(
        Command::new(&sandbox_bin).args(["pool-serve", s(&loose), s(&seed_dir)]),
        secs(10),
    );
    assert_ne!(code(out_loose.status), 0, "pool-serve should refuse 0755 directory");
    assert_eq!(fs::read(&loose_keep).unwrap(), b"stay");

    // 4. Self-owned 0700 non-empty directory without marker is refused and untouched.
    let foreign = tmp.path().join("f");
    assert!(litevm::pool_dir_fits_unix_socket(&foreign));
    fs::create_dir(&foreign).unwrap();
    fs::set_permissions(&foreign, fs::Permissions::from_mode(0o700)).unwrap();
    let precious = foreign.join("precious.txt");
    fs::write(&precious, b"do not delete").unwrap();
    let out = run(
        Command::new(&sandbox_bin).args(["pool-serve", s(&foreign), s(&seed_dir)]),
        secs(10),
    );
    assert_ne!(code(out.status), 0, "pool-serve should refuse non-empty directory without marker");
    assert!(foreign.exists(), "foreign directory was deleted");
    assert_eq!(fs::read(&precious).unwrap(), b"do not delete");

    // 5. Path exceeding Unix sun_path limit fails clearly.
    let too_long = tmp.path().join("a".repeat(80));
    assert!(!litevm::pool_dir_fits_unix_socket(&too_long));
    let out_long = run(
        Command::new(&sandbox_bin).args(["pool-serve", s(&too_long), s(&seed_dir)]),
        secs(10),
    );
    assert_ne!(code(out_long.status), 0, "pool-serve should reject overly long socket path");
    assert!(!too_long.exists());

    // 6. Empty self-owned 0700 directory recovers cleanly (crash between mkdir and marker write).
    let empty = tmp.path().join("e");
    assert!(litevm::pool_dir_fits_unix_socket(&empty));
    fs::create_dir(&empty).unwrap();
    fs::set_permissions(&empty, fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(&sandbox_bin);
    cmd.env("LITEVM_POOL_SIZE", "1")
        .env("LITEVM_POOL_IDLE_SECS", "15")
        .args(["pool-serve", s(&empty), s(&seed_dir)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut daemon = Spawned(cmd.spawn().unwrap());
    let sock = empty.join("p.sock");
    let deadline = Instant::now() + secs(15);
    while pool_status(&sock).is_none() {
        assert!(Instant::now() < deadline, "daemon did not recover empty pool dir");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(empty.join(".litevm-pool-v1").is_file());
    assert!(pool_shutdown(&sock));
    assert_eq!(daemon.wait(secs(15)), 0);
    assert!(!empty.exists(), "recovered pool dir was not cleaned up on shutdown");
    assert_eq!(machine_processes_for(&empty), Vec::<String>::new());
}

#[test]
fn test_pool_owned_env_outside_pool_does_not_kill_caller_group() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let sandbox_bin = release("sandbox");
    let seed_dir = seed();

    // 1. Direct sandbox invocation with inherited LITEVM_POOL_OWNED=1 and stdin=/dev/null
    // when sandbox is NOT its own process group leader must not arm the watchdog or kill its parent group.
    let grants = root.join("grants.json");
    fs::write(&grants, b"{}").unwrap();
    let disk = root.join("disk");
    let sock = root.join("s");
    let br = run(
        Command::new(&sandbox_bin)
            .env("LITEVM_EPHEMERAL", "1")
            .args(["machine-branch", s(&seed_dir), s(&disk), s(&grants)]),
        secs(30),
    );
    assert_eq!(code(br.status), 0, "{}", text(&br.stderr));

    let out = run(
        Command::new("/bin/sh")
            .process_group(0)
            .args([
                "-ec",
                "LITEVM_POOL_OWNED=1 LITEVM_EPHEMERAL=1 \"$1\" machine-start \"$2\" \"$3\" </dev/null >/dev/null 2>&1 & \
                 pid=$!; \
                 i=0; while [ ! -S \"$3\" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done; \
                 test -S \"$3\"; \
                 kill -0 \"$pid\"; \
                 kill -9 \"$pid\" 2>/dev/null || true; \
                 wait \"$pid\" 2>/dev/null || true; \
                 echo GROUP_SURVIVED",
                "sh",
                s(&sandbox_bin),
                s(&disk),
                s(&sock),
            ]),
        secs(30),
    );
    // Clean up any child krun-bridge tied to `sock` if still exiting.
    for _ in 0..40 {
        if machine_processes_for(root).is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(code(out.status), 0, "caller shell group was killed: {}", text(&out.stderr));
    assert!(text(&out.stdout).contains("GROUP_SURVIVED"), "missing marker: {}", text(&out.stdout));

    // 2. Cold `litevm run` with inherited LITEVM_POOL_OWNED=1 must scrub the variable so
    // its own setsid() child does not immediately self-kill on /dev/null stdin EOF.
    let repo = root.join("repo");
    make_fixture_repo(&repo);
    let patch = root.join("cold-env.patch");
    let cold = run(
        Command::new(cli())
            .env("LITEVM_POOL", "0")
            .env("LITEVM_POOL_OWNED", "1")
            .args(["run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&patch), "--", "true"]),
        secs(60),
    );
    assert_eq!(code(cold.status), 0, "cold litevm run failed with inherited LITEVM_POOL_OWNED=1: {}", text(&cold.stderr));
}

#[test]
fn test_stale_pgid_pointing_to_other_live_sandbox_is_not_killed() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let sandbox_bin = release("sandbox");
    let seed_dir = seed();

    // 1. Start an unrelated live `sandbox machine-start` in its own process group.
    let other_dir = root.join("o");
    fs::create_dir(&other_dir).unwrap();
    fs::set_permissions(&other_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let grants = other_dir.join("grants.json");
    fs::write(&grants, b"{}").unwrap();
    let other_disk = other_dir.join("disk");
    let other_sock = other_dir.join("s");
    let br = run(
        Command::new(&sandbox_bin)
            .env("LITEVM_EPHEMERAL", "1")
            .args(["machine-branch", s(&seed_dir), s(&other_disk), s(&grants)]),
        secs(30),
    );
    assert_eq!(code(br.status), 0, "{}", text(&br.stderr));

    let mut other_cmd = Command::new(&sandbox_bin);
    other_cmd
        .env("LITEVM_EPHEMERAL", "1")
        .env_remove("LITEVM_POOL_OWNED")
        .args(["machine-start", s(&other_disk), s(&other_sock)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        other_cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    struct PgrpGuard(std::process::Child);
    impl Drop for PgrpGuard {
        fn drop(&mut self) {
            let pid = self.0.id() as libc::pid_t;
            unsafe { libc::killpg(pid, libc::SIGKILL) };
            let _ = self.0.wait();
        }
    }
    let mut other = PgrpGuard(other_cmd.spawn().unwrap());
    let other_pid = other.0.id();
    let deadline = Instant::now() + secs(15);
    while !other_sock.exists() {
        assert!(other.0.try_wait().unwrap().is_none(), "unrelated sandbox exited early");
        assert!(Instant::now() < deadline, "unrelated sandbox socket did not appear");
        thread::sleep(Duration::from_millis(20));
    }

    // 2. Seed a pool dir with TWO stale marked VM dirs:
    //    - `v-deadbeef-1`: `pgid` points at the unrelated `other_pid` (must NOT be killed).
    //    - `v-match001-1`: `pgid` points at a live `sandbox machine-start` launched with THAT
    //      exact vm dir's disk and socket (MUST be killed by `reap_stale_vm_dir`).
    let pool_dir = root.join("p");
    assert!(litevm::pool_dir_fits_unix_socket(&pool_dir));
    fs::create_dir(&pool_dir).unwrap();
    fs::set_permissions(&pool_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(pool_dir.join(".litevm-pool-v1"), b"").unwrap();

    let stale_other = pool_dir.join("v-deadbeef-1");
    fs::create_dir(&stale_other).unwrap();
    fs::set_permissions(&stale_other, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(stale_other.join(".vm"), b"").unwrap();
    fs::write(stale_other.join("pgid"), format!("{other_pid}\n")).unwrap();

    let stale_match = pool_dir.join("v-match001-1");
    fs::create_dir(&stale_match).unwrap();
    fs::set_permissions(&stale_match, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(stale_match.join(".vm"), b"").unwrap();
    let match_grants = stale_match.join("grants.json");
    fs::write(&match_grants, b"{}").unwrap();
    let match_disk = stale_match.join("disk");
    let match_sock = stale_match.join("s");
    let br2 = run(
        Command::new(&sandbox_bin)
            .env("LITEVM_EPHEMERAL", "1")
            .args(["machine-branch", s(&seed_dir), s(&match_disk), s(&match_grants)]),
        secs(30),
    );
    assert_eq!(code(br2.status), 0, "{}", text(&br2.stderr));
    let mut match_cmd = Command::new(&sandbox_bin);
    match_cmd
        .env("LITEVM_EPHEMERAL", "1")
        .env_remove("LITEVM_POOL_OWNED")
        .args(["machine-start", s(&match_disk), s(&match_sock)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        match_cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut matching = PgrpGuard(match_cmd.spawn().unwrap());
    let matching_pid = matching.0.id();
    let deadline = Instant::now() + secs(15);
    while !match_sock.exists() {
        assert!(matching.0.try_wait().unwrap().is_none(), "matching stale sandbox exited early");
        assert!(Instant::now() < deadline, "matching stale sandbox socket did not appear");
        thread::sleep(Duration::from_millis(20));
    }
    // Wait until `matching` is fully booted and idle so deleting its directory alone cannot stop it.
    {
        let mut mc = UnixStream::connect(&match_sock).expect("connect to matching stale sandbox");
        mc.set_read_timeout(Some(secs(10))).unwrap();
        mc.set_write_timeout(Some(secs(10))).unwrap();
        litevm::write_frame(&mut mc, b"/bin/true").unwrap();
        assert_eq!(litevm::read_number(&mut mc).unwrap(), 0);
        let _ = litevm::read_frame(&mut mc).unwrap();
        let _ = litevm::read_frame(&mut mc).unwrap();
    }
    fs::write(stale_match.join("pgid"), format!("{matching_pid}\n")).unwrap();

    // 3. Start `pool-serve` on `pool_dir`: it must kill `matching` and remove both stale dirs
    //    while leaving the unrelated `other` sandbox completely untouched.
    let mut d_cmd = Command::new(&sandbox_bin);
    d_cmd
        .env("LITEVM_POOL_SIZE", "1")
        .env("LITEVM_POOL_IDLE_SECS", "15")
        .args(["pool-serve", s(&pool_dir), s(&seed_dir)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        d_cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut daemon = Spawned(d_cmd.spawn().unwrap());
    let pool_sock = pool_dir.join("p.sock");
    let deadline = Instant::now() + secs(15);
    while pool_status(&pool_sock).is_none() {
        assert!(Instant::now() < deadline, "pool daemon did not start");
        thread::sleep(Duration::from_millis(20));
    }

    assert!(!stale_other.exists(), "stale unrelated-pgid vm directory should be removed");
    assert!(!stale_match.exists(), "stale matching-pgid vm directory should be removed");
    let match_status = wait(&mut matching.0, secs(5))
        .expect("stale sandbox whose argv matched its own vm dir was NOT killed by reap_stale_vm_dir");
    assert_eq!(
        code(match_status),
        -libc::SIGKILL,
        "matching stale sandbox should be SIGKILLed by reap_stale_vm_dir"
    );
    assert!(other.0.try_wait().unwrap().is_none(), "unrelated live sandbox was killed by stale pgid reap!");

    // Confirm the unrelated sandbox still answers RPCs normally.
    let mut client = UnixStream::connect(&other_sock).expect("connect to unrelated sandbox");
    client.set_read_timeout(Some(secs(10))).unwrap();
    client.set_write_timeout(Some(secs(10))).unwrap();
    litevm::write_frame(&mut client, b"/bin/true").unwrap();
    assert_eq!(litevm::read_number(&mut client).unwrap(), 0);
    let _ = litevm::read_frame(&mut client).unwrap();
    let _ = litevm::read_frame(&mut client).unwrap();

    assert!(pool_shutdown(&pool_sock));
    assert_eq!(daemon.wait(secs(15)), 0);
    assert!(!pool_dir.exists());
    drop(other);
    assert_eq!(machine_processes_for(root), Vec::<String>::new());
}
