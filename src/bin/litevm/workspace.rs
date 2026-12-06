//! Named lifecycle commands over the Rust machine controller.
use super::{
    check_interrupted, classify_token, format_extras, jobs, make_absolute, parse_timeout_int,
    path_from_argparse_arg, store, take_opt_value, wait_child, CliExit, Layout, OptDef, OptKind,
    ParsedAction, TokenClass, TOP_OPTS,
};
use jobs::{Begun, Job};
use serde_json::{json, Value};
use std::{
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, BorrowedFd, RawFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
use store::{fail, Result, Retire, State};

#[derive(Debug, PartialEq, Eq)]
pub struct Named {
    /// Only `recover` may omit the name; it then reconciles the whole store.
    pub name: Option<String>,
    pub op: Op,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Op {
    Create(PathBuf),
    Start,
    Status,
    Exec(Vec<OsString>),
    Stop,
    Resume,
    Fork(String),
    Delete(Option<String>),
    Recover { expire_after: i64, copy_image: Option<PathBuf> },
    Job(Job),
}

impl Op {
    fn shared(&self) -> bool {
        matches!(self, Op::Exec(_) | Op::Status | Op::Job(_))
    }

    fn reports(&self) -> bool {
        matches!(self, Op::Status | Op::Recover { .. })
    }

    fn copy_image(&self) -> Option<&Path> {
        match self {
            Op::Recover { copy_image, .. } => copy_image.as_deref(),
            _ => None,
        }
    }
}

pub(crate) const fn opt(long: &'static str, kind: OptKind) -> OptDef {
    OptDef { long, short: None, kind }
}

pub(crate) const HELP: OptDef = OptDef { long: "--help", short: Some("-h"), kind: OptKind::Help };
static CREATE_OPTS: [OptDef; 2] = [HELP, opt("--seed", OptKind::Value)];
static DELETE_OPTS: [OptDef; 2] = [HELP, opt("--workspace-id", OptKind::Value)];
static RECOVER_OPTS: [OptDef; 3] =
    [HELP, opt("--expire-after", OptKind::Value), opt("--copy-image", OptKind::Value)];
static SUBMIT_OPTS: [OptDef; 2] = [HELP, opt("--timeout", OptKind::Value)];
static LOGS_OPTS: [OptDef; 2] = [HELP, opt("--follow", OptKind::Flag)];

const INVALID_NAME: &str = "invalid workspace name (use 1–64 lowercase ASCII letters, digits, - or _)";

/// Parse a named verb with argparse semantics, or return `None` for any other verb.
pub fn parse(verb: &str, args: &[OsString], default_seed: &Path) -> Result<Option<ParsedAction>> {
    let (opts, positionals, remainder, about): (&'static [OptDef], &[&str], bool, &str) = match verb {
        "create" => (&CREATE_OPTS, &["name"], false, "create a stopped workspace from the local seed"),
        "start" => (TOP_OPTS, &["name"], false, "boot a stopped workspace"),
        "status" => (TOP_OPTS, &["name"], false, "show workspace and running instance identity"),
        "exec" => (TOP_OPTS, &["name"], true, "run argv in the named guest"),
        "stop" => (TOP_OPTS, &["name"], false, "flush the disk and stop the guest"),
        "resume" => (TOP_OPTS, &["name"], false, "boot a fresh guest from the stopped disk"),
        "fork" => (TOP_OPTS, &["name", "child"], false, "branch a stopped workspace under a new name"),
        "delete" => (&DELETE_OPTS, &["name"], false, "remove a stopped workspace"),
        "recover" => (&RECOVER_OPTS, &["name"], false, "reconcile a workspace or the entire store"),
        "job-start" => (&SUBMIT_OPTS, &["name"], true, "start a job and print its ID"),
        "job-run" => (&SUBMIT_OPTS, &["name"], true, "start a job and follow its output"),
        "job-status" => (TOP_OPTS, &["name", "job_id"], false, "show job state and output counts"),
        "job-logs" => (&LOGS_OPTS, &["name", "job_id"], false, "read retained stdout and stderr"),
        "job-cancel" => (TOP_OPTS, &["name", "job_id"], false, "cancel the job and wait for its terminal state"),
        _ => return Ok(None),
    };
    let prog = format!("litevm {verb}");
    let usage = |msg: String| CliExit::Usage(format!("{prog}: error: {msg}"));
    let mut values: Vec<String> = Vec::new();
    let mut command: Vec<OsString> = Vec::new();
    let mut extras: Vec<OsString> = Vec::new();
    let (mut seed, mut workspace_id, mut copy_image) = (default_seed.to_path_buf(), None, None);
    let (mut expire_after, mut timeout, mut follow) = (3600, None, false);
    let mut after_double_dash = false;
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        let class = if after_double_dash { TokenClass::Arg } else { classify_token(arg, opts) };
        match class {
            TokenClass::DoubleDash => after_double_dash = true,
            TokenClass::Arg if values.len() < positionals.len() => {
                let dest = positionals[values.len()];
                let value = arg.to_string_lossy().into_owned();
                if matches!(dest, "name" | "child") && !store::is_name(&value) {
                    return Err(usage(format!("argument {dest}: {INVALID_NAME}")));
                }
                values.push(value);
                if remainder {
                    // argparse REMAINDER: the rest is the guest command, minus a first `--`.
                    let rest = &args[idx + 1..];
                    let skip = usize::from(!after_double_dash && rest.first().is_some_and(|a| a == "--"));
                    command = rest[skip..].to_vec();
                    break;
                }
            }
            TokenClass::Arg | TokenClass::UnknownOption => extras.push(arg.clone()),
            TokenClass::Ambiguous { matches } => {
                return Err(usage(format!(
                    "ambiguous option: {} could match {}",
                    arg.to_string_lossy(),
                    matches.join(", ")
                )));
            }
            TokenClass::Option { opt, explicit } => {
                if opt.kind != OptKind::Value {
                    if let Some(val) = explicit {
                        let flags = opt.short.map_or(opt.long.to_owned(), |s| format!("{s}/{}", opt.long));
                        return Err(usage(format!(
                            "argument {flags}: ignored explicit argument '{}'",
                            val.to_string_lossy()
                        )));
                    }
                    if opt.kind == OptKind::Help {
                        let usage_line = format!(
                            "usage: {prog} [-h]{} {}{}",
                            opts[1..].iter().map(|o| format!(" [{}]", o.long)).collect::<String>(),
                            positionals.join(" "),
                            if remainder { " ..." } else { "" }
                        );
                        let text = format!("{usage_line}\n\n{about}\n");
                        return Ok(Some(ParsedAction::Help(Box::leak(text.into_boxed_str()))));
                    }
                    follow = true;
                } else {
                    let val = take_opt_value(args, &mut idx, explicit, opt.long, opts, &prog)?;
                    let int = || {
                        parse_timeout_int(val.to_str().unwrap_or("\0")).map_err(|_| {
                            usage(format!("argument {}: invalid int value: '{}'", opt.long, val.to_string_lossy()))
                        })
                    };
                    match opt.long {
                        "--seed" => seed = path_from_argparse_arg(val),
                        "--workspace-id" => workspace_id = Some(val.to_string_lossy().into_owned()),
                        "--copy-image" => copy_image = Some(path_from_argparse_arg(val)),
                        "--expire-after" => expire_after = int()?,
                        "--timeout" => timeout = Some(int()?),
                        _ => unreachable!(),
                    }
                }
            }
        }
        idx += 1;
    }
    if values.len() < positionals.len() && verb != "recover" {
        return Err(usage(format!(
            "the following arguments are required: {}",
            positionals[values.len()..].join(", ")
        )));
    }
    if !extras.is_empty() {
        return Err(CliExit::Usage(format!(
            "litevm: error: unrecognized arguments: {}",
            format_extras(&extras)
        )));
    }
    let mut values = values.into_iter();
    let name = values.next();
    let mut next = || values.next().unwrap_or_default();
    let op = match verb {
        "create" => Op::Create(seed),
        "start" => Op::Start,
        "status" => Op::Status,
        "exec" => Op::Exec(command),
        "stop" => Op::Stop,
        "resume" => Op::Resume,
        "fork" => Op::Fork(next()),
        // An empty ID guards nothing, as in Python where it is falsy.
        "delete" => Op::Delete(workspace_id.filter(|id| !id.is_empty())),
        "recover" => Op::Recover { expire_after, copy_image },
        "job-start" | "job-run" => Op::Job(Job::Submit { timeout, command, run: verb == "job-run" }),
        "job-status" => Op::Job(Job::Status(next())),
        "job-logs" => Op::Job(Job::Logs { job_id: next(), follow }),
        _ => Op::Job(Job::Cancel(next())),
    };
    Ok(Some(ParsedAction::Named(Named { name, op })))
}

fn mkdir_p(path: &Path, mode: u32) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::DirBuilder::new().mode(mode).create(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        result => result,
    }
}

