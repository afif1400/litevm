//! A tiny newc initramfs. The pinned image supplies only BusyBox and musl.
use super::{output, run, At, Manifest, Result};
use sha2::{Digest, Sha256};
use std::{fs, fs::File, path::Path, process::Command};

const DIR: u32 = 0o040000;
const FILE: u32 = 0o100000;
const LINK: u32 = 0o120000;
const APPLETS: [&str; 18] = [
    "sh", "cat", "ls", "echo", "uname", "id", "mount", "cp", "pwd", "touch", "mkdir", "rm", "sleep",
    "true", "printf", "test", "wc", "head",
];

#[derive(Default)]
struct Cpio {
    bytes: Vec<u8>,
    inode: u32,
}

impl Cpio {
    fn add(&mut self, name: &str, mode: u32, data: &[u8], uid: u32) {
        self.inode += 1;
        let fields = [self.inode, mode, uid, uid, 1, 0, data.len() as u32, 0, 0, 0, 0, name.len() as u32 + 1, 0];
        self.bytes.extend(b"070701");
        for field in fields {
            self.bytes.extend(format!("{field:08x}").as_bytes());
        }
        self.bytes.extend(name.as_bytes());
        self.bytes.push(0);
        self.pad();
        self.bytes.extend(data);
        self.pad();
    }

    fn pad(&mut self) {
        self.bytes.resize(self.bytes.len().next_multiple_of(4), 0);
    }
}

/// Write out/initrd.cpio, taking BusyBox and musl from `inputs` or from the pinned initrd image.
pub fn write(m: &Manifest, inputs: Option<&Path>) -> Result<()> {
    let mut cpio = Cpio::default();
    for d in ["bin", "lib", "dev", "proc", "sys", "sdk", "source", "workspace", "tmp"] {
        cpio.add(d, DIR | if d == "tmp" { 0o1777 } else { 0o755 }, b"", if d == "workspace" { 1000 } else { 0 });
    }
    for path in ["bin/busybox", "lib/ld-musl-aarch64.so.1"] {
        let data = match inputs {
            Some(dir) => fs::read(dir.join(path)).at(dir.join(path))?,
            None => output(Command::new("docker").args(["run", "--rm", "--network", "none", "--platform", "linux/arm64",
                "--entrypoint", "/bin/cat", &m.initrd.image, &format!("/{path}")]))?,
        };
        if m.files.get(path) != Some(&format!("{:x}", Sha256::digest(&data))) {
            return Err(format!("checksum mismatch for {path}"));
        }
        cpio.add(path, FILE | 0o755, &data, 0);
    }
    for applet in APPLETS {
        cpio.add(&format!("bin/{applet}"), LINK | 0o777, b"busybox", 0);
    }
    cpio.add("lib/libc.musl-aarch64.so.1", LINK | 0o777, b"ld-musl-aarch64.so.1", 0);
    cpio.add("opt", LINK | 0o777, b"/sdk/opt", 0);
    cpio.add("init", FILE | 0o755, include_bytes!("init.sh"), 0);
    let guest = Path::new("target/aarch64-unknown-linux-musl/release/guest");
    cpio.add("agent", FILE | 0o755, &fs::read(guest).at(guest)?, 0);
    cpio.add("TRAILER!!!", 0, b"", 0);
    fs::write("out/initrd.cpio", cpio.bytes).at("out/initrd.cpio")
}

/// Compress out/initrd.cpio into out/initrd.gz with a `gzip -c`-style command.
pub fn compress(gzip: &mut Command) -> Result<()> {
    let cpio = File::open("out/initrd.cpio").at("out/initrd.cpio")?;
    let gz = File::create("out/initrd.gz").at("out/initrd.gz")?;
    run(gzip.stdin(cpio).stdout(gz))
}
