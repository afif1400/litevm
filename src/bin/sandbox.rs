#[path = "sandbox/image_disk.rs"]
mod image_disk;
#[path = "sandbox/machine.rs"]
mod machine;
#[path = "sandbox/pool_daemon.rs"]
mod pool_daemon;
#[path = "sandbox/session.rs"]
mod session;
use std::{
    env, fs,
    io::{self, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use litevm::{WORKSPACE_STOP, args_blob, deadline_ms, invalid, read_frame, read_number, reply, write_frame, CANCEL_PREFIX, DEADLINE_PREFIX, MORE_OUTPUT, START_PREFIX, STREAM_PREFIX};

#[derive(Clone, Copy, PartialEq)]
enum Startup {
    Direct,
    Pool,
    Notify,
}

fn ephemeral() -> bool {
    env::var_os("LITEVM_EPHEMERAL").as_deref() == Some(std::ffi::OsStr::new("1"))
}

fn pool_owned() -> bool {
    env::var_os("LITEVM_POOL_OWNED").as_deref() == Some(std::ffi::OsStr::new("1"))
}

fn serve(
    sock: &Path,
    kernel: &str,
    image: &str,
    source: &[String],
    startup: Startup,
    workspace: Option<&Path>,
    machine: Option<&machine::Machine>,
) -> io::Result<()> {
    let dir = sock
        .parent()
        .ok_or_else(|| invalid("use an absolute socket path"))?;
    if !sock.is_absolute() || fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
        return Err(invalid("put the socket in a private (0700) directory"));
    }
    let lease = workspace.map(fs::File::open).transpose()?;
    if let Some(dir) = &lease {
        dir.try_lock().map_err(|e| io::Error::other(format!("workspace lock: {e}")))?;
    }
    if let Some(dir) = workspace {
        if machine.is_none() && dir.join("machine.json").try_exists()? {
            return Err(invalid("use machine-start for configured workspaces"));
        }
    }
    let journal = if startup == Startup::Notify {
        let path = workspace.unwrap().join(".session");
        path.is_dir().then_some(path)
    } else { None };
    let image_file = match (machine, workspace) {
        (Some(m), Some(dir)) => m.boot_image(dir)?,
        _ => None,
    };
    let config = machine.map(machine::Machine::boot_config).transpose()?;
    let hello = if machine.is_some_and(|m| m.profile.image_disk.is_some()) { b"CFI1" } else { b"CFG1" };
    let boot_message = config.as_deref().map(|data| (hello, data));
    let listener = UnixListener::bind(sock)?;
    let cleanup = SocketPath(sock.to_owned());
    // When owned by a warm pool daemon, stdin is an ownership pipe. Losing the daemon
    // (including SIGKILL) immediately tears down this VM process group and removes sockets.
    // Never arm unless this process leads its own process group, so inherited env vars
    // cannot kill a caller's shell or parent group.
    let self_pid = unsafe { libc::getpid() };
    let is_pgrp_leader = unsafe { libc::getpgrp() == self_pid };
    if pool_owned() && startup == Startup::Direct && is_pgrp_leader {
        let sock_copy = sock.to_owned();
        let vsock_copy = sock.with_file_name(format!("{}.vsock", sock.file_name().unwrap().to_string_lossy()));
        std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            while let Ok(n) = io::stdin().read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
            let _ = fs::remove_file(&sock_copy);
            let _ = fs::remove_file(&vsock_copy);
            unsafe {
                libc::killpg(self_pid, libc::SIGKILL);
            }
            std::process::exit(0);
        });
    }
    if startup == Startup::Pool {
        use std::os::fd::AsFd;
        let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
        return relay(listener, stream.try_clone()?, stream, true, false, None, None, None, None).map(|_| ());
    }
    let use_krun = machine.map_or_else(|| env::var("PROTOTYPE_BACKEND").as_deref() == Ok("libkrun"), |m| m.profile.backend == "libkrun");
    let helper = env::current_exe()?.with_file_name(if use_krun { "krun-bridge" } else { "vm-bridge" });
    let mut bridge = Command::new(helper);
    // The bundled libkrun only returns guest-freed memory to macOS when this is set.
    // SmolVM enables it by default the same way; an explicit host value still wins.
    if use_krun && env::var_os("SMOLVM_BALLOON_RECLAIM").is_none() { bridge.env("SMOLVM_BALLOON_RECLAIM", "1"); }
    bridge
        .env_remove("LITEVM_POOL_OWNED")
        .env_remove("PROTOTYPE_IMAGE_ROOT")
        .env_remove("PROTOTYPE_MACHINE")
        .env_remove("PROTOTYPE_WORKSPACE_DISK")
        .env_remove("PROTOTYPE_WORKSPACE_SYNC");
    if ephemeral() && startup == Startup::Direct {
        bridge.env("PROTOTYPE_WORKSPACE_SYNC", "0");
    }
    if let Some(m) = machine {
        bridge.env("PROTOTYPE_MACHINE", "1").env("PROTOTYPE_CPUS", m.profile.cpus.to_string())
            .env("PROTOTYPE_MEMORY_MIB", m.profile.memory_mib.to_string()).env_remove("PROTOTYPE_SDK_DISK");
        if let Some(file) = &image_file {
            use std::os::{fd::AsRawFd, unix::process::CommandExt};
            let fd = file.as_raw_fd();
            bridge.env("PROTOTYPE_IMAGE_ROOT", "1").env("PROTOTYPE_SDK_DISK", format!("/dev/fd/{fd}"));
            // Clear close-on-exec in the helper child only.
            unsafe { bridge.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
            }); }
        }
    }
    if let Some(dir) = workspace { bridge.env("PROTOTYPE_WORKSPACE_DISK", dir.join("workspace.ext4")); }
    // Keep the advisory lease until the VM itself has exited, even on SIGKILL
    // between controller death and the ownership pipe reaching EOF in the bridge.
    if let Some(file) = &lease {
        use std::{os::fd::AsRawFd, os::unix::process::CommandExt};
        let fd = file.as_raw_fd();
        unsafe { bridge.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }); }
    }
    let mut transport = None;
    let mut transport_path = None;
    if use_krun {
        let path = sock.with_file_name(format!("{}.vsock", sock.file_name().unwrap().to_string_lossy()));
        let private = UnixListener::bind(&path)?;
        transport_path = Some(SocketPath(path.clone()));
        private.set_nonblocking(true)?;
        transport = Some(private);
        bridge.arg(path);
    }
    // Once the bridge can inherit the disk, an unsuccessful handshake is
    // ambiguous. Retire the positive prelaunch proof durably before spawn.
    let proof = journal.as_ref().map(|dir| dir.parent().unwrap().join(".prelaunch-v2"));
    let mut prelaunch = None;
    if let Some(path) = &proof {
        if path.try_exists()? {
            prelaunch = Some(serde_json::from_slice(&fs::read(path)?)?);
            fs::remove_file(path)?;
            fs::File::open(path.parent().unwrap())?.sync_all()?;
        }
    }
    let spawned = bridge.args([kernel, image]).args(source).stdin(Stdio::piped())
        .stdout(if use_krun { Stdio::null() } else { Stdio::piped() }).spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => {
            if let (Some(path), Some(record)) = (proof, prelaunch) {
                session::save(&path, &record)?;
            }
            return Err(err);
        }
    };
    let startup_deadline = journal.as_ref().map(|_| Instant::now() + Duration::from_secs(15));
    let result = (|| {
        if let Some(private) = transport {
            use std::os::fd::AsRawFd;
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                match private.accept() {
                    Ok((guest, _)) => {
                        guest.set_nonblocking(false)?;
                        let job_channel = (startup == Startup::Notify).then(|| (private, sock.with_file_name("jobs")));
                        return relay(listener, guest.try_clone()?, guest, startup == Startup::Notify, workspace.is_some(), boot_message, job_channel, journal.as_deref(), startup_deadline.map(|end| (&mut child, end)));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
                if child.try_wait()?.is_some() || Instant::now() >= deadline {
                    return Err(io::Error::other("libkrun guest did not connect; see boot log"));
                }
                let mut pfd = libc::pollfd {
                    fd: private.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, 5) };
            }
        }
        relay(listener, child.stdin.take().unwrap(), child.stdout.take().unwrap(),
              startup == Startup::Notify, workspace.is_some(), boot_message, None, journal.as_deref(), startup_deadline.map(|end| (&mut child, end)))
    })();
    drop(transport_path);
    let _ = child.kill();
    let _ = child.wait();
    let waiter = result?;
    if waiter.is_some() {
        if let Some(dir) = journal { session::save(&dir.join("clean"), &serde_json::json!(true))?; }
    }
    drop(cleanup);
    drop(lease);
    if let Some(mut client) = waiter { reply(&mut client, 0, &[], &[])?; }
    Ok(())
}

