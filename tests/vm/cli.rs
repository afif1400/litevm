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

    let pool_sock = pool_dir.join("pool.sock");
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
    let claims_before = pool_field(&status_before, "claims").expect("claims field in status");
    assert_eq!(claims_before, 0, "unexpected status before warm claim: {status_before}");

    // 3. Second run claims the pre-booted VM and must see a clean single-use workspace.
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
    let claims_after = pool_field(&status_after, "claims").expect("claims field in status");
    assert_eq!(
        claims_after,
        claims_before + 1,
        "second run fell back to cold boot instead of claiming warm VM: {status_after}"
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
    let temp_sock = temp_pool_dir.join("pool.sock");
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
    let pool_sock = pool_dir.join("pool.sock");

    // Warm up the pool to idle=1.
    let warmup_patch = root.join("warmup.patch");
    let warmup = run(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .env("LITEVM_POOL_IDLE_SECS", "30")
            .args(["run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&warmup_patch), "--", "true"]),
        secs(60),
    );
    assert_eq!(code(warmup.status), 0, "{}", text(&warmup.stderr));
    let deadline = Instant::now() + secs(15);
    while Instant::now() < deadline {
        if let Some(st) = pool_status(&pool_sock) {
            if st.contains("idle=1") && st.contains("active=0") {
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let daemon_pids = pool_daemon_pids_for(&pool_dir);
    assert_eq!(daemon_pids.len(), 1, "expected one pool-serve daemon, found {daemon_pids:?}");
    let daemon_pid = daemon_pids[0];

    // Start job1 that claims the warm VM, announces start on stderr, then sleeps 3s before editing.
    let p1 = root.join("job1.patch");
    let mut job1 = Spawned(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .env("LITEVM_POOL_IDLE_SECS", "30")
            .args([
                "run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&p1),
                "--", "sh", "-ec", "echo JOB1_STARTED >&2; sleep 3; echo job1 > old.txt",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stderr = job1.0.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut buf = [0u8; 256];
        let mut seen = String::new();
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            if seen.contains("JOB1_STARTED") {
                let _ = tx.send(());
                break;
            }
        }
        let mut rest = Vec::new();
        let _ = stderr.read_to_end(&mut rest);
    });
    rx.recv_timeout(secs(15)).expect("job1 did not start in warm VM");
    let st_active = pool_status(&pool_sock).expect("pool status while job1 active");
    assert_eq!(pool_field(&st_active, "claims"), Some(1), "job1 did not claim warm VM: {st_active}");

    // SIGKILL the pool daemon while job1 is executing.
    unsafe { libc::kill(daemon_pid, libc::SIGKILL) };

    // Wait for the orphaned warm VM to die promptly via the stdin ownership watchdog.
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

    // Run job2 immediately; it must start a fresh daemon / VM and succeed with its own patch.
    let p2 = root.join("job2.patch");
    let job2 = run(
        Command::new(cli())
            .env("LITEVM_POOL_SIZE", "1")
            .env("LITEVM_POOL_IDLE_SECS", "30")
            .args([
                "run", "--seed", s(&seed_dir), "--repo", s(&repo), "--patch", s(&p2),
                "--", "sh", "-ec", "echo job2 > old.txt",
            ]),
        secs(60),
    );
    assert_eq!(code(job2.status), 0, "{}", text(&job2.stderr));
    let p2_text = fs::read_to_string(&p2).unwrap();
    assert!(p2_text.contains("+job2"), "job2 patch missing expected edit: {p2_text}");
    assert!(!p2_text.contains("job1"), "job2 patch contaminated by job1: {p2_text}");

    // job1 must fail and never publish a patch.
    let job1_code = job1.wait(secs(15));
    let _ = reader.join();
    assert_ne!(job1_code, 0, "job1 unexpectedly succeeded after pool daemon SIGKILL");
    assert!(!p1.exists(), "job1 published a patch after losing its VM lease");

    let stop_out = run(Command::new(&sandbox_bin).args(["pool-stop", s(&seed_dir)]), secs(15));
    assert_eq!(code(stop_out.status), 0, "{}", text(&stop_out.stderr));
    assert!(!pool_dir.exists());
    assert_eq!(machine_processes_for(&pool_dir), Vec::<String>::new());
    no_new_guests(&before);
}

#[test]
fn test_pool_serve_refuses_foreign_directory_without_marker() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir();
    let foreign = tmp.path().join("not-a-pool");
    fs::create_dir(&foreign).unwrap();
    fs::set_permissions(&foreign, fs::Permissions::from_mode(0o700)).unwrap();
    let precious = foreign.join("precious.txt");
    fs::write(&precious, b"do not delete").unwrap();

    let out = run(
        Command::new(release("sandbox")).args(["pool-serve", s(&foreign), s(&seed())]),
        secs(10),
    );
    assert_ne!(code(out.status), 0, "pool-serve should refuse directory without marker");
    assert!(foreign.exists(), "foreign directory was deleted");
    assert_eq!(fs::read(&precious).unwrap(), b"do not delete");
}
