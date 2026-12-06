//! Lightweight, single-use warm VM pool for ephemeral `litevm run` invocations.
//!
//! Every claimed VM is freshly booted from the verified seed, never executes user
//! code before being claimed, and is SIGKILLed + deleted as soon as the client's
//! lease connection closes (whether on normal finish, SIGTERM/SIGINT, or crash).
use super::*;
use std::{
    collections::VecDeque,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    process::{Child, ChildStdin},
    sync::{Arc, Condvar, Mutex},
    thread,
};

const DEFAULT_POOL_SIZE: usize = 3;
const MAX_POOL_SIZE: usize = 8;
const MAX_TOTAL_VMS: usize = 12;
const DEFAULT_IDLE_SECS: u64 = 30;
const MAX_CONSECUTIVE_FAILURES: u32 = 5;
const POOL_MARKER: &str = ".litevm-pool-v1";

struct WarmVm {
    dir: PathBuf,
    sock: PathBuf,
    child: Child,
    pid: libc::pid_t,
    /// Closing this pipe triggers the child `sandbox` ownership watchdog even if this daemon is SIGKILLed.
    _owner_pipe: Option<ChildStdin>,
}

impl WarmVm {
    fn terminate(mut self) {
        drop(self._owner_pipe.take());
        if self.pid > 0 {
            unsafe {
                libc::killpg(self.pid, libc::SIGKILL);
            }
        }
        let _ = self.child.wait();
        if self.pid > 0 {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if unsafe { libc::killpg(self.pid, 0) } == -1
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    break;
                }
                thread::sleep(Duration::from_micros(500));
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct FileStamp {
    path: PathBuf,
    dev: u64,
    ino: u64,
    len: u64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    fn read(path: PathBuf) -> io::Result<Self> {
        let m = fs::metadata(&path)?;
        Ok(Self {
            path,
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        })
    }

    fn matches(&self) -> bool {
        fs::metadata(&self.path).is_ok_and(|m| {
            m.dev() == self.dev
                && m.ino() == self.ino
                && m.len() == self.len
                && m.ctime() == self.ctime
                && m.ctime_nsec() == self.ctime_nsec
        })
    }
}

struct PoolState {
    idle: VecDeque<WarmVm>,
    booting: usize,
    active: usize,
    claims: u64,
    seq: u64,
    consecutive_failures: u32,
    next_refill_at: Instant,
    stopping: bool,
    last_activity: Instant,
}

struct Pool {
    sandbox: PathBuf,
    pool_dir: PathBuf,
    daemon_id: String,
    seed: PathBuf,
    seed_sha: Vec<u8>,
    watched_files: Vec<FileStamp>,
    target_size: usize,
    idle_timeout: Duration,
    state: Mutex<PoolState>,
    changed: Condvar,
}

fn random_hex_12() -> io::Result<String> {
    let mut bytes = [0u8; 6];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut s = String::with_capacity(12);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    Ok(s)
}

#[cfg(target_os = "macos")]
fn pid_matches_executable(pid: libc::pid_t, expected: &Path) -> bool {
    extern "C" {
        fn proc_pidpath(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
    }
    let mut buf = [0u8; 4096];
    let n = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return false;
    }
    let actual = Path::new(std::str::from_utf8(&buf[..n as usize]).unwrap_or(""));
    match (fs::canonicalize(actual), fs::canonicalize(expected)) {
        (Ok(a), Ok(b)) => a == b,
        _ => actual == expected,
    }
}

#[cfg(not(target_os = "macos"))]
fn pid_matches_executable(pid: libc::pid_t, expected: &Path) -> bool {
    fs::read_link(format!("/proc/{pid}/exe"))
        .and_then(fs::canonicalize)
        .ok()
        .is_some_and(|actual| fs::canonicalize(expected).ok().as_deref() == Some(actual.as_path()))
}

fn reap_stale_vm_dir(vm_dir: &Path, sandbox: &Path) {
    if let Ok(raw) = fs::read_to_string(vm_dir.join("pgid")) {
        if let Ok(pgid) = raw.trim().parse::<libc::pid_t>() {
            if pgid > 1 && pid_matches_executable(pgid, sandbox) {
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if unsafe { libc::killpg(pgid, 0) } == -1
                        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
    let _ = fs::remove_dir_all(vm_dir);
}

impl Pool {
    fn seed_still_valid(&self) -> bool {
        fs::read(self.seed.join("machine.sha256")).ok().as_deref() == Some(self.seed_sha.as_slice())
            && self.watched_files.iter().all(FileStamp::matches)
    }

    fn boot_one(&self, seq: u64) -> io::Result<WarmVm> {
        let vm_dir = self.pool_dir.join(format!("vm-{}-{seq}", self.daemon_id));
        fs::DirBuilder::new().mode(0o700).create(&vm_dir)?;
        let grants = vm_dir.join("grants.json");
        fs::write(&grants, b"{}")?;
        let disk = vm_dir.join("disk");
        let sock = vm_dir.join("socket");

        if let Err(e) = machine::branch(&self.seed, &disk, &grants, None, false) {
            let _ = fs::remove_dir_all(&vm_dir);
            return Err(e);
        }

        let mut cmd = Command::new(&self.sandbox);
        cmd.env("LITEVM_EPHEMERAL", "1")
            .env("LITEVM_POOL_OWNED", "1")
            .arg("machine-start")
            .arg(&disk)
            .arg(&sock)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_dir_all(&vm_dir);
                return Err(e);
            }
        };
        let pid = child.id() as libc::pid_t;
        let owner_pipe = child.stdin.take();
        let _ = fs::write(vm_dir.join("pgid"), format!("{pid}\n"));
        let mut vm = WarmVm {
            dir: vm_dir,
            sock: sock.clone(),
            child,
            pid,
            _owner_pipe: owner_pipe,
        };

        // Wait until the socket appears, then run a no-op `/bin/true` probe to confirm
        // guest RDW1 readiness without touching `/workspace`.
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut pause = Duration::from_micros(500);
        while !sock.exists() {
            if vm.child.try_wait()?.is_some() || Instant::now() >= deadline {
                vm.terminate();
                return Err(io::Error::other("warm VM socket did not appear"));
            }
            thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(5));
        }

        let probe = (|| -> io::Result<()> {
            let mut client = UnixStream::connect(&sock)?;
            if !litevm::peer_is_self(&client) {
                return Err(invalid("warm VM socket peer UID mismatch"));
            }
            let timeout = Some(Duration::from_secs(10));
            client.set_read_timeout(timeout)?;
            client.set_write_timeout(timeout)?;
            write_frame(&mut client, b"/bin/true")?;
            let status = read_number(&mut client)?;
            let _out = read_frame(&mut client)?;
            let _err = read_frame(&mut client)?;
            if status != 0 {
                return Err(io::Error::other("warm VM readiness probe failed"));
            }
            Ok(())
        })();

        if let Err(e) = probe {
            vm.terminate();
            return Err(e);
        }
        Ok(vm)
    }

    fn maybe_refill(self: &Arc<Self>) {
        let mut to_spawn = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            let now = Instant::now();
            if st.stopping
                || st.consecutive_failures >= MAX_CONSECUTIVE_FAILURES
                || now < st.next_refill_at
            {
                return;
            }
            while st.idle.len() + st.booting < self.target_size
                && st.idle.len() + st.booting + st.active < MAX_TOTAL_VMS
            {
                st.booting += 1;
                st.seq += 1;
                to_spawn.push(st.seq);
                // After a failure, probe with one refill at a time before scaling back up.
                if st.consecutive_failures > 0 {
                    break;
                }
            }
        }
        for seq in to_spawn {
            let pool = Arc::clone(self);
            thread::spawn(move || {
                let res = pool.boot_one(seq);
                let mut discard = None;
                {
                    let mut st = pool.state.lock().unwrap();
                    st.booting = st.booting.saturating_sub(1);
                    match res {
                        Ok(vm) => {
                            st.consecutive_failures = 0;
                            st.next_refill_at = Instant::now();
                            if st.stopping || st.idle.len() >= pool.target_size {
                                discard = Some(vm);
                            } else {
                                st.idle.push_back(vm);
                            }
                        }
                        Err(_) => {
                            st.consecutive_failures = st.consecutive_failures.saturating_add(1);
                            let shift = st.consecutive_failures.saturating_sub(1).min(7);
                            let delay = Duration::from_millis(50u64 << shift)
                                .min(Duration::from_secs(5));
                            st.next_refill_at = Instant::now() + delay;
                        }
                    }
                    pool.changed.notify_all();
                }
                if let Some(vm) = discard {
                    vm.terminate();
                }
            });
        }
    }

    fn pop_live_idle(&self) -> Option<WarmVm> {
        let mut dead = Vec::new();
        let chosen = {
            let mut st = self.state.lock().unwrap();
            st.last_activity = Instant::now();
            if st.stopping {
                None
            } else {
                let mut found = None;
                while let Some(mut vm) = st.idle.pop_front() {
                    if matches!(vm.child.try_wait(), Ok(None)) {
                        st.active += 1;
                        st.claims += 1;
                        found = Some(vm);
                        break;
                    }
                    dead.push(vm);
                }
                found
            }
        };
        for vm in dead {
            vm.terminate();
        }
        chosen
    }

    fn finish_lease(&self, vm: WarmVm) {
        vm.terminate();
        let mut st = self.state.lock().unwrap();
        st.active = st.active.saturating_sub(1);
        st.last_activity = Instant::now();
        self.changed.notify_all();
    }
}

fn handle_client(pool: Arc<Pool>, mut client: UnixStream) {
    if !litevm::peer_is_self(&client) {
        return;
    }
    let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
    let Ok(req) = read_frame(&mut client) else {
        return;
    };
    match req.as_slice() {
        b"claim" => {
            if !pool.seed_still_valid() {
                let mut st = pool.state.lock().unwrap();
                st.stopping = true;
                pool.changed.notify_all();
                let _ = write_frame(&mut client, b"miss");
                return;
            }
            let Some(vm) = pool.pop_live_idle() else {
                {
                    let mut st = pool.state.lock().unwrap();
                    if st.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        st.consecutive_failures = MAX_CONSECUTIVE_FAILURES - 1;
                    }
                }
                pool.maybe_refill();
                let _ = write_frame(&mut client, b"miss");
                return;
            };
            pool.maybe_refill();
            let Some(sock_str) = vm.sock.to_str() else {
                pool.finish_lease(vm);
                let _ = write_frame(&mut client, b"miss");
                return;
            };
            let mut payload = Vec::with_capacity(3 + sock_str.len());
            payload.extend_from_slice(b"ok\0");
            payload.extend_from_slice(sock_str.as_bytes());
            if write_frame(&mut client, &payload).is_err() {
                pool.finish_lease(vm);
                return;
            }
            // Hold the lease until the client sends `release` or disconnects (including SIGKILL).
            let _ = client.set_read_timeout(None);
            let explicit_release = matches!(read_frame(&mut client), Ok(msg) if msg == b"release");
            pool.finish_lease(vm);
            if explicit_release {
                let _ = write_frame(&mut client, b"done");
            }
        }
        b"status" => {
            let st = pool.state.lock().unwrap();
            let msg = format!(
                "idle={} booting={} active={} claims={}",
                st.idle.len(),
                st.booting,
                st.active,
                st.claims
            );
            let _ = write_frame(&mut client, msg.as_bytes());
        }
        b"shutdown" => {
            {
                let mut st = pool.state.lock().unwrap();
                st.stopping = true;
                pool.changed.notify_all();
            }
            let _ = write_frame(&mut client, b"ok");
        }
        _ => {
            let _ = write_frame(&mut client, b"err");
        }
    }
}

