// A machine owns its own read-only, copy-on-write image. At launch, pass a
// descriptor to an unlinked snapshot so a host rename cannot redirect the VM.
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
    },
    path::Path,
};
use litevm::invalid;

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    device: u64,
    inode: u64,
    bytes: u64,
    ctime: i64,
    ctime_ns: i64,
}

impl Identity {
    pub fn read(file: &File) -> io::Result<Self> {
        let m = file.metadata()?;
        if !m.is_file() || m.mode() & 0o7777 != 0o400 {
            return Err(invalid("imported image permissions changed"));
        }
        Ok(Self {
            device: m.dev(),
            inode: m.ino(),
            bytes: m.len(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        })
    }

    fn check(&self, file: &File) -> io::Result<()> {
        if self != &Self::read(file)? {
            return Err(invalid("imported image changed or was replaced"));
        }
        Ok(())
    }
}

pub fn snapshot(src: &Path, expected: Option<&Identity>, directory: &Path) -> io::Result<File> {
    // A caller's import path can be a symlink: we verify the bytes copied from
    // the opened file. Managed paths must still name the original regular file.
    let flags = if expected.is_some() {
        libc::O_NOFOLLOW
    } else {
        0
    };
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(flags | libc::O_NONBLOCK)
        .open(src)?;
    if !source.metadata()?.is_file() {
        return Err(invalid("expected regular image disk"));
    }
    if let Some(id) = expected {
        id.check(&source)?;
    }
    let dst = directory.join("base.ext4");
    copy_image(&source, &dst)?;
    if let Some(id) = expected {
        id.check(&source)?;
    }
    fs::set_permissions(&dst, Permissions::from_mode(0o400))?;
    File::open(dst)
}

fn copy_image(mut source: &File, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let path = CString::new(dst.as_os_str().as_bytes())?;
        let status =
            unsafe { libc::fclonefileat(source.as_raw_fd(), libc::AT_FDCWD, path.as_ptr(), 0) };
        if status == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EXDEV | libc::ENOTSUP)) {
            return Err(err);
        }
    }
    let mut copy = File::create_new(dst)?;
    io::copy(&mut source, &mut copy)?;
    Ok(())
}
