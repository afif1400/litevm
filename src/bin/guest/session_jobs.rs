// This connection carries only short job RPCs. Pipe readers run independently of clients.
use litevm::{invalid, read_frame, reply, JobLog, JobRequest};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::Stdio,
    sync::{Arc, Mutex},
    thread,
};

#[derive(Default)]
struct Record {
    stdout: JobLog,
    stderr: JobLog,
    terminal: Option<(&'static str, i32)>,
}

struct Job {
    record: Arc<Mutex<Record>>,
    control: UnixStream,
}

fn drain(mut pipe: impl Read, record: &Mutex<Record>, stderr: bool) -> io::Result<()> {
    let mut bytes = [0; 16384];
    loop {
        let n = match pipe.read(&mut bytes) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(());
        }
        let mut state = record.lock().unwrap();
        let log = if stderr {
            &mut state.stderr
        } else {
            &mut state.stdout
        };
        log.append(&bytes[..n]);
    }
}

impl Job {
    fn start(argv: &[String], timeout: Option<i32>) -> io::Result<Self> {
        if argv.first().is_none_or(String::is_empty) || timeout.is_some_and(|ms| ms < 1) {
            return Err(invalid("invalid job command or timeout"));
        }
        let mode = timeout.map_or_else(|| "managed-detached".into(), |ms| format!("managed-{ms}"));
        let args: Vec<_> = argv.iter().map(String::as_str).collect();
        let (control, child_end) = UnixStream::pair()?;
        let mut report = control.try_clone()?;
        let mut child = super::jobs::supervisor(&mode, &args)
            .stdin(Stdio::from(OwnedFd::from(child_end)))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let record = Arc::new(Mutex::new(Record::default()));
        let state = record.clone();
        thread::spawn(move || {
            let drained = thread::scope(|s| {
                let stderr = s.spawn(|| drain(err, &state, true));
                let stdout = drain(out, &state, false);
                stdout.and(stderr.join().unwrap())
            });
            let mut tag = [0];
            let status = child.wait();
            let outcome = match (status, drained, report.read_exact(&mut tag), tag[0]) {
                (Ok(status), Ok(()), Ok(()), tag) => (
                    match tag {
                        1 => "timed_out",
                        2 => "cancelled",
                        _ => "exited",
                    },
                    status.code().unwrap_or(125),
                ),
                _ => ("failed", 125),
            };
            state.lock().unwrap().terminal = Some(outcome);
        });
        Ok(Self { record, control })
    }

    fn snapshot(&self, offsets: Option<(u64, u64)>) -> io::Result<Value> {
        let r = self.record.lock().unwrap();
        let (state, code) = r.terminal.map_or(("running", None), |(s, c)| (s, Some(c)));
        let mut result = json!({"state":state, "exit_code":code,
            "stdout_bytes":r.stdout.total, "stderr_bytes":r.stderr.total,
            "stdout_dropped":r.stdout.first(), "stderr_dropped":r.stderr.first()});
        if let Some((out, err)) = offsets {
            for (name, log, offset) in [("stdout", &r.stdout, out), ("stderr", &r.stderr, err)] {
                let (start, bytes) = log.page(offset)?;
                result[name] = json!({"offset":start, "bytes":bytes});
            }
        }
        Ok(result)
    }
}

fn handle(jobs: &mut HashMap<String, Job>, req: JobRequest) -> io::Result<Value> {
    let (id, offsets, cancel) = match req {
        JobRequest::Inventory => {
            let mut states = Vec::with_capacity(jobs.len());
            for (id, job) in jobs.iter() {
                let mut state = job.snapshot(None)?;
                state["id"] = json!(id);
                states.push(state);
            }
            return Ok(json!(states));
        }
        JobRequest::Start { argv, timeout_ms, id } => {
            if jobs.len() >= 64 {
                return Err(invalid("workspace quota of 64 jobs reached; stop and resume the workspace"));
            }
            let id = match id {
                Some(id) if id.len() == 36 && !jobs.contains_key(&id)
                    && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') => id,
                Some(_) => return Err(invalid("invalid or duplicate job ID")),
                None => std::fs::read_to_string("/proc/sys/kernel/random/uuid")?.trim().to_owned(),
            };
            let job = Job::start(&argv, timeout_ms)?;
            jobs.insert(id.clone(), job);
            (id, None, false)
        }
        JobRequest::Cancel { id } => (id, None, true),
        JobRequest::Status { id } => (id, None, false),
        JobRequest::Read { id, stdout, stderr } => (id, Some((stdout, stderr)), false),
    };
    let job = jobs.get(&id).ok_or_else(|| invalid("unknown job ID"))?;
    if cancel && job.record.lock().unwrap().terminal.is_none() {
        job.control.shutdown(Shutdown::Write)?;
    }
    let mut state = job.snapshot(offsets)?;
    state["id"] = json!(id);
    Ok(state)
}

pub fn serve(mut socket: File) -> io::Result<()> {
    let mut jobs = HashMap::new();
    loop {
        let data = read_frame(&mut socket)?;
        let result = serde_json::from_slice(&data)
            .map_err(io::Error::from)
            .and_then(|req| handle(&mut jobs, req));
        match result {
            Ok(value) => reply(&mut socket, 0, &serde_json::to_vec(&value)?, &[])?,
            Err(e) => reply(&mut socket, 1, &[], e.to_string().as_bytes())?,
        }
    }
}
