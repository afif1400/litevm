//! Lightweight, single-use warm VM pool for ephemeral `litevm run` invocations.
//!
//! Every claimed VM is freshly booted from the verified seed, never executes user
//! code before being claimed, and is SIGKILLed + deleted as soon as the client's
//! lease connection closes (whether on normal finish, SIGTERM/SIGINT, or crash).
use super::*;
use std::{
    collections::VecDeque,
    ffi::{CStr, CString},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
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
#[cfg(test)]
const POOL_MARKER: &str = ".litevm-pool-v1";
const VM_MARKER: &str = ".vm";
const POOL_SOCK_NAME: &str = "p.sock";
const VM_SOCK_NAME: &str = "s";

struct WarmVm {
    dir: PathBuf,
    sock: PathBuf,
    child: Child,
    pid: libc::pid_t,
    /// Closing this pipe triggers the child `sandbox` ownership watchdog even if this daemon is SIGKILLed.
    _owner_pipe: Option<ChildStdin>,
    reaped: bool,
}

impl WarmVm {
    fn terminate(mut self) {
        drop(self._owner_pipe.take());
        if !self.reaped && self.pid > 0 {
            unsafe {
                libc::killpg(self.pid, libc::SIGKILL);
            }
            let _ = self.child.wait();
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileMeta {
    dev: u64,
    ino: u64,
    len: u64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileMeta {
    fn read_optional(path: &Path) -> io::Result<Option<Self>> {
        match fs::metadata(path) {
            Ok(m) => Ok(Some(Self {
                dev: m.dev(),
                ino: m.ino(),
                len: m.len(),
                ctime: m.ctime(),
                ctime_nsec: m.ctime_nsec(),
            })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

struct FileStamp {
    path: PathBuf,
    meta: Option<FileMeta>,
}

impl FileStamp {
    fn read_required(path: PathBuf) -> io::Result<Self> {
        let meta = FileMeta::read_optional(&path)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("missing {}", path.display())))?;
        Ok(Self {
            path,
            meta: Some(meta),
        })
    }

    fn read_optional(path: PathBuf) -> io::Result<Self> {
        let meta = FileMeta::read_optional(&path)?;
        Ok(Self { path, meta })
    }

    fn matches(&self) -> bool {
        FileMeta::read_optional(&self.path).ok() == Some(self.meta)
    }
}

struct PoolState {
    idle: VecDeque<WarmVm>,
    booting: usize,
    active: usize,
    claims: u64,
    releases: u64,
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

fn cstring_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| invalid("path contains NUL byte"))
}

fn cstring_name(name: &str) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| invalid("filename contains NUL byte"))
}

fn open_dir_nofollow(path: &Path) -> io::Result<OwnedFd> {
    let cpath = cstring_path(path)?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn openat_dir_nofollow(dir_fd: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::openat(
            dir_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn openat_file_nofollow(
    dir_fd: RawFd,
    name: &CStr,
    flags: libc::c_int,
    mode: u32,
) -> io::Result<fs::File> {
    let fd = unsafe {
        libc::openat(
            dir_fd,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }
}

fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(st)
    }
}

fn fstatat_nofollow(dir_fd: RawFd, name: &CStr) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(st)
    }
}

fn is_regular_owned(st: &libc::stat, uid: libc::uid_t) -> bool {
    (st.st_mode as u32 & libc::S_IFMT as u32) == libc::S_IFREG as u32 && st.st_uid == uid
}

fn is_private_dir_stat(st: &libc::stat, uid: libc::uid_t) -> bool {
    (st.st_mode as u32 & libc::S_IFMT as u32) == libc::S_IFDIR as u32
        && st.st_uid == uid
        && (st.st_mode as u32 & 0o077) == 0
}

fn list_dir_fd_names(dir_fd: RawFd) -> io::Result<Vec<String>> {
    let dup_fd = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        unsafe { libc::close(dup_fd) };
        return Err(err);
    }
    unsafe { libc::rewinddir(dirp) };
    let mut names = Vec::new();
    loop {
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            break;
        }
        let cname = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = cname.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(bytes) {
            names.push(s.to_owned());
        } else {
            names.push(String::from_utf8_lossy(bytes).into_owned());
        }
    }
    unsafe { libc::closedir(dirp) };
    Ok(names)
}

fn random_hex_8() -> io::Result<String> {
    let mut bytes = [0u8; 4];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut s = String::with_capacity(8);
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

#[cfg(target_os = "macos")]
fn read_pid_argv(pid: libc::pid_t) -> Option<Vec<Vec<u8>>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: usize = 0;
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if argc <= 0 {
        return None;
    }
    // Skip exec_path (NUL-terminated) and any trailing NUL padding before argv[0].
    let mut pos = 4;
    while pos < buf.len() && buf[pos] != 0 {
        pos += 1;
    }
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }
    let mut args = Vec::with_capacity((argc as usize).min(64));
    for _ in 0..argc {
        if pos >= buf.len() {
            return None;
        }
        let start = pos;
        while pos < buf.len() && buf[pos] != 0 {
            pos += 1;
        }
        args.push(buf[start..pos].to_vec());
        if pos < buf.len() {
            pos += 1;
        }
    }
    Some(args)
}

#[cfg(not(target_os = "macos"))]
fn read_pid_argv(pid: libc::pid_t) -> Option<Vec<Vec<u8>>> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut args: Vec<Vec<u8>> = raw.split(|&b| b == 0).map(|s| s.to_vec()).collect();
    if args.last().is_some_and(|a| a.is_empty()) {
        args.pop();
    }
    (!args.is_empty()).then_some(args)
}

