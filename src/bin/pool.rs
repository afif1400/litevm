//! One-slot, single-use VM pool for the local warm-start experiment.
use std::{
    env, fs,
    io::{self, Read, Write},
    os::fd::OwnedFd,
    os::unix::{
        fs::DirBuilderExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};
use litevm::{invalid, read_frame, write_frame};

struct Vm {
    process: Child,
    socket: PathBuf,
}

impl Drop for Vm {
    fn drop(&mut self) {
        // Closing the Rust host's pipes also stops the Swift bridge.
        if let Ok(mut client) = UnixStream::connect(&self.socket) {
            let _ = write_frame(&mut client, &[]);
        }
        for _ in 0..100 {
            if matches!(self.process.try_wait(), Ok(Some(_))) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = fs::remove_file(&self.socket);
    }
}

#[derive(Clone)]
struct Config {
    sandbox: PathBuf,
    root: PathBuf,
    kernel: String,
    initrd: String,
}

impl Config {
    fn create(&self, id: usize) -> io::Result<Vm> {
        let socket = self.root.join(format!("vm-{id}"));
        let guest = UnixStream::connect(self.root.join("bridge"))?;
        let process = Command::new(&self.sandbox)
            .arg("serve-pool")
            .arg(&socket)
            .args([&self.kernel, &self.initrd])
            .stdout(Stdio::piped())
            .stdin(Stdio::from(OwnedFd::from(guest)))
            .spawn()?;
        let mut vm = Vm { process, socket };
        // The host forwards the guest handshake after mounting its filesystems
        // and connecting vsock. Closing the pipe reports startup failure.
        let mut ready = [0; 4];
        vm.process.stdout.take().unwrap().read_exact(&mut ready)?;
        if &ready != b"RDY1" {
            return Err(invalid("guest readiness failed"));
        }
        Ok(vm)
    }
}

enum Event {
    Request(UnixStream),
    Started(Option<UnixStream>, io::Result<Vm>),
}

fn launch(config: Config, tx: Sender<Event>, id: usize, client: Option<UnixStream>) {
    thread::spawn(move || {
        let _ = tx.send(Event::Started(client, config.create(id)));
    });
}

fn assign(mut client: UnixStream, mode: &str, vm: Vm, active: &mut Vec<Vm>) {
    if writeln!(client, "{mode} {}", vm.socket.display()).is_ok() {
        active.push(vm);
    }
}

fn serve(config: Config) -> io::Result<()> {
    let mut dir = fs::DirBuilder::new();
    dir.mode(0o700).create(&config.root)?;
    let bridge_path = config.root.join("bridge");
    let bridge_listener = UnixListener::bind(&bridge_path)?;
    let mut bridge = Command::new(config.sandbox.with_file_name("vm-bridge"))
        .args(["--broker", &config.kernel, &config.initrd])
        .stdin(Stdio::from(OwnedFd::from(bridge_listener)))
        .spawn()?;
    let listener = UnixListener::bind(config.root.join("pool"))?;
    let (tx, rx) = mpsc::channel();
    let incoming = tx.clone();
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            if incoming.send(Event::Request(stream)).is_err() {
                break;
            }
        }
    });
    let mut idle: Option<Vm> = None;
    let mut active = Vec::<Vm>::new();
    let mut starting_idle = false;
    let mut outstanding = 0;
    let mut id = 0;
    let mut stopping = false;
    let mut tick = Instant::now();
    loop {
        active.retain_mut(|vm| !matches!(vm.process.try_wait(), Ok(Some(_))));
        if let Some(vm) = &mut idle {
            if vm.process.try_wait()?.is_some() {
                idle.take();
            }
        }
        if stopping && outstanding == 0 {
            break;
        }
        if Instant::now() >= tick {
            if idle.is_none() && !starting_idle && !stopping {
                starting_idle = true;
                outstanding += 1;
                id += 1;
                launch(config.clone(), tx.clone(), id, None);
            }
            tick = Instant::now() + Duration::from_secs(5);
        }
        match rx.recv_timeout(tick.saturating_duration_since(Instant::now())) {
            Ok(Event::Request(mut client)) => {
                client.set_read_timeout(Some(Duration::from_secs(1)))?;
                let Ok(request) = read_frame(&mut client) else {
                    continue;
                };
                match request.as_slice() {
                    b"status" => {
                        let _ = writeln!(client, "{}", usize::from(idle.is_some()));
                    }
                    b"shutdown" => {
                        stopping = true;
                        let _ = writeln!(client, "ok");
                    }
                    b"claim" if active.len() + outstanding - usize::from(starting_idle) >= 8 => {
                        let _ = writeln!(client, "error all eight leases are in use");
                    }
                    b"claim" if !stopping => {
                        if let Some(vm) = idle.take() {
                            assign(client, "pool", vm, &mut active);
                        } else {
                            outstanding += 1;
                            id += 1;
                            launch(config.clone(), tx.clone(), id, Some(client));
                        }
                    }
                    _ => {
                        let _ = writeln!(client, "error invalid request");
                    }
                }
            }
            Ok(Event::Started(client, vm)) => {
                outstanding -= 1;
                if client.is_none() {
                    starting_idle = false;
                }
                match (client, vm) {
                    (Some(client), Ok(vm)) => assign(client, "cold", vm, &mut active),
                    (None, Ok(vm)) => idle = Some(vm),
                    (Some(mut client), Err(e)) => {
                        let _ = writeln!(client, "error {e}");
                    }
                    (None, Err(e)) => eprintln!("pool refill failed: {e}"),
                }
            }
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(active);
    drop(idle);
    let _ = bridge.kill();
    bridge.wait()?;
    fs::remove_file(bridge_path)?;
    fs::remove_file(config.root.join("pool"))?;
    fs::remove_dir(config.root)
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [op, root, kernel, initrd] if op == "serve" => serve(Config {
            sandbox: env::current_exe()?.with_file_name("sandbox"),
            root: std::path::absolute(root)?,
            kernel: kernel.clone(),
            initrd: initrd.clone(),
        }),
        [op, root] if matches!(op.as_str(), "claim" | "status" | "shutdown") => {
            let mut sock = UnixStream::connect(Path::new(root).join("pool"))?;
            write_frame(&mut sock, op.as_bytes())?;
            let mut reply = String::new();
            sock.read_to_string(&mut reply)?;
            if reply.starts_with("error") || reply.is_empty() {
                return Err(io::Error::other(reply));
            }
            print!("{reply}");
            Ok(())
        }
        _ => Err(invalid(
            "pool serve NEW_DIR KERNEL INITRD | pool claim|status|shutdown DIR",
        )),
    }
}
