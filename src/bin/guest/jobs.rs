// Each managed command gets a Linux PID namespace. Its trusted PID 1 exits
// with the workload, so the kernel also cleans up grandchildren and new sessions.
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd},
        unix::process::ExitStatusExt,
    },
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
use litevm::{deadline_ms, invalid};

const DETACHED: &str = "detached";
const CANCELLED: i32 = 137;

pub fn supervisor(mode: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new("/proc/self/exe");
    cmd.arg("supervise").arg(mode).args(args);
    cmd
}

#[derive(Default)]
pub struct Jobs(HashMap<String, Child>);

impl Jobs {
    pub fn reap(&mut self) -> io::Result<()> {
        let mut ended = Vec::new();
        for (id, child) in &mut self.0 {
            if child.try_wait()?.is_some() {
                ended.push(id.clone());
            }
        }
        for id in ended {
            self.0.remove(&id);
        }
        Ok(())
    }

    pub fn start(&mut self, args: &[&str]) -> io::Result<String> {
        if self.0.len() >= 64 {
            return Err(invalid("64 detached jobs already active"));
        }
        let id = std::fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        let mut child = supervisor(DETACHED, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut ready = [0u8];
        // Only the namespace init sends this, after it successfully spawns the command.
        if child.stdout.take().unwrap().read_exact(&mut ready).is_err() || ready != [1] {
            child.wait()?;
            return Err(invalid("could not launch detached command"));
        }
        self.0.insert(id.trim().to_owned(), child);
        Ok(id)
    }

    pub fn cancel(&mut self, id: &[u8]) -> io::Result<()> {
        let key = std::str::from_utf8(id).map_err(|_| invalid("invalid job ID"))?;
        let child = self
            .0
            .get_mut(key)
            .ok_or_else(|| invalid("job is unknown or finished"))?;
        // EOF on this job's private pipe wakes its supervisor. Wait for kernel teardown.
        drop(child.stdin.take());
        let status = child.wait()?;
        self.0.remove(key);
        if code(status) != CANCELLED {
            return Err(invalid("job finished before cancellation"));
        }
        Ok(())
    }
}

fn code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

fn syscall(result: i32) -> io::Result<i32> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

pub fn helper(args: &[&str]) -> io::Result<i32> {
    match args {
        ["supervise", mode, rest @ ..] if !rest.is_empty() => supervise(mode, rest),
        ["job-init", mode, rest @ ..] if !rest.is_empty() && std::process::id() == 1 => {
            // Mount proc from inside the new PID namespace so command PIDs match /proc.
            unsafe {
                syscall(libc::mount(
                    c"proc".as_ptr(),
                    c"/proc".as_ptr(),
                    c"proc".as_ptr(),
                    libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                    std::ptr::null(),
                ))?;
            }
            let mut cmd = super::linux::workload(rest)?;
            cmd.stdin(Stdio::null());
            if *mode == DETACHED {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
            let child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    eprintln!("{e}");
                    return Ok(127);
                }
            };
            if *mode == DETACHED {
                io::stdout().write_all(&[1])?;
                io::stdout().flush()?;
            }
            // Reap orphaned children while the main command is alive.
            loop {
                let mut status = 0;
                let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
                if pid < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if syscall(pid)? as u32 == child.id() {
                    return Ok(code(ExitStatus::from_raw(status)));
                }
            }
        }
        _ => Err(invalid("invalid guest helper invocation")),
    }
}

fn supervise(mode: &str, args: &[&str]) -> io::Result<i32> {
    let managed = mode.strip_prefix("managed-");
    let timer = managed.unwrap_or(mode);
    let deadline = if timer == DETACHED {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(deadline_ms(timer)? as u64))
    };
    // This helper is single-threaded. Its next child becomes PID 1 in the new namespace.
    unsafe {
        syscall(libc::unshare(libc::CLONE_NEWPID | libc::CLONE_NEWNS))?;
        syscall(libc::mount(
            std::ptr::null(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        ))?;
    }
    let mut init = Command::new("/proc/self/exe")
        .arg("job-init")
        .arg(mode)
        .args(args)
        .stdin(Stdio::null())
        .spawn()?;
    let event = wait_event(&init, deadline, managed.is_some() || mode == DETACHED);
    if !matches!(event, Ok(None)) {
        init.kill()?;
    }
    let status = init.wait()?;
    let event = event?;
    if managed.is_some() {
        // stdin is a private full-duplex control socket. No workload inherits it.
        let tag = match event { Some(124) => 1, Some(CANCELLED) => 2, _ => 0 };
        let control = io::stdin().as_fd().try_clone_to_owned()?;
        std::os::unix::net::UnixStream::from(control).write_all(&[tag])?;
    }
    Ok(event.unwrap_or_else(|| if mode == DETACHED { 0 } else { code(status) }))
}

// A pidfd stays bound to this child. poll sleeps until exit, cancellation, or deadline.
fn wait_event(init: &Child, deadline: Option<Instant>, cancellable: bool) -> io::Result<Option<i32>> {
    let fd = unsafe { syscall(libc::syscall(libc::SYS_pidfd_open, init.id(), 0) as i32)? };
    let pidfd = unsafe { File::from_raw_fd(fd) };
    let mut fds = [
        libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: if cancellable { 0 } else { -1 },
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        let ms = deadline.map_or(-1, |end| {
            end.saturating_duration_since(Instant::now())
                .as_micros()
                .div_ceil(1000)
                .min(i32::MAX as u128) as i32
        });
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if syscall(n)? == 0 {
            return Ok(Some(124));
        }
        if fds[0].revents != 0 {
            return Ok(None);
        }
        if fds[1].revents != 0 {
            return Ok(Some(CANCELLED));
        }
    }
}