/// Confirm `pid` is the exact `sandbox machine-start <disk> <sock>` process group leader
/// for this specific VM directory, preventing false kills after PID reuse.
fn pid_matches_vm_instance(
    pid: libc::pid_t,
    sandbox: &Path,
    expected_disk: &Path,
    expected_sock: &Path,
) -> bool {
    if pid <= 1 {
        return false;
    }
    if unsafe { libc::getpgid(pid) } != pid {
        return false;
    }
    if !pid_matches_executable(pid, sandbox) {
        return false;
    }
    let Some(argv) = read_pid_argv(pid) else {
        return false;
    };
    argv.len() >= 4
        && argv[1] == b"machine-start"
        && argv[2] == expected_disk.as_os_str().as_bytes()
        && argv[3] == expected_sock.as_os_str().as_bytes()
}

fn read_vm_pgid(vm_fd: RawFd, uid: libc::uid_t) -> Option<libc::pid_t> {
    let mut pgid_file = openat_file_nofollow(vm_fd, c"pgid", libc::O_RDONLY, 0).ok()?;
    let pst = fstat_fd(pgid_file.as_raw_fd()).ok()?;
    if !is_regular_owned(&pst, uid) || pst.st_size > 64 {
        return None;
    }
    let mut raw = String::new();
    pgid_file.read_to_string(&mut raw).ok()?;
    raw.trim().parse::<libc::pid_t>().ok()
}

