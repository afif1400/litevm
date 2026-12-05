// Host-side records survive the loss of the guest transport. The controller writes
// each outcome before acknowledging it to any client, under the guest RPC lock.
use super::*;
use serde_json::{json, Value};
use std::os::unix::fs::MetadataExt;

pub(super) fn save(path: &Path, value: &Value) -> io::Result<()> {
    let parent = path.parent().unwrap();
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut tmp, value)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    fs::File::open(parent)?.sync_all()
}

fn identity(path: &Path) -> io::Result<Value> {
    let meta = fs::symlink_metadata(path)?;
    Ok(json!([meta.dev(), meta.ino()]))
}

pub(super) fn ready(dir: &Path, socket: &Path) -> io::Result<()> {
    let mut sockets = serde_json::Map::new();
    for name in ["socket", "socket.vsock", "jobs"] {
        let path = socket.with_file_name(name);
        if path.try_exists()? {
            sockets.insert(name.into(), identity(&path)?);
        }
    }
    save(
        &dir.join("ready"),
        &json!({
            "dir": identity(socket.parent().unwrap())?, "sockets": sockets,
            "controller_pid": std::process::id()
        }),
    )
}

pub(super) fn receipt(dir: &Path, out: &[u8]) -> io::Result<()> {
    let mut state: Value = serde_json::from_slice(out)?;
    let id = state["id"]
        .as_str()
        .ok_or_else(|| invalid("missing job ID"))?
        .to_owned();
    if id.len() != 36 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(invalid("invalid guest job ID"));
    }
    let path = dir.join(id);
    let obj = state
        .as_object_mut()
        .ok_or_else(|| invalid("invalid job response"))?;
    obj.remove("stdout");
    obj.remove("stderr");
    if state["state"] == "running" && path.exists() {
        return Ok(());
    }
    if state["state"] != "running"
        && fs::read(&path).ok().as_deref() == Some(&serde_json::to_vec(&state)?)
    {
        return Ok(());
    }
    save(&path, &state)
}

type Response = (u32, Vec<u8>, Vec<u8>);

pub(super) struct Jobs {
    guest: UnixStream,
    dir: Option<PathBuf>,
    tracking: bool,
    running: bool,
}

impl Jobs {
    pub fn new(guest: UnixStream, dir: Option<PathBuf>) -> Self {
        Self {
            guest,
            dir,
            tracking: false,
            running: false,
        }
    }

    fn rpc(&mut self, request: &[u8]) -> io::Result<Response> {
        write_frame(&mut self.guest, request)?;
        Ok((
            read_number(&mut self.guest)?,
            read_frame(&mut self.guest)?,
            read_frame(&mut self.guest)?,
        ))
    }

    pub fn enable_tracking(&mut self) -> bool {
        self.tracking =
            self.dir.is_some() && matches!(self.rpc(br#"{"op":"inventory"}"#), Ok((0, _, _)));
        self.tracking
    }

    pub fn refresh(&mut self) -> io::Result<()> {
        if self.running {
            let (code, out, _) = self.rpc(br#"{"op":"inventory"}"#)?;
            if code != 0 {
                return Err(invalid("job inventory unavailable"));
            }
            let states: Vec<Value> = serde_json::from_slice(&out)?;
            self.running = states.iter().any(|s| s["state"] == "running");
            for state in states {
                receipt(self.dir.as_ref().unwrap(), &serde_json::to_vec(&state)?)?;
            }
        }
        Ok(())
    }

    pub fn request(&mut self, request: &[u8]) -> io::Result<Response> {
        let mut op: Value = serde_json::from_slice(request)?;
        let start = op["op"] == "start";
        if op["op"] == "inventory" {
            return Err(invalid("reserved controller request"));
        }
        let mut pending = None;
        if start && self.tracking {
            let mut bytes = [0; 16];
            fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
            let hex = format!("{:032x}", u128::from_be_bytes(bytes));
            let id = format!(
                "{}-{}-{}-{}-{}",
                &hex[..8],
                &hex[8..12],
                &hex[12..16],
                &hex[16..20],
                &hex[20..]
            );
            let path = self.dir.as_ref().unwrap().join("pending");
            if path.try_exists()? {
                return Err(invalid("unresolved job submission"));
            }
            save(
                &path,
                &json!({"id": id, "state":"running", "exit_code":null}),
            )?;
            op["id"] = json!(id);
            pending = Some(path);
        }
        let result = self.rpc(&serde_json::to_vec(&op)?)?;
        if result.0 == 0 {
            if let Some(dir) = &self.dir {
                receipt(dir, &result.1)?;
            }
            self.running |= start;
        }
        if let Some(path) = pending {
            fs::remove_file(path)?;
        }
        Ok(result)
    }
}
