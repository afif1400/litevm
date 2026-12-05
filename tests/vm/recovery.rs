//! Recovery boundaries on private sparse disks, without booting a VM.
use super::support::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn write(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

fn read(path: &Path) -> Value {
    json(&fs::read(path).unwrap())
}

fn binding(disk: &Path) -> Value {
    let raw = fs::read(disk.join("machine.json")).unwrap();
    json!({
        "workspace_id": json(&raw)["workspace_id"], "directory": identity(disk),
        "disk": identity(&disk.join("workspace.ext4")), "checksum": sha256_hex(&raw),
    })
}

fn machine(path: &Path) {
    fs::create_dir(path).unwrap();
    let raw = serde_json::to_vec(&json!({"workspace_id": uuid_hex(), "profile": {"workspace_mib": 64}})).unwrap();
    fs::write(path.join("machine.json"), &raw).unwrap();
    fs::write(path.join("machine.sha256"), sha256_hex(&raw)).unwrap();
    fs::File::create(path.join("workspace.ext4")).unwrap().set_len(64 << 20).unwrap();
}

fn mkdir_private(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn entries(dir: &Path) -> BTreeSet<PathBuf> {
    fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect()
}

struct Recovery {
    root: PathBuf,
    disk: PathBuf,
    owner: Value,
    instance: String,
    runtime: PathBuf,
    _store: tempfile::TempDir,
}

impl Recovery {
    fn new() -> Self {
        let store = tempdir();
        let root = store.path().to_owned();
        fs::create_dir(root.join(".locks")).unwrap();
        let disk = root.join("target");
        machine(&disk);
        let owner = binding(&disk);
        let instance = uuid_hex();
        let runtime = Path::new("/tmp").join(format!("litevm-{instance}"));
        mkdir_private(&runtime);
        let fixture = Recovery { root, disk, owner, instance, runtime, _store: store };
        write(&fixture.registry(&fixture.disk), &fixture.owner);
        fixture
    }

    fn registry(&self, disk: &Path) -> PathBuf {
        self.root.join(".locks").join(format!("{}.owner", name(disk)))
    }

    fn transaction(&self, disk: &Path, intent: Option<Value>) -> PathBuf {
        let tx = self.root.join(".locks").join(format!("{}.txn", name(disk)));
        mkdir_private(&tx);
        if let Some(intent) = intent {
            write(&tx.join("intent"), &intent);
        }
        tx
    }

    fn call_with(&self, cli: &Path, args: &[&str]) -> Output {
        run(Command::new(cli).args(args).env("LITEVM_WORKSPACES", &self.root), Duration::from_secs(30))
    }

    fn ok(&self, args: &[&str]) -> Value {
        let result = self.call_with(&cli(), args);
        assert_eq!(code(result.status), 0, "{}", text(&result.stderr));
        json(&result.stdout)
    }

    fn reject_with(&self, cli: &Path, expected: &str, args: &[&str]) {
        let result = self.call_with(cli, args);
        assert_eq!(code(result.status), 1, "{}", text(&result.stderr));
        assert!(text(&result.stderr).contains(expected), "{expected:?} not in {}", text(&result.stderr));
    }

    fn reject(&self, expected: &str, args: &[&str]) {
        self.reject_with(&cli(), expected, args)
    }

    fn recover_name(&self, name: &str) -> Value {
        self.ok(&["recover", name, "--expire-after", "3600"])
    }

    fn recover(&self) -> Value {
        self.recover_name("target")
    }

    fn state(&self) -> Value {
        self.recover()["state"].clone()
    }

    fn boot(&self) -> PathBuf {
        let session = self.disk.join(".session");
        fs::create_dir(&session).unwrap();
        write(&session.join("boot"), &json!({"owner": self.owner, "instance": self.instance, "dir": identity(&self.runtime)}));
        write(&self.runtime.join("owner"), &read(&session.join("boot")));
        write(&self.disk.join("instance.json"), &json!(self.instance));
        session
    }
}

impl Drop for Recovery {
    fn drop(&mut self) {
        if self.runtime.exists() {
            let _ = fs::remove_file(self.runtime.join("owner"));
            let removed = fs::remove_dir(&self.runtime);
            if !std::thread::panicking() {
                removed.unwrap();
            }
        }
    }
}

fn name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

/// A name `NamedTemporaryFile` could produce; with mode 0600 the store treats it as unpublished.
fn py_temp_name() -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let random: String = random_bytes()[..8].iter().map(|b| CHARS[*b as usize % CHARS.len()] as char).collect();
    format!("tmp{random}")
}

#[test]
fn test_incompatible_controller_leaves_stopped_workspace_intact() {
    let t = Recovery::new();
    let checkout = t.root.join(".pilot");
    let cli = pilot_cli(&checkout);
    write_exec(&checkout.join("target/release/sandbox"), "#!/bin/sh\nexit 1\n", 0o700);
    let before = entries(&t.disk);
    t.reject_with(&cli, "incompatible sandbox", &["start", "target"]);
    assert_eq!(entries(&t.disk), before);
    assert_eq!(t.state(), "stopped");
}

#[test]
fn test_export_preserves_existing_destination() {
    let t = Recovery::new();
    let tmp = tempdir();
    let dest = tmp.path().join("copy.ext4");
    fs::write(&dest, "keep").unwrap();
    t.reject("destination already exists", &["recover", "target", "--copy-image", dest.to_str().unwrap()]);
    assert_eq!(fs::read(&dest).unwrap(), b"keep");
}

#[test]
fn test_export_requires_a_workspace() {
    let t = Recovery::new();
    let tmp = tempdir();
    let dest = tmp.path().join("copy.ext4");
    t.reject("unknown workspace", &["recover", "absent", "--copy-image", dest.to_str().unwrap()]);
    assert!(!dest.exists());
}

#[test]
fn test_export_rejects_case_alias_of_store() {
    let t = Recovery::new();
    let alias = t.root.with_file_name(name(&t.root).to_uppercase()).join(name(&t.disk));
    if !alias.exists() {
        eprintln!("skipped: case-sensitive filesystem");
        return;
    }
    t.reject("outside the workspace store", &["recover", "target", "--copy-image", alias.join("copy.ext4").to_str().unwrap()]);
    assert!(!t.disk.join("copy.ext4").exists());
}

#[test]
fn test_interrupted_start_no_ready() {
    let t = Recovery::new();
    t.boot();
    assert_eq!(t.state(), "inspection");
    assert!(t.disk.join("workspace.ext4").is_file());
}

#[test]
fn test_interrupted_stop_after_flush() {
    let t = Recovery::new();
    let session = t.boot();
    write(&session.join("clean"), &json!(true));
    assert_eq!(t.state(), "stopped");
    assert_eq!(t.state(), "stopped");
}

#[test]
fn test_unpublished_intent_retry() {
    let t = Recovery::new();
    for (disk, state) in [(t.disk.clone(), "stopped"), (t.root.join("new"), "absent")] {
        let tx = t.transaction(&disk, None);
        fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(tx.join(py_temp_name()))
            .unwrap().write_all(b"{\"op\":").unwrap();
        assert_eq!(t.recover_name(&name(&disk))["state"], state);
        assert!(!tx.exists());
    }
    assert_eq!(binding(&t.disk), t.owner);
}

#[test]
fn test_unknown_unpublished_transaction() {
    let t = Recovery::new();
    let tx = t.transaction(&t.disk, None);
    std::os::unix::fs::symlink(t.disk.join("machine.json"), tx.join("tmp12345678")).unwrap();
    assert_eq!(t.state(), "inspection");
    assert!(tx.join("tmp12345678").is_symlink());
}

#[test]
fn test_prelaunch_before_boot_publication() {
    let t = Recovery::new();
    let session = t.boot();
    let boot = read(&session.join("boot"));
    write(&t.disk.join(".prelaunch-v2"), &json!({"boot": boot, "owner": t.owner, "instance": t.instance}));
    fs::remove_file(session.join("boot")).unwrap();
    assert_eq!(t.state(), "stopped");
    assert_eq!(t.state(), "stopped");
}

#[test]
fn test_legacy_proof_remains_ambiguous() {
    let t = Recovery::new();
    let session = t.boot();
    let boot = read(&session.join("boot"));
    write(&t.disk.join(".prelaunch"), &json!({"boot": boot, "owner": t.owner, "instance": t.instance}));
    for _ in 0..2 {
        assert_eq!(t.state(), "inspection");
        assert!(t.disk.join(".prelaunch").is_file());
    }
}

#[test]
fn test_retry_partial_retirement() {
    // State left by a clean-stop retirement that died while clearing the session.
    let t = Recovery::new();
    let session = t.boot();
    let boot = read(&session.join("boot"));
    write(&t.disk.join(".retiring"), &json!({"instance": t.instance, "owner": t.owner, "session": identity(&session), "boot": boot}));
    fs::remove_file(t.runtime.join("owner")).unwrap();
    fs::remove_dir(&t.runtime).unwrap();
    fs::remove_file(t.disk.join("instance.json")).unwrap();
    fs::remove_file(session.join("boot")).unwrap();
    fs::OpenOptions::new().create(true).write(true).mode(0o600).open(session.join(".tmp123abc")).unwrap();
    assert_eq!(t.state(), "stopped");
    assert_eq!(t.state(), "stopped");
}

#[test]
fn test_retry_reads_the_retirement_proof_the_cli_wrote() {
    let t = Recovery::new();
    let session = t.boot();
    write(&session.join("clean"), &json!(true));
    let stray = session.join("stray");
    fs::write(&stray, "x").unwrap();
    assert_eq!(t.state(), "inspection");
    assert!(t.disk.join(".retiring").is_file());
    fs::remove_file(&stray).unwrap();
    assert_eq!(t.state(), "stopped");
    assert!(!t.disk.join(".retiring").exists());
    assert!(!session.exists());
}

#[test]
fn test_malformed_ready_record_is_not_retired() {
    let t = Recovery::new();
    let session = t.boot();
    write(&session.join("clean"), &json!(true));
    write(&session.join("ready"), &json!({"sockets": []}));
    assert_eq!(t.state(), "inspection");
    assert!(session.is_dir());
}

#[test]
fn test_interrupted_create_published() {
    let t = Recovery::new();
    let tx = t.transaction(&t.disk, Some(json!({"op": "create", "id": t.owner["workspace_id"]})));
    fs::rename(&t.disk, tx.join("disk")).unwrap();
    assert_eq!(t.recover()["workspace_id"], t.owner["workspace_id"]);
    assert_eq!(t.state(), "stopped");
}

#[test]
fn test_partial_create() {
    let t = Recovery::new();
    let target = t.root.join("new");
    let tx = t.transaction(&target, Some(json!({"op": "create", "id": uuid_hex()})));
    fs::create_dir(tx.join(".machine-unfinished")).unwrap();
    let result = t.recover_name("new");
    assert_eq!(result["state"], "inspection");
    assert!(result["reason"].as_str().unwrap().contains("incomplete transaction"), "{result}");
    assert!(!target.exists());
    assert!(tx.join(".machine-unfinished").is_dir());
}

#[test]
fn test_interrupted_delete_after_rename() {
    let t = Recovery::new();
    let tx = t.transaction(&t.disk, Some(json!({"op": "delete", "owner": t.owner})));
    fs::rename(&t.disk, tx.join("disk")).unwrap();
    assert_eq!(t.state(), "absent");
    assert_eq!(t.state(), "absent");
    assert!(!tx.exists());
}

#[test]
fn test_delete_conflicting_replacement() {
    let t = Recovery::new();
    let tx = t.transaction(&t.disk, Some(json!({"op": "delete", "owner": t.owner})));
    fs::rename(&t.disk, tx.join("disk")).unwrap();
    machine(&t.disk);
    assert_eq!(t.state(), "inspection");
    assert!(t.disk.join("workspace.ext4").exists());
    assert!(tx.join("disk/workspace.ext4").exists());
}

#[test]
fn test_unknown_disk() {
    let t = Recovery::new();
    fs::rename(t.disk.join("workspace.ext4"), t.disk.join("saved")).unwrap();
    fs::File::create(t.disk.join("workspace.ext4")).unwrap();
    assert_eq!(t.state(), "inspection");
    assert!(t.disk.join("saved").exists());
}

#[test]
fn test_legacy_stopped_and_unproved_instance() {
    let t = Recovery::new();
    fs::remove_file(t.registry(&t.disk)).unwrap();
    assert_eq!(t.state(), "stopped");
    write(&t.disk.join("instance.json"), &json!(t.instance));
    assert_eq!(t.state(), "inspection");
}

#[test]
fn test_held_lease() {
    let t = Recovery::new();
    t.boot();
    let lease = fs::File::open(&t.disk).unwrap();
    assert_eq!(unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX) }, 0);
    assert_eq!(t.state(), "inspection");
    assert!(!t.disk.join(".session/interrupted").exists());
}

