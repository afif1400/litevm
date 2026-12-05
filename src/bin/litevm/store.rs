//! Crash reconciliation for a trusted, local named workspace store.
use super::CliExit;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, CliExit>;

pub fn fail<T>(msg: impl Into<String>) -> Result<T> {
    Err(CliExit::Error(msg.into()))
}

fn lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

pub fn is_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(lower_hex)
}

pub fn is_job(s: &str) -> bool {
    s.len() == 36
        && s.bytes()
            .enumerate()
            .all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { lower_hex(b) })
}

pub fn is_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b[1..]
            .iter()
            .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

/// Python `NamedTemporaryFile` names, which `write` also produces.
fn is_py_temp(s: &str) -> bool {
    s.len() == 11
        && s.starts_with("tmp")
        && s.bytes().skip(3).all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// Rust `tempfile` names, which the sandbox controller produces.
fn is_rust_temp(s: &str) -> bool {
    s.len() == 10 && s.starts_with(".tmp") && s.bytes().skip(4).all(|c| c.is_ascii_alphanumeric())
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), N) };
    bytes
}

pub fn random_hex() -> String {
    random_bytes::<16>().iter().map(|b| format!("{b:02x}")).collect()
}

/// Python `obj[key]`: a missing key fails with the same text as `str(KeyError(key))`.
pub fn key<'a>(value: &'a Value, name: &str) -> Result<&'a Value> {
    value.get(name).ok_or_else(|| CliExit::Error(format!("'{name}'")))
}

pub fn lexists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub fn identity(path: &Path) -> Result<Value> {
    let meta = fs::symlink_metadata(path)?;
    Ok(json!([meta.dev(), meta.ino()]))
}

fn fsync(file: &impl AsRawFd) -> io::Result<()> {
    // Python's os.fsync, not the F_FULLFSYNC that std's sync_all issues on Darwin.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn sync(path: &Path) -> Result<()> {
    Ok(fsync(&File::open(path)?)?)
}

fn parent(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

fn temp_in(dir: &Path) -> io::Result<(PathBuf, File)> {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    loop {
        let suffix: String = random_bytes::<8>()
            .iter()
            .map(|b| CHARS[*b as usize % CHARS.len()] as char)
            .collect();
        let path = dir.join(format!("tmp{suffix}"));
        match OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn write(path: &Path, value: &Value) -> Result<()> {
    let dir = parent(path);
    let (tmp, mut file) = temp_in(dir)?;
    let result = (|| {
        file.write_all(&serde_json::to_vec(value)?)?;
        fsync(&file)?;
        fs::rename(&tmp, path)?;
        sync(dir)
    })();
    let _ = fs::remove_file(&tmp);
    result
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn small_file(path: &Path) -> Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() || fs::metadata(path)?.len() > 131072 {
        return fail(format!("invalid metadata {}", path.display()));
    }
    Ok(fs::read(path)?)
}

pub fn read(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&small_file(path)?)?)
}

pub fn binding(disk: &Path) -> Result<Value> {
    if !fs::symlink_metadata(disk)?.is_dir() {
        return fail("invalid workspace directory");
    }
    let raw = small_file(&disk.join("machine.json"))?;
    let machine: Value = serde_json::from_slice(&raw)?;
    let digest = format!("{:x}", Sha256::digest(&raw));
    if !machine.get("profile").is_some_and(Value::is_object) {
        return fail("invalid machine profile");
    }
    let Some(id) = machine["workspace_id"].as_str().filter(|id| is_hex32(id)) else {
        return fail("unknown workspace identity");
    };
    let image = disk.join("workspace.ext4");
    let size = machine["profile"].get("workspace_mib").map_or(Some(64.0), Value::as_f64);
    let intact = small_file(&disk.join("machine.sha256"))? == digest.as_bytes()
        && fs::symlink_metadata(&image)?.is_file()
        && Some(fs::metadata(&image)?.len() as f64) == size.map(|mib| mib * 1048576.0);
    if !intact {
        return fail("disk or machine checksum mismatch");
    }
    Ok(json!({
        "workspace_id": id,
        "directory": identity(disk)?,
        "disk": identity(&image)?,
        "checksum": digest,
    }))
}

fn sibling(disk: &Path, suffix: &str) -> PathBuf {
    let name = disk.file_name().unwrap_or_default().to_string_lossy();
    parent(disk).join(".locks").join(format!("{name}{suffix}"))
}

pub fn registry(disk: &Path) -> PathBuf {
    sibling(disk, ".owner")
}

pub fn transaction(disk: &Path) -> PathBuf {
    sibling(disk, ".txn")
}

pub fn verified(disk: &Path) -> Result<Value> {
    let owner = binding(disk)?;
    let path = registry(disk);
    if lexists(&path) && read(&path)? != owner {
        return fail("workspace ownership changed");
    }
    Ok(owner)
}

fn private_temp(path: &Path, accept: fn(&str) -> bool) -> Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    Ok(path.file_name().and_then(|n| n.to_str()).is_some_and(accept)
        && meta.is_file()
        && meta.uid() == unsafe { libc::getuid() }
        && meta.nlink() == 1
        && meta.mode() & 0o077 == 0)
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(fs::read_dir(dir)?.map(|e| e.map(|e| e.path())).collect::<io::Result<_>>()?)
}

