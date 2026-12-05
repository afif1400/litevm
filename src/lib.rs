use std::io::{self, Read, Write};

pub const LIMIT: usize = 8 * 1024 * 1024;
// An empty executable is invalid in legacy requests. Use that prefix for opt-in streaming.
pub const WORKSPACE_STOP: &[u8] = b"\0workspace-stop-v1";
pub const STREAM_PREFIX: &[u8] = b"\0stream-v1\0";
pub const DEADLINE_PREFIX: &[u8] = b"\0deadline-ms-v1\0";
pub const START_PREFIX: &[u8] = b"\0start-v1\0";
pub const CANCEL_PREFIX: &[u8] = b"\0cancel-v1\0";
pub fn deadline_ms(value: &str) -> io::Result<i32> {
    value.parse::<i32>().ok().filter(|n| *n > 0)
        .ok_or_else(|| invalid("deadline must be 1..2147483647 milliseconds"))
}
pub const MORE_OUTPUT: u32 = 256;
pub fn reply(w: &mut impl Write, status: u32, stdout: &[u8], stderr: &[u8]) -> io::Result<()> {
    write_number(w, status)?;
    write_frame(w, stdout)?;
    write_frame(w, stderr)
}
pub fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}
pub fn read_number(stream: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    stream.read_exact(&mut bytes)?;
    Ok(u32::from_be_bytes(bytes))
}
pub fn write_number(stream: &mut impl Write, value: u32) -> io::Result<()> {
    stream.write_all(&value.to_be_bytes())
}
pub fn read_frame(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let n = read_number(stream)? as usize;
    if n > LIMIT {
        return Err(invalid("frame exceeds limit"));
    }
    let mut bytes = vec![0; n];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}
pub fn write_frame(stream: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > LIMIT {
        return Err(invalid("frame exceeds limit"));
    }
    write_number(stream, bytes.len() as u32)?;
    stream.write_all(bytes)
}
// Unix argument strings may contain arbitrary bytes other than NUL.
pub fn args_blob(args: &[String]) -> Vec<u8> {
    args.join("\0").into_bytes()
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub enum WorkspaceMode {
    #[serde(rename = "0700")]
    Private,
    #[serde(rename = "0755")]
    Readable,
    #[serde(rename = "1777")]
    Shared,
}

impl WorkspaceMode {
    pub fn bits(self) -> u32 {
        match self {
            Self::Private => 0o700,
            Self::Readable => 0o755,
            Self::Shared => 0o1777,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadConfig {
    pub uid: u32,
    pub gid: u32,
    pub workdir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<WorkspaceMode>,
    pub env: std::collections::BTreeMap<String, String>,
}

pub const ENABLE_JOBS: &[u8] = b"\0session-jobs-v1";
pub const JOB_LOG_CAP: usize = 65536;

#[derive(serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum JobRequest {
    Start { argv: Vec<String>, timeout_ms: Option<i32>, id: Option<String> },
    Inventory,
    Status { id: String },
    Cancel { id: String },
    Read { id: String, stdout: u64, stderr: u64 },
}

#[derive(Default)]
pub struct JobLog {
    bytes: std::collections::VecDeque<u8>,
    pub total: u64,
}

impl JobLog {
    pub fn append(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        let chunk = &chunk[chunk.len().saturating_sub(JOB_LOG_CAP)..];
        self.bytes.drain(..(self.bytes.len() + chunk.len()).saturating_sub(JOB_LOG_CAP));
        self.bytes.extend(chunk);
    }

    pub fn first(&self) -> u64 {
        self.total - self.bytes.len() as u64
    }

    pub fn page(&self, cursor: u64) -> io::Result<(u64, Vec<u8>)> {
        if cursor > self.total {
            return Err(invalid("log offset exceeds stream length"));
        }
        let start = cursor.max(self.first());
        let bytes = self.bytes.range((start - self.first()) as usize..)
            .take(16384).copied().collect();
        Ok((start, bytes))
    }
}

#[cfg(test)]
mod job_tests {
    use super::*;

    #[test]
    fn log_offsets_survive_eviction_and_large_writes() {
        let mut log = JobLog::default();
        log.append(&vec![1; JOB_LOG_CAP + 10]);
        log.append(&[2, 3, 4]);
        assert_eq!(log.page(0).unwrap(), (13, vec![1; 16384]));
        assert_eq!(log.page(log.total - 4).unwrap().1, [1, 2, 3, 4]);
        assert!(log.page(log.total + 1).is_err());
    }
}
