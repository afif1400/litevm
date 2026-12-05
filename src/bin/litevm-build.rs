//! Build the local arm64 candidate in a fresh checkout. See release/README.md.
#[path = "litevm-build/build.rs"]
mod build;
#[path = "litevm-build/initrd.rs"]
mod initrd;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const USAGE: &str = "usage: litevm-build {validate,verify --cache DIR,build --cache DIR,initrd [--inputs DIR]}";
const DYLIBS: [&str; 6] = [
    "libMoltenVK.dylib",
    "libepoxy.0.dylib",
    "libkrun.dylib",
    "libkrunfw.5.dylib",
    "libkrunfw.dylib",
    "libvirglrenderer.1.dylib",
];
const INITRD: [&str; 2] = ["bin/busybox", "lib/ld-musl-aarch64.so.1"];
const BUILD_TOOLS: [&str; 2] = ["e2fsprogs-1.47.3.tar.gz", "libarchive-3.8.2.tar.xz"];

type Result<T> = std::result::Result<T, String>;

#[derive(Deserialize, Clone)]
struct Manifest {
    format: u64,
    archives: BTreeMap<String, Source>,
    initrd: Initrd,
    cargo_lock_sha256: String,
    files: BTreeMap<String, String>,
    builder_sources: BTreeMap<String, Source>,
    guest_image: String,
    rustc_commit: String,
    notices: BTreeMap<String, String>,
    rootfs_sha256: String,
    sdk_version: String,
    xcode_build: String,
}

#[derive(Deserialize, Clone)]
struct Source {
    url: String,
    sha256: String,
    #[serde(default)]
    members: BTreeMap<String, String>,
}

#[derive(Deserialize, Clone)]
struct Initrd {
    image: String,
}

trait At<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T>;
}

impl<T> At<T> for io::Result<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T> {
        self.map_err(|e| format!("{}: {e}", path.as_ref().display()))
    }
}

fn digest(path: &Path) -> Result<String> {
    let mut h = Sha256::new();
    io::copy(&mut File::open(path).at(path)?, &mut h).at(path)?;
    Ok(format!("{:x}", h.finalize()))
}

