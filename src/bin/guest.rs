#[cfg(target_os = "linux")]
#[path = "guest/jobs.rs"]
mod jobs;
#[cfg(target_os = "linux")]
#[path = "guest/session_jobs.rs"]
mod session_jobs;
#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs::File,
        io::{self, Read, Write},
        mem,
        os::fd::FromRawFd,
        os::unix::process::{CommandExt, ExitStatusExt},
        process::{Command, Stdio},
        sync::Mutex,
        thread,
    };
    use litevm::{deadline_ms, invalid, read_frame, reply, CANCEL_PREFIX, DEADLINE_PREFIX, LIMIT, MORE_OUTPUT, START_PREFIX, STREAM_PREFIX, UPLOAD_PREFIX};

    fn forward(mut pipe: impl Read, socket: &Mutex<&mut File>, stderr: bool) -> io::Result<()> {
        let mut buffer = [0u8; 16384];
        loop {
            let n = match pipe.read(&mut buffer) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if n == 0 { return Ok(()) }
            let data = &buffer[..n];
            let (out, err): (&[u8], &[u8]) = if stderr { (&[], data) } else { (data, &[]) };
            let mut writer = socket.lock().map_err(|_| invalid("stream writer failed"))?;
            reply(&mut **writer, MORE_OUTPUT, out, err)?;
        }
    }

    fn stream_command(command: &mut Command, socket: &mut File) -> io::Result<()> {
        let mut child = match command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
            Ok(child) => child,
            Err(e) => return reply(socket, 127, &[], e.to_string().as_bytes()),
        };
        let out = child.stdout.take().expect("piped stdout");
        let err = child.stderr.take().expect("piped stderr");
        let writer = Mutex::new(&mut *socket);
        let streams = thread::scope(|scope| {
            let stderr = scope.spawn(|| forward(err, &writer, true));
            let stdout = forward(out, &writer, false);
            let stderr = stderr.join().map_err(|_| invalid("stderr reader failed"))?;
            stdout.and(stderr)
        });
        let status = child.wait()?;
        streams?;
        let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
        reply(socket, code as u32, &[], &[])
    }

    fn connect() -> io::Result<File> {
        unsafe {
            let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let file = File::from_raw_fd(fd);
            let mut addr: libc::sockaddr_vm = mem::zeroed();
            addr.svm_family = libc::AF_VSOCK as _;
            addr.svm_port = 4000;
            addr.svm_cid = libc::VMADDR_CID_HOST;
            if libc::connect(fd, &addr as *const _ as _, mem::size_of_val(&addr) as _) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(file)
        }
    }

    // Give each command a fresh view of host directory entries and file sizes.
    // This fixture mount is read-only. A busy mount is an explicit error.
    fn refresh_source() -> io::Result<()> {
        unsafe {
            if libc::umount(c"/source".as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::mount(
                c"source".as_ptr(),
                c"/source".as_ptr(),
                c"virtiofs".as_ptr(),
                libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
                std::ptr::null(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn session_path() -> &'static str {
        if std::env::var_os("PROTOTYPE_IMAGE_SESSION").is_some() {
            "/run/machine-session.json"
        } else {
            "/machine-session.json"
        }
    }

    pub(super) fn workload(args: &[&str]) -> io::Result<Command> {
        let mut command = Command::new(args[0]);
        command.args(&args[1..]).current_dir("/workspace").uid(1000).gid(1000)
            .env_clear().env("PATH", "/bin").env("HOME", "/workspace");
        if let Some(dir) = std::env::var_os("GOCACHE") {
            command.env("GOCACHE", dir).env("PATH", "/opt/go/bin:/bin")
                .env("GOFLAGS", "-trimpath").env("CGO_ENABLED", "0");
        }
        // The initramfs is private to this boot. Namespace helpers open this as root,
        // then Command drops privileges before starting the workload.
        match File::open(session_path()) {
            Ok(file) => {
                let cfg: litevm::WorkloadConfig = serde_json::from_reader(file)?;
                command.uid(cfg.uid).gid(cfg.gid).current_dir(cfg.workdir).envs(cfg.env);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(command)
    }

    fn close_workspace() -> io::Result<()> {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::kill(-1, libc::SIGKILL);
            loop {
                if libc::waitpid(-1, std::ptr::null_mut(), 0) >= 0 { continue; }
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted { continue; }
                if e.raw_os_error() == Some(libc::ECHILD) { break; }
                return Err(e);
            }
            if libc::syncfs(File::open("/workspace")?.as_raw_fd()) < 0 ||
                libc::umount(c"/workspace".as_ptr()) < 0 { return Err(io::Error::last_os_error()); }
        }
        Ok(())
    }

    // The kernel leaves lo down; jobs need 127.0.0.1 for local test servers.
    fn loopback_up() -> io::Result<()> {
        use std::os::fd::{AsRawFd, OwnedFd};
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut req: libc::ifreq = unsafe { mem::zeroed() };
        req.ifr_name[0] = b'l' as libc::c_char;
        req.ifr_name[1] = b'o' as libc::c_char;
        unsafe {
            if libc::ioctl(socket.as_raw_fd(), libc::SIOCGIFFLAGS as _, &mut req) < 0 { return Err(io::Error::last_os_error()); }
            req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            if libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFFLAGS as _, &req) < 0 { return Err(io::Error::last_os_error()); }
        }
        Ok(())
    }

    pub fn run() -> io::Result<()> {
        let argv: Vec<_> = std::env::args().skip(1).collect();
        let argv: Vec<_> = argv.iter().map(String::as_str).collect();
        if !argv.is_empty() {
            std::process::exit(super::jobs::helper(&argv)?);
        }
        loopback_up()?;
        let has_source = std::fs::read_to_string("/proc/cmdline")?
            .split_whitespace()
            .any(|key| key == "prototype.source=1");
        let mut jobs = super::jobs::Jobs::default();
        let mut stream = connect()?;
        let durable = std::env::var_os("PROTOTYPE_WORKSPACE_MOUNTED").is_some();
        if std::fs::read_to_string("/proc/cmdline")?.split_whitespace().any(|key| key == "prototype.machine=1") {
            use std::os::unix::fs::{chown, OpenOptionsExt, PermissionsExt};
            if !durable { return Err(invalid("machine requires mounted workspace")); }
            let image_root = std::env::var_os("PROTOTYPE_IMAGE_SESSION").is_some();
            stream.write_all(if image_root { b"CFI1" } else { b"CFG1" })?;
            let data = read_frame(&mut stream)?;
            let cfg: litevm::WorkloadConfig = serde_json::from_slice(&data)?;
            chown("/workspace", Some(cfg.uid), Some(cfg.gid))?;
            if let Some(mode) = cfg.workspace_mode {
                std::fs::set_permissions("/workspace", std::fs::Permissions::from_mode(mode.bits()))?;
            }
            File::options().write(true).create_new(true).mode(0o600)
                .open(session_path())?.write_all(&data)?;
        }
        stream.write_all(if durable { b"RDW1" } else { b"RDY1" })?;
        loop {
            let blob = read_frame(&mut stream)?;
            if durable && blob == litevm::WORKSPACE_STOP {
                // PID 1 quiesces this VM's processes before flushing and unmounting.
                jobs = super::jobs::Jobs::default();
                let result = close_workspace();
                match result {
                    Ok(()) => reply(&mut stream, 0, &[], &[])?,
                    Err(e) => reply(&mut stream, 1, &[], e.to_string().as_bytes())?,
                }
                continue;
            }
            if blob == litevm::ENABLE_JOBS {
                match connect() {
                    Ok(socket) => {
                        thread::spawn(|| super::session_jobs::serve(socket));
                        reply(&mut stream, 0, &[], &[])?;
                    }
                    Err(e) => reply(&mut stream, 1, &[], e.to_string().as_bytes())?,
                }
                continue;
            }
            jobs.reap()?;
            if let Some(data) = blob.strip_prefix(UPLOAD_PREFIX) {
                let res = (|| -> io::Result<()> {
                    use std::os::fd::AsRawFd;
                    use std::os::unix::fs::OpenOptionsExt;
                    let mut opts = std::fs::OpenOptions::new();
                    opts.create(true)
                        .append(true)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                    let mut f = opts.open("/workspace/input.pack")?;
                    let meta = f.metadata()?;
                    if !meta.file_type().is_file() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "input.pack is not a regular file",
                        ));
                    }
                    litevm::check_upload_size(meta.len(), data.len(), litevm::MAX_INPUT_PACK_BYTES)?;
                    let (uid, gid) = match File::open(session_path()) {
                        Ok(sf) => {
                            let cfg: litevm::WorkloadConfig = serde_json::from_reader(sf)?;
                            (cfg.uid, cfg.gid)
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => (1000, 1000),
                        Err(e) => return Err(e),
                    };
                    if unsafe { libc::fchown(f.as_raw_fd(), uid, gid) } != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    f.write_all(data)?;
                    Ok(())
                })();
                match res {
                    Ok(()) => reply(&mut stream, 0, &[], &[])?,
                    Err(e) => reply(&mut stream, 1, &[], e.to_string().as_bytes())?,
                }
                continue;
            }
            if let Some(id) = blob.strip_prefix(CANCEL_PREFIX) {
                match jobs.cancel(id) {
                    Ok(()) => reply(&mut stream, 0, &[], &[])?,
                    Err(e) => reply(&mut stream, 1, &[], e.to_string().as_bytes())?,
                }
                continue;
            }
            let streamed = blob.strip_prefix(STREAM_PREFIX);
            let timed = blob.strip_prefix(DEADLINE_PREFIX);
            let detached = blob.strip_prefix(START_PREFIX);
            let Ok(line) = std::str::from_utf8(streamed.or(timed).or(detached).unwrap_or(&blob)) else {
                reply(&mut stream, 125, &[], b"invalid argv")?;
                continue;
            };
            let args: Vec<_> = line.split('\0').collect();
            if has_source {
                if let Err(e) = refresh_source() {
                    reply(&mut stream, 125, &[], e.to_string().as_bytes())?;
                    continue;
                }
            }
            if detached.is_some() {
                match jobs.start(&args) {
                    Ok(id) => reply(&mut stream, 0, id.as_bytes(), &[])?,
                    Err(e) => reply(&mut stream, 1, &[], e.to_string().as_bytes())?,
                }
                continue;
            }
            if timed.is_some() {
                if args.len() < 2 || deadline_ms(args[0]).is_err() {
                    reply(&mut stream, 125, &[], b"invalid timed command")?;
                    continue;
                }
                stream_command(&mut super::jobs::supervisor(args[0], &args[1..]), &mut stream)?;
                continue;
            }
            let mut command = workload(&args)?;
            if streamed.is_some() {
                stream_command(&mut command, &mut stream)?;
                continue;
            }
            let output = command.output();
            let (status, out, err) = match output {
                Ok(o) if o.stdout.len() <= LIMIT && o.stderr.len() <= LIMIT => (
                    o.status
                        .code()
                        .unwrap_or_else(|| 128 + o.status.signal().unwrap_or(0)),
                    o.stdout,
                    o.stderr,
                ),
                Ok(_) => (125, vec![], b"prototype output limit exceeded\n".to_vec()),
                Err(e) => (127, vec![], e.to_string().into_bytes()),
            };
            reply(&mut stream, status as u32, &out, &err)?;
        }
    }
}
#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    linux::run()
}
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("guest requires Linux");
}