pub fn mkdir(path: &Path) -> Result<()> {
    Ok(fs::DirBuilder::new().mode(0o700).create(path)?)
}

pub fn begin(disk: &Path, intent: Value) -> Result<PathBuf> {
    let tx = transaction(disk);
    mkdir(&tx)?;
    write(&tx.join("intent"), &intent)?;
    sync(parent(&tx))?;
    Ok(tx)
}

pub fn finish_transaction(disk: &Path) -> Result<()> {
    let tx = transaction(disk);
    if !fs::symlink_metadata(&tx)?.is_dir() {
        return fail("invalid transaction directory");
    }
    let intent_path = tx.join("intent");
    if !lexists(&intent_path) {
        let found = entries(&tx)?;
        if let Some(first) = found.first() {
            if found.len() != 1 || !private_temp(first, is_py_temp)? {
                return fail("unrecognized unpublished transaction");
            }
            fs::remove_file(first)?;
        }
        // Death immediately before intent publication, or immediately after retirement.
        fs::remove_dir(&tx)?;
        return sync(parent(&tx));
    }
    let intent = read(&intent_path)?;
    let staged = tx.join("disk");
    match key(&intent, "op")?.as_str() {
        Some("create") => {
            if staged.exists() {
                if lexists(disk) || binding(&staged)?["workspace_id"] != *key(&intent, "id")? {
                    return fail("conflicting create transaction");
                }
                fs::rename(&staged, disk)?;
                sync(parent(disk))?;
            }
            if disk.exists() {
                let owner = binding(disk)?;
                if owner["workspace_id"] != *key(&intent, "id")? {
                    return fail("conflicting workspace identity");
                }
                write(&registry(disk), &owner)?;
            }
        }
        Some("delete") => {
            if lexists(disk) {
                if staged.exists() || verified(disk)? != *key(&intent, "owner")? {
                    return fail("conflicting delete transaction");
                }
                fs::rename(disk, &staged)?;
                sync(parent(disk))?;
                sync(&tx)?;
            }
            if lexists(&staged) {
                if identity(&staged)? != *key(key(&intent, "owner")?, "directory")? {
                    return fail("unrecognized deletion target");
                }
                fs::remove_dir_all(&staged)?;
            }
            sync(&tx)?;
            match fs::remove_file(registry(disk)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            sync(parent(&tx))?;
        }
        _ => return fail("invalid transaction"),
    }
    if entries(&tx)? != [intent_path.clone()] {
        return fail(format!("incomplete transaction retained at {}", tx.display()));
    }
    fs::remove_file(&intent_path)?;
    fs::remove_dir(&tx)?;
    sync(parent(&tx))
}

pub fn runtime(instance: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/litevm-{instance}"))
}

fn instance_of(value: &Value) -> Result<String> {
    match value.as_str() {
        Some(s) if is_hex32(s) => Ok(s.to_owned()),
        _ => fail("invalid instance identity"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retire {
    Prelaunch,
    Retiring,
    Clean,
}

impl Retire {
    fn proof(self, disk: &Path) -> PathBuf {
        disk.join(if self == Retire::Prelaunch { ".prelaunch-v2" } else { ".retiring" })
    }
}

/// What a workspace's on-disk session says about its instance.
#[derive(Debug)]
pub enum State {
    Stopped,
    /// A proven session to retire: a stop that flushed, or a startup or retirement that never finished.
    Retire(Retire, String),
    Interrupted(String),
    Running(String),
}

const SOCKETS: [&str; 3] = ["socket", "jobs", "socket.vsock"];

pub fn inspect(disk: &Path, available: bool, owner: &Value) -> Result<State> {
    let marker = disk.join("instance.json");
    let session = disk.join(".session");
    if lexists(&disk.join(".prelaunch")) {
        return fail("ambiguous legacy startup; use recover NAME --copy-image NEW_FILE");
    }
    for phase in [Retire::Retiring, Retire::Prelaunch] {
        let proof = phase.proof(disk);
        if !(available && lexists(&proof)) {
            continue;
        }
        let record = read(&proof)?;
        if key(&record, "owner")? != owner {
            return fail("session ownership changed");
        }
        let instance = key(&record, "instance")?;
        let id = instance_of(instance)?;
        let boot = key(&record, "boot")?;
        if key(boot, "owner")? != owner || key(boot, "instance")? != instance {
            return fail("boot ownership mismatch");
        }
        if lexists(&marker) && read(&marker)? != *instance {
            return fail("instance ownership mismatch");
        }
        if lexists(&session) {
            if !fs::symlink_metadata(&session)?.is_dir() {
                return fail("invalid session directory");
            }
            if phase == Retire::Retiring && identity(&session)? != *key(&record, "session")? {
                return fail("retired session changed");
            }
            let published = session.join("boot");
            if lexists(&published) && read(&published)? != *boot {
                return fail("boot record changed");
            }
            if phase == Retire::Prelaunch {
                for path in entries(&session)? {
                    if path.file_name() != Some("boot".as_ref()) && !private_temp(&path, is_py_temp)? {
                        return fail("unexpected prelaunch session contents");
                    }
                }
            }
        }
        return Ok(State::Retire(phase, id));
    }
    if !lexists(&marker) && !lexists(&session) {
        if !available {
            return fail("unexpected disk lease");
        }
        return Ok(State::Stopped);
    }
    if fs::symlink_metadata(&session).is_ok_and(|m| m.is_symlink()) {
        return fail("unexpected session link");
    }
    let boot = read(&session.join("boot"))?;
    let instance = if lexists(&marker) { read(&marker)? } else { key(&boot, "instance")?.clone() };
    let id = instance_of(&instance)?;
    let directory = runtime(&id);
    if *key(&boot, "instance")? != instance || key(&boot, "owner")? != owner {
        return fail("instance ownership mismatch");
    }
    if available {
        let clean = session.join("clean");
        return Ok(if clean.exists() && read(&clean)? == Value::Bool(true) {
            State::Retire(Retire::Clean, id)
        } else {
            State::Interrupted(id)
        });
    }
    let ready = read(&session.join("ready"))?;
    let current = identity(&directory)?;
    let dir = key(&boot, "dir")?;
    if current != *dir || key(&ready, "dir")? != dir || read(&directory.join("owner"))? != boot {
        return fail("instance directory changed");
    }
    let sockets = match key(&ready, "sockets")?.as_object() {
        Some(s) if s.contains_key("socket") => s,
        _ => return fail("missing controller socket"),
    };
    for (name, node) in sockets {
        if !SOCKETS.contains(&name.as_str()) {
            return fail("unexpected socket");
        }
        let path = directory.join(name);
        if !fs::symlink_metadata(&path)?.file_type().is_socket() || identity(&path)? != *node {
            return fail("instance socket changed");
        }
    }
    // A held lease plus stale socket files is insufficient. Check the process
    // actually listening on the socket without sending a guest command. Darwin
    // refuses a unix connect to a full backlog instead of blocking, so the
    // connect needs no timeout.
    let probe = UnixStream::connect(directory.join(if sockets.contains_key("jobs") { "jobs" } else { "socket" }))?;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SOL_LOCAL, LOCAL_PEERPID
    if unsafe { libc::getsockopt(probe.as_raw_fd(), 0, 2, (&mut pid as *mut libc::pid_t).cast(), &mut len) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if json!(pid) != *key(&ready, "controller_pid")? {
        return fail("controller peer changed");
    }
    Ok(State::Running(id))
}

fn clear_runtime(session: &Path, instance: &str, boot: Option<&Value>) -> Result<()> {
    let directory = runtime(instance);
    let boot = match boot {
        Some(boot) => boot.clone(),
        None => read(&session.join("boot"))?,
    };
    if !lexists(&directory) || identity(&directory)? != *key(&boot, "dir")? {
        return Ok(());
    }
    let proof = directory.join("owner");
    if !proof.is_file() || read(&proof)? != boot {
        return Ok(());
    }
    let ready_path = session.join("ready");
    let ready = if ready_path.exists() { read(&ready_path)? } else { json!({}) };
    let sockets = match ready.as_object().map(|ready| ready.get("sockets")) {
        Some(None) => None,
        Some(Some(Value::Object(sockets))) => Some(sockets),
        _ => return fail("invalid ready record"),
    };
    if let Some(sockets) = sockets {
        for (name, node) in sockets {
            let path = directory.join(name);
            if SOCKETS.contains(&name.as_str())
                && fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket())
                && identity(&path)? == *node
            {
                fs::remove_file(&path)?;
            }
        }
    }
    if entries(&directory)? == [proof.clone()] {
        fs::remove_file(&proof)?;
        fs::remove_dir(&directory)?;
    }
    Ok(())
}

pub fn interrupted(disk: &Path, instance: &str, expiry: i64) -> Result<()> {
    let session = disk.join(".session");
    let stamp = session.join("interrupted");
    if !stamp.exists() {
        write(&stamp, &json!(now()))?;
    }
    let pending = session.join("pending");
    if lexists(&pending) {
        let mut submission = read(&pending)?;
        let job = key(&submission, "id")?.as_str().unwrap_or_default().to_owned();
        if !is_job(&job) {
            return fail("unrecognized pending job");
        }
        if !session.join(&job).exists() {
            let Some(fields) = submission.as_object_mut() else {
                return fail("invalid pending job");
            };
            fields.insert("state".into(), json!("interrupted"));
            fields.insert("admission".into(), json!("unconfirmed"));
            write(&session.join(&job), &submission)?;
        }
        fs::remove_file(&pending)?;
    }
    for path in entries(&session)? {
        if path.file_name().and_then(|n| n.to_str()).is_some_and(is_job) {
            let mut state = read(&path)?;
            if *key(&state, "state")? == "running" {
                mark_interrupted(&mut state);
                write(&path, &state)?;
            }
        }
    }
    let Some(since) = read(&stamp)?.as_f64() else {
        return fail("invalid interruption time");
    };
    if now() - since >= expiry as f64 {
        clear_runtime(&session, instance, None)?;
    }
    Ok(())
}

fn mark_interrupted(state: &mut Value) {
    if let Some(fields) = state.as_object_mut() {
        fields.insert("state".into(), json!("interrupted"));
        fields.insert("exit_code".into(), Value::Null);
    }
}

pub fn archived(disk: &Path, instance: &str, job_id: &str) -> Result<Value> {
    let (prefix, job) = job_id.split_once('.').unwrap_or((job_id, ""));
    let path = disk.join(".session").join(job);
    if prefix != instance || !is_job(job) || !path.is_file() {
        return fail("unknown job ID for this workspace instance");
    }
    let mut state = read(&path)?;
    let Some(fields) = state.as_object_mut() else {
        return fail("invalid job record");
    };
    if fields.remove("id").ok_or_else(|| CliExit::Error("'id'".into()))? != job {
        return fail("invalid job record");
    }
    if *key(&state, "state")? == "running" {
        mark_interrupted(&mut state);
    }
    state["job_id"] = json!(job_id);
    Ok(state)
}

pub fn jobs(disk: &Path, instance: &str) -> Result<Vec<String>> {
    let mut found: Vec<String> = entries(&disk.join(".session"))?
        .iter()
        .filter_map(|p| p.file_name()?.to_str().filter(|n| is_job(n)).map(|n| format!("{instance}.{n}")))
        .collect();
    found.sort();
    Ok(found)
}

fn clear_session(disk: &Path) -> Result<()> {
    let session = disk.join(".session");
    let found = entries(&session)?;
    for path in &found {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let known = ["ready", "boot", "clean", "pending", "interrupted"].contains(&name)
            || is_job(name)
            || private_temp(path, |n| is_rust_temp(n) || is_py_temp(n))?;
        if !known || !fs::symlink_metadata(path)?.is_file() {
            return fail(format!("unrecognized session files at {}", session.display()));
        }
    }
    for path in &found {
        fs::remove_file(path)?;
    }
    Ok(fs::remove_dir(&session)?)
}

pub fn retire_session(disk: &Path, phase: Retire, instance: &str, owner: &Value) -> Result<()> {
    let session = disk.join(".session");
    let proof = phase.proof(disk);
    if phase == Retire::Clean {
        let record = json!({
            "instance": instance,
            "owner": owner,
            "session": identity(&session)?,
            "boot": read(&session.join("boot"))?,
        });
        write(&proof, &record)?;
    }
    let record = read(&proof)?;
    clear_runtime(&session, instance, Some(key(&record, "boot")?))?;
    match fs::remove_file(disk.join("instance.json")) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    if session.exists() {
        clear_session(disk)?;
    }
    sync(disk)?;
    fs::remove_file(&proof)?;
    sync(disk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matchers_follow_the_python_patterns() {
        assert!(is_hex32("0123456789abcdef0123456789abcdef"));
        assert!(!is_hex32("0123456789ABCDEF0123456789abcdef"));
        assert!(!is_hex32("0123456789abcdef0123456789abcde"));
        assert!(is_job("01234567-89ab-cdef-0123-456789abcdef"));
        assert!(!is_job("0123456789ab-cdef-0123-456789abcdef"));
        assert!(!is_job("01234567-89ab-cdef-0123-456789abcdeg"));
        for good in ["a", "0", "a-b_c", &"a".repeat(64)] {
            assert!(is_name(good), "{good}");
        }
        for bad in ["", "-a", "_a", "Upper", "a/b", ".", "../escape", &"a".repeat(65)] {
            assert!(!is_name(bad), "{bad}");
        }
        assert!(is_py_temp("tmpab_12xyz"));
        assert!(!is_py_temp("tmpAB_12xyz"));
        assert!(!is_py_temp("tmp12345678x"));
        assert!(is_rust_temp(".tmp123abc"));
        assert!(is_rust_temp(".tmpAbC9zZ"));
        assert!(!is_rust_temp(".tmp12_abc"));
    }

    #[test]
    fn write_leaves_only_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        write(&path, &json!({"a": [1, 2]})).unwrap();
        write(&path, &json!(1.5)).unwrap();
        assert_eq!(read(&path).unwrap(), json!(1.5));
        assert_eq!(entries(dir.path()).unwrap(), [path]);
        let (temp, _) = temp_in(dir.path()).unwrap();
        assert!(private_temp(&temp, is_py_temp).unwrap());
        assert_eq!(random_hex().len(), 32);
        assert!(is_hex32(&random_hex()));
    }
}