/// Python `Path.resolve()`: resolve the existing prefix and keep the missing tail.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    let path = make_absolute(path)?;
    match fs::canonicalize(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => Ok(resolve(parent)?.join(name)),
            _ => Ok(path),
        },
        result => result,
    }
}

fn flock(file: &File, exclusive: bool) -> io::Result<bool> {
    let mode = if exclusive { libc::LOCK_EX } else { libc::LOCK_SH };
    if unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Lock files live in ROOT/.locks and are never deleted, so every contender locks the same inode.
fn lock_names(root: &Path, names: &[&str], shared: bool) -> Result<Vec<File>> {
    let locks = root.join(".locks");
    mkdir_p(&locks, 0o700)?;
    if locks.is_symlink() {
        return fail("invalid lock directory");
    }
    let mut sorted = names.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut held = Vec::new();
    for name in sorted {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(locks.join(name))?;
        if !flock(&file, !shared)? {
            return fail(format!("workspace {name} is busy"));
        }
        held.push(file);
    }
    Ok(held)
}

/// Try the controller's advisory lock on the disk directory. The lease lasts as long as the file.
fn disk_lease(disk: &Path, exclusive: bool) -> Result<(File, bool)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(disk)?;
    let available = flock(&file, exclusive)?;
    Ok((file, available))
}

