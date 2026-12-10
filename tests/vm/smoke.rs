//! The post-build smoke check: the local agent CLI against a disposable checkout and real microVMs.
use super::support::*;
use std::fs;
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;

const EDIT: &str = r#"
test "$(cat old.txt)" = committed
test ! -e private.txt
test "$(id -u)" = 12345
test -z "$(git remote)"
echo edit > old.txt
rm delete-me
printf '\000\377' > new.bin
ln -s old.txt shortcut
"#;

#[test]
fn smoke() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let root = tmp.path();
    let repo = root.join("source");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "--template="]);
    fs::write(repo.join("old.txt"), "committed\n").unwrap();
    fs::write(repo.join("delete-me"), "").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["-c", "user.name=test", "-c", "user.email=test@local", "commit", "-qm", "base"]);
    fs::write(repo.join("old.txt"), "private unstaged change\n").unwrap();
    fs::write(repo.join("private.txt"), "local only").unwrap();
    let initial_status = git(&repo, &["status", "--porcelain=v1"]);
    let before_guests = guests();

    let job = |name: &str, script: &str, timeout: u32| -> Output {
        run(Command::new(cli()).arg("run").arg("--repo").arg(&repo).args(["--timeout", &timeout.to_string()])
            .arg("--patch").arg(root.join(name)).args(["--", "sh", "-ec", script]), Duration::from_secs(60))
    };

    let (edit, failure) = thread::scope(|s| {
        let edited = s.spawn(|| job("success.patch", EDIT, 20));
        let failed = s.spawn(|| job("failure.patch", "echo evidence >&2; exit 37", 20));
        (edited.join().unwrap(), failed.join().unwrap())
    });
    assert_eq!(code(edit.status), 0, "{}", text(&edit.stderr));
    let result = json(&edit.stdout);
    assert!(result["bytes"].as_u64().unwrap() > 0);
    assert_eq!(result["commit"], text(&git(&repo, &["rev-parse", "HEAD"])).trim());
    assert_eq!(code(failure.status), 37);
    assert!(text(&failure.stderr).contains("evidence"));
    assert!(!root.join("failure.patch").exists());

    let clean = root.join("review");
    let cloned = run(Command::new("git").args(["clone", "-q", "--no-local"]).arg(&repo).arg(&clean), Duration::from_secs(60));
    assert!(cloned.status.success(), "{}", text(&cloned.stderr));
    git(&clean, &["apply", "--index", root.join("success.patch").to_str().unwrap()]);
    assert_eq!(fs::read(clean.join("new.bin")).unwrap(), [0, 255]);
    assert!(clean.join("shortcut").is_symlink() && !clean.join("delete-me").exists());
    assert_eq!(text(&git(&clean, &["write-tree"])).trim(), result["tree"]);
    assert_eq!(code(job("timeout.patch", "sleep 30", 1).status), 124);
    assert!(!root.join("timeout.patch").exists());
    let original = fs::read(root.join("success.patch")).unwrap();
    assert_ne!(code(job("success.patch", "true", 20).status), 0);
    assert_eq!(fs::read(root.join("success.patch")).unwrap(), original);
    assert_eq!(fs::read_to_string(repo.join("old.txt")).unwrap(), "private unstaged change\n");
    assert_eq!(initial_status, git(&repo, &["status", "--porcelain=v1"]));
    assert_eq!(new_guests(&before_guests), Vec::<std::path::PathBuf>::new());
    println!("Passed concurrent success/failure, timeout, verified binary/add/delete/symlink patch, \
              no overwrite, dirty checkout isolation and disposable workspace cleanup.");
}

const LOOPBACK: &str = r#"
import os, socket, sys
assert os.listdir("/sys/class/net") == ["lo"], os.listdir("/sys/class/net")
assert open("/proc/net/route").read().count("\n") == 1, "guest has a route out"
server = socket.socket()
server.bind(("127.0.0.1", 0))
server.listen(1)
client = socket.create_connection(server.getsockname(), timeout=5)
conn, _ = server.accept()
client.sendall(b"loopback-ok")
print(conn.recv(32).decode(), file=sys.stderr)
"#;

#[test]
fn loopback() {
    let _vm = vm_lock();
    let tmp = tempdir();
    let repo = tmp.path().join("source");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "--template="]);
    fs::write(repo.join("README"), "x\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["-c", "user.name=test", "-c", "user.email=test@local", "commit", "-qm", "base"]);
    let out = run(Command::new(cli()).arg("run").arg("--repo").arg(&repo).args(["--timeout", "20"])
        .arg("--patch").arg(tmp.path().join("loopback.patch")).args(["--", "python3", "-c", LOOPBACK]),
        Duration::from_secs(60));
    assert_eq!(code(out.status), 0, "{}", text(&out.stderr));
    assert_eq!(text(&out.stderr).trim(), "loopback-ok");
}