fn check(path: &Path, expected: &str, label: Option<&str>) -> Result<()> {
    let actual = digest(path)?;
    if actual != expected {
        let label = label.map_or_else(|| path.file_name().unwrap().to_string_lossy(), Into::into);
        return Err(format!("checksum mismatch for {label}: expected {expected}, received {actual}"));
    }
    Ok(())
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn load() -> Result<Manifest> {
    let path = Path::new(ROOT).join("release/inputs.json");
    serde_json::from_str(&fs::read_to_string(&path).at(&path)?).map_err(|e| format!("{}: {e}", path.display()))
}

fn validate(m: &Manifest) -> Result<()> {
    let mut required: Vec<String> = ["vmlinux-arm64".to_string()].into_iter()
        .chain(DYLIBS.iter().map(|name| format!("lib/{name}")))
        .chain(INITRD.iter().map(|name| name.to_string()))
        .collect();
    required.sort();
    let mut members: Vec<&String> = m.archives.values().flat_map(|a| a.members.keys()).collect();
    members.sort();
    if m.format != 1 || !m.files.keys().eq(required.iter()) || !members.into_iter().eq(required.iter())
        || !m.builder_sources.keys().eq(BUILD_TOOLS.iter()) {
        return Err("incomplete or duplicate release input".into());
    }
    let sources: Vec<&Source> = m.archives.values().chain(m.builder_sources.values()).collect();
    if !sources.iter().all(|s| s.url.starts_with("https://")) {
        return Err("expected a public HTTPS source".into());
    }
    let hashes = sources.iter().map(|s| &s.sha256).chain(m.files.values()).chain([&m.rootfs_sha256]);
    if !hashes.into_iter().all(|h| is_sha256(h)) {
        return Err("invalid SHA-256 pin".into());
    }
    if !m.guest_image.strip_prefix("golang@sha256:").is_some_and(is_sha256) {
        return Err("expected an immutable guest image".into());
    }
    check(&Path::new(ROOT).join("Cargo.lock"), &m.cargo_lock_sha256, None)?;
    let notices = Path::new(ROOT).join("release/notices");
    let mut present = BTreeSet::new();
    for entry in fs::read_dir(&notices).at(&notices)? {
        let path = entry.at(&notices)?.path();
        if path.is_file() {
            present.insert(path.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    if !m.notices.keys().eq(present.iter()) || m.notices.is_empty() {
        return Err("incomplete notice inventory".into());
    }
    m.notices.iter().try_for_each(|(name, expected)| check(&notices.join(name), expected, None))
}

fn describe(cmd: &Command) -> String {
    [cmd.get_program()].into_iter().chain(cmd.get_args())
        .map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ")
}

fn run(cmd: &mut Command) -> Result<()> {
    eprintln!("+ {}", describe(cmd));
    let status = cmd.status().map_err(|e| format!("{}: {e}", describe(cmd)))?;
    if !status.success() {
        return Err(format!("command '{}' returned non-zero {status}", describe(cmd)));
    }
    Ok(())
}

fn output(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.stderr(Stdio::inherit()).output().map_err(|e| format!("{}: {e}", describe(cmd)))?;
    if !out.status.success() {
        return Err(format!("command '{}' returned non-zero {}", describe(cmd), out.status));
    }
    Ok(out.stdout)
}

fn capture(cmd: &mut Command) -> Result<String> {
    Ok(String::from_utf8_lossy(&output(cmd)?).trim().to_string())
}

type Fetch<'a> = &'a dyn Fn(&Path, &str) -> Result<()>;

fn curl(to: &Path, url: &str) -> Result<()> {
    run(Command::new("curl").args(["-fLsS", "--retry", "2", "--output"]).arg(to).arg(url))
}

fn source_file(source: &Source, cache: &Path, fetch: Option<Fetch>) -> Result<PathBuf> {
    let name = source.url.rsplit('/').next().unwrap();
    let path = cache.join(name);
    if let Some(fetch) = fetch.filter(|_| !path.exists()) {
        let tmp = tempfile::NamedTempFile::new_in(cache).at(cache)?;
        fetch(tmp.path(), &source.url)?;
        check(tmp.path(), &source.sha256, Some(name))?;
        // Concurrent fetches can publish only bytes verified against this pin.
        match fs::hard_link(tmp.path(), &path) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(format!("{}: {e}", path.display())),
            _ => {}
        }
    }
    check(&path, &source.sha256, None)?;
    Ok(path)
}

/// Read one member through the system tar. A link member yields the bytes of the member it names.
fn extract(archive: &Path, member: &str) -> Result<Vec<u8>> {
    let tar = |flags: &str, member: &str| {
        let mut cmd = Command::new("tar");
        // APK v2 has consecutive signature, metadata and data tar archives.
        if archive.extension().is_some_and(|e| e == "apk") {
            cmd.arg("--ignore-zeros");
        }
        output(cmd.arg(flags).arg(archive).arg(member))
    };
    let mut member = member.to_string();
    for _ in 0..8 {
        let listing = String::from_utf8_lossy(&tar("-tvf", &member)?).into_owned();
        let line = listing.lines().next().unwrap_or("");
        let symlink = line.starts_with('l').then(|| line.split_once(&format!(" {member} -> "))).flatten();
        let hardlink = line.starts_with('h').then(|| line.split_once(&format!(" {member} link to "))).flatten();
        member = match (symlink, hardlink) {
            (Some((_, to)), _) => match member.rsplit_once('/') {
                Some((dir, _)) => format!("{dir}/{to}"),
                None => to.to_string(),
            },
            (_, Some((_, to))) => to.to_string(),
            _ => return tar("-xOf", &member),
        };
    }
    Err(format!("too many links while resolving {member} in {}", archive.display()))
}

fn unpack(archives: &BTreeMap<String, Source>, files: &BTreeMap<String, String>, cache: &Path, staging: &Path) -> Result<()> {
    for source in archives.values() {
        let path = source_file(source, cache, None)?;
        for (name, member) in &source.members {
            let target = staging.join(name);
            fs::create_dir_all(target.parent().unwrap()).at(&target)?;
            let data = extract(&path, member)?;
            OpenOptions::new().write(true).create_new(true).open(&target)
                .and_then(|mut f| f.write_all(&data)).at(&target)?;
            check(&target, files.get(name).ok_or_else(|| format!("no pin for {name}"))?, None)?;
        }
    }
    Ok(())
}

struct Args {
    action: String,
    cache: Option<PathBuf>,
    inputs: Option<PathBuf>,
}

fn parse(argv: &[String]) -> Option<Args> {
    let mut args = Args { action: String::new(), cache: None, inputs: None };
    let mut rest = argv.iter();
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let slot = match flag {
            "--cache" => &mut args.cache,
            "--inputs" => &mut args.inputs,
            _ if args.action.is_empty() && !arg.starts_with('-') => {
                args.action = arg.clone();
                continue;
            }
            _ => return None,
        };
        *slot = Some(PathBuf::from(inline.or_else(|| rest.next().cloned())?));
    }
    let release = matches!(args.action.as_str(), "validate" | "verify" | "build");
    let ok = (release && args.inputs.is_none()) || (args.action == "initrd" && args.cache.is_none());
    ok.then_some(args)
}

fn main() -> ExitCode {
    let argv: Vec<String> = env::args().skip(1).collect();
    let Some(args) = parse(&argv) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match dispatch(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(args: Args) -> Result<ExitCode> {
    let root = fs::canonicalize(ROOT).at(ROOT)?;
    env::set_current_dir(&root).at(&root)?;
    let m = load()?;
    if args.action == "initrd" {
        initrd::write(&m, args.inputs.as_deref())?;
        initrd::compress(Command::new("gzip").args(["-n", "-9", "-c"]))?;
        // The Python build left the gzip OS byte at 255. Keeping it leaves the file
        // byte-identical, so seeds prepared before the port still pass their boot checksum.
        let mut gz = fs::read("out/initrd.gz").at("out/initrd.gz")?;
        gz[9] = 0xff;
        fs::write("out/initrd.gz", gz).at("out/initrd.gz")?;
        return Ok(ExitCode::SUCCESS);
    }
    validate(&m)?;
    let cache = match (&args.cache, args.action.as_str()) {
        (_, "validate") => return Ok(ExitCode::SUCCESS),
        (Some(cache), _) => cache,
        (None, _) => {
            eprintln!("{USAGE}\nerror: --cache is required");
            return Ok(ExitCode::from(2));
        }
    };
    if args.action == "verify" {
        let stage = tempfile::tempdir().at(env::temp_dir())?;
        unpack(&m.archives, &m.files, cache, stage.path())?;
        for source in m.builder_sources.values() {
            source_file(source, cache, None)?;
        }
    } else {
        // Cargo may reuse unpacked registry sources without hashing the source tree.
        // A fresh Cargo home makes the package checksums in Cargo.lock authoritative.
        let registry = tempfile::Builder::new().prefix("litevm-cargo-").rand_bytes(8).tempdir().at(env::temp_dir())?;
        let cargo_home = fs::canonicalize(registry.path()).at(registry.path())?;
        env::set_var("CARGO_HOME", &cargo_home);
        build::build(&m, &root, &root.join(cache), &cargo_home)?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn sha(data: &[u8]) -> String {
        format!("{:x}", Sha256::digest(data))
    }

    #[test]
    fn checked_in_inventory() {
        validate(&load().unwrap()).unwrap();
    }

    #[test]
    fn each_member_is_required() {
        let m = load().unwrap();
        for (key, archive) in &m.archives {
            for name in archive.members.keys() {
                let mut incomplete = m.clone();
                incomplete.archives.get_mut(key).unwrap().members.remove(name);
                assert_eq!(validate(&incomplete).unwrap_err(), "incomplete or duplicate release input", "{name}");
            }
        }
    }

    #[test]
    fn mutable_guest_tag_rejected() {
        let mut m = load().unwrap();
        m.guest_image = "golang:latest".into();
        assert_eq!(validate(&m).unwrap_err(), "expected an immutable guest image");
    }

    #[test]
    fn missing_pin_names_file() {
        let dir = tempfile::tempdir().unwrap();
        let error = source_file(&load().unwrap().archives["busybox"], dir.path(), None).unwrap_err();
        assert!(error.contains("busybox-1.37.0-r20.apk") && error.contains("No such file"), "{error}");
    }

    #[test]
    fn changed_cache_rejected_without_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("busybox-1.37.0-r20.apk");
        fs::write(&file, b"changed").unwrap();
        let fetched = Cell::new(false);
        let fetch = |_: &Path, _: &str| -> Result<()> {
            fetched.set(true);
            Ok(())
        };
        let error = source_file(&load().unwrap().archives["busybox"], dir.path(), Some(&fetch)).unwrap_err();
        assert!(error.starts_with("checksum mismatch for busybox-1.37.0-r20.apk: expected "), "{error}");
        assert!(!fetched.get());
        assert_eq!(fs::read(&file).unwrap(), b"changed");
    }

    #[test]
    fn wrong_download_does_not_publish() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = |to: &Path, _: &str| fs::write(to, b"changed").at(to);
        let error = source_file(&load().unwrap().archives["busybox"], dir.path(), Some(&fetch)).unwrap_err();
        assert!(error.starts_with("checksum mismatch for busybox-1.37.0-r20.apk"), "{error}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn member_pin_checked_even_when_archive_matches() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree/pkg/bin");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("test"), b"one").unwrap();
        let path = dir.path().join("archive.tar");
        run(Command::new("tar").arg("-cf").arg(&path).arg("-C").arg(dir.path().join("tree")).arg("pkg/bin/test")).unwrap();
        let archive = Source {
            url: "https://example.org/archive.tar".into(),
            sha256: digest(&path).unwrap(),
            members: [("bin/test".to_string(), "pkg/bin/test".to_string())].into(),
        };
        let files = [("bin/test".to_string(), sha(b"two"))].into();
        let error = unpack(&[("fixture".to_string(), archive)].into(), &files, dir.path(), &dir.path().join("staging")).unwrap_err();
        assert_eq!(error, format!("checksum mismatch for test: expected {}, received {}", sha(b"two"), sha(b"one")));
    }

    #[test]
    fn symlink_member_reads_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree/pkg/lib");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("libx.5.dylib"), b"real").unwrap();
        std::os::unix::fs::symlink("libx.5.dylib", tree.join("libx.dylib")).unwrap();
        let path = dir.path().join("archive.tar.gz");
        run(Command::new("tar").arg("-czf").arg(&path).arg("-C").arg(dir.path().join("tree")).arg("pkg")).unwrap();
        assert_eq!(extract(&path, "pkg/lib/libx.dylib").unwrap(), b"real");
    }

    #[test]
    fn external_host_dependency_is_rejected() {
        let error = build::check_links(
            &Path::new(ROOT).join("target/release/litevm"),
            "helper:\n\t/opt/homebrew/lib/libextra.dylib (version)",
        ).unwrap_err();
        assert_eq!(error, "litevm: unbundled dependency /opt/homebrew/lib/libextra.dylib");
    }

    #[test]
    fn usage_errors() {
        let parse = |s: &str| parse(&s.split_whitespace().map(String::from).collect::<Vec<_>>()).map(|a| (a.action, a.cache, a.inputs));
        assert_eq!(parse("verify --cache c"), Some(("verify".into(), Some("c".into()), None)));
        assert_eq!(parse("build --cache=c"), Some(("build".into(), Some("c".into()), None)));
        assert_eq!(parse("initrd --inputs i"), Some(("initrd".into(), None, Some("i".into()))));
        assert_eq!(parse("initrd"), Some(("initrd".into(), None, None)));
        for bad in ["", "install", "verify --cache", "validate --inputs i", "initrd --cache c", "verify extra"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
