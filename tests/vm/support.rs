use serde_json::Value;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

pub const SEATBELT_DENY_PYTHON: &str =
    r##"(version 1)(allow default)(deny process-exec (regex #"/(python[0-9.]*|Python)$"))"##;

pub fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

pub fn release(name: &str) -> PathBuf {
    let path = root().join("target/release").join(name);
    assert!(path.is_file(), "missing {}; run scripts/setup-local first", path.display());
    path
}

pub fn cli() -> PathBuf {
    release("litevm")
}

pub fn seed() -> PathBuf {
    let seed = root().join("out/litevm-seed");
    assert!(seed.is_dir(), "missing {}; run scripts/setup-local first", seed.display());
    seed
}

/// The fake helper from tests/fakes, which only a plain `cargo test` builds.
pub fn mock_sandbox() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let mock = exe.parent().unwrap().parent().unwrap().join("examples/mock-sandbox");
    assert!(mock.is_file(), "missing {}; run `cargo test --locked`, which builds examples", mock.display());
    mock
}

/// Serialises every test that boots a VM, sends signals or inspects /tmp, as unittest did.
pub fn vm_lock() -> MutexGuard<'static, ()> {
    static VM: Mutex<()> = Mutex::new(());
    for helper in ["litevm", "sandbox", "krun-bridge"] {
        release(helper);
    }
    seed();
    VM.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// `subprocess.run(..., capture_output=True, timeout=...)`: kills the child and fails on expiry.
pub fn run(cmd: &mut Command, timeout: Duration) -> Output {
    try_run(cmd, timeout).unwrap_or_else(|| panic!("{cmd:?} timed out after {timeout:?}"))
}

/// `run` for cleanup code, which must not panic while a failed test unwinds.
pub fn try_run(cmd: &mut Command, timeout: Duration) -> Option<Output> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .unwrap_or_else(|e| panic!("spawn {cmd:?}: {e}"));
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let Some(status) = wait(&mut child, timeout) else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let collect = |rx: mpsc::Receiver<Vec<u8>>| rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok();
    Some(Output { status, stdout: collect(stdout)?, stderr: collect(stderr)? })
}

pub fn drain(mut reader: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = reader.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    rx
}

pub fn wait(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Python's `returncode`: the exit code, or minus the signal number.
pub fn code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| -status.signal().unwrap())
}

/// A spawned child that is killed and reaped when the test ends, even on a failed assertion.
pub struct Spawned(pub Child);

impl Spawned {
    pub fn wait(&mut self, timeout: Duration) -> i32 {
        code(wait(&mut self.0, timeout).unwrap_or_else(|| panic!("child did not exit within {timeout:?}")))
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// `select.select([fd], [], [], timeout)` for reading.
pub fn readable(fd: &impl AsRawFd, timeout: Duration) -> bool {
    let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as libc::c_int) == 1 }
}

pub fn json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(bytes)))
}

/// Python's `record[key]`: a missing key fails the test instead of comparing as null.
pub fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or_else(|| panic!("missing {key} in {value}"))
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn guests() -> BTreeSet<PathBuf> {
    fs::read_dir("/tmp").unwrap().map(|e| e.unwrap())
        .filter(|e| e.file_name().to_string_lossy().starts_with("agent-vm-"))
        .map(|e| e.path()).collect()
}

pub fn new_guests(before: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    guests().difference(before).cloned().collect()
}

pub fn write_exec(path: &Path, content: &str, mode: u32) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

pub fn identity(path: &Path) -> Value {
    let st = fs::symlink_metadata(path).unwrap();
    serde_json::json!([st.dev(), st.ino()])
}

pub fn random_bytes() -> [u8; 16] {
    let mut bytes = [0; 16];
    fs::File::open("/dev/urandom").unwrap().read_exact(&mut bytes).unwrap();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}

/// `uuid.uuid4().hex`
pub fn uuid_hex() -> String {
    random_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// `str(uuid.uuid4())`
pub fn uuid_str() -> String {
    let h = uuid_hex();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// `subprocess.check_output(["git", "-C", repo, ...])`
pub fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(Command::new("git").arg("-C").arg(repo).args(args), Duration::from_secs(60));
    assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    out.stdout
}

pub fn make_fixture_repo(path: &Path) -> String {
    fs::create_dir(path).unwrap();
    git(path, &["init", "-q", "--template=", "--object-format=sha1"]);
    fs::write(path.join("old.txt"), "committed\n").unwrap();
    fs::write(path.join("delete-me"), "").unwrap();
    git(path, &["add", "."]);
    git(path, &["-c", "user.name=test", "-c", "user.email=test@local", "commit", "-qm", "base"]);
    fs::write(path.join("old.txt"), "private unstaged change\n").unwrap();
    fs::write(path.join("private.txt"), "local only").unwrap();
    text(&git(path, &["rev-parse", "HEAD"])).trim().to_owned()
}

/// A minimal PATH holding only git and mke2fs plus poisoned python shims.
pub struct NoPython {
    pub env: Vec<(&'static str, OsString)>,
    pub marker: PathBuf,
}

impl NoPython {
    pub fn new(root: &Path) -> Self {
        let bindir = root.join("no-python-bin");
        fs::create_dir(&bindir).unwrap();
        let marker = root.join("python-invoked.marker");
        for tool in ["git", "mke2fs"] {
            let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|dir| dir.join(tool)).find(|p| p.is_file())
                .unwrap_or_else(|| panic!("{tool} must be on PATH for tests"));
            std::os::unix::fs::symlink(found, bindir.join(tool)).unwrap();
        }
        for py in ["python", "python3", "python3.11", "python3.12", "python3.13", "python3.14"] {
            let shim = format!(
                "#!/bin/sh\necho \"$0 $@\" >> \"{}\"\necho \"poisoned host python shim invoked\" >&2\nexit 99\n",
                marker.display()
            );
            write_exec(&bindir.join(py), &shim, 0o755);
        }
        let env = vec![
            ("PATH", bindir.into_os_string()),
            ("HOME", root.as_os_str().to_owned()),
            ("TMPDIR", std::env::var_os("TMPDIR").unwrap_or_else(|| "/tmp".into())),
        ];
        NoPython { env, marker }
    }

    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear().envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd
    }

    /// Runs `program` under the seatbelt profile that denies executing Python.
    pub fn seatbelt(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = self.command("/usr/bin/sandbox-exec");
        cmd.args(["-p", SEATBELT_DENY_PYTHON]).arg(program);
        cmd
    }
}

/// Installs the CLI into a private checkout whose target/release holds test helpers.
pub fn pilot_cli(checkout: &Path) -> PathBuf {
    let tools = checkout.join("target/release");
    fs::create_dir_all(&tools).unwrap();
    fs::hard_link(cli(), tools.join("litevm")).unwrap();
    tools.join("litevm")
}