fn ensure_private_pool_dir(pool_dir: &Path) -> io::Result<()> {
    let uid = unsafe { libc::geteuid() };
    let marker = pool_dir.join(POOL_MARKER);
    match fs::DirBuilder::new().mode(0o700).create(pool_dir) {
        Ok(()) => {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&marker)?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(pool_dir)?;
            if !meta.is_dir() || meta.uid() != uid || (meta.permissions().mode() & 0o077) != 0 {
                return Err(invalid("pool directory has unsafe ownership or permissions"));
            }
            let marker_meta = fs::symlink_metadata(&marker)
                .map_err(|_| invalid("refusing to use existing directory without pool marker"))?;
            if !marker_meta.is_file() || marker_meta.uid() != uid {
                return Err(invalid("refusing to use directory with invalid pool marker"));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn lock_matches_path(lock_file: &fs::File, lock_path: &Path) -> bool {
    match (lock_file.metadata(), fs::symlink_metadata(lock_path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

pub fn serve(pool_dir: &Path, seed: &Path) -> io::Result<()> {
    let seed = fs::canonicalize(seed)?;
    let machine = machine::Machine::load(&seed)?;
    if machine.profile.backend != "libkrun" {
        return Err(invalid("warm pool requires libkrun seed"));
    }
    let seed_sha = fs::read(seed.join("machine.sha256"))?;
    let sandbox = fs::canonicalize(env::current_exe()?)?;
    ensure_private_pool_dir(pool_dir)?;

    let lock_path = pool_dir.join("lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)?;
    if lock_file.try_lock().is_err() {
        // Another pool daemon already owns this pool directory.
        return Ok(());
    }
    if !lock_matches_path(&lock_file, &lock_path) {
        // Predecessor unlinked this directory right before we acquired the lock.
        return Ok(());
    }
    if fs::symlink_metadata(pool_dir.join(POOL_MARKER)).is_err() {
        // Predecessor already started tearing down this pool directory before we locked.
        let _ = fs::remove_file(&lock_path);
        let _ = fs::remove_dir(pool_dir);
        return Ok(());
    }

    // Reap any leftover socket or vm-* directories (and orphan processes) from a crashed daemon.
    let sock_path = pool_dir.join("pool.sock");
    let _ = fs::remove_file(&sock_path);
    if let Ok(entries) = fs::read_dir(pool_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("vm-") {
                reap_stale_vm_dir(&entry.path(), &sandbox);
            }
        }
    }

    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;

    let target_size = env::var("LITEVM_POOL_SIZE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map(|n| n.clamp(1, MAX_POOL_SIZE))
        .unwrap_or(DEFAULT_POOL_SIZE);
    let idle_secs = env::var("LITEVM_POOL_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|s| s.clamp(1, 3600))
        .unwrap_or(DEFAULT_IDLE_SECS);

    let mut watched_files = vec![
        FileStamp::read(PathBuf::from(&machine.profile.kernel))?,
        FileStamp::read(PathBuf::from(&machine.profile.initrd))?,
        FileStamp::read(seed.join("workspace.ext4"))?,
        FileStamp::read(sandbox.clone())?,
    ];
    if seed.join("base.ext4").is_file() {
        watched_files.push(FileStamp::read(seed.join("base.ext4"))?);
    }
    let bridge = sandbox.with_file_name("krun-bridge");
    if bridge.is_file() {
        watched_files.push(FileStamp::read(bridge)?);
    }

    let pool = Arc::new(Pool {
        sandbox,
        pool_dir: pool_dir.to_path_buf(),
        daemon_id: random_hex_12()?,
        seed,
        seed_sha,
        watched_files,
        target_size,
        idle_timeout: Duration::from_secs(idle_secs),
        state: Mutex::new(PoolState {
            idle: VecDeque::new(),
            booting: 0,
            active: 0,
            claims: 0,
            seq: 0,
            consecutive_failures: 0,
            next_refill_at: Instant::now(),
            stopping: false,
            last_activity: Instant::now(),
        }),
        changed: Condvar::new(),
    });

    pool.maybe_refill();

    // Accept loop in a background thread using poll() so shutdown wakes cleanly.
    let accept_pool = Arc::clone(&pool);
    let accept_thread = thread::spawn(move || {
        use std::os::fd::AsRawFd;
        loop {
            if accept_pool.state.lock().unwrap().stopping {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let p = Arc::clone(&accept_pool);
                    thread::spawn(move || handle_client(p, stream));
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            let mut pfd = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe { libc::poll(&mut pfd, 1, 200) };
        }
    });

    // Monitor idle timeout, dead idle VMs, and seed/binary changes.
    loop {
        let mut dead = Vec::new();
        let should_stop = {
            let mut st = pool.state.lock().unwrap();
            let mut kept = VecDeque::with_capacity(st.idle.len());
            while let Some(mut vm) = st.idle.pop_front() {
                if matches!(vm.child.try_wait(), Ok(None)) {
                    kept.push_back(vm);
                } else {
                    dead.push(vm);
                }
            }
            st.idle = kept;
            if !pool.seed_still_valid() {
                st.stopping = true;
            }
            if st.active == 0 && st.last_activity.elapsed() >= pool.idle_timeout {
                st.stopping = true;
            }
            if st.stopping {
                true
            } else {
                let _ = pool.changed.wait_timeout(st, Duration::from_millis(500)).unwrap();
                false
            }
        };
        for vm in dead {
            vm.terminate();
        }
        if should_stop {
            break;
        }
        pool.maybe_refill();
    }

    // Drain all idle VMs and wait for any active leases or in-flight boots to finish.
    let _ = fs::remove_file(&sock_path);
    let _ = accept_thread.join();
    loop {
        let to_kill: Vec<WarmVm> = {
            let mut st = pool.state.lock().unwrap();
            st.idle.drain(..).collect()
        };
        for vm in to_kill {
            vm.terminate();
        }
        let st = pool.state.lock().unwrap();
        if st.booting == 0 && st.active == 0 && st.idle.is_empty() {
            break;
        }
        let _ = pool.changed.wait_timeout(st, Duration::from_millis(100)).unwrap();
    }

    // Remove only pool-owned entries while still holding `lock_file`, then remove_dir (never remove_dir_all).
    if let Ok(entries) = fs::read_dir(pool_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("vm-") {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    let _ = fs::remove_file(pool_dir.join(POOL_MARKER));
    let _ = fs::remove_file(&lock_path);
    let _ = fs::remove_dir(pool_dir);
    drop(lock_file);
    Ok(())
}

pub fn stop(seed: &Path) -> io::Result<()> {
    let sandbox = env::current_exe()?;
    let Some(pool_dir) = litevm::pool_dir_for(&sandbox, seed) else {
        return Ok(());
    };
    let uid = unsafe { libc::geteuid() };
    let Ok(meta) = fs::symlink_metadata(&pool_dir) else {
        return Ok(());
    };
    if !meta.is_dir() || meta.uid() != uid || (meta.permissions().mode() & 0o077) != 0 {
        return Ok(());
    }
    let sock = pool_dir.join("pool.sock");
    if let Ok(mut client) = UnixStream::connect(&sock) {
        if litevm::peer_is_self(&client) {
            let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = client.set_write_timeout(Some(Duration::from_secs(5)));
            let _ = write_frame(&mut client, b"shutdown");
            let _ = read_frame(&mut client);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while pool_dir.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