/// Reap one marked, user-owned `v-*` VM directory inside `dir_fd`.
/// Never follows symlinks and never deletes unmarked directories.
fn reap_stale_vm_dir(dir_fd: RawFd, name: &str, pool_dir: &Path, sandbox: &Path) {
    let uid = unsafe { libc::geteuid() };
    let Ok(cname) = cstring_name(name) else {
        return;
    };
    let Ok(vm_fd) = openat_dir_nofollow(dir_fd, &cname) else {
        return;
    };
    let Ok(vm_st) = fstat_fd(vm_fd.as_raw_fd()) else {
        return;
    };
    if !is_private_dir_stat(&vm_st, uid) {
        return;
    }
    let Ok(marker_st) = fstatat_nofollow(vm_fd.as_raw_fd(), c".vm") else {
        return;
    };
    if !is_regular_owned(&marker_st, uid) {
        return;
    }
    let vm_dir = pool_dir.join(name);
    if let Some(pgid) = read_vm_pgid(vm_fd.as_raw_fd(), uid) {
        let expected_disk = vm_dir.join("disk");
        let expected_sock = vm_dir.join(VM_SOCK_NAME);
        if pid_matches_vm_instance(pgid, sandbox, &expected_disk, &expected_sock) {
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
    drop(vm_fd);
    let _ = fs::remove_dir_all(&vm_dir);
}

fn remove_marked_vm_dir(dir_fd: RawFd, name: &str, pool_dir: &Path) {
    let uid = unsafe { libc::geteuid() };
    let Ok(cname) = cstring_name(name) else {
        return;
    };
    let Ok(vm_fd) = openat_dir_nofollow(dir_fd, &cname) else {
        return;
    };
    let Ok(vm_st) = fstat_fd(vm_fd.as_raw_fd()) else {
        return;
    };
    if !is_private_dir_stat(&vm_st, uid) {
        return;
    }
    let Ok(marker_st) = fstatat_nofollow(vm_fd.as_raw_fd(), c".vm") else {
        return;
    };
    if !is_regular_owned(&marker_st, uid) {
        return;
    }
    drop(vm_fd);
    let _ = fs::remove_dir_all(pool_dir.join(name));
}

impl Pool {
    fn seed_still_valid(&self) -> bool {
        fs::read(self.seed.join("machine.sha256")).ok().as_deref() == Some(self.seed_sha.as_slice())
            && self.watched_files.iter().all(FileStamp::matches)
    }

    fn boot_one(&self, seq: u64) -> io::Result<WarmVm> {
        let vm_dir = self.pool_dir.join(format!("v-{}-{seq}", self.daemon_id));
        let sock = vm_dir.join(VM_SOCK_NAME);
        let vsock = vm_dir.join(format!("{VM_SOCK_NAME}.vsock"));
        if vsock.as_os_str().as_bytes().len() > litevm::MAX_UNIX_SOCK_PATH {
            return Err(invalid("warm VM socket path exceeds Unix sun_path limit"));
        }
        fs::DirBuilder::new().mode(0o700).create(&vm_dir)?;
        let vm_marker = vm_dir.join(VM_MARKER);
        if let Err(e) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&vm_marker)
        {
            let _ = fs::remove_dir_all(&vm_dir);
            return Err(e);
        }
        let grants = vm_dir.join("grants.json");
        fs::write(&grants, b"{}")?;
        let disk = vm_dir.join("disk");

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
        if let Ok(mut f) = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(vm_dir.join("pgid"))
        {
            let _ = write!(f, "{pid}\n");
        }
        let mut vm = WarmVm {
            dir: vm_dir,
            sock: sock.clone(),
            child,
            pid,
            _owner_pipe: owner_pipe,
            reaped: false,
        };

        // Wait until the socket appears, then run a no-op `/bin/true` probe to confirm
        // guest RDW1 readiness without touching `/workspace`.
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut pause = Duration::from_micros(500);
        while !sock.exists() {
            if vm.child.try_wait()?.is_some() {
                vm.reaped = true;
                vm.terminate();
                return Err(io::Error::other("warm VM socket did not appear"));
            }
            if Instant::now() >= deadline {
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
                    vm.reaped = true;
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

    fn finish_lease(&self, vm: WarmVm, explicit_release: bool) {
        vm.terminate();
        let mut st = self.state.lock().unwrap();
        st.active = st.active.saturating_sub(1);
        if explicit_release {
            st.releases += 1;
        }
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
                pool.finish_lease(vm, false);
                let _ = write_frame(&mut client, b"miss");
                return;
            };
            let mut payload = Vec::with_capacity(3 + sock_str.len());
            payload.extend_from_slice(b"ok\0");
            payload.extend_from_slice(sock_str.as_bytes());
            if write_frame(&mut client, &payload).is_err() {
                pool.finish_lease(vm, false);
                return;
            }
            // Hold the lease until the client sends `release` or disconnects (including SIGKILL).
            let _ = client.set_read_timeout(None);
            let explicit_release = matches!(read_frame(&mut client), Ok(msg) if msg == b"release");
            pool.finish_lease(vm, explicit_release);
            if explicit_release {
                let _ = write_frame(&mut client, b"done");
            }
        }
        b"status" => {
            let st = pool.state.lock().unwrap();
            let msg = format!(
                "idle={} booting={} active={} claims={} releases={}",
                st.idle.len(),
                st.booting,
                st.active,
                st.claims,
                st.releases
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

struct PoolDirHandle {
    dir_fd: OwnedFd,
    lock_file: fs::File,
    dev: u64,
    ino: u64,
}

fn verify_parent_private(pool_dir: &Path) -> io::Result<()> {
    let uid = unsafe { libc::geteuid() };
    let parent = pool_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| invalid("pool directory must have a private parent directory"))?;
    let parent_fd = open_dir_nofollow(parent)?;
    let st = fstat_fd(parent_fd.as_raw_fd())?;
    if !is_private_dir_stat(&st, uid) {
        return Err(invalid("pool parent directory has unsafe ownership or permissions"));
    }
    Ok(())
}

fn dir_fd_matches_path(dev: u64, ino: u64, pool_dir: &Path) -> bool {
    let uid = unsafe { libc::geteuid() };
    fs::symlink_metadata(pool_dir).is_ok_and(|m| {
        m.is_dir()
            && m.dev() == dev
            && m.ino() == ino
            && m.uid() == uid
            && (m.permissions().mode() & 0o077) == 0
    })
}

fn lock_matches_at(dir_fd: RawFd, lock_file: &fs::File) -> bool {
    match (lock_file.metadata(), fstatat_nofollow(dir_fd, c"lock")) {
        (Ok(a), Ok(b)) => a.dev() == b.st_dev as u64 && a.ino() == b.st_ino,
        _ => false,
    }
}

/// Open, validate, mark, and lock `pool_dir` pinned to an `O_DIRECTORY|O_NOFOLLOW` descriptor,
/// re-verifying directory identity after locking so a replaced directory is never used.
fn acquire_pool_dir(pool_dir: &Path) -> io::Result<Option<PoolDirHandle>> {
    if !pool_dir.is_absolute() {
        return Err(invalid("pool directory must be an absolute path"));
    }
    if !litevm::pool_dir_fits_unix_socket(pool_dir) {
        return Err(invalid("pool directory path is too long for Unix sockets"));
    }
    verify_parent_private(pool_dir)?;

    let uid = unsafe { libc::geteuid() };
    let created = match fs::DirBuilder::new().mode(0o700).create(pool_dir) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };

    let dir_fd = open_dir_nofollow(pool_dir)?;
    let dir_st = fstat_fd(dir_fd.as_raw_fd())?;
    if !is_private_dir_stat(&dir_st, uid) {
        return Err(invalid("pool directory has unsafe ownership or permissions"));
    }
    let dev = dir_st.st_dev as u64;
    let ino = dir_st.st_ino;

    if created {
        openat_file_nofollow(
            dir_fd.as_raw_fd(),
            c".litevm-pool-v1",
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
    } else {
        match fstatat_nofollow(dir_fd.as_raw_fd(), c".litevm-pool-v1") {
            Ok(mst) => {
                if !is_regular_owned(&mst, uid) {
                    return Err(invalid("refusing to use directory with invalid pool marker"));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Recover cleanly if a previous daemon crashed between mkdir and creating the marker.
                if list_dir_fd_names(dir_fd.as_raw_fd())?.is_empty() {
                    match openat_file_nofollow(
                        dir_fd.as_raw_fd(),
                        c".litevm-pool-v1",
                        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                        0o600,
                    ) {
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                            let mst = fstatat_nofollow(dir_fd.as_raw_fd(), c".litevm-pool-v1")?;
                            if !is_regular_owned(&mst, uid) {
                                return Err(invalid("refusing to use directory with invalid pool marker"));
                            }
                        }
                        Err(err) => return Err(err),
                    }
                } else {
                    return Err(invalid("refusing to use existing non-empty directory without pool marker"));
                }
            }
            Err(e) => return Err(e),
        }
    }

    let lock_file = openat_file_nofollow(
        dir_fd.as_raw_fd(),
        c"lock",
        libc::O_WRONLY | libc::O_CREAT,
        0o600,
    )?;
    let lock_st = fstat_fd(lock_file.as_raw_fd())?;
    if !is_regular_owned(&lock_st, uid) {
        return Err(invalid("pool lock file has unsafe ownership or type"));
    }
    if lock_file.try_lock().is_err() {
        // Another pool daemon already owns this pool directory.
        return Ok(None);
    }

    // Re-verify after acquiring the lock that `pool_dir`, `lock`, and marker still belong
    // to this exact pinned directory inode and were not unlinked or replaced in between.
    if !dir_fd_matches_path(dev, ino, pool_dir) || !lock_matches_at(dir_fd.as_raw_fd(), &lock_file) {
        return Ok(None);
    }
    match fstatat_nofollow(dir_fd.as_raw_fd(), c".litevm-pool-v1") {
        Ok(mst) if is_regular_owned(&mst, uid) => {}
        _ => {
            // Predecessor already started tearing down this pool directory before we locked.
            unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c"lock".as_ptr(), 0) };
            if dir_fd_matches_path(dev, ino, pool_dir) {
                let _ = fs::remove_dir(pool_dir);
            }
            return Ok(None);
        }
    }

    Ok(Some(PoolDirHandle {
        dir_fd,
        lock_file,
        dev,
        ino,
    }))
}

pub fn serve(pool_dir: &Path, seed: &Path) -> io::Result<()> {
    let seed = fs::canonicalize(seed)?;
    let machine = machine::Machine::load(&seed)?;
    if machine.profile.backend != "libkrun" {
        return Err(invalid("warm pool requires libkrun seed"));
    }
    let seed_sha = fs::read(seed.join("machine.sha256"))?;
    let sandbox = fs::canonicalize(env::current_exe()?)?;

    let Some(handle) = acquire_pool_dir(pool_dir)? else {
        return Ok(());
    };

    // Reap any leftover socket or marked v-* directories (and exact-instance orphan VMs)
    // from a previously crashed daemon.
    let sock_path = pool_dir.join(POOL_SOCK_NAME);
    unsafe { libc::unlinkat(handle.dir_fd.as_raw_fd(), c"p.sock".as_ptr(), 0) };
    if let Ok(names) = list_dir_fd_names(handle.dir_fd.as_raw_fd()) {
        for name in names {
            if name.starts_with("v-") {
                reap_stale_vm_dir(handle.dir_fd.as_raw_fd(), &name, pool_dir, &sandbox);
            }
        }
    }

    if !dir_fd_matches_path(handle.dev, handle.ino, pool_dir) {
        return Err(invalid("pool directory changed before socket bind"));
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

    let watched_files = vec![
        FileStamp::read_required(PathBuf::from(&machine.profile.kernel))?,
        FileStamp::read_required(PathBuf::from(&machine.profile.initrd))?,
        FileStamp::read_required(seed.join("machine.json"))?,
        FileStamp::read_required(seed.join("workspace.ext4"))?,
        FileStamp::read_required(sandbox.clone())?,
        FileStamp::read_optional(seed.join("base.ext4"))?,
        FileStamp::read_optional(sandbox.with_file_name("krun-bridge"))?,
    ];

    let pool = Arc::new(Pool {
        sandbox,
        pool_dir: pool_dir.to_path_buf(),
        daemon_id: random_hex_8()?,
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
            releases: 0,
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
                    vm.reaped = true;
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
    unsafe { libc::unlinkat(handle.dir_fd.as_raw_fd(), c"p.sock".as_ptr(), 0) };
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

    cleanup_pool_dir(handle, pool_dir);
    Ok(())
}

/// Remove only pool-owned entries via the pinned `dir_fd` while still holding `lock_file`,
/// then `remove_dir` only if `pool_dir` still resolves to the pinned inode.
fn cleanup_pool_dir(handle: PoolDirHandle, pool_dir: &Path) {
    if let Ok(names) = list_dir_fd_names(handle.dir_fd.as_raw_fd()) {
        for name in names {
            if name.starts_with("v-") {
                remove_marked_vm_dir(handle.dir_fd.as_raw_fd(), &name, pool_dir);
            }
        }
    }
    unsafe {
        libc::unlinkat(handle.dir_fd.as_raw_fd(), c".litevm-pool-v1".as_ptr(), 0);
        libc::unlinkat(handle.dir_fd.as_raw_fd(), c"lock".as_ptr(), 0);
    }
    if dir_fd_matches_path(handle.dev, handle.ino, pool_dir) {
        let _ = fs::remove_dir(pool_dir);
    }
    drop(handle.lock_file);
    drop(handle.dir_fd);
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
    let sock = pool_dir.join(POOL_SOCK_NAME);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn empty_self_owned_dir_recovers_marker_and_non_empty_is_refused() {
        let tmp = private_tempdir();
        let empty = tmp.path().join("lp-empty");
        fs::DirBuilder::new().mode(0o700).create(&empty).unwrap();
        let handle = acquire_pool_dir(&empty).unwrap().expect("should recover empty dir");
        assert!(empty.join(POOL_MARKER).is_file());
        drop(handle);

        let foreign = tmp.path().join("lp-foreign");
        fs::DirBuilder::new().mode(0o700).create(&foreign).unwrap();
        let keep = foreign.join("keep.txt");
        fs::write(&keep, b"precious").unwrap();
        assert!(acquire_pool_dir(&foreign).is_err());
        assert_eq!(fs::read(&keep).unwrap(), b"precious");
        assert!(!foreign.join(POOL_MARKER).exists());
    }

    #[test]
    fn replaced_pool_dir_is_detected_and_untouched() {
        let tmp = private_tempdir();
        let pool_dir = tmp.path().join("lp-swap");
        let moved = tmp.path().join("lp-old");
        let handle = acquire_pool_dir(&pool_dir).unwrap().expect("initial acquire");
        assert!(dir_fd_matches_path(handle.dev, handle.ino, &pool_dir));

        // Replace `pool_dir` with an *empty* new directory at the same path so a broken
        // `dir_fd_matches_path` guard in `cleanup_pool_dir` would actually delete it.
        fs::rename(&pool_dir, &moved).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&pool_dir).unwrap();

        cleanup_pool_dir(handle, &pool_dir);
        assert!(pool_dir.exists(), "replacement pool_dir was deleted despite inode mismatch");
        assert!(!moved.join(POOL_MARKER).exists(), "original pinned marker should be unlinked");
        assert!(!moved.join("lock").exists(), "original pinned lock should be unlinked");
    }

    #[test]
    fn unmarked_v_subdir_and_symlink_pgid_are_safe() {
        let tmp = private_tempdir();
        let pool_dir = tmp.path().join("lp-vmguard");
        let handle = acquire_pool_dir(&pool_dir).unwrap().expect("acquire");
        let uid = unsafe { libc::geteuid() };

        // Unmarked v-* directory must not be deleted.
        let unmarked = pool_dir.join("v-foreign-1");
        fs::DirBuilder::new().mode(0o700).create(&unmarked).unwrap();
        let keep = unmarked.join("keep.txt");
        fs::write(&keep, b"stay").unwrap();
        let exe = env::current_exe().unwrap();
        reap_stale_vm_dir(handle.dir_fd.as_raw_fd(), "v-foreign-1", &pool_dir, &exe);
        assert_eq!(fs::read(&keep).unwrap(), b"stay");

        // Verify `read_vm_pgid` accepts a regular `pgid` file and rejects a symlink directly
        // (independent of `pid_matches_vm_instance`).
        let marked = pool_dir.join("v-dead-1");
        fs::DirBuilder::new().mode(0o700).create(&marked).unwrap();
        fs::write(marked.join(VM_MARKER), b"").unwrap();
        fs::write(marked.join("pgid"), b"12345\n").unwrap();
        {
            let vm_fd = openat_dir_nofollow(handle.dir_fd.as_raw_fd(), c"v-dead-1").unwrap();
            assert_eq!(read_vm_pgid(vm_fd.as_raw_fd(), uid), Some(12345));
        }

        fs::remove_file(marked.join("pgid")).unwrap();
        let target = tmp.path().join("pid-target");
        fs::write(&target, b"12345\n").unwrap();
        std::os::unix::fs::symlink(&target, marked.join("pgid")).unwrap();
        {
            let vm_fd = openat_dir_nofollow(handle.dir_fd.as_raw_fd(), c"v-dead-1").unwrap();
            assert_eq!(
                read_vm_pgid(vm_fd.as_raw_fd(), uid),
                None,
                "symlink pgid must not be followed"
            );
        }
        reap_stale_vm_dir(handle.dir_fd.as_raw_fd(), "v-dead-1", &pool_dir, &exe);
        assert!(!marked.exists(), "marked stale vm dir should be removed");
        assert!(target.exists(), "symlink target must remain untouched");
        drop(handle);
    }

    #[test]
    fn optional_file_stamp_detects_appearance_and_disappearance() {
        let tmp = private_tempdir();
        let bridge = tmp.path().join("krun-bridge");
        let stamp = FileStamp::read_optional(bridge.clone()).unwrap();
        assert!(stamp.matches());
        fs::write(&bridge, b"binary").unwrap();
        assert!(!stamp.matches(), "appearing krun-bridge must invalidate pool");

        let present_stamp = FileStamp::read_optional(bridge.clone()).unwrap();
        assert!(present_stamp.matches());
        fs::remove_file(&bridge).unwrap();
        assert!(!present_stamp.matches(), "disappearing krun-bridge must invalidate pool");
    }
}
