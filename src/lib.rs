use std::io::{self, Read, Write};

pub const LIMIT: usize = 8 * 1024 * 1024;
// An empty executable is invalid in legacy requests. Use that prefix for opt-in streaming.
pub const WORKSPACE_STOP: &[u8] = b"\0workspace-stop-v1";
pub const STREAM_PREFIX: &[u8] = b"\0stream-v1\0";
pub const DEADLINE_PREFIX: &[u8] = b"\0deadline-ms-v1\0";
pub const START_PREFIX: &[u8] = b"\0start-v1\0";
pub const CANCEL_PREFIX: &[u8] = b"\0cancel-v1\0";
pub const UPLOAD_PREFIX: &[u8] = b"\0upload-v1\0";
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
/// Maximum workspace disk size supported by `Profile::validate` (16 GiB).
pub const MAX_WORKSPACE_MIB: u32 = 16384;
/// Guest-side runaway-append ceiling for `/workspace/input.pack`, matching `MAX_WORKSPACE_MIB`.
pub const MAX_INPUT_PACK_BYTES: u64 = (MAX_WORKSPACE_MIB as u64) * 1024 * 1024;

pub fn check_upload_size(current: u64, chunk: usize, limit: u64) -> io::Result<()> {
    if current.saturating_add(chunk as u64) > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "input.pack exceeds size limit",
        ));
    }
    Ok(())
}
#[cfg(target_os = "macos")]
pub const MAX_UNIX_SOCK_PATH: usize = 103;
#[cfg(not(target_os = "macos"))]
pub const MAX_UNIX_SOCK_PATH: usize = 107;
/// Reserve space below `pool_dir` for `/v-<8hex>-<6digit-seq>/s.vsock` (26 bytes).
pub const POOL_DIR_SOCK_OVERHEAD: usize = 26;

pub fn pool_dir_fits_unix_socket(pool_dir: &std::path::Path) -> bool {
    pool_dir.as_os_str().as_encoded_bytes().len() + POOL_DIR_SOCK_OVERHEAD <= MAX_UNIX_SOCK_PATH
}

fn is_private_owned_dir(path: &std::path::Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let uid = unsafe { libc::geteuid() };
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.is_dir() && m.uid() == uid && (m.permissions().mode() & 0o077) == 0)
}

#[cfg(target_os = "macos")]
fn darwin_user_temp_dir() -> Option<std::path::PathBuf> {
    let need = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, std::ptr::null_mut(), 0) };
    if need == 0 {
        return None;
    }
    let mut buf = vec![0u8; need];
    let got = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if got == 0 || got > buf.len() {
        return None;
    }
    if buf.last() == Some(&0) {
        buf.pop();
    }
    while buf.last() == Some(&b'/') && buf.len() > 1 {
        buf.pop();
    }
    let s = std::str::from_utf8(&buf).ok()?;
    Some(std::path::PathBuf::from(s))
}