#[test]
fn test_expiry_only_owned_runtime() {
    let t = Recovery::new();
    let session = t.boot();
    let other = t.runtime.join("user-file");
    fs::File::create(&other).unwrap();
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _cleanup = RemoveOnDrop(other.clone());
    t.ok(&["recover", "target", "--expire-after", "0"]);
    assert!(other.exists());
    fs::remove_file(&other).unwrap();
    t.ok(&["recover", "target", "--expire-after", "0"]);
    assert!(!t.runtime.exists());
    assert!(session.join("interrupted").exists());
}

#[test]
fn test_quota_and_outcome_retention() {
    let t = Recovery::new();
    let session = t.boot();
    for i in 0..64 {
        let job = uuid_str();
        let record = if i == 0 {
            json!({"id": job, "state": "exited", "exit_code": 19})
        } else {
            json!({"id": job, "state": "running", "exit_code": null})
        };
        write(&session.join(&job), &record);
    }
    let first = t.recover();
    let jobs = first["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 64);
    assert_eq!(first, t.recover());
    let outcomes: Vec<Value> = jobs.iter().map(|j| t.ok(&["job-status", "target", j.as_str().unwrap()])).collect();
    assert_eq!(outcomes.iter().filter(|j| field(j, "state") == "interrupted").count(), 63);
    let exit_codes: Vec<&Value> = outcomes.iter().map(|j| field(j, "exit_code")).collect();
    assert!(exit_codes.iter().any(|c| **c == 19));
}

#[test]
fn test_guarded_delete_rejects_reused_name() {
    let t = Recovery::new();
    let id = t.owner["workspace_id"].as_str().unwrap().to_owned();
    let guard = ["delete", "target", "--workspace-id", &id];
    assert_eq!(t.ok(&guard)["state"], "deleted");
    assert_eq!(t.ok(&guard)["state"], "absent");
    machine(&t.disk);
    t.reject("workspace ID mismatch", &guard);
    assert!(t.disk.join("workspace.ext4").exists());
}

#[test]
fn test_replaced_runtime_proof() {
    let t = Recovery::new();
    let session = t.boot();
    write(&t.runtime.join("owner"), &json!({"different": "owner"}));
    t.ok(&["recover", "target", "--expire-after", "0"]);
    assert!(t.runtime.is_dir());
    assert!(session.join("interrupted").exists());
}

#[test]
fn test_unconfirmed_submission() {
    let t = Recovery::new();
    let session = t.boot();
    let job = uuid_str();
    write(&session.join("pending"), &json!({"id": job, "state": "running", "exit_code": null}));
    assert_eq!(t.recover()["jobs"], json!([format!("{}.{job}", t.instance)]));
    assert_eq!(read(&session.join(&job))["admission"], "unconfirmed");
}