fn record(name: &str, identity: &Value, instance: Option<&str>) -> Value {
    json!({
        "name": name,
        "workspace_id": identity,
        "state": if instance.is_some() { "running" } else { "stopped" },
        "instance_id": instance,
    })
}

fn inspect_record(name: &str, disk: &Path, reason: &str, instance: Option<&str>) -> Value {
    json!({
        "name": name,
        "state": "inspection",
        "instance_id": instance,
        "disk": disk.to_string_lossy(),
        "reason": reason,
    })
}

/// Wait for a helper like `subprocess.run`: a signal kills it and exits like Python.
fn wait(command: &mut Command) -> Result<ExitStatus> {
    check_interrupted()?;
    let mut child = command.spawn()?;
    wait_child(&mut child, Duration::from_secs(u32::MAX.into()), "sandbox")
}

fn code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

fn checked(command: &mut Command) -> Result<()> {
    let status = wait(command)?;
    if !status.success() {
        return fail(format!("sandbox failed with exit code {}", code(status)));
    }
    Ok(())
}

fn branch(sandbox: &Path, source: &Path, dest: &Path, locks: &[File]) -> Result<String> {
    if store::lexists(dest) {
        let name = dest.file_name().unwrap_or_default().to_string_lossy();
        return fail(format!("workspace {name} already exists"));
    }
    let identity = store::random_hex();
    let tx = store::begin(dest, json!({"op": "create", "id": identity}))?;
    let grants = tempfile::NamedTempFile::new()?;
    fs::write(grants.path(), b"{}")?;
    let fds: Vec<RawFd> = locks.iter().map(AsRawFd::as_raw_fd).collect();
    let mut command = Command::new(sandbox);
    command
        .env_remove("LITEVM_POOL_OWNED")
        .arg("machine-branch-named")
        .arg(source)
        .arg(tx.join("disk"))
        .arg(grants.path())
        .arg(&identity);
    // The helper inherits the name locks, so they outlive a killed client.
    unsafe {
        command.pre_exec(move || {
            for &fd in &fds {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    checked(&mut command)?;
    store::finish_transaction(dest)?;
    Ok(identity)
}

/// Start the controller. `Ok(Err(message))` means it exited before reporting ready.
fn boot(sandbox: &Path, disk: &Path, lock: &File) -> Result<std::result::Result<String, String>> {
    let protocol = Command::new(sandbox).arg("named-start-protocol").output()?;
    if !protocol.status.success() || protocol.stdout != b"2\n" {
        return fail("incompatible sandbox for named startup; run scripts/setup-local");
    }
    let instance = store::random_hex();
    let directory = store::runtime(&instance);
    let sock = directory.join("socket");
    let session = disk.join(".session");
    store::mkdir(&directory)?;
    let owner = store::verified(disk)?;
    let boot_record = json!({"instance": instance, "owner": owner, "dir": store::identity(&directory)?});
    store::write(
        &disk.join(".prelaunch-v2"),
        &json!({"instance": instance, "owner": owner, "boot": boot_record}),
    )?;
    store::mkdir(&session)?;
    store::write(&session.join("boot"), &boot_record)?;
    store::write(&directory.join("owner"), &boot_record)?;
    store::write(&disk.join("instance.json"), &json!(instance))?;
    let log = tempfile::NamedTempFile::new_in(disk)?.persist(disk.join("boot.log")).map_err(|e| e.error)?;
    // The controller holds the launching client's name lock on stdin until it reports ready.
    let lock = unsafe { BorrowedFd::borrow_raw(lock.as_raw_fd()) }.try_clone_to_owned()?;
    let mut command = Command::new(sandbox);
    command
        .env_remove("LITEVM_POOL_OWNED")
        .arg("machine-start-ready-v2")
        .arg(disk)
        .arg(&sock)
        .stdin(Stdio::from(lock))
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log));
    unsafe {
        command.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut child = command.spawn()?;
    let mut ready = child.stdout.take().unwrap();
    // Let the controller report its 15-second handshake timeout first.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let mut poll = libc::pollfd { fd: ready.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let left = deadline.saturating_duration_since(Instant::now()).as_millis() as libc::c_int;
        match unsafe { libc::poll(&mut poll, 1, left) } {
            0 => return fail("startup still pending; retry status"),
            n if n > 0 => break,
            _ => {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err.into());
                }
                check_interrupted()?;
            }
        }
    }
    let mut greeting = Vec::new();
    (&mut ready).take(4).read_to_end(&mut greeting)?;
    if greeting != b"RDW1" {
        child.wait()?;
        return Ok(Err(format!("guest failed to start (see {})", disk.join("boot.log").display())));
    }
    Ok(Ok(instance))
}

