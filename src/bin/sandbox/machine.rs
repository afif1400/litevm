use super::*;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use litevm::{WorkloadConfig, WorkspaceMode};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub backend: String,
    pub cpus: u8,
    pub memory_mib: u32,
    #[serde(default = "default_workspace_mib")]
    pub workspace_mib: u32,
    pub kernel: String,
    pub initrd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_disk: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_disk_sha256: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub workdir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<WorkspaceMode>,
    pub network: String,
}

#[derive(Clone, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Grants {
    pub source: Option<String>,
    env: BTreeMap<String, String>,
    secret_files: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    pub profile: Profile,
    kernel_sha256: String,
    initrd_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    imported_image: Option<image_disk::Identity>,
    pub grants: Grants,
}

const MAX_CONFIG: u64 = 64 * 1024;

fn small_file(path: &Path) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG {
        return Err(invalid("configuration exceeds 64 KiB"));
    }
    Ok(bytes)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_slice(&small_file(path)?)?)
}

fn digest(path: &str) -> io::Result<String> {
    let file = fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected regular boot artifact"));
    }
    file_digest(&file)
}

#[cfg(target_os = "macos")]
fn file_digest(mut file: &fs::File) -> io::Result<String> {
    #[repr(C)]
    struct CcSha256Ctx {
        count: [u32; 2],
        hash: [u32; 8],
        wbuf: [u32; 16],
    }
    extern "C" {
        fn CC_SHA256_Init(c: *mut CcSha256Ctx) -> i32;
        fn CC_SHA256_Update(c: *mut CcSha256Ctx, data: *const std::ffi::c_void, len: u32) -> i32;
        fn CC_SHA256_Final(md: *mut u8, c: *mut CcSha256Ctx) -> i32;
    }
    let mut ctx = CcSha256Ctx { count: [0; 2], hash: [0; 8], wbuf: [0; 16] };
    unsafe { CC_SHA256_Init(&mut ctx) };
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        unsafe { CC_SHA256_Update(&mut ctx, buf.as_ptr().cast(), n as u32) };
    }
    let mut out = [0u8; 32];
    unsafe { CC_SHA256_Final(out.as_mut_ptr(), &mut ctx) };
    let mut hex = String::with_capacity(64);
    for b in out {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

#[cfg(not(target_os = "macos"))]
fn file_digest(mut file: &fs::File) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

pub(super) fn default_workspace_mib() -> u32 {
    64
}

impl Profile {
    fn validate(&self) -> io::Result<()> {
        if !matches!(self.backend.as_str(), "vz" | "libkrun")
            || !(1..=2).contains(&self.cpus)
            || !(256..=4096).contains(&self.memory_mib)
            || !(64..=litevm::MAX_WORKSPACE_MIB).contains(&self.workspace_mib)
            || self.image_disk_sha256.as_ref().is_some_and(|hash| {
                self.image_disk.is_none()
                    || hash.len() != 64
                    || !hash
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
            || self.network != "none"
            || self.workdir != "/workspace"
            || !(1..=65533).contains(&self.uid)
            || !(1..=65533).contains(&self.gid)
            || !Path::new(&self.kernel).is_absolute()
            || self
                .image_disk
                .as_ref()
                .is_some_and(|p| !Path::new(p).is_absolute())
            || !Path::new(&self.initrd).is_absolute()
        {
            return Err(invalid("unsupported machine profile"));
        }
        Ok(())
    }
}

impl Grants {
    fn validate(&self) -> io::Result<()> {
        for key in self.env.keys().chain(self.secret_files.keys()) {
            if key.is_empty()
                || !key.bytes().enumerate().all(|(i, b)| {
                    b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
                })
            {
                return Err(invalid("invalid environment variable name"));
            }
        }
        if self.env.values().any(|v| v.contains('\0'))
            || self
                .secret_files
                .iter()
                .any(|(k, p)| self.env.contains_key(k) || !Path::new(p).is_absolute())
        {
            return Err(invalid("invalid or conflicting environment grant"));
        }
        if let Some(source) = &self.source {
            let path = Path::new(source);
            if !path.is_absolute() || !path.is_dir() {
                return Err(invalid("invalid source directory"));
            }
        }
        Ok(())
    }
}

impl Machine {
    pub fn load(dir: &Path) -> io::Result<Self> {
        let bytes = small_file(&dir.join("machine.json"))?;
        if small_file(&dir.join("machine.sha256"))?
            != format!("{:x}", Sha256::digest(&bytes)).as_bytes()
        {
            return Err(invalid("machine record checksum mismatch"));
        }
        let machine: Self = serde_json::from_slice(&bytes)?;
        machine.profile.validate()?;
        Ok(machine)
    }

    pub fn boot_config(&self) -> io::Result<Vec<u8>> {
        let p = &self.profile;
        if digest(&p.kernel)? != self.kernel_sha256 || digest(&p.initrd)? != self.initrd_sha256 {
            return Err(invalid("boot artifact checksum mismatch"));
        }
        self.validate_grants()?;
        let mut env = self.grants.env.clone();
        let mut total = 0;
        for (name, path) in &self.grants.secret_files {
            let bytes = small_file(Path::new(path))?;
            total += bytes.len();
            if total > MAX_CONFIG as usize || bytes.contains(&0) {
                return Err(invalid("invalid credential data"));
            }
            let value =
                String::from_utf8(bytes).map_err(|_| invalid("expected UTF-8 credential"))?;
            env.insert(name.clone(), value);
        }
        let data = serde_json::to_vec(&WorkloadConfig {
            uid: p.uid,
            gid: p.gid,
            workdir: p.workdir.clone(),
            workspace_mode: p.workspace_mode,
            env,
        })?;
        if data.len() as u64 > MAX_CONFIG {
            return Err(invalid("resolved configuration exceeds 64 KiB"));
        }
        Ok(data)
    }

    fn validate_grants(&self) -> io::Result<()> {
        if self.profile.image_disk.is_some() && self.grants.source.is_some() {
            return Err(invalid(
                "image profile uses snapshot inputs and cannot mount a host directory",
            ));
        }
        self.grants.validate()
    }

    fn snapshot_image(&self, parent: Option<&Path>, dest: &Path) -> io::Result<Option<fs::File>> {
        let Some(original) = &self.profile.image_disk else {
            if self.imported_image.is_some() || self.image_sha256.is_some() {
                return Err(invalid("missing image disk configuration"));
            }
            return Ok(None);
        };
        let src = if self.imported_image.is_some() {
            parent
                .ok_or_else(|| invalid("missing imported image directory"))?
                .join("base.ext4")
        } else {
            PathBuf::from(original)
        };
        Ok(Some(image_disk::snapshot(
            &src,
            self.imported_image.as_ref(),
            dest,
        )?))
    }

    pub fn boot_image(&self, dir: &Path) -> io::Result<Option<fs::File>> {
        if self.profile.image_disk.is_none() {
            return Ok(None);
        }
        let staging = tempfile::Builder::new()
            .prefix(".boot-image-")
            .tempdir_in(dir)?;
        let file = self
            .snapshot_image(Some(dir), staging.path())?
            .ok_or_else(|| invalid("missing image disk"))?;
        // Legacy records have a digest but no private import. Verify the exact snapshot.
        if self.imported_image.is_none()
            && self.image_sha256.as_deref() != Some(&file_digest(&file)?)
        {
            return Err(invalid("image disk checksum mismatch"));
        }
        staging.close()?;
        if self.imported_image.is_none() {
            use std::io::Seek;
            (&file).rewind()?;
        }
        Ok(Some(file))
    }

    pub fn save(&self, dir: &Path, parent: Option<&Path>, durable: bool) -> io::Result<()> {
        let mut record = self.clone();
        if let Some(file) = self.snapshot_image(parent, dir)? {
            if self.imported_image.is_none() {
                let actual = file_digest(&file)?;
                let pinned = self
                    .profile
                    .image_disk_sha256
                    .as_ref()
                    .or(self.image_sha256.as_ref());
                if pinned.is_some_and(|expected| *expected != actual) {
                    return Err(invalid("image disk checksum mismatch"));
                }
                record.image_sha256 = Some(actual);
            }
            if durable {
                file.sync_all()?;
            }
            record.imported_image = Some(image_disk::Identity::read(&file)?);
        }
        let bytes = serde_json::to_vec_pretty(&record)?;
        if bytes.len() as u64 > MAX_CONFIG {
            return Err(invalid("machine record exceeds 64 KiB"));
        }
        for (name, data) in [
            (
                "machine.sha256",
                format!("{:x}", Sha256::digest(&bytes)).into_bytes(),
            ),
            ("machine.json", bytes),
        ] {
            let mut f = fs::File::create_new(dir.join(name))?;
            f.write_all(&data)?;
            if durable {
                f.sync_all()?;
            }
        }
        Ok(())
    }
}

pub fn create(dir: &Path, spec: &Path, grants: &Path) -> io::Result<()> {
    let mut profile: Profile = read_json(spec)?;
    // Only new machines adopt the default. Existing records retain their disk permissions.
    profile.workspace_mode.get_or_insert(WorkspaceMode::Private);
    profile.validate()?;
    let machine = Machine {
        workspace_id: None,
        kernel_sha256: digest(&profile.kernel)?,
        initrd_sha256: digest(&profile.initrd)?,
        image_sha256: None,
        imported_image: None,
        profile,
        grants: read_json(grants)?,
    };
    machine.validate_grants()?;
    create_workspace(dir, Some(&machine))
}

pub fn branch(source: &Path, dest: &Path, grants: &Path, workspace_id: Option<&str>, durable: bool) -> io::Result<()> {
    let mut machine = Machine::load(source)?;
    machine.workspace_id = workspace_id.map(str::to_owned);
    machine.grants = read_json(grants)?;
    machine.validate_grants()?;
    branch_workspace(source, dest, Some(&machine), durable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_digest_matches_sha2_crate() {
        let mut f = tempfile::tempfile().unwrap();
        let data: Vec<u8> = (0..(512 * 1024 + 137)).map(|i| (i % 251) as u8).collect();
        f.write_all(&data).unwrap();
        use std::io::Seek;
        f.rewind().unwrap();
        let expected = format!("{:x}", Sha256::digest(&data));
        assert_eq!(file_digest(&f).unwrap(), expected);
    }
}

pub(super) fn start(dir: &Path, socket: &Path, startup: Startup) -> io::Result<()> {
    let machine = Machine::load(dir)?;
    let source: Vec<_> = machine.grants.source.iter().cloned().collect();
    serve(
        socket,
        &machine.profile.kernel,
        &machine.profile.initrd,
        &source,
        startup,
        Some(dir),
        Some(&machine),
    )
}