// Bound the whole handshake, including reads and the optional jobs connection,
// even after the launching CLI disconnects. Only named controllers use this.
fn with_startup_deadline<T>(
    startup: Option<(&mut std::process::Child, Instant)>,
    handshake: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let Some((bridge, deadline)) = startup else { return handshake() };
    std::thread::scope(|scope| {
        let (done, receiver) = mpsc::channel::<()>();
        scope.spawn(move || {
            if receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                == Err(RecvTimeoutError::Timeout)
            {
                // A second accept can stay blocked even after the bridge exits.
                // Reap our VM before releasing the disk lease by exiting.
                let _ = bridge.kill();
                let _ = bridge.wait();
                eprintln!("guest startup timed out before readiness");
                std::process::exit(1);
            }
        });
        let result = handshake();
        drop(done);
        result
    })
}

fn relay(
    listener: UnixListener,
    mut tx: impl Write,
    mut rx: impl Read,
    notify_ready: bool, durable: bool, config: Option<(&[u8; 4], &[u8])>,
    job_channel: Option<(UnixListener, PathBuf)>,
    journal: Option<&Path>,
    startup_deadline: Option<(&mut std::process::Child, Instant)>,
) -> io::Result<Option<UnixStream>> {
    let (ready, _jobs_path, job_service) = with_startup_deadline(startup_deadline, || {
        let mut ready = [0; 4];
        rx.read_exact(&mut ready)?;
        if let Some((hello, data)) = config {
            if &ready != hello { return Err(invalid("guest did not request machine config")); }
            write_frame(&mut tx, data)?;
            tx.flush()?;
            rx.read_exact(&mut ready)?;
        }
        if &ready != if durable { b"RDW1" } else { b"RDY1" } {
            return Err(invalid("guest handshake failed"));
        }
        let mut jobs_path = None;
        let mut job_service = None;
        if let Some((transport, path)) = job_channel {
            write_frame(&mut tx, litevm::ENABLE_JOBS)?;
            let status = read_number(&mut rx)?;
            let _ = read_frame(&mut rx)?;
            let _ = read_frame(&mut rx)?;
            // Previous seeds can still run ordinary named commands.
            if status == 0 {
                transport.set_nonblocking(false)?;
                let (guest, _) = transport.accept()?;
                guest.set_nonblocking(false)?;
                let clients = UnixListener::bind(&path)?;
                jobs_path = Some(SocketPath(path));
                let dir = journal.map(Path::to_owned);
                let mut jobs = session::Jobs::new(guest, dir);
                let tracking = jobs.enable_tracking();
                let service = std::sync::Arc::new(std::sync::Mutex::new(Some(jobs)));
                job_service = Some(service.clone());
                std::thread::spawn(move || serve_job_clients(clients, service, tracking));
            }
        }
        Ok((ready, jobs_path, job_service))
    })?;
    // Publish only once the deadline thread has joined without firing.
    if notify_ready {
        if let Some(dir) = journal { session::ready(dir, listener.local_addr()?.as_pathname().ok_or_else(|| invalid("missing socket name"))?)?; }
        if journal.is_some() {
            // stdin carries the launching CLI's name lock until ready is published.
            use std::os::fd::AsRawFd;
            let null = fs::File::open("/dev/null")?;
            if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let mut ready_pipe = io::stdout().lock();
        let notification = ready_pipe.write_all(&ready).and_then(|_| ready_pipe.flush());
        if journal.is_none() {
            notification?;
        }
    }
    let check_peer = pool_owned() && !notify_ready;
    for stream in listener.incoming() {
        let mut client = stream?;
        if check_peer && !litevm::peer_is_self(&client) {
            continue;
        }
        let Ok(request) = read_frame(&mut client) else {
            continue;
        };
        if request.is_empty() || request == WORKSPACE_STOP {
            // Drain the current receipt writer before asking the guest to stop.
            // Keep admission locked until stop succeeds or we resume serving.
            let mut jobs = job_service.as_ref().map(|service| service.lock().unwrap());
            if durable {
                write_frame(&mut tx, WORKSPACE_STOP)?;
                let status = read_number(&mut rx)?;
                let out = read_frame(&mut rx)?;
                let err = read_frame(&mut rx)?;
                if status != 0 {
                    let _ = reply(&mut client, status, &out, &err);
                    continue;
                }
            } else if request == WORKSPACE_STOP {
                let _ = reply(&mut client, 1, &[], b"session has no durable workspace");
                continue;
            }
            if let Some(service) = &mut jobs {
                service.take();
            }
            return Ok((request == WORKSPACE_STOP).then_some(client));
        }
        write_frame(&mut tx, &request)?;
        let streaming = request.starts_with(STREAM_PREFIX) || request.starts_with(DEADLINE_PREFIX);
        if streaming {
            client.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
        }
        let mut connected = true;
        loop {
            let status = read_number(&mut rx)?;
            let out = read_frame(&mut rx)?;
            let err = read_frame(&mut rx)?;
            // Drain even after a broken client pipe so the next exec starts on a frame boundary.
            if connected {
                connected = reply(&mut client, status, &out, &err).is_ok();
            }
            if !streaming || status != MORE_OUTPUT {
                break;
            }
        }
    }
    Ok(None)
}
// Keep client I/O outside the guest transport lock. Each request gets one bounded reply.
fn serve_job_clients(listener: UnixListener, guest: std::sync::Arc<std::sync::Mutex<Option<session::Jobs>>>, tracking: bool) {
    if tracking {
        let guest = guest.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let mut guard = guest.lock().unwrap();
            let Some(jobs) = guard.as_mut() else { break };
            if jobs.refresh().is_err() { break; }
        });
    }
    for client in listener.incoming() {
        let Ok(mut client) = client else { break };
        let guest = guest.clone();
        std::thread::spawn(move || -> io::Result<()> {
            let timeout = Some(std::time::Duration::from_secs(5));
            client.set_read_timeout(timeout)?;
            client.set_write_timeout(timeout)?;
            let request = read_frame(&mut client)?;
            let (status, out, err) = guest.lock().unwrap().as_mut().ok_or_else(|| invalid("session stopped"))?.request(&request)?;
            reply(&mut client, status, &out, &err)
        });
    }
}
struct SocketPath(PathBuf);
impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [op,s,k,i,source @ ..] if matches!(op.as_str(), "serve" | "serve-pool") && source.len() <= 1 => serve(Path::new(s),k,i,source,if op=="serve-pool" { Startup::Pool } else { Startup::Direct },None,None),
        [op,s,k,i,w,source @ ..] if op=="serve-workspace" && source.len() <= 1 => serve(Path::new(s),k,i,source,Startup::Direct,Some(Path::new(w)),None),
        [op,dir,spec,grants] if op=="machine-create" => machine::create(dir.as_ref(),spec.as_ref(),grants.as_ref()),
        [op,pool_dir,seed] if op=="pool-serve" => pool_daemon::serve(pool_dir.as_ref(), seed.as_ref()),
        [op,seed] if op=="pool-stop" => pool_daemon::stop(seed.as_ref()),
        [op,source,dest,grants] if op=="machine-branch" => machine::branch(source.as_ref(),dest.as_ref(),grants.as_ref(), None, !ephemeral()),
        [op,source,dest,grants,id] if op=="machine-branch-named" => machine::branch(source.as_ref(),dest.as_ref(),grants.as_ref(), Some(id), true),
        [op,dir,sock] if op=="machine-start" => machine::start(dir.as_ref(),sock.as_ref(),Startup::Direct),
        [op] if op=="named-start-protocol" => { println!("2"); Ok(()) },
        [op,dir,sock] if op=="machine-start-ready-v2" => machine::start(dir.as_ref(),sock.as_ref(),Startup::Notify),
        [op,source,dest] if op=="workspace-branch" => branch_workspace(Path::new(source), Path::new(dest), None, true),
        [op,w] if op=="workspace-create" => create_workspace(Path::new(w), None),
        [op,s] if op=="workspace-stop" => {
            let mut client = UnixStream::connect(s)?;
            write_frame(&mut client, WORKSPACE_STOP)?;
            let status = read_number(&mut client)?;
            let _ = read_frame(&mut client)?;
            let err = read_frame(&mut client)?;
            if status == 0 { Ok(()) } else { Err(io::Error::other(String::from_utf8_lossy(&err).into_owned())) }
        },
        [op,s] if op=="stop" => write_frame(&mut UnixStream::connect(s)?, &[]),
        [op,s,cmd @ ..] if !cmd.is_empty() && !cmd[0].is_empty() => {
            let prefix: &[u8] = match op.as_str() {
                "exec" => &[],
                "exec-stream" => STREAM_PREFIX,
                "exec-timeout" if cmd.len() >= 2 && !cmd[1].is_empty() => {
                    deadline_ms(&cmd[0])?;
                    DEADLINE_PREFIX
                }
                "job-start" => START_PREFIX,
                "job-cancel" if cmd.len() == 1 => CANCEL_PREFIX,
                _ => return Err(invalid(USAGE)),
            };
            let mut client = UnixStream::connect(s)?;
            let streaming = matches!(op.as_str(), "exec-stream" | "exec-timeout");
            let mut request = prefix.to_vec();
            request.extend(args_blob(cmd));
            write_frame(&mut client, &request)?;
            let mut out = io::stdout().lock();
            let mut err = io::stderr().lock();
            loop {
                let status = read_number(&mut client)?;
                out.write_all(&read_frame(&mut client)?)?;
                err.write_all(&read_frame(&mut client)?)?;
                out.flush()?;
                err.flush()?;
                if !streaming || status != MORE_OUTPUT {
                    std::process::exit(status as i32);
                }
            }
        }
        _ => Err(invalid(USAGE))
    }
}
const USAGE: &str = "usage: sandbox machine-create DIR PROFILE.json GRANTS.json | machine-branch SOURCE NEW_DIR GRANTS.json | machine-branch-named SOURCE NEW_DIR GRANTS.json ID | machine-start|machine-start-ready-v2 DIR SOCKET | workspace-create DIR | workspace-branch SOURCE NEW_DIR | serve-workspace SOCKET KERNEL INITRD DIR [READ_ONLY_DIRECTORY] | workspace-stop SOCKET | serve SOCKET KERNEL INITRD [READ_ONLY_DIRECTORY] | exec|exec-stream|job-start SOCKET COMMAND [ARGS...] | exec-timeout SOCKET MILLISECONDS COMMAND [ARGS...] | job-cancel SOCKET JOB_ID | stop SOCKET";