fn copy_image(root: &Path, disk: &Path, name: &str, destination: &Path) -> Result<Value> {
    let parent = destination.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let destination = resolve(parent)?.join(destination.file_name().unwrap_or_default());
    let store_root = fs::metadata(root)?;
    for ancestor in destination.ancestors().skip(1) {
        let meta = fs::metadata(ancestor)?;
        if (meta.dev(), meta.ino()) == (store_root.dev(), store_root.ino()) {
            return fail("choose a destination outside the workspace store");
        }
    }
    if store::lexists(&destination) {
        return fail(format!("destination already exists: {}", destination.display()));
    }
    let directory = destination.parent().unwrap();
    let mut copy = tempfile::NamedTempFile::new_in(directory)?;
    io::copy(&mut File::open(disk.join("workspace.ext4"))?, &mut copy)?;
    if unsafe { libc::fsync(copy.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    fs::hard_link(copy.path(), &destination)?;
    store::sync(directory)?;
    Ok(json!({"name": name, "copy": destination.to_string_lossy()}))
}

enum Outcome {
    Record(Value),
    Exit(i32),
    Job(Begun),
}

fn operate(name: &str, op: &Op, root: &Path, sandbox: &Path, locks: &[File]) -> Result<Outcome> {
    let shared = op.shared();
    let disk = root.join(name);
    let expected = match op {
        Op::Delete(id) => id.as_deref(),
        _ => None,
    };
    if expected.is_some_and(|id| !store::is_hex32(id)) {
        return fail("invalid workspace ID");
    }
    let tx = store::transaction(&disk);
    if tx.exists() {
        if shared || op.copy_image().is_some() {
            return fail("pending lifecycle transaction; run recover");
        }
        let mut leases = Vec::new();
        for candidate in [disk.clone(), tx.join("disk")] {
            if store::lexists(&candidate) {
                let (lease, available) = disk_lease(&candidate, true)?;
                if !available {
                    return fail("workspace is busy (disk locked)");
                }
                leases.push(lease);
            }
        }
        let intent_path = tx.join("intent");
        let intent = if intent_path.exists() { store::read(&intent_path)? } else { json!({}) };
        let claimed = intent.get("owner").and_then(|owner| owner.get("workspace_id"));
        if let Some(id) = expected {
            if intent.as_object().is_some_and(|i| !i.is_empty()) && claimed != Some(&json!(id)) {
                return fail("workspace ID mismatch");
            }
        }
        store::finish_transaction(&disk)?;
        drop(leases);
        if matches!(op, Op::Create(_)) && intent.get("op") == Some(&json!("create")) && disk.exists() {
            return Ok(Outcome::Record(record(name, store::key(&intent, "id")?, None)));
        }
        if matches!(op, Op::Recover { .. } | Op::Delete(_)) && !disk.exists() {
            return Ok(Outcome::Record(json!({"name": name, "state": "absent"})));
        }
    }
    if let Op::Create(seed) = op {
        let identity = branch(sandbox, seed, &disk, locks)?;
        return Ok(Outcome::Record(record(name, &json!(identity), None)));
    }
    if !store::lexists(&disk) {
        if matches!(op, Op::Recover { copy_image: None, .. }) || expected.is_some() {
            return Ok(Outcome::Record(json!({"name": name, "state": "absent"})));
        }
        return fail(format!("unknown workspace {name}"));
    }
    let (lease, available) = disk_lease(&disk, !shared)?;
    let owner = store::verified(&disk)?;
    if let Some(destination) = op.copy_image() {
        if !available {
            return fail("workspace disk is in use");
        }
        return Ok(Outcome::Record(copy_image(root, &disk, name, destination)?));
    }
    let state = store::inspect(&disk, available, &owner)?;
    let identity = owner["workspace_id"].clone();
    if expected.is_some_and(|id| identity != id) {
        return fail("workspace ID mismatch");
    }
    let instance = match state {
        State::Interrupted(instance) => {
            if !shared {
                let expiry = match op {
                    Op::Recover { expire_after, .. } => *expire_after,
                    _ => 3600,
                };
                store::interrupted(&disk, &instance, expiry)?;
            }
            if op.reports() {
                let reason = "interrupted instance; use recover NAME --copy-image NEW_FILE";
                let mut result = inspect_record(name, &disk, reason, Some(&instance));
                result["workspace_id"] = identity;
                result["lease"] = json!("available");
                result["jobs"] = json!(store::jobs(&disk, &instance)?);
                return Ok(Outcome::Record(result));
            }
            if let Op::Job(Job::Status(job_id) | Job::Cancel(job_id)) = op {
                return Ok(Outcome::Job(Begun::Archived(store::archived(&disk, &instance, job_id)?)));
            }
            return fail(format!("interrupted instance; inspect {}", disk.display()));
        }
        State::Retire(phase, instance) => {
            if !shared {
                store::retire_session(&disk, phase, &instance, &owner)?;
            }
            None
        }
        State::Running(instance) => Some(instance),
        State::Stopped => None,
    };
    if op.reports() {
        return Ok(Outcome::Record(record(name, &identity, instance.as_deref())));
    }
    if matches!(op, Op::Delete(_)) && available {
        store::begin(&disk, json!({"op": "delete", "owner": owner}))?;
        store::finish_transaction(&disk)?;
        return Ok(Outcome::Record(json!({"name": name, "workspace_id": identity, "state": "deleted"})));
    }
    let registry = store::registry(&disk);
    if !shared && instance.is_none() && !registry.exists() {
        store::write(&registry, &owner)?;
    }
    drop(lease);
    let sock = instance.as_deref().map(|instance| store::runtime(instance).join("socket"));
    match (op, instance.as_deref(), sock) {
        (Op::Job(_) | Op::Exec(_) | Op::Stop, None, _) => fail(format!("workspace {name} is stopped")),
        (Op::Job(job), Some(instance), Some(sock)) => {
            Ok(Outcome::Job(jobs::begin(job, sock.with_file_name("jobs"), instance)?))
        }
        (Op::Exec(command), Some(_), Some(sock)) => {
            if command.first().is_none_or(|c| c.is_empty()) {
                return fail("provide a guest command");
            }
            let status = wait(Command::new(sandbox).arg("exec-stream").arg(&sock).args(command))?;
            if !status.success() {
                let full = Command::new(sandbox)
                    .arg("exec")
                    .arg(&sock)
                    .args(["sh", "-c", "df -Pk /workspace | awk 'END {exit ($4 == 0 ? 0 : 1)}'"])
                    .output()?;
                if full.status.success() {
                    eprintln!("litevm: workspace disk quota exhausted");
                }
            }
            Ok(Outcome::Exit(code(status)))
        }
        (Op::Stop, Some(instance), Some(sock)) => {
            checked(Command::new(sandbox).arg("workspace-stop").arg(&sock))?;
            let (_lease, available) = disk_lease(&disk, true)?;
            if !matches!(store::inspect(&disk, available, &store::verified(&disk)?)?, State::Retire(Retire::Clean, _)) {
                return fail("stop incomplete; run recover");
            }
            store::retire_session(&disk, Retire::Clean, instance, &owner)?;
            Ok(Outcome::Record(record(name, &identity, None)))
        }
        (_, Some(_), _) => fail(format!("workspace {name} is busy (running)")),
        (Op::Start | Op::Resume, None, _) => match boot(sandbox, &disk, &locks[0])? {
            Ok(instance) => Ok(Outcome::Record(record(name, &identity, Some(&instance)))),
            Err(failed) => {
                // A killed client retries through operate(). On an ordinary failure,
                // retire the same proven prelaunch state before returning to the caller.
                if store::lexists(&disk.join(".prelaunch-v2")) {
                    let (_lease, available) = disk_lease(&disk, true)?;
                    if available {
                        if let State::Retire(Retire::Prelaunch, instance) = store::inspect(&disk, true, &owner)? {
                            store::retire_session(&disk, Retire::Prelaunch, &instance, &owner)?;
                        }
                    }
                }
                fail(failed)
            }
        },
        (Op::Fork(child), None, _) => {
            let identity = branch(sandbox, &disk, &root.join(child), locks)?;
            Ok(Outcome::Record(record(child, &json!(identity), None)))
        }
        _ => unreachable!("every other verb returned above"),
    }
}

pub fn run(named: Named, layout: &Layout) -> Result<i32> {
    let root = env::var_os("LITEVM_WORKSPACES").map_or_else(|| layout.default_workspaces.clone(), PathBuf::from);
    let root = resolve(&root)?;
    let Named { name, op } = named;
    if matches!(op, Op::Recover { expire_after, .. } if expire_after < 0) {
        return fail("expiry must be nonnegative");
    }
    let scan = name.is_none();
    if scan && op.copy_image().is_some() {
        return fail("--copy-image requires a workspace name");
    }
    let names = match name {
        Some(name) => vec![name],
        None => {
            mkdir_p(&root, 0o700)?;
            let mut names = Vec::new();
            for entry in fs::read_dir(&root)? {
                let path = entry?.path();
                let file = path.file_name().unwrap_or_default().to_string_lossy();
                if path.is_dir() && !file.starts_with('.') {
                    names.push(file.into_owned());
                }
            }
            if let Ok(locks) = fs::read_dir(root.join(".locks")) {
                for entry in locks {
                    let file = entry?.file_name().to_string_lossy().into_owned();
                    if let Some(name) = file.strip_suffix(".txn") {
                        names.push(name.to_owned());
                    }
                }
            }
            names.retain(|n| store::is_name(n));
            names.sort();
            names.dedup();
            names
        }
    };
    let mut records = Vec::new();
    let mut last = None;
    for name in &names {
        check_interrupted()?;
        let mut targets = vec![name.as_str()];
        if let Op::Fork(child) = &op {
            targets.push(child);
        }
        let result = lock_names(&root, &targets, op.shared())
            .and_then(|locks| operate(name, &op, &root, &layout.sandbox, &locks));
        let outcome = match result {
            Err(CliExit::Error(reason))
                if op.reports() && op.copy_image().is_none() && !reason.starts_with("unknown workspace ") =>
            {
                let mut result = inspect_record(name, &root.join(name), &reason, None);
                if reason == format!("workspace {name} is busy") {
                    result["state"] = json!("busy");
                }
                Outcome::Record(result)
            }
            other => other?,
        };
        match outcome {
            Outcome::Record(record) => records.push(record),
            outcome => last = Some(outcome),
        }
    }
    check_interrupted()?;
    match (last, &op) {
        (Some(Outcome::Job(begun)), Op::Job(job)) => jobs::finish(job, begun),
        (Some(Outcome::Exit(code)), _) => Ok(code),
        _ if scan => {
            println!("{}", Value::Array(records));
            Ok(0)
        }
        _ => {
            println!("{}", records.pop().unwrap_or(Value::Null));
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(items: &[&str]) -> Result<ParsedAction> {
        let args: Vec<OsString> = items[1..].iter().map(OsString::from).collect();
        Ok(parse(items[0], &args, Path::new("/seed"))?.unwrap())
    }

    fn named(items: &[&str]) -> Named {
        match parse_args(items).unwrap() {
            ParsedAction::Named(named) => named,
            other => panic!("{items:?} parsed as {other:?}"),
        }
    }

    fn exec(command: &[&str]) -> Op {
        Op::Exec(command.iter().map(OsString::from).collect())
    }

    fn usage(items: &[&str]) -> String {
        match parse_args(items) {
            Err(CliExit::Usage(msg)) => msg,
            other => panic!("{items:?} gave {other:?}"),
        }
    }

    #[test]
    fn remainder_matches_python_argparse() {
        assert_eq!(named(&["exec", "demo", "--", "true"]).op, exec(&["true"]));
        assert_eq!(named(&["exec", "demo", "true", "--", "x"]).op, exec(&["true", "--", "x"]));
        assert_eq!(named(&["exec", "demo", "--", "--", "x"]).op, exec(&["--", "x"]));
        assert_eq!(named(&["exec", "--", "demo", "--", "true"]).op, exec(&["--", "true"]));
        assert_eq!(named(&["exec", "demo", "-h"]).op, exec(&["-h"]));
        assert_eq!(named(&["exec", "demo"]).op, exec(&[]));
        let submit = named(&["job-start", "one", "--timeout", "5", "sh"]);
        assert_eq!(
            submit.op,
            Op::Job(Job::Submit { timeout: None, command: ["--timeout", "5", "sh"].map(OsString::from).to_vec(), run: false })
        );
        let submit = named(&["job-run", "--t", "１０", "--", "one", "sh"]);
        assert_eq!(submit.op, Op::Job(Job::Submit { timeout: Some(10), command: vec!["sh".into()], run: true }));
    }

    #[test]
    fn options_positionals_and_errors_match_python_argparse() {
        assert_eq!(
            named(&["recover", "--copy-image", "/tmp/c", "x"]),
            Named { name: Some("x".into()), op: Op::Recover { expire_after: 3600, copy_image: Some("/tmp/c".into()) } }
        );
        assert_eq!(named(&["recover", "--e", "-5"]).op, Op::Recover { expire_after: -5, copy_image: None });
        assert_eq!(named(&["recover"]).name, None);
        assert_eq!(named(&["create", "demo", "--seed="]).op, Op::Create(".".into()));
        assert_eq!(named(&["create", "demo"]).op, Op::Create("/seed".into()));
        assert_eq!(named(&["delete", "demo", "--w=abc"]).op, Op::Delete(Some("abc".into())));
        assert_eq!(named(&["fork", "a", "--", "b"]).op, Op::Fork("b".into()));
        assert_eq!(named(&["job-logs", "--follow", "one", "abc"]).op, Op::Job(Job::Logs { job_id: "abc".into(), follow: true }));
        assert_eq!(named(&["job-logs", "one", "--f", "abc"]).op, Op::Job(Job::Logs { job_id: "abc".into(), follow: true }));
        assert!(matches!(parse_args(&["status", "-h", "Upper"]), Ok(ParsedAction::Help(_))));
        assert!(matches!(parse_args(&["exec", "-h"]), Ok(ParsedAction::Help(_))));
        for (argv, expected) in [
            (&["create", "Upper"][..], "argument name: invalid workspace name"),
            (&["create", "Upper", "-h"][..], "argument name: invalid workspace name"),
            (&["fork", "a", "B"][..], "argument child: invalid workspace name"),
            (&["status", "-1"][..], "argument name: invalid workspace name"),
            (&["exec", "--", "--", "true"][..], "argument name: invalid workspace name"),
            (&["status"][..], "required: name"),
            (&["fork", "a"][..], "required: child"),
            (&["job-status", "one", "-abc"][..], "required: job_id"),
            (&["status", "a", "b"][..], "unrecognized arguments: b"),
            (&["start", "--bogus", "a"][..], "unrecognized arguments: --bogus"),
            (&["job-logs", "one", "abc", "--", "--follow"][..], "unrecognized arguments: --follow"),
            (&["job-start", "--timeout", "1.5", "one", "sh"][..], "argument --timeout: invalid int value: '1.5'"),
            (&["recover", "--expire-after", "x"][..], "argument --expire-after: invalid int value: 'x'"),
            (&["recover", "--copy-image", "--expire-after", "3"][..], "argument --copy-image: expected one argument"),
            (&["job-logs", "one", "abc", "--follow=1"][..], "argument --follow: ignored explicit argument '1'"),
        ] {
            let msg = usage(argv);
            assert!(msg.contains(expected), "{argv:?}: {msg}");
        }
    }
}
