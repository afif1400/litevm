//! The release build: pinned inputs in, `out/` and `target/release` plus a build manifest out.
use super::{capture, check, curl, digest, initrd, run, source_file, unpack, At, Manifest, Result, BUILD_TOOLS, DYLIBS};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

/// Copy contents only. The destination's mode comes from the umask.
fn copy_bytes(from: &Path, to: &Path) -> Result<()> {
    fs::write(to, fs::read(from).at(from)?).at(to)
}

/// Copy the regular files of a flat directory, keeping their modes.
fn copy_dir(from: &Path, to: &Path, skip: impl Fn(&str) -> bool) -> Result<()> {
    fs::create_dir_all(to).at(to)?;
    for entry in fs::read_dir(from).at(from)? {
        let path = entry.at(from)?.path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !skip(&name) {
            fs::copy(&path, to.join(&name)).at(&path)?;
        }
    }
    Ok(())
}

fn files_under(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).at(dir)? {
        let entry = entry.at(dir)?;
        if entry.file_type().at(entry.path())?.is_dir() {
            files_under(&entry.path(), found)?;
        } else if entry.path().is_file() {
            found.push(entry.path());
        }
    }
    Ok(())
}

pub fn check_links(path: &Path, otool: &str) -> Result<Vec<String>> {
    let name = path.file_name().unwrap().to_string_lossy();
    let in_lib = path.parent().and_then(Path::file_name).is_some_and(|d| d == "lib");
    let mut libs: Vec<String> = otool.lines().skip(1)
        .map(|line| line.trim().split(" (").next().unwrap().to_string()).collect();
    if in_lib && !libs.is_empty() {
        libs.remove(0); // LC_ID_DYLIB
    }
    for lib in &libs {
        let bundled = lib.strip_prefix("@loader_path/").is_some_and(|l| in_lib && DYLIBS.contains(&l));
        if lib.starts_with("/usr/lib/") || lib.starts_with("/System/Library/") || bundled
            || (name == "krun-bridge" && lib == "@rpath/libkrun.dylib") {
            continue;
        }
        return Err(format!("{name}: unbundled dependency {lib}"));
    }
    Ok(libs)
}

fn verify_links(root: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    let bins = ["litevm", "sandbox", "krun-bridge", "mke2fs"].map(|n| root.join("target/release").join(n));
    let mut evidence = BTreeMap::new();
    for path in bins.into_iter().chain(DYLIBS.map(|n| root.join("out/lib").join(n))) {
        let libs = check_links(&path, &capture(Command::new("otool").arg("-L").arg(&path))?)?;
        evidence.insert(path.file_name().unwrap().to_string_lossy().into_owned(), libs);
    }
    Ok(evidence)
}

#[derive(Serialize)]
struct Notice {
    name: String,
    version: String,
    license: serde_json::Value,
    files: Vec<String>,
}

fn cargo_notices(dest: &Path) -> Result<()> {
    let metadata: serde_json::Value = serde_json::from_str(&capture(
        Command::new("cargo").args(["metadata", "--locked", "--format-version=1"]),
    )?).map_err(|e| format!("cargo metadata: {e}"))?;
    let mut records = Vec::new();
    for pkg in metadata["packages"].as_array().into_iter().flatten() {
        if pkg["source"].is_null() {
            continue;
        }
        let (name, version) = (pkg["name"].as_str().unwrap_or_default(), pkg["version"].as_str().unwrap_or_default());
        let src = Path::new(pkg["manifest_path"].as_str().unwrap_or_default()).parent().unwrap();
        let folder = dest.join(format!("{name}-{version}"));
        fs::create_dir_all(dest).at(dest)?;
        fs::create_dir(&folder).at(&folder)?;
        let mut paths = Vec::new();
        files_under(src, &mut paths)?;
        let mut files = Vec::new();
        for path in paths {
            let upper = path.file_name().unwrap().to_string_lossy().to_uppercase();
            if !["LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE"].iter().any(|p| upper.starts_with(p)) {
                continue;
            }
            let rel = path.strip_prefix(src).unwrap();
            let to = folder.join(rel);
            fs::create_dir_all(to.parent().unwrap()).at(&to)?;
            copy_bytes(&path, &to)?;
            files.push(rel.to_string_lossy().into_owned());
        }
        files.sort();
        records.push(Notice { name: name.into(), version: version.into(), license: pkg["license"].clone(), files });
    }
    let index = dest.join("index.json");
    fs::write(&index, serde_json::to_string_pretty(&records).unwrap() + "\n").at(&index)
}