fn create_workspace(dir: &Path, machine: Option<&machine::Machine>) -> io::Result<()> {
    publish_workspace(dir, machine, None, true, |staging| {
        let file = fs::File::create_new(staging)?;
        let size_mib = machine.map_or_else(machine::default_workspace_mib, |m| m.profile.workspace_mib);
        file.set_len(u64::from(size_mib) * 1024 * 1024)?;
        let bundled = env::current_exe()?.with_file_name("mke2fs");
        let formatter = if bundled.try_exists()? { bundled.as_path() } else { Path::new("mke2fs") };
        let status = Command::new(formatter).args(["-q", "-t", "ext4", "-F"])
            .arg(fs::canonicalize(staging)?).status()?;
        if !status.success() { return Err(io::Error::other("mke2fs failed")); }
        Ok(())
    })
}

pub(crate) fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        extern "C" {
            fn clonefile(src: *const std::ffi::c_char, dst: *const std::ffi::c_char, flags: u32) -> i32;
        }
        let src_c = CString::new(src.as_os_str().as_bytes())?;
        let dst_c = CString::new(dst.as_os_str().as_bytes())?;
        if unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        fs::copy(src, dst).map(|_| ())
    }
}

fn branch_workspace(source: &Path, dest: &Path, machine: Option<&machine::Machine>, durable: bool) -> io::Result<()> {
    let lease = fs::File::open(source)?;
    lease.try_lock_shared().map_err(|e| io::Error::other(format!("workspace lock: {e}")))?;
    if machine.is_none() && source.join("machine.json").try_exists()? {
        return Err(invalid("use machine-branch for configured workspaces"));
    }
    let image = source.join("workspace.ext4");
    if !fs::symlink_metadata(&image)?.is_file() {
        return Err(invalid("expected a regular workspace image"));
    }
    publish_workspace(dest, machine, Some(source), durable, |staging| clone_file(&image, staging))
}

fn publish_workspace(dir: &Path, machine: Option<&machine::Machine>, parent_machine: Option<&Path>, durable: bool, populate: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let parent = dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let tmp = tempfile::Builder::new().prefix(".machine-").tempdir_in(parent)?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let image = tmp.path().join("workspace.ext4");
    populate(&image)?;
    if durable {
        fs::File::open(&image)?.sync_all()?;
    }
    if let Some(m) = machine { m.save(tmp.path(), parent_machine, durable)?; }
    if durable {
        fs::File::open(tmp.path())?.sync_all()?;
    }
    let src = CString::new(tmp.path().as_os_str().as_bytes())?;
    let dst = CString::new(dir.as_os_str().as_bytes())?;
    #[cfg(target_os = "macos")]
    let status = unsafe { libc::renamex_np(src.as_ptr(), dst.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let status = unsafe { libc::renameat2(libc::AT_FDCWD, src.as_ptr(), libc::AT_FDCWD, dst.as_ptr(), libc::RENAME_NOREPLACE) };
    if status < 0 { return Err(io::Error::last_os_error()); }
    let _ = tmp.keep();
    if durable {
        fs::File::open(parent)?.sync_all()
    } else {
        Ok(())
    }
}