fn private_pool_parent(leaf_len: usize) -> Option<std::path::PathBuf> {
    let fits = |dir: &std::path::Path| {
        is_private_owned_dir(dir)
            && dir.as_os_str().as_encoded_bytes().len() + 1 + leaf_len + POOL_DIR_SOCK_OVERHEAD
                <= MAX_UNIX_SOCK_PATH
    };
    #[cfg(target_os = "macos")]
    {
        if let Some(dir) = darwin_user_temp_dir() {
            if fits(&dir) {
                return Some(dir);
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let caches = std::path::PathBuf::from(home).join("Library/Caches");
            if fits(&caches) {
                return Some(caches);
            }
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let dir = std::path::PathBuf::from(runtime);
            if fits(&dir) {
                return Some(dir);
            }
        }
        None
    }
}

/// Compute the deterministic private `<user-0700-dir>/lp-<12hex>` directory for a `(sandbox, seed)` pair.
/// Placed under a per-user `0700` parent (`_CS_DARWIN_USER_TEMP_DIR` on macOS, `XDG_RUNTIME_DIR` on Linux)
/// so no other local UID can create or replace the pool directory, while staying within `sun_path` limits.
pub fn pool_dir_for(sandbox: &std::path::Path, seed: &std::path::Path) -> Option<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    let seed_sha = std::fs::read(seed.join("machine.sha256")).ok()?;
    if seed_sha.len() != 64 {
        return None;
    }
    let canon_sandbox = std::fs::canonicalize(sandbox).ok()?;
    let canon_seed = std::fs::canonicalize(seed).ok()?;
    let uid = unsafe { libc::geteuid() };
    let mut h = Sha256::new();
    h.update(uid.to_be_bytes());
    h.update(canon_sandbox.as_os_str().as_encoded_bytes());
    h.update(b"\0");
    h.update(canon_seed.as_os_str().as_encoded_bytes());
    h.update(b"\0");
    h.update(&seed_sha);
    let digest = format!("{:x}", h.finalize());
    let leaf = format!("lp-{}", &digest[..12]);
    let parent = private_pool_parent(leaf.len())?;
    let dir = parent.join(leaf);
    if !pool_dir_fits_unix_socket(&dir) {
        return None;
    }
    Some(dir)
}

/// Verify via kernel peer credentials that a connected Unix stream peer runs as our effective UID.
#[cfg(target_os = "macos")]
pub fn peer_is_self(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    unsafe {
        libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) == 0 && euid == libc::geteuid()
    }
}

#[cfg(target_os = "linux")]
pub fn peer_is_self(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
    };
    ok && cred.uid == unsafe { libc::geteuid() }
}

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

    #[test]
    fn pool_dir_key_tracks_sandbox_seed_and_checksum() {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox_a = tmp.path().join("sandbox-a");
        let sandbox_b = tmp.path().join("sandbox-b");
        let seed = tmp.path().join("seed");
        std::fs::write(&sandbox_a, b"a").unwrap();
        std::fs::write(&sandbox_b, b"b").unwrap();
        std::fs::create_dir(&seed).unwrap();

        // Missing or malformed machine.sha256 opts out of pooling (e.g. mock seeds).
        assert_eq!(pool_dir_for(&sandbox_a, &seed), None);
        std::fs::write(seed.join("machine.sha256"), b"short").unwrap();
        assert_eq!(pool_dir_for(&sandbox_a, &seed), None);

        std::fs::write(seed.join("machine.sha256"), "a".repeat(64)).unwrap();
        let dir1 = pool_dir_for(&sandbox_a, &seed).unwrap();
        let parent = dir1.parent().unwrap();
        assert!(is_private_owned_dir(parent), "pool parent is not a private 0700 dir: {}", parent.display());
        assert!(!dir1.starts_with("/tmp"), "pool dir should not live in shared /tmp: {}", dir1.display());
        assert!(pool_dir_fits_unix_socket(&dir1), "pool dir exceeds sun_path budget: {}", dir1.display());
        assert!(dir1.file_name().unwrap().to_str().unwrap().starts_with("lp-"));
        assert_eq!(pool_dir_for(&sandbox_a, &seed).unwrap(), dir1);
        assert_ne!(pool_dir_for(&sandbox_b, &seed).unwrap(), dir1);

        std::fs::write(seed.join("machine.sha256"), "b".repeat(64)).unwrap();
        assert_ne!(pool_dir_for(&sandbox_a, &seed).unwrap(), dir1);
    }

    #[test]
    fn input_pack_limit_covers_max_workspace_and_checks_bounds() {
        assert_eq!(MAX_INPUT_PACK_BYTES, (MAX_WORKSPACE_MIB as u64) * 1024 * 1024);
        assert!(MAX_INPUT_PACK_BYTES >= 4096 * 1024 * 1024);
        assert!(check_upload_size(0, 100, 100).is_ok());
        assert!(check_upload_size(60, 40, 100).is_ok());
        assert!(check_upload_size(60, 41, 100).is_err());
        assert!(check_upload_size(u64::MAX, 1, 100).is_err());
    }
}
