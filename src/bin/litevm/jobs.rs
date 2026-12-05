//! Reconnectable commands on a running named workspace's private job socket.
use super::{
    check_interrupted,
    store::{fail, key, Result},
};
use litevm::{read_frame, read_number, write_frame};
use serde_json::{json, Value};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    os::unix::{fs::FileTypeExt, net::UnixStream},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Job {
    /// `job-start`, or `job-run` when `run` is set.
    Submit { timeout: Option<i64>, command: Vec<OsString>, run: bool },
    Status(String),
    Logs { job_id: String, follow: bool },
    Cancel(String),
}

/// The job state resolved under the workspace lock, finished after it is released.
pub enum Begun {
    Logs(PathBuf, String, bool),
    Live(PathBuf, Value, Value),
    Archived(Value),
}

fn disconnected(err: io::Error) -> super::CliExit {
    if err.kind() == io::ErrorKind::UnexpectedEof {
        super::CliExit::Error("job controller disconnected".into())
    } else {
        err.into()
    }
}

fn request(path: &Path, op: Value) -> Result<Value> {
    let mut client = UnixStream::connect(path)?;
    write_frame(&mut client, &serde_json::to_vec(&op)?)?;
    let status = read_number(&mut client).map_err(disconnected)?;
    let out = read_frame(&mut client).map_err(disconnected)?;
    let err = read_frame(&mut client).map_err(disconnected)?;
    if status != 0 {
        return fail(String::from_utf8_lossy(&err));
    }
    Ok(serde_json::from_slice(&out)?)
}

fn offset(page: &Value, field: &str) -> Result<u64> {
    key(page, field)?.as_u64().ok_or_else(|| super::CliExit::Error(format!("invalid {field}")))
}

fn observe(path: &Path, job: &Value, follow: bool) -> Result<i32> {
    const STREAMS: [&str; 2] = ["stdout", "stderr"];
    let mut offsets = [0u64; 2];
    let mut ends: Option<[u64; 2]> = None;
    loop {
        check_interrupted()?;
        let page = request(
            path,
            json!({"op": "read", "id": job, "stdout": offsets[0], "stderr": offsets[1]}),
        )?;
        if ends.is_none() || follow {
            ends = Some([offset(&page, "stdout_bytes")?, offset(&page, "stderr_bytes")?]);
        }
        let end = ends.unwrap();
        for (i, name) in STREAMS.into_iter().enumerate() {
            let chunk = key(&page, name)?;
            let start = offset(chunk, "offset")?;
            if start > offsets[i] {
                eprintln!("litevm: {name} truncated, skipped {} bytes", start - offsets[i]);
            }
            let data: Vec<u8> = key(chunk, "bytes")?
                .as_array()
                .map(|bytes| bytes.iter().filter_map(|b| b.as_u64().map(|b| b as u8)).collect())
                .unwrap_or_default();
            let data = &data[..data.len().min(end[i].saturating_sub(start) as usize)];
            if !data.is_empty() {
                if i == 0 {
                    let mut out = io::stdout().lock();
                    out.write_all(data)?;
                    out.flush()?;
                } else {
                    io::stderr().lock().write_all(data)?;
                }
            }
            offsets[i] = start + data.len() as u64;
        }
        if offsets.iter().zip(end).all(|(offset, end)| *offset >= end) {
            if !follow || page["state"] != "running" {
                return Ok(if follow { page["exit_code"].as_i64().unwrap_or(0) as i32 } else { 0 });
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn label(state: &mut Value, job_id: String) -> Result<()> {
    let Some(fields) = state.as_object_mut() else {
        return fail("invalid job response");
    };
    fields.remove("id").ok_or_else(|| super::CliExit::Error("'id'".into()))?;
    fields.insert("job_id".into(), json!(job_id));
    Ok(())
}

/// Resolve the instance and submit mutations under the shared lifecycle lock.
pub fn begin(job: &Job, path: PathBuf, instance: &str) -> Result<Begun> {
    if !fs::metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
        return fail("job service unavailable; build a current libkrun seed");
    }
    let (id, mut state) = match job {
        Job::Submit { timeout, command, .. } => {
            if command.first().is_none_or(|c| c.is_empty()) {
                return fail("provide a guest command");
            }
            if timeout.is_some_and(|t| !(1..=2147483).contains(&t)) {
                return fail("timeout must be 1..2147483 seconds");
            }
            let argv = command
                .iter()
                .map(|a| a.to_str().ok_or_else(|| super::CliExit::Error("guest command arguments must be valid UTF-8".into())))
                .collect::<Result<Vec<_>>>()?;
            let state = request(
                &path,
                json!({"op": "start", "argv": argv, "timeout_ms": timeout.map(|t| t * 1000)}),
            )?;
            (key(&state, "id")?.clone(), state)
        }
        Job::Status(job_id) | Job::Cancel(job_id) | Job::Logs { job_id, .. } => {
            let Some((_, id)) = job_id.split_once('.').filter(|(prefix, _)| *prefix == instance) else {
                return fail("unknown job ID for this workspace instance");
            };
            if let Job::Logs { follow, .. } = job {
                return Ok(Begun::Logs(path, id.to_owned(), *follow));
            }
            let op = if matches!(job, Job::Cancel(_)) { "cancel" } else { "status" };
            (json!(id), request(&path, json!({"op": op, "id": id}))?)
        }
    };
    let shown = match key(&state, "id")? {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    label(&mut state, format!("{instance}.{shown}"))?;
    Ok(Begun::Live(path, id, state))
}

pub fn finish(job: &Job, begun: Begun) -> Result<i32> {
    // An output consumer can block indefinitely. Never retain a workspace lock here.
    let (path, id, mut state) = match begun {
        Begun::Logs(path, id, follow) => return observe(&path, &json!(id), follow),
        Begun::Live(path, id, state) => (Some(path), id, state),
        Begun::Archived(state) => (None, Value::Null, state),
    };
    if let (Job::Cancel(job_id), Some(path)) = (job, &path) {
        while state["state"] == "running" {
            thread::sleep(Duration::from_millis(20));
            check_interrupted()?;
            state = request(path, json!({"op": "status", "id": id}))?;
            label(&mut state, job_id.clone())?;
        }
    }
    if let (Job::Submit { run: true, .. }, Some(path)) = (job, &path) {
        eprintln!("{state}");
        return observe(path, &id, true);
    }
    println!("{state}");
    Ok(0)
}
