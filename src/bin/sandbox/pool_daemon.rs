//! Lightweight, single-use warm VM pool for ephemeral `litevm run` invocations.
//!
//! Every claimed VM is freshly booted from the verified seed, never executes user
//! code before being claimed, and is SIGKILLed + deleted as soon as the client's
//! lease connection closes (whether on normal finish, SIGTERM/SIGINT, or crash).
use super::*;
use std::{
    collections::VecDeque,
    os::unix::{fs::MetadataExt, process::CommandExt},
    process::Child,
    sync::{Arc, Condvar, Mutex},
    thread,
};

const DEFAULT_POOL_SIZE: usize = 3;
const MAX_POOL_SIZE: usize = 8;
const MAX_TOTAL_VMS: usize = 12;
const DEFAULT_IDLE_SECS: u64 = 30;

struct WarmVm {
    dir: PathBuf,
    sock: PathBuf,
    child: Child,
    pid: libc::pid_t,
}

impl WarmVm {
    fn terminate(mut self) {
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

struct PoolState {
    idle: VecDeque<WarmVm>,
    booting: usize,
    active: usize,
    seq: u64,
    stopping: bool,
    last_activity: Instant,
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

struct Pool {
    sandbox: PathBuf,
    pool_dir: PathBuf,
    seed: PathBuf,
    seed_sha: Vec<u8>,
    watched_files: Vec<FileStamp>,
    target_size: usize,
    idle_timeout: Duration,
    state: Mutex<PoolState>,
    changed: Condvar,
}

impl Pool {
    fn seed_still_valid(&self) -> bool {
        fs::read(self.seed.join("machine.sha256")).ok().as_deref() == Some(self.seed_sha.as_slice())
            && self.watched_files.iter().all(FileStamp::matches)
    }

    fn boot_one(&self, seq: u64) -> io::Result<WarmVm> {
        let vm_dir = self.pool_dir.join(format!("vm-{seq}"));
        fs::create_dir(&vm_dir)?;
        fs::set_permissions(&vm_dir, fs::Permissions::from_mode(0o700))?;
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
            .arg("machine-start")
            .arg(&disk)
            .arg(&sock)
            .stdin(Stdio::null())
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
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_dir_all(&vm_dir);
                return Err(e);
            }
        };
        let pid = child.id() as libc::pid_t;
        let mut vm = WarmVm {
            dir: vm_dir,
            sock: sock.clone(),
            child,
            pid,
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
            while !st.stopping
                && st.idle.len() + st.booting < self.target_size
                && st.idle.len() + st.booting + st.active < MAX_TOTAL_VMS
            {
                st.booting += 1;
                st.seq += 1;
                to_spawn.push(st.seq);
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
                            if st.stopping || st.idle.len() >= pool.target_size {
                                discard = Some(vm);
                            } else {
                                st.idle.push_back(vm);
                            }
                        }
                        Err(_) => {}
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
                "idle={} booting={} active={}",
                st.idle.len(),
                st.booting,
                st.active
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
    match fs::symlink_metadata(pool_dir) {
        Ok(meta) => {
            let uid = unsafe { libc::getuid() };
            if !meta.is_dir() || meta.uid() != uid || (meta.permissions().mode() & 0o077) != 0 {
                return Err(invalid("pool directory has unsafe ownership or permissions"));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(pool_dir)?;
            fs::set_permissions(pool_dir, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub fn serve(pool_dir: &Path, seed: &Path) -> io::Result<()> {
    let seed = fs::canonicalize(seed)?;
    let machine = machine::Machine::load(&seed)?;
    if machine.profile.backend != "libkrun" {
        return Err(invalid("warm pool requires libkrun seed"));
    }
    let seed_sha = fs::read(seed.join("machine.sha256"))?;
    ensure_private_pool_dir(pool_dir)?;

    let lock_path = pool_dir.join("lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)?;
    if lock_file.try_lock().is_err() {
        // Another pool daemon already owns this pool directory.
        return Ok(());
    }

    // Clean up any leftover socket or vm-* directories from a crashed previous daemon.
    let sock_path = pool_dir.join("pool.sock");
    let _ = fs::remove_file(&sock_path);
    if let Ok(entries) = fs::read_dir(pool_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("vm-") {
                let _ = fs::remove_dir_all(entry.path());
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
    ];
    if seed.join("base.ext4").is_file() {
        watched_files.push(FileStamp::read(seed.join("base.ext4"))?);
    }

    let pool = Arc::new(Pool {
        sandbox: env::current_exe()?,
        pool_dir: pool_dir.to_path_buf(),
        seed,
        seed_sha,
        watched_files,
        target_size,
        idle_timeout: Duration::from_secs(idle_secs),
        state: Mutex::new(PoolState {
            idle: VecDeque::new(),
            booting: 0,
            active: 0,
            seq: 0,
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

    // Monitor idle timeout, dead idle VMs, and seed changes/deletions.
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
    drop(lock_file);
    let _ = fs::remove_file(&lock_path);
    let _ = fs::remove_dir_all(pool_dir);
    Ok(())
}

pub fn stop(seed: &Path) -> io::Result<()> {
    let sandbox = env::current_exe()?;
    let Some(pool_dir) = litevm::pool_dir_for(&sandbox, seed) else {
        return Ok(());
    };
    let sock = pool_dir.join("pool.sock");
    if let Ok(mut client) = UnixStream::connect(&sock) {
        let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = client.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = write_frame(&mut client, b"shutdown");
        let _ = read_frame(&mut client);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while pool_dir.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