fn seconds(from: Instant, to: Instant) -> f64 {
    ((to - from).as_secs_f64() * 100.0).round() / 100.0
}

pub fn build(m: &Manifest, root: &Path, cache: &Path, cargo_home: &Path) -> Result<()> {
    if env::consts::OS != "macos" || env::consts::ARCH != "aarch64" {
        return Err("requires Apple Silicon macOS".into());
    }
    if !capture(Command::new("rustc").arg("-Vv"))?.split_whitespace().any(|w| w == m.rustc_commit) {
        return Err("requires rustc 1.93.0 from the official Rust distribution".into());
    }
    if capture(Command::new("xcrun").args(["--sdk", "macosx", "--show-sdk-version"]))? != m.sdk_version
        || capture(Command::new("xcodebuild").arg("-version"))?.lines().last() != Some(&format!("Build version {}", m.xcode_build)) {
        return Err(format!("requires Xcode build {} with macOS SDK {}", m.xcode_build, m.sdk_version));
    }
    if Path::new("out").exists() || Path::new("target").exists() {
        return Err("build requires a fresh checkout with no out/ or target/".into());
    }
    if env::var_os("CARGO_TARGET_DIR").is_some_and(|v| !v.is_empty()) {
        return Err("unset CARGO_TARGET_DIR for the checkout-relative runtime layout".into());
    }
    let start = Instant::now();
    fs::create_dir_all(cache).at(cache)?;
    let cache = &fs::canonicalize(cache).at(cache)?;
    for source in m.archives.values().chain(m.builder_sources.values()) {
        source_file(source, cache, Some(&curl))?;
    }
    run(Command::new("docker").args(["pull", "--platform", "linux/arm64", &m.guest_image]))?;
    let rust = |cmd: &mut Command| -> Result<()> {
        run(cmd.env("RUSTC_WRAPPER", root.join("release/rustc.sh")).env("LITEVM_SRC", root)
            .env("LITEVM_CARGO_HOME", cargo_home).env("LITEVM_CARGO_REAL", cargo_home))
    };
    run(Command::new("cargo").args(["fetch", "--locked"]))?;
    let fetched = Instant::now();
    let stage_dir = tempfile::Builder::new().prefix("tmp").rand_bytes(8).tempdir().at(env::temp_dir())?;
    let stage = stage_dir.path();
    unpack(&m.archives, &m.files, cache, stage)?;
    let out = Path::new("out");
    let image = &out.join("image");
    fs::create_dir_all(image).at(image)?;
    copy_dir(&stage.join("lib"), &out.join("lib"), |name| name.starts_with("ld-musl-"))?;
    copy_bytes(&stage.join("vmlinux-arm64"), &out.join("vmlinux-arm64"))?;
    let mut docker = Command::new("docker");
    docker.args(["run", "--rm", "--pull", "never", "--platform", "linux/arm64", "--network", "none", "--read-only",
        "--tmpfs", "/tmp:exec,size=650m"]);
    for name in BUILD_TOOLS {
        docker.arg("-v").arg(format!("{}:/inputs/{name}:ro", cache.join(name).display()));
    }
    let image_abs = fs::canonicalize(image).at(image)?;
    run(docker.arg("-v").arg(format!("{}/release/rootfs.sh:/build.sh:ro", root.display()))
        .arg("-v").arg(format!("{}:/output", image_abs.display())).args([&m.guest_image, "bash", "/build.sh"]))?;
    check(&image.join("rootfs.ext4"), &m.rootfs_sha256, None)?;
    fs::write(image.join("rootfs.ext4.sha256"), format!("{}\n", m.rootfs_sha256)).at(image)?;
    rust(Command::new("cargo").args(["build", "--release", "--frozen", "--bin", "litevm", "--bin", "sandbox"]))?;
    rust(Command::new("cargo").args(["build", "--release", "--frozen", "--target", "aarch64-unknown-linux-musl", "--bin", "guest"]))?;
    initrd::write(m, Some(stage))?;
    // Compress inside the pinned image so the initramfs bytes stay tied to its digest.
    initrd::compress(Command::new("docker").args(["run", "--rm", "-i", "--pull", "never", "--platform", "linux/arm64",
        "--network", "none", "--read-only", &m.guest_image, "gzip", "-n", "-9", "-c"]))?;
    let bins = &root.join("target/release");
    let bridge = &bins.join("krun-bridge");
    run(Command::new("rustc").args(["--edition=2021", "-O", "libkrun/bridge.rs", "-L"])
        .arg(format!("native={}/out/lib", root.display()))
        .args(["-C", "link-arg=-Wl,-rpath,@executable_path/../../out/lib", "-o"]).arg(bridge))?;
    run(Command::new("codesign").args(["--force", "-s", "-", "--entitlements", "libkrun/hv.plist"]).arg(bridge))?;
    run(Command::new("codesign").args(["--verify", "--strict"]).arg(bridge))?;
    run(Command::new("tar").arg("-xf").arg(cache.join("e2fsprogs-1.47.3.tar.gz")).arg("-C").arg(stage))?;
    let src = &stage.join("e2fsprogs-1.47.3");
    let conf = |cmd: &mut Command| -> Result<()> {
        run(cmd.current_dir(src).env("CFLAGS", "-O2 -g0").env("ZERO_AR_DATE", "1").env("SOURCE_DATE_EPOCH", "1736899200"))
    };
    conf(Command::new(src.join("configure")).args(["--disable-nls", "--without-libarchive", "--disable-fuse2fs"]))?;
    conf(Command::new("make").args(["-s", "-j4", "libs"]))?;
    conf(Command::new("make").args(["-s", "-j4", "-C", "misc", "mke2fs"]))?;
    fs::copy(src.join("misc/mke2fs"), bins.join("mke2fs")).at(src.join("misc/mke2fs"))?;
    cargo_notices(&out.join("notices/cargo"))?;
    copy_dir(&root.join("release/notices"), &out.join("notices/upstream"), |_| false)?;
    copy_bytes(&src.join("NOTICE"), &out.join("notices/e2fsprogs-NOTICE"))?;
    let rust_docs = PathBuf::from(capture(Command::new("rustc").args(["--print", "sysroot"]))?).join("share/doc/rust");
    copy_bytes(&rust_docs.join("COPYRIGHT-library.html"), &out.join("notices/Rust-library.html"))?;
    let links = verify_links(root)?;
    run(Command::new(bins.join("litevm")).arg("prepare").arg("--images").arg(image))?;
    let mut artifacts: Vec<PathBuf> = ["litevm", "sandbox", "krun-bridge", "mke2fs"].map(|n| bins.join(n)).into();
    for entry in fs::read_dir(out.join("lib")).at(out.join("lib"))? {
        artifacts.push(entry.at(out.join("lib"))?.path());
    }
    artifacts.extend(["vmlinux-arm64", "initrd.gz", "initrd.cpio", "image/rootfs.ext4", "image/debian-packages.tsv"].map(|n| out.join(n)));
    artifacts.push("target/aarch64-unknown-linux-musl/release/guest".into());
    let mut digests = BTreeMap::new();
    for path in &artifacts {
        let real = fs::canonicalize(path).at(path)?;
        digests.insert(real.strip_prefix(root).unwrap_or(&real).to_string_lossy().into_owned(), digest(path)?);
    }
    let receipt = serde_json::json!({
        "source": capture(Command::new("git").args(["rev-parse", "HEAD"]))?,
        "inputs_sha256": digest(&root.join("release/inputs.json"))?,
        "acquisition_seconds": seconds(start, fetched),
        "build_seconds": seconds(fetched, Instant::now()),
        "rustc": capture(Command::new("rustc").arg("-Vv"))?,
        "sdk": m.sdk_version,
        "macos": capture(&mut Command::new("sw_vers"))?,
        "clang": capture(Command::new("xcrun").args(["clang", "--version"]))?,
        "docker": capture(Command::new("docker").args(["version", "--format", "{{.Server.Version}}"]))?,
        "dependencies": links,
        "artifacts": digests,
    });
    let manifest = out.join("build-manifest.json");
    fs::write(&manifest, serde_json::to_string_pretty(&receipt).unwrap() + "\n").at(&manifest)
}
