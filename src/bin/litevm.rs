#[path = "litevm/jobs.rs"]
mod jobs;
#[path = "litevm/replay.rs"]
mod replay;
#[path = "litevm/store.rs"]
mod store;
#[path = "litevm/workspace.rs"]
mod workspace;

use litevm::{
    args_blob, read_frame, read_number, write_frame, DEADLINE_PREFIX, LIMIT, MORE_OUTPUT,
    UPLOAD_PREFIX,
};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    sync::{
        atomic::{AtomicI32, Ordering},
        OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

const HELPER_TIMEOUT: Duration = Duration::from_secs(180);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_JOB_TIMEOUT_SECS: i64 = 2_147_483;
const UPLOAD_CHUNK_BYTES: usize = 48 * 1024;
const RAW_UPLOAD_CHUNK_BYTES: usize = 4 * 1024 * 1024;

static SIGNAL_RECEIVED: AtomicI32 = AtomicI32::new(0);

extern "C" fn handle_termination_signal(sig: libc::c_int) {
    let _ = SIGNAL_RECEIVED.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_termination_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        // Leave SA_RESTART unset so blocking I/O wakes promptly on SIGINT/SIGTERM.
        action.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());

        // Match Python/POSIX: preserve SIG_IGN for SIGINT if the parent ignored it.
        let mut old_int: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGINT, std::ptr::null(), &mut old_int) == 0
            && old_int.sa_sigaction != libc::SIG_IGN
        {
            libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        }
    }
}

fn signal_exit_opt() -> Option<CliExit> {
    match SIGNAL_RECEIVED.load(Ordering::SeqCst) {
        0 => None,
        libc::SIGTERM => Some(CliExit::Code(143)),
        sig => Some(CliExit::Signal(sig)),
    }
}

fn is_interrupted() -> bool {
    SIGNAL_RECEIVED.load(Ordering::SeqCst) != 0
}

fn check_interrupted() -> Result<(), CliExit> {
    if let Some(exit) = signal_exit_opt() {
        Err(exit)
    } else {
        Ok(())
    }
}

#[derive(Debug)]
enum CliExit {
    Code(i32),
    Signal(libc::c_int),
    Usage(String),
    Error(String),
}

impl From<io::Error> for CliExit {
    fn from(err: io::Error) -> Self {
        CliExit::Error(err.to_string())
    }
}

impl From<String> for CliExit {
    fn from(msg: String) -> Self {
        CliExit::Error(msg)
    }
}

impl From<serde_json::Error> for CliExit {
    fn from(err: serde_json::Error) -> Self {
        CliExit::Error(err.to_string())
    }
}

struct Layout {
    sandbox: PathBuf,
    default_seed: PathBuf,
    kernel: PathBuf,
    initrd: PathBuf,
    default_workspaces: PathBuf,
}

impl Layout {
    fn detect() -> Result<Self, CliExit> {
        let exe = fs::canonicalize(env::current_exe()?)?;
        let sandbox = exe.with_file_name("sandbox");
        let root = exe
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .ok_or_else(|| CliExit::Error("cannot determine repository root from executable path".into()))?
            .to_path_buf();
        // Installed versions live at PREFIX/lib/litevm/versions/VERSION.
        let installed = root.join("package.json").is_file()
            && root.parent().and_then(Path::file_name) == Some(OsStr::new("versions"));
        let default_workspaces = match root.ancestors().nth(4) {
            Some(prefix) if installed => prefix.join("share/litevm/workspaces"),
            _ => root.join("out/workspaces"),
        };
        Ok(Self {
            default_seed: root.join("out/litevm-seed"),
            kernel: root.join("out/vmlinux-arm64"),
            initrd: root.join("out/initrd.gz"),
            default_workspaces,
            sandbox,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PrepareOpts {
    images: PathBuf,
    seed: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct RunOpts {
    repo: PathBuf,
    rev: String,
    patch: PathBuf,
    timeout: i64,
    seed: PathBuf,
    command: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedAction {
    Help(&'static str),
    Prepare(PrepareOpts),
    Run(RunOpts),
    Replay(replay::Opts),
    Named(workspace::Named),
}

const TOP_HELP: &str = "\
usage: litevm [-h] [--version] {prepare,run,replay,trial,recover,job-start,job-run,job-status,job-logs,job-cancel,create,start,status,exec,stop,resume,fork,delete} ...

Run offline jobs and manage named Linux workspaces.

commands:
  prepare          import the locally prepared project image once
  run              run argv against a committed tree and return a verified patch
  replay           commit a returned patch in a fresh clone and rerun its check
  trial            check that an edit turns a failing guest check green, then replay it
  recover          reconcile a workspace or the entire store
  job-start        start a job and print its ID
  job-run          start a job and follow its output
  job-status       show job state and output counts
  job-logs         read retained stdout and stderr
  job-cancel       cancel the job and wait for its terminal state
  create           create a stopped workspace from the local seed
  start            boot a stopped workspace
  status           show workspace and running instance identity
  exec             run argv in the named guest
  stop             flush the disk and stop the guest
  resume           boot a fresh guest from the stopped disk
  fork             branch a stopped workspace under a new name
  delete           remove a stopped workspace
";

const PREPARE_HELP: &str = "\
usage: litevm prepare [-h] --images IMAGES [--seed SEED]

Import the locally prepared project image once.

options:
  -h, --help       show this help message and exit
  --images IMAGES  directory containing rootfs.ext4 and rootfs.ext4.sha256
  --seed SEED      destination seed directory (default: out/litevm-seed)
";

const RUN_HELP: &str = "\
usage: litevm run [-h] --repo REPO [--rev REV] --patch PATCH [--timeout TIMEOUT] [--seed SEED] [--] COMMAND [ARGS...]

Run argv against a committed tree and return a verified patch.

options:
  -h, --help         show this help message and exit
  --repo REPO        source Git repository path
  --rev REV          commit-ish to snapshot (default: HEAD)
  --patch PATCH      new host path for the verified patch
  --timeout TIMEOUT  guest deadline in seconds (default: 120)
  --seed SEED        prepared VM seed directory (default: out/litevm-seed)
";

fn os_to_utf8(arg: &OsStr, label: &str) -> Result<String, CliExit> {
    arg.to_str()
        .map(str::to_owned)
        .ok_or_else(|| CliExit::Usage(format!("{label} must be valid UTF-8")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptKind {
    Help,
    Version,
    Value,
    Flag,
}

#[derive(Clone, Copy, Debug)]
struct OptDef {
    long: &'static str,
    short: Option<&'static str>,
    kind: OptKind,
}

const TOP_OPTS: &[OptDef] = &[
    OptDef {
        long: "--help",
        short: Some("-h"),
        kind: OptKind::Help,
    },
    OptDef {
        long: "--version",
        short: None,
        kind: OptKind::Version,
    },
];

const VERSION: &str = concat!("litevm ", env!("CARGO_PKG_VERSION"), "\n");

const PREPARE_OPTS: &[OptDef] = &[
    OptDef {
        long: "--help",
        short: Some("-h"),
        kind: OptKind::Help,
    },
    OptDef {
        long: "--images",
        short: None,
        kind: OptKind::Value,
    },
    OptDef {
        long: "--seed",
        short: None,
        kind: OptKind::Value,
    },
];

const RUN_OPTS: &[OptDef] = &[
    OptDef {
        long: "--help",
        short: Some("-h"),
        kind: OptKind::Help,
    },
    OptDef {
        long: "--repo",
        short: None,
        kind: OptKind::Value,
    },
    OptDef {
        long: "--rev",
        short: None,
        kind: OptKind::Value,
    },
    OptDef {
        long: "--patch",
        short: None,
        kind: OptKind::Value,
    },
    OptDef {
        long: "--timeout",
        short: None,
        kind: OptKind::Value,
    },
    OptDef {
        long: "--seed",
        short: None,
        kind: OptKind::Value,
    },
];

enum TokenClass {
    Arg,
    DoubleDash,
    Option {
        opt: &'static OptDef,
        explicit: Option<OsString>,
    },
    Ambiguous {
        matches: Vec<&'static str>,
    },
    UnknownOption,
}

/// Match CPython `argparse.ArgumentParser._parse_optional` / `_get_option_tuples`.
fn classify_token(arg: &OsStr, opts: &'static [OptDef]) -> TokenClass {
    let bytes = arg.as_encoded_bytes();
    if bytes.is_empty() || bytes[0] != b'-' || bytes == b"-" {
        return TokenClass::Arg;
    }
    if bytes == b"--" {
        return TokenClass::DoubleDash;
    }

    let (prefix_bytes, explicit) = match bytes.iter().position(|&b| b == b'=') {
        Some(eq) => {
            // SAFETY: eq is at an ASCII '=' byte boundary within a valid OsStr encoding.
            let val =
                unsafe { OsStr::from_encoded_bytes_unchecked(&bytes[eq + 1..]) }.to_os_string();
            (&bytes[..eq], Some(val))
        }
        None => (bytes, None),
    };

    if explicit.is_none() {
        if let Ok(full) = std::str::from_utf8(bytes) {
            if let Some(opt) = opts
                .iter()
                .find(|opt| opt.long == full || opt.short == Some(full))
            {
                return TokenClass::Option {
                    opt,
                    explicit: None,
                };
            }
        }
    } else if let Ok(prefix) = std::str::from_utf8(prefix_bytes) {
        if let Some(opt) = opts
            .iter()
            .find(|opt| opt.long == prefix || opt.short == Some(prefix))
        {
            return TokenClass::Option { opt, explicit };
        }
    }

    if bytes.starts_with(b"--") {
        if let Ok(prefix) = std::str::from_utf8(prefix_bytes) {
            let matched: Vec<&'static OptDef> = opts
                .iter()
                .filter(|opt| opt.long.starts_with(prefix))
                .collect();
            match matched.len() {
                1 => {
                    return TokenClass::Option {
                        opt: matched[0],
                        explicit,
                    };
                }
                n if n > 1 => {
                    return TokenClass::Ambiguous {
                        matches: matched.into_iter().map(|opt| opt.long).collect(),
                    };
                }
                _ => {}
            }
        }
    } else if bytes.len() >= 2 {
        for opt in opts {
            if let Some(short) = opt.short {
                if bytes.starts_with(short.as_bytes()) {
                    return TokenClass::Option {
                        opt,
                        explicit: None,
                    };
                }
            }
        }
    }

    // CPython treats negative-number tokens (`^-\.?\d`, with Unicode decimal `\d`) and tokens with spaces as positional values.
    let looks_like_negative_number = std::str::from_utf8(bytes).ok().is_some_and(|s| {
        let mut chars = s.chars();
        match (chars.next(), chars.next()) {
            (Some('-'), Some(c)) if unicode_decimal_digit(c).is_some() => true,
            (Some('-'), Some('.')) => chars.next().and_then(unicode_decimal_digit).is_some(),
            _ => false,
        }
    });
    if looks_like_negative_number || bytes.contains(&b' ') {
        return TokenClass::Arg;
    }

    TokenClass::UnknownOption
}

fn format_extras(extras: &[OsString]) -> String {
    extras
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

fn path_from_argparse_arg(val: OsString) -> PathBuf {
    if val.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(val)
    }
}

fn take_opt_value(
    args: &[OsString],
    idx: &mut usize,
    explicit: Option<OsString>,
    flag: &str,
    opts: &'static [OptDef],
    prog: &str,
) -> Result<OsString, CliExit> {
    if let Some(val) = explicit {
        return Ok(val);
    }
    if let Some(next) = args.get(*idx + 1) {
        if matches!(classify_token(next, opts), TokenClass::Arg) {
            *idx += 1;
            return Ok(next.clone());
        }
    }
    Err(CliExit::Usage(format!(
        "{prog}: error: argument {flag}: expected one argument"
    )))
}

/// Unicode 16.0 General Category `Nd` (Decimal_Number) zero code points.
/// Every `Nd` script in Unicode is a contiguous block of 10 code points (0..=9),
/// matching CPython's `Py_UNICODE_TODECIMAL` / base-10 `int()` digit decoding.
const UNICODE_DECIMAL_ZERO_CODEPOINTS: &[u32] = &[
    0x0030,  // ASCII
    0x0660,  // Arabic-Indic
    0x06F0,  // Extended Arabic-Indic
    0x07C0,  // NKo
    0x0966,  // Devanagari
    0x09E6,  // Bengali
    0x0A66,  // Gurmukhi
    0x0AE6,  // Gujarati
    0x0B66,  // Oriya
    0x0BE6,  // Tamil
    0x0C66,  // Telugu
    0x0CE6,  // Kannada
    0x0D66,  // Malayalam
    0x0DE6,  // Sinhala Lith
    0x0E50,  // Thai
    0x0ED0,  // Lao
    0x0F20,  // Tibetan
    0x1040,  // Myanmar
    0x1090,  // Myanmar Shan
    0x17E0,  // Khmer
    0x1810,  // Mongolian
    0x1946,  // Limbu
    0x19D0,  // New Tai Lue
    0x1A80,  // Tai Tham Hora
    0x1A90,  // Tai Tham Tham
    0x1B50,  // Balinese
    0x1BB0,  // Sundanese
    0x1C40,  // Lepcha
    0x1C50,  // Ol Chiki
    0xA620,  // Vai
    0xA8D0,  // Saurashtra
    0xA900,  // Kayah Li
    0xA9D0,  // Javanese
    0xA9F0,  // Myanmar Tai Laing
    0xAA50,  // Cham
    0xABF0,  // Meetei Mayek
    0xFF10,  // Fullwidth
    0x104A0, // Osmanya
    0x10D30, // Hanifi Rohingya
    0x10D40, // Garay
    0x11066, // Brahmi
    0x110F0, // Sora Sompeng
    0x11136, // Chakma
    0x111D0, // Sharada
    0x112F0, // Khudawadi
    0x11450, // Newa
    0x114D0, // Tirhuta
    0x11650, // Modi
    0x116C0, // Takri
    0x116D0, // Myanmar Pao Karen
    0x116DA, // Myanmar Eastern Pwo Karen
    0x11730, // Ahom
    0x118E0, // Warang Citi
    0x11950, // Dives Akuru
    0x11BF0, // Sunuwar
    0x11C50, // Bhaiksuki
    0x11D50, // Masaram Gondi
    0x11DA0, // Gunjala Gondi
    0x11F50, // Kawi
    0x16130, // Gurung Khema
    0x16A60, // Mro
    0x16AC0, // Tangsa
    0x16B50, // Pahawh Hmong
    0x16D70, // Kirat Rai
    0x1CCF0, // Outlined
    0x1D7CE, // Mathematical Bold
    0x1D7D8, // Mathematical Double-Struck
    0x1D7E2, // Mathematical Sans-Serif
    0x1D7EC, // Mathematical Sans-Serif Bold
    0x1D7F6, // Mathematical Monospace
    0x1E140, // Nyiakeng Puachue Hmong
    0x1E2F0, // Wancho
    0x1E4F0, // Nag Mundari
    0x1E5F1, // Ol Onal
    0x1E950, // Adlam
    0x1FBF0, // Segmented
];

const PYTHON_INT_MAX_STR_DIGITS: usize = 4300;

fn unicode_decimal_digit(ch: char) -> Option<u8> {
    if ch.is_ascii_digit() {
        return Some((ch as u8) - b'0');
    }
    let cp = ch as u32;
    if cp < 0x0660 {
        return None;
    }
    let idx = UNICODE_DECIMAL_ZERO_CODEPOINTS.partition_point(|&start| start <= cp);
    if idx == 0 {
        return None;
    }
    let diff = cp - UNICODE_DECIMAL_ZERO_CODEPOINTS[idx - 1];
    if diff < 10 {
        Some(diff as u8)
    } else {
        None
    }
}

/// Match CPython base-10 `int(s)` syntax: leading/trailing Unicode whitespace,
/// optional ASCII sign, Unicode decimal digits (`Nd`), and single `_` digit separators.
/// Valid integers that exceed `i64` range (within CPython's 4300-digit limit) saturate
/// to `i64::MIN`/`i64::MAX` so `cmd_run` reports them as out-of-range (exit 1) rather
/// than an argparse invalid-int error (exit 2).
fn parse_timeout_int(raw: &str) -> Result<i64, CliExit> {
    let invalid = || {
        CliExit::Usage(format!(
            "litevm run: error: argument --timeout: invalid int value: '{raw}'"
        ))
    };
    let trimmed = raw.trim();
    let (neg, rest) = if let Some(after) = trimmed.strip_prefix('-') {
        (true, after)
    } else if let Some(after) = trimmed.strip_prefix('+') {
        (false, after)
    } else {
        (false, trimmed)
    };
    if rest.is_empty() {
        return Err(invalid());
    }

    let mut acc: i64 = 0;
    let mut overflowed = false;
    let mut digit_count: usize = 0;
    let mut prev_underscore = false;

    for ch in rest.chars() {
        if ch == '_' {
            if digit_count == 0 || prev_underscore {
                return Err(invalid());
            }
            prev_underscore = true;
            continue;
        }
        let Some(d) = unicode_decimal_digit(ch) else {
            return Err(invalid());
        };
        prev_underscore = false;
        digit_count += 1;
        if digit_count > PYTHON_INT_MAX_STR_DIGITS {
            return Err(invalid());
        }
        if !overflowed {
            if let Some(next) = acc.checked_mul(10).and_then(|v| v.checked_add(d as i64)) {
                acc = next;
            } else {
                overflowed = true;
                acc = i64::MAX;
            }
        }
    }

    if digit_count == 0 || prev_underscore {
        return Err(invalid());
    }

    Ok(if neg {
        if overflowed {
            i64::MIN
        } else {
            -acc
        }
    } else {
        acc
    })
}

fn parse_cli(args: &[OsString], default_seed: &Path) -> Result<ParsedAction, CliExit> {
    let mut extras: Vec<OsString> = Vec::new();
    let mut after_double_dash = false;
    let mut op_idx: Option<usize> = None;

    for (idx, arg) in args.iter().enumerate() {
        if after_double_dash {
            op_idx = Some(idx);
            break;
        }
        match classify_token(arg, TOP_OPTS) {
            TokenClass::DoubleDash => {
                after_double_dash = true;
            }
            TokenClass::Option { opt, explicit } => {
                let (name, text) = match opt.kind {
                    OptKind::Version => ("--version", VERSION),
                    _ => ("-h/--help", TOP_HELP),
                };
                if let Some(val) = explicit {
                    return Err(CliExit::Usage(format!(
                        "litevm: error: argument {name}: ignored explicit argument '{}'",
                        val.to_string_lossy()
                    )));
                }
                return Ok(ParsedAction::Help(text));
            }
            TokenClass::Ambiguous { matches } => {
                return Err(CliExit::Usage(format!(
                    "litevm: error: ambiguous option: {} could match {}",
                    arg.to_string_lossy(),
                    matches.join(", ")
                )));
            }
            TokenClass::UnknownOption => {
                extras.push(arg.clone());
            }
            TokenClass::Arg => {
                op_idx = Some(idx);
                break;
            }
        }
    }

    let Some(op_idx) = op_idx else {
        return Err(CliExit::Usage(
            "usage: litevm [-h] [--version] {prepare,run,...} ...\nlitevm: error: the following arguments are required: op"
                .into(),
        ));
    };

    let verb = args[op_idx].to_string_lossy();
    let rest = &args[op_idx + 1..];

    if verb == "prepare" {
        let parsed = parse_prepare(rest, default_seed)?;
        if matches!(parsed, ParsedAction::Help(_)) {
            return Ok(parsed);
        }
        if !extras.is_empty() {
            return Err(CliExit::Usage(format!(
                "litevm: error: unrecognized arguments: {}",
                format_extras(&extras)
            )));
        }
        return Ok(parsed);
    }
    if verb == "run" {
        let parsed = parse_run(rest, default_seed)?;
        if matches!(parsed, ParsedAction::Help(_)) {
            return Ok(parsed);
        }
        if !extras.is_empty() {
            return Err(CliExit::Usage(format!(
                "litevm: error: unrecognized arguments: {}",
                format_extras(&extras)
            )));
        }
        return Ok(parsed);
    }
    let named = match workspace::parse(&verb, rest, default_seed)? {
        Some(parsed) => Some(parsed),
        None => replay::parse(&verb, rest, default_seed)?,
    };
    if let Some(parsed) = named {
        if !matches!(parsed, ParsedAction::Help(_)) && !extras.is_empty() {
            return Err(CliExit::Usage(format!(
                "litevm: error: unrecognized arguments: {}",
                format_extras(&extras)
            )));
        }
        return Ok(parsed);
    }
    Err(CliExit::Usage(format!(
        "litevm: error: argument op: invalid choice: '{verb}' (choose from 'prepare', 'run', ...)"
    )))
}

fn parse_prepare(args: &[OsString], default_seed: &Path) -> Result<ParsedAction, CliExit> {
    let mut images: Option<PathBuf> = None;
    let mut seed = default_seed.to_path_buf();
    let mut extras: Vec<OsString> = Vec::new();
    let mut idx = 0;

    while idx < args.len() {
        let arg = &args[idx];
        match classify_token(arg, PREPARE_OPTS) {
            TokenClass::DoubleDash => {
                // `prepare` has no positionals, so `--` and trailing args remain unrecognized.
                extras.extend_from_slice(&args[idx..]);
                break;
            }
            TokenClass::Option { opt, explicit } => match opt.kind {
                OptKind::Help => {
                    if let Some(val) = explicit {
                        return Err(CliExit::Usage(format!(
                            "litevm prepare: error: argument -h/--help: ignored explicit argument '{}'",
                            val.to_string_lossy()
                        )));
                    }
                    return Ok(ParsedAction::Help(PREPARE_HELP));
                }
                OptKind::Value => {
                    let val = take_opt_value(
                        args,
                        &mut idx,
                        explicit,
                        opt.long,
                        PREPARE_OPTS,
                        "litevm prepare",
                    )?;
                    match opt.long {
                        "--images" => images = Some(path_from_argparse_arg(val)),
                        "--seed" => seed = path_from_argparse_arg(val),
                        _ => unreachable!(),
                    }
                }
                OptKind::Flag | OptKind::Version => unreachable!("no flag or version options"),
            },
            TokenClass::Ambiguous { matches } => {
                return Err(CliExit::Usage(format!(
                    "litevm prepare: error: ambiguous option: {} could match {}",
                    arg.to_string_lossy(),
                    matches.join(", ")
                )));
            }
            TokenClass::UnknownOption | TokenClass::Arg => {
                extras.push(arg.clone());
            }
        }
        idx += 1;
    }

    let images = images.ok_or_else(|| {
        CliExit::Usage("litevm prepare: error: the following arguments are required: --images".into())
    })?;
    if !extras.is_empty() {
        return Err(CliExit::Usage(format!(
            "litevm: error: unrecognized arguments: {}",
            format_extras(&extras)
        )));
    }
    Ok(ParsedAction::Prepare(PrepareOpts { images, seed }))
}

fn parse_run(args: &[OsString], default_seed: &Path) -> Result<ParsedAction, CliExit> {
    let mut repo: Option<PathBuf> = None;
    let mut rev = String::from("HEAD");
    let mut patch: Option<PathBuf> = None;
    let mut timeout: i64 = 120;
    let mut seed = default_seed.to_path_buf();
    let mut raw_command: Vec<OsString> = Vec::new();
    let mut extras: Vec<OsString> = Vec::new();

    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        match classify_token(arg, RUN_OPTS) {
            TokenClass::DoubleDash | TokenClass::Arg => {
                // Match argparse REMAINDER: `--` or first positional starts the guest command verbatim.
                raw_command.extend_from_slice(&args[idx..]);
                break;
            }
            TokenClass::Option { opt, explicit } => match opt.kind {
                OptKind::Help => {
                    if let Some(val) = explicit {
                        return Err(CliExit::Usage(format!(
                            "litevm run: error: argument -h/--help: ignored explicit argument '{}'",
                            val.to_string_lossy()
                        )));
                    }
                    return Ok(ParsedAction::Help(RUN_HELP));
                }
                OptKind::Value => {
                    let val = take_opt_value(
                        args,
                        &mut idx,
                        explicit,
                        opt.long,
                        RUN_OPTS,
                        "litevm run",
                    )?;
                    match opt.long {
                        "--repo" => repo = Some(path_from_argparse_arg(val)),
                        "--rev" => rev = os_to_utf8(&val, "--rev")?,
                        "--patch" => patch = Some(path_from_argparse_arg(val)),
                        "--timeout" => {
                            let s = os_to_utf8(&val, "--timeout")?;
                            timeout = parse_timeout_int(&s)?;
                        }
                        "--seed" => seed = path_from_argparse_arg(val),
                        _ => unreachable!(),
                    }
                }
                OptKind::Flag | OptKind::Version => unreachable!("no flag or version options"),
            },
            TokenClass::Ambiguous { matches } => {
                return Err(CliExit::Usage(format!(
                    "litevm run: error: ambiguous option: {} could match {}",
                    arg.to_string_lossy(),
                    matches.join(", ")
                )));
            }
            TokenClass::UnknownOption => {
                extras.push(arg.clone());
            }
        }
        idx += 1;
    }

    let mut missing = Vec::new();
    if repo.is_none() {
        missing.push("--repo");
    }
    if patch.is_none() {
        missing.push("--patch");
    }
    if !missing.is_empty() {
        return Err(CliExit::Usage(format!(
            "litevm run: error: the following arguments are required: {}",
            missing.join(", ")
        )));
    }
    if !extras.is_empty() {
        return Err(CliExit::Usage(format!(
            "litevm: error: unrecognized arguments: {}",
            format_extras(&extras)
        )));
    }

    let slice = if raw_command.first().is_some_and(|a| a == "--") {
        &raw_command[1..]
    } else {
        &raw_command[..]
    };
    let mut command = Vec::with_capacity(slice.len());
    for item in slice {
        let s = os_to_utf8(item, "command argument")?;
        if s.contains('\0') {
            return Err(CliExit::Error("guest command arguments cannot contain NUL bytes".into()));
        }
        command.push(s);
    }

    Ok(ParsedAction::Run(RunOpts {
        repo: repo.unwrap(),
        rev,
        patch: patch.unwrap(),
        timeout,
        seed,
        command,
    }))
}

fn path_str(path: &Path) -> Result<&str, CliExit> {
    path.to_str()
        .ok_or_else(|| CliExit::Error(format!("non-UTF-8 path: {}", path.display())))
}

/// Match Python `Path.absolute()` without dereferencing symlinks.
fn make_absolute(path: &Path) -> io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        if comp != Component::CurDir {
            normalized.push(comp);
        }
    }
    Ok(normalized)
}

fn is_sha1_hex(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn wait_child_poll(
    child: &mut Child,
    deadline: Instant,
    label: &str,
) -> Result<std::process::ExitStatus, CliExit> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(sig_exit) = signal_exit_opt() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(sig_exit);
        }
        if let Some(status) = child.try_wait()? {
            if let Some(sig_exit) = signal_exit_opt() {
                return Err(sig_exit);
            }
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CliExit::Error(format!("{label} timed out")));
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

#[cfg(target_os = "macos")]
fn wait_child(child: &mut Child, timeout: Duration, label: &str) -> Result<std::process::ExitStatus, CliExit> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let deadline = Instant::now() + timeout;
    if let Some(sig_exit) = signal_exit_opt() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(sig_exit);
    }
    if let Some(status) = child.try_wait()? {
        if let Some(sig_exit) = signal_exit_opt() {
            return Err(sig_exit);
        }
        return Ok(status);
    }
    let kq_raw = unsafe { libc::kqueue() };
    if kq_raw < 0 {
        return wait_child_poll(child, deadline, label);
    }
    let kq = unsafe { OwnedFd::from_raw_fd(kq_raw) };
    let change = libc::kevent {
        ident: child.id() as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let mut registered = false;
    loop {
        if let Some(sig_exit) = signal_exit_opt() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(sig_exit);
        }
        if let Some(status) = child.try_wait()? {
            if let Some(sig_exit) = signal_exit_opt() {
                return Err(sig_exit);
            }
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CliExit::Error(format!("{label} timed out")));
        }
        let rem = (deadline - now).min(Duration::from_millis(200));
        let ts = libc::timespec {
            tv_sec: rem.as_secs() as libc::time_t,
            tv_nsec: rem.subsec_nanos() as libc::c_long,
        };
        let mut out: libc::kevent = unsafe { std::mem::zeroed() };
        let (changelist, nchanges) = if registered {
            (std::ptr::null(), 0)
        } else {
            (&change as *const libc::kevent, 1)
        };
        let n = unsafe { libc::kevent(kq.as_raw_fd(), changelist, nchanges, &mut out, 1, &ts) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::ESRCH) {
                let status = child.wait()?;
                if let Some(sig_exit) = signal_exit_opt() {
                    return Err(sig_exit);
                }
                return Ok(status);
            }
            return wait_child_poll(child, deadline, label);
        }
        if n == 0 {
            registered = true;
            continue;
        }
        if (out.flags & libc::EV_ERROR) != 0 {
            if out.data == libc::ESRCH as isize {
                let status = child.wait()?;
                if let Some(sig_exit) = signal_exit_opt() {
                    return Err(sig_exit);
                }
                return Ok(status);
            }
            return wait_child_poll(child, deadline, label);
        }
        let status = child.wait()?;
        if let Some(sig_exit) = signal_exit_opt() {
            return Err(sig_exit);
        }
        return Ok(status);
    }
}

#[cfg(not(target_os = "macos"))]
fn wait_child(child: &mut Child, timeout: Duration, label: &str) -> Result<std::process::ExitStatus, CliExit> {
    wait_child_poll(child, Instant::now() + timeout, label)
}

fn run_checked(
    mut cmd: Command,
    label: &str,
    stdin_data: Option<&[u8]>,
    capture_stdout: bool,
    timeout: Duration,
) -> Result<Vec<u8>, CliExit> {
    check_interrupted()?;
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    }
    if capture_stdout {
        cmd.stdout(Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|e| CliExit::Error(format!("{label}: {e}")))?;

    let mut child_stdin = child.stdin.take();
    let mut child_stdout = child.stdout.take();

    let (status, out) = thread::scope(|scope| -> Result<(std::process::ExitStatus, Vec<u8>), CliExit> {
        let writer = stdin_data.map(|bytes| {
            let mut pipe = child_stdin.take().expect("piped stdin");
            scope.spawn(move || {
                let _ = pipe.write_all(bytes);
                let _ = pipe.flush();
                drop(pipe);
            })
        });
        let reader = child_stdout.take().map(|mut pipe| {
            scope.spawn(move || {
                let mut buf = Vec::new();
                let res = pipe.read_to_end(&mut buf);
                (res, buf)
            })
        });

        let status = wait_child(&mut child, timeout, label)?;
        if let Some(w) = writer {
            let _ = w.join();
        }
        let out = match reader {
            Some(r) => {
                let (res, buf) = r
                    .join()
                    .map_err(|_| CliExit::Error(format!("{label} stdout reader panicked")))?;
                res?;
                buf
            }
            None => Vec::new(),
        };
        Ok((status, out))
    })?;

    if !status.success() {
        let code = status.code().unwrap_or(1);
        return Err(CliExit::Error(format!("{label} failed with exit code {code}")));
    }
    Ok(out)
}

fn git_executable() -> &'static OsStr {
    static GIT_BIN: OnceLock<OsString> = OnceLock::new();
    GIT_BIN.get_or_init(|| {
        #[cfg(target_os = "macos")]
        {
            // On macOS, /usr/bin/git is an xcrun shim that adds ~5 ms per spawn.
            // Respect any custom `git` earlier on PATH; only bypass /usr/bin/git itself.
            let first_on_path = env::var_os("PATH").and_then(|paths| {
                env::split_paths(&paths).find_map(|dir| {
                    let cand = dir.join("git");
                    if cand.is_file()
                        && fs::metadata(&cand)
                            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
                    {
                        Some(cand)
                    } else {
                        None
                    }
                })
            });
            if first_on_path.as_deref() == Some(Path::new("/usr/bin/git")) {
                let mut candidates = Vec::new();
                if let Some(dev) = env::var_os("DEVELOPER_DIR") {
                    if !dev.is_empty() {
                        let dev_path = PathBuf::from(dev);
                        candidates.push(dev_path.join("usr/bin/git"));
                        candidates.push(dev_path.join("Contents/Developer/usr/bin/git"));
                    }
                }
                if let Ok(selected) = fs::canonicalize("/var/db/xcode_select_link") {
                    candidates.push(selected.join("usr/bin/git"));
                    candidates.push(selected.join("Contents/Developer/usr/bin/git"));
                }
                candidates.push(PathBuf::from(
                    "/Library/Developer/CommandLineTools/usr/bin/git",
                ));
                candidates.push(PathBuf::from(
                    "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
                ));
                for cand in candidates {
                    if cand.is_file()
                        && fs::metadata(&cand)
                            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
                    {
                        return cand.into_os_string();
                    }
                }
            }
        }
        OsString::from("git")
    })
}

fn git_command(repo: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(git_executable());
    for (k, _) in env::vars_os() {
        if k.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("-C")
        .arg(repo)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args);
    cmd
}

fn local_git(
    repo: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    capture_stdout: bool,
) -> Result<Vec<u8>, CliExit> {
    let mut cmd = git_command(repo, args);
    if !capture_stdout {
        cmd.stdout(Stdio::null());
    }
    run_checked(cmd, "git", stdin_data, capture_stdout, HELPER_TIMEOUT)
}

fn local_git_to_file(
    repo: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    dest: &Path,
) -> Result<(), CliExit> {
    let file = File::create(dest)?;
    let mut cmd = git_command(repo, args);
    cmd.stdout(Stdio::from(file));
    run_checked(cmd, "git", stdin_data, false, HELPER_TIMEOUT)?;
    Ok(())
}

fn local_git_from_file(repo: &Path, args: &[&str], src: &Path) -> Result<(), CliExit> {
    let file = File::open(src)?;
    let mut cmd = git_command(repo, args);
    cmd.stdin(Stdio::from(file)).stdout(Stdio::null());
    run_checked(cmd, "git", None, false, HELPER_TIMEOUT)?;
    Ok(())
}

fn resolve_commit(repo: &Path, rev: &str) -> Result<String, CliExit> {
    let rev_commit = format!("{rev}^{{commit}}");
    let out = local_git(
        repo,
        &["rev-parse", "--verify", "--end-of-options", &rev_commit],
        None,
        true,
    )?;
    let commit = String::from_utf8(out)
        .map_err(|_| CliExit::Error("non-UTF-8 commit hash".into()))?
        .trim()
        .to_owned();
    Ok(commit)
}

fn resolve_commit_and_tree(repo: &Path, rev: &str) -> Result<(String, String), CliExit> {
    if rev == "HEAD" || is_sha1_hex(rev) {
        let rev_commit = format!("{rev}^{{commit}}");
        let out = local_git(
            repo,
            &[
                "log",
                "-1",
                "--no-walk",
                "--format=%H%n%T",
                "--end-of-options",
                &rev_commit,
                "--",
            ],
            None,
            true,
        )?;
        let text = String::from_utf8(out)
            .map_err(|_| CliExit::Error("this image supports SHA-1 Git repositories".into()))?;
        let mut lines = text.lines();
        if let (Some(c), Some(t), None) = (lines.next(), lines.next(), lines.next()) {
            let commit = c.trim().to_owned();
            let tree = t.trim().to_owned();
            if !is_sha1_hex(&tree) {
                return Err(CliExit::Error(
                    "this image supports SHA-1 Git repositories".into(),
                ));
            }
            return Ok((commit, tree));
        }
    }
    let commit = resolve_commit(repo, rev)?;
    let tree_raw = local_git(
        repo,
        &["rev-parse", &format!("{commit}^{{tree}}")],
        None,
        true,
    )?;
    let tree = String::from_utf8(tree_raw)
        .map_err(|_| CliExit::Error("this image supports SHA-1 Git repositories".into()))?
        .trim()
        .to_owned();
    if !is_sha1_hex(&tree) {
        return Err(CliExit::Error(
            "this image supports SHA-1 Git repositories".into(),
        ));
    }
    Ok((commit, tree))
}

fn prepare_review_repo(review: &Path, pack: &Path, tree: &str) -> Result<(), CliExit> {
    // Minimal bare SHA-1 Git directory populated strictly from the snapshotted tree pack.
    // Skips `git init` while keeping the object database isolated from other branches or
    // unreachable blobs in the source repository.
    fs::create_dir_all(review.join("objects/pack"))?;
    fs::create_dir_all(review.join("refs"))?;
    fs::write(review.join("HEAD"), b"ref: refs/heads/main\n")?;
    fs::write(
        review.join("config"),
        b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
    )?;
    local_git_from_file(review, &["index-pack", "--stdin"], pack)?;
    local_git(review, &["read-tree", tree], None, false)?;
    Ok(())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

struct DeadlineIo<'a> {
    stream: &'a mut UnixStream,
    read_deadline: Instant,
    write_deadline: Instant,
    label: &'static str,
}

impl<'a> DeadlineIo<'a> {
    fn new(
        stream: &'a mut UnixStream,
        read_timeout: Duration,
        write_timeout: Duration,
        label: &'static str,
    ) -> io::Result<Self> {
        // Set SO_RCVTIMEO and SO_SNDTIMEO once before peer closes; Darwin returns EINVAL after peer close.
        let read_step = read_timeout
            .min(Duration::from_millis(200))
            .max(Duration::from_millis(1));
        let write_step = write_timeout
            .min(Duration::from_millis(200))
            .max(Duration::from_millis(1));
        stream.set_read_timeout(Some(read_step))?;
        stream.set_write_timeout(Some(write_step))?;
        let now = Instant::now();
        Ok(Self {
            stream,
            read_deadline: now + read_timeout,
            write_deadline: now + write_timeout,
            label,
        })
    }
}

impl<'a> Read for DeadlineIo<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if is_interrupted() {
                return Err(io::Error::other("interrupted"));
            }
            if Instant::now() >= self.read_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{} timed out", self.label),
                ));
            }
            match self.stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl<'a> Write for DeadlineIo<'a> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            if is_interrupted() {
                return Err(io::Error::other("interrupted"));
            }
            if Instant::now() >= self.write_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{} timed out", self.label),
                ));
            }
            match self.stream.write(buf) {
                Ok(n) => return Ok(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        loop {
            if is_interrupted() {
                return Err(io::Error::other("interrupted"));
            }
            if Instant::now() >= self.write_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{} timed out", self.label),
                ));
            }
            match self.stream.flush() {
                Ok(()) => return Ok(()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn map_rpc_err(err: io::Error) -> CliExit {
    if let Some(sig_exit) = signal_exit_opt() {
        sig_exit
    } else {
        CliExit::Error(err.to_string())
    }
}

fn connect_unix(sock: &Path) -> Result<UnixStream, CliExit> {
    loop {
        check_interrupted()?;
        match UnixStream::connect(sock) {
            Ok(stream) => {
                if !litevm::peer_is_self(&stream) {
                    return Err(CliExit::Error("sandbox socket peer UID mismatch".into()));
                }
                return Ok(stream);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_rpc_err(e)),
        }
    }
}

fn connect_session(session: &VmSession, sock: &Path) -> Result<UnixStream, CliExit> {
    session.check_alive()?;
    connect_unix(sock)
}

fn guest_exec(
    session: &VmSession,
    sock: &Path,
    script: &str,
    params: &[&str],
    capture_stdout: bool,
) -> Result<Vec<u8>, CliExit> {
    check_interrupted()?;
    let mut cmd = Vec::with_capacity(4 + params.len());
    cmd.push("sh".to_owned());
    cmd.push("-ec".to_owned());
    cmd.push(script.to_owned());
    cmd.push("litevm".to_owned());
    for &p in params {
        cmd.push(p.to_owned());
    }

    let mut client = connect_session(session, sock)?;
    let mut rpc = DeadlineIo::new(&mut client, HELPER_TIMEOUT, HELPER_TIMEOUT, "sandbox")
        .map_err(map_rpc_err)?;
    write_frame(&mut rpc, &args_blob(&cmd)).map_err(map_rpc_err)?;

    let status = read_number(&mut rpc).map_err(|e| {
        if let Err(lease_err) = session.check_alive() {
            return lease_err;
        }
        map_rpc_err(e)
    })?;
    let out = read_frame(&mut rpc).map_err(|e| {
        if let Err(lease_err) = session.check_alive() {
            return lease_err;
        }
        map_rpc_err(e)
    })?;
    let err = read_frame(&mut rpc).map_err(|e| {
        if let Err(lease_err) = session.check_alive() {
            return lease_err;
        }
        map_rpc_err(e)
    })?;
    if !err.is_empty() {
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(&err);
        let _ = stderr.flush();
    }
    check_interrupted()?;
    session.check_alive()?;
    if status != 0 {
        return Err(CliExit::Error(format!(
            "sandbox failed with exit code {status}"
        )));
    }
    if capture_stdout {
        Ok(out)
    } else {
        Ok(Vec::new())
    }
}

fn guest_exec_timeout(
    session: &VmSession,
    sock: &Path,
    timeout_ms: &str,
    launch: &str,
    argv: &[String],
    host_timeout: Duration,
) -> Result<i32, CliExit> {
    check_interrupted()?;
    let mut cmd = Vec::with_capacity(5 + argv.len());
    cmd.push(timeout_ms.to_owned());
    cmd.push("sh".to_owned());
    cmd.push("-ec".to_owned());
    cmd.push(launch.to_owned());
    cmd.push("litevm".to_owned());
    cmd.extend(argv.iter().cloned());

    let mut request = DEADLINE_PREFIX.to_vec();
    request.extend(args_blob(&cmd));

    let mut client = connect_session(session, sock)?;
    let mut rpc = DeadlineIo::new(&mut client, host_timeout, HELPER_TIMEOUT, "sandbox")
        .map_err(map_rpc_err)?;
    write_frame(&mut rpc, &request).map_err(map_rpc_err)?;
    let mut stderr = io::stderr().lock();
    loop {
        check_interrupted()?;
        let status = read_number(&mut rpc).map_err(|e| {
            if let Err(lease_err) = session.check_alive() {
                return lease_err;
            }
            map_rpc_err(e)
        })?;
        let out = read_frame(&mut rpc).map_err(|e| {
            if let Err(lease_err) = session.check_alive() {
                return lease_err;
            }
            map_rpc_err(e)
        })?;
        let err = read_frame(&mut rpc).map_err(|e| {
            if let Err(lease_err) = session.check_alive() {
                return lease_err;
            }
            map_rpc_err(e)
        })?;
        if !out.is_empty() {
            let _ = stderr.write_all(&out);
        }
        if !err.is_empty() {
            let _ = stderr.write_all(&err);
        }
        let _ = stderr.flush();
        if status != MORE_OUTPUT {
            check_interrupted()?;
            session.check_alive()?;
            return Ok(status as i32);
        }
    }
}

struct MachineGuard {
    child: Child,
    stopped: bool,
}

impl MachineGuard {
    fn start(sandbox: &Path, disk: &Path, sock: &Path, ephemeral: bool) -> Result<Self, CliExit> {
        check_interrupted()?;
        let mut cmd = Command::new(sandbox);
        cmd.env_remove("LITEVM_POOL_OWNED")
            .arg("machine-start")
            .arg(disk)
            .arg(sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if ephemeral {
            cmd.env("LITEVM_EPHEMERAL", "1");
        }
        // Match Python `start_new_session=True` so Drop can kill the whole bridge process group.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = cmd.spawn().map_err(|e| CliExit::Error(format!("sandbox: {e}")))?;
        let mut guard = Self {
            child,
            stopped: false,
        };
        let deadline = Instant::now() + START_TIMEOUT;
        let mut pause = Duration::from_micros(500);
        while !sock.exists() {
            check_interrupted()?;
            if guard.child.try_wait()?.is_some() || Instant::now() >= deadline {
                check_interrupted()?;
                return Err(CliExit::Error("guest did not start".into()));
            }
            thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(5));
        }
        check_interrupted()?;
        Ok(guard)
    }
}

impl Drop for MachineGuard {
    fn drop(&mut self) {
        if !self.stopped {
            let pid = self.child.id() as libc::pid_t;
            if pid > 0 {
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                }
            }
            let _ = self.child.wait();
            if pid > 0 {
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if unsafe { libc::killpg(pid, 0) } == -1
                        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                    {
                        break;
                    }
                    thread::sleep(Duration::from_micros(500));
                }
            }
            self.stopped = true;
        }
    }
}

struct PoolLease {
    conn: UnixStream,
    sock: PathBuf,
    released: bool,
}

impl PoolLease {
    fn check_alive(&self) -> Result<(), CliExit> {
        use std::os::fd::AsRawFd;
        let fd = self.conn.as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(CliExit::Error("warm VM lease lost".into()));
            }
            if rc == 0 {
                return Ok(());
            }
            if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                return Err(CliExit::Error("warm VM lease lost".into()));
            }
            let mut byte = [0u8; 1];
            let n = unsafe {
                libc::recv(
                    fd,
                    byte.as_mut_ptr().cast(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if n == 0 {
                return Err(CliExit::Error("warm VM lease lost".into()));
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(());
                }
                return Err(CliExit::Error("warm VM lease lost".into()));
            }
            return Err(CliExit::Error("warm VM lease lost".into()));
        }
    }
}

impl Drop for PoolLease {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.conn.set_write_timeout(Some(Duration::from_secs(3)));
            let _ = self.conn.set_read_timeout(Some(Duration::from_secs(3)));
            if write_frame(&mut self.conn, b"release").is_ok() {
                let _ = read_frame(&mut self.conn);
            }
            self.released = true;
        }
    }
}

enum VmSession {
    Cold(#[allow(dead_code)] MachineGuard),
    Pooled(PoolLease),
}

impl VmSession {
    fn sock<'a>(&'a self, default_sock: &'a Path) -> &'a Path {
        match self {
            VmSession::Cold(_) => default_sock,
            VmSession::Pooled(lease) => &lease.sock,
        }
    }

    fn check_alive(&self) -> Result<(), CliExit> {
        match self {
            VmSession::Cold(_) => Ok(()),
            VmSession::Pooled(lease) => lease.check_alive(),
        }
    }
}

fn spawn_pool_daemon(sandbox: &Path, pool_dir: &Path, seed: &Path) {
    let mut cmd = Command::new(sandbox);
    cmd.env_remove("LITEVM_POOL_OWNED")
        .arg("pool-serve")
        .arg(pool_dir)
        .arg(seed)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let _ = cmd.spawn();
}

fn validate_claimed_vm_sock(pool_dir: &Path, vm_sock: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    if !vm_sock.is_absolute()
        || vm_sock.file_name() != Some(OsStr::new("s"))
        || vm_sock
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    let Some(vm_dir) = vm_sock.parent() else {
        return false;
    };
    if vm_dir.parent() != Some(pool_dir) {
        return false;
    }
    let Some(vm_name) = vm_dir.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if !vm_name.starts_with("v-") || vm_name.len() <= 2 {
        return false;
    }
    let uid = unsafe { libc::geteuid() };
    let Ok(dir_meta) = fs::symlink_metadata(vm_dir) else {
        return false;
    };
    if !dir_meta.is_dir()
        || dir_meta.uid() != uid
        || (dir_meta.permissions().mode() & 0o077) != 0
    {
        return false;
    }
    let Ok(sock_meta) = fs::symlink_metadata(vm_sock) else {
        return false;
    };
    sock_meta.file_type().is_socket() && sock_meta.uid() == uid
}

fn try_claim_warm_vm(sandbox: &Path, seed: &Path, work_sock: &Path) -> Option<PoolLease> {
    if env::var_os("LITEVM_POOL").as_deref() == Some(OsStr::new("0")) {
        return None;
    }
    let canon_seed = fs::canonicalize(seed).ok()?;
    let pool_dir = litevm::pool_dir_for(sandbox, &canon_seed)?;
    let uid = unsafe { libc::geteuid() };
    let parent = pool_dir.parent()?;
    let parent_meta = fs::symlink_metadata(parent).ok()?;
    if !parent_meta.is_dir()
        || parent_meta.uid() != uid
        || (parent_meta.permissions().mode() & 0o077) != 0
    {
        return None;
    }
    if let Ok(meta) = fs::symlink_metadata(&pool_dir) {
        if !meta.is_dir() || meta.uid() != uid || (meta.permissions().mode() & 0o077) != 0 {
            return None;
        }
    }
    let pool_sock = pool_dir.join("p.sock");
    let mut conn = match UnixStream::connect(&pool_sock) {
        Ok(s) => s,
        Err(_) => {
            spawn_pool_daemon(sandbox, &pool_dir, &canon_seed);
            return None;
        }
    };
    if !litevm::peer_is_self(&conn) {
        return None;
    }
    let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = conn.set_write_timeout(Some(Duration::from_millis(500)));
    if write_frame(&mut conn, b"claim").is_err() {
        return None;
    }
    let Ok(reply) = read_frame(&mut conn) else {
        return None;
    };
    let rest = reply.strip_prefix(b"ok\0")?;
    let sock_str = std::str::from_utf8(rest).ok()?;
    let vm_sock = PathBuf::from(sock_str);
    if !validate_claimed_vm_sock(&pool_dir, &vm_sock) {
        return None;
    }
    // Expose `work/socket` as a symlink so lifecycle/signal probes observe it consistently.
    let _ = std::os::unix::fs::symlink(&vm_sock, work_sock);
    Some(PoolLease {
        conn,
        sock: vm_sock,
        released: false,
    })
}

enum RawUpload {
    Done,
    Unsupported,
}

fn upload_pack_raw(session: &VmSession, sock: &Path, pack: &Path) -> Result<RawUpload, CliExit> {
    let mut file = File::open(pack)?;
    let max_payload = RAW_UPLOAD_CHUNK_BYTES.min(LIMIT - UPLOAD_PREFIX.len());
    let mut buf = vec![0u8; max_payload];
    let mut frame = Vec::with_capacity(UPLOAD_PREFIX.len() + max_payload);
    loop {
        check_interrupted()?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        frame.clear();
        frame.extend_from_slice(UPLOAD_PREFIX);
        frame.extend_from_slice(&buf[..n]);
        let mut client = connect_session(session, sock)?;
        let mut rpc = DeadlineIo::new(&mut client, HELPER_TIMEOUT, HELPER_TIMEOUT, "sandbox")
            .map_err(map_rpc_err)?;
        write_frame(&mut rpc, &frame).map_err(map_rpc_err)?;
        let status = read_number(&mut rpc).map_err(|e| {
            if let Err(lease_err) = session.check_alive() {
                return lease_err;
            }
            map_rpc_err(e)
        })?;
        let _out = read_frame(&mut rpc).map_err(|e| {
            if let Err(lease_err) = session.check_alive() {
                return lease_err;
            }
            map_rpc_err(e)
        })?;
        let err = read_frame(&mut rpc).map_err(|e| {
            if let Err(lease_err) = session.check_alive() {
                return lease_err;
            }
            map_rpc_err(e)
        })?;
        check_interrupted()?;
        session.check_alive()?;
        if status != 0 {
            // Only fall back to shell base64 upload when an older guest does not recognize
            // UPLOAD_PREFIX (exit 125 invalid argv / 127 command not found). Never fall back
            // on explicit handler rejections such as the 512 MiB cap or symlink refusal.
            if status == 125 || status == 127 {
                return Ok(RawUpload::Unsupported);
            }
            let detail = String::from_utf8_lossy(&err).trim().to_owned();
            if detail.is_empty() {
                return Err(CliExit::Error(format!(
                    "guest pack upload failed with exit code {status}"
                )));
            }
            return Err(CliExit::Error(detail));
        }
    }
    Ok(RawUpload::Done)
}

fn setup_guest_repo(session: &VmSession, sock: &Path, pack: &Path, tree: &str) -> Result<(), CliExit> {
    let pack_len = fs::metadata(pack)?.len();
    if pack_len <= UPLOAD_CHUNK_BYTES as u64 {
        let data = fs::read(pack)?;
        let encoded = base64_encode(&data);
        return guest_exec(
            session,
            sock,
            "mkdir repo; cd repo; \
             git -c core.fsync=none init -q --template= --object-format=sha1; \
             printf %s \"$1\" | base64 -d > ../input.pack; \
             git -c core.fsync=none index-pack --stdin < ../input.pack >/dev/null; \
             rm ../input.pack; \
             base=$(echo snapshot | git -c core.fsync=none -c user.name=Agent -c user.email=agent@local commit-tree \"$2\"); \
             git -c core.fsync=none reset -q --hard \"$base\"; \
             test \"$(git write-tree)\" = \"$2\"",
            &[&encoded, tree],
            false,
        )
        .map(|_| ());
    }
    if matches!(upload_pack_raw(session, sock, pack)?, RawUpload::Unsupported) {
        guest_exec(session, sock, ": > input.pack", &[], false)?;
        upload_pack(session, sock, "input.pack", pack)?;
    }
    guest_exec(
        session,
        sock,
        "mkdir repo; cd repo; \
         git -c core.fsync=none init -q --template= --object-format=sha1; \
         git -c core.fsync=none index-pack --stdin < ../input.pack >/dev/null; \
         rm ../input.pack; \
         base=$(echo snapshot | git -c core.fsync=none -c user.name=Agent -c user.email=agent@local commit-tree \"$1\"); \
         git -c core.fsync=none reset -q --hard \"$base\"; \
         test \"$(git write-tree)\" = \"$1\"",
        &[tree],
        false,
    )?;
    Ok(())
}

fn upload_pack(session: &VmSession, sock: &Path, dest: &str, pack: &Path) -> Result<(), CliExit> {
    let mut file = File::open(pack)?;
    let mut buf = vec![0u8; UPLOAD_CHUNK_BYTES];
    loop {
        check_interrupted()?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let encoded = base64_encode(&buf[..n]);
        guest_exec(
            session,
            sock,
            "printf %s \"$1\" | base64 -d >> \"$2\"",
            &[&encoded, dest],
            false,
        )?;
    }
    Ok(())
}

fn verify_guest_patch(
    review: &Path,
    expected_tree: &str,
    patch_bytes: &[u8],
) -> Result<String, CliExit> {
    if !is_sha1_hex(expected_tree) {
        return Err(CliExit::Error(
            "returned patch does not reproduce guest tree".into(),
        ));
    }
    if !patch_bytes.is_empty() {
        local_git(
            review,
            &["apply", "--cached", "--binary", "--whitespace=nowarn", "-"],
            Some(patch_bytes),
            false,
        )?;
    }
    let verified_raw = local_git(review, &["write-tree"], None, true)?;
    let verified = String::from_utf8(verified_raw)
        .map_err(|_| CliExit::Error("invalid host write-tree output".into()))?
        .trim()
        .to_owned();
    if verified != expected_tree {
        return Err(CliExit::Error(
            "returned patch does not reproduce guest tree".into(),
        ));
    }
    Ok(verified)
}

fn publish_patch_no_overwrite(patch: &Path, data: &[u8]) -> Result<(), CliExit> {
    check_interrupted()?;
    let parent = patch
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(data)?;
    staged.as_file().flush()?;
    check_interrupted()?;
    // Atomic link refuses to overwrite an existing destination even under concurrency.
    fs::hard_link(staged.path(), patch)?;
    Ok(())
}

fn cmd_prepare(layout: &Layout, opts: PrepareOpts) -> Result<(), CliExit> {
    let images = fs::canonicalize(&opts.images)?;
    let image_sha256 = fs::read_to_string(images.join("rootfs.ext4.sha256"))?
        .trim()
        .to_owned();
    let temp = tempfile::tempdir()?;
    let spec_path = temp.path().join("profile.json");
    let grants_path = temp.path().join("grants.json");
    let spec = serde_json::json!({
        "backend": "libkrun",
        "cpus": 1,
        "memory_mib": 1024,
        "workspace_mib": 4096,
        "kernel": path_str(&layout.kernel)?,
        "initrd": path_str(&layout.initrd)?,
        "image_disk": path_str(&images.join("rootfs.ext4"))?,
        "image_disk_sha256": image_sha256,
        "network": "none",
        "uid": 12345,
        "gid": 12345,
        "workdir": "/workspace",
    });
    fs::write(&spec_path, serde_json::to_vec(&spec)?)?;
    fs::write(&grants_path, b"{}")?;

    let mut cmd = Command::new(&layout.sandbox);
    cmd.env_remove("LITEVM_POOL_OWNED")
        .arg("machine-create")
        .arg(&opts.seed)
        .arg(&spec_path)
        .arg(&grants_path)
        .stdout(Stdio::null());
    run_checked(cmd, "sandbox", None, false, HELPER_TIMEOUT)?;

    let resolved_seed = fs::canonicalize(&opts.seed)?;
    let output = serde_json::json!({ "seed": path_str(&resolved_seed)? });
    println!("{output}");
    Ok(())
}

fn cmd_run(layout: &Layout, opts: RunOpts) -> Result<i32, CliExit> {
    let (status, result) = run_job(layout, &opts)?;
    if let Some(result) = result {
        println!("{result}");
    }
    Ok(status)
}

/// Run one job and return its exit status and, on success, the verified patch record.
fn run_job(layout: &Layout, opts: &RunOpts) -> Result<(i32, Option<serde_json::Value>), CliExit> {
    if opts.command.is_empty() || opts.timeout <= 0 || opts.timeout > MAX_JOB_TIMEOUT_SECS {
        return Err(CliExit::Error(
            "provide a guest command and a positive timeout in seconds".into(),
        ));
    }

    let patch = make_absolute(&opts.patch)?;
    match fs::symlink_metadata(&patch) {
        Ok(_) => {
            return Err(CliExit::Error(format!(
                "File exists: '{}'",
                patch.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(CliExit::from(e)),
    }

    if !opts.repo.exists() {
        let _ = resolve_commit(&opts.repo, &opts.rev)?;
    }

    let work = tempfile::Builder::new()
        .prefix("agent-vm-")
        .tempdir_in("/tmp")?;
    fs::set_permissions(work.path(), fs::Permissions::from_mode(0o700))?;

    let grants = work.path().join("grants.json");
    fs::write(&grants, b"{}")?;
    let disk = work.path().join("disk");
    let sock = work.path().join("socket");
    let pack = work.path().join("tree.pack");
    let review = work.path().join("review");
    fs::create_dir(&review)?;

    let (commit, tree, expected_tree, patch_bytes) = thread::scope(
        |scope| -> Result<(String, String, Option<(String, Vec<u8>)>, Option<i32>), CliExit> {
            // Claim a pre-booted single-use VM from the pool (or fall back to fast cold boot)
            // in parallel with host Git snapshotting.
            let vm_handle = scope.spawn(|| -> Result<VmSession, CliExit> {
                if let Some(lease) = try_claim_warm_vm(&layout.sandbox, &opts.seed, &sock) {
                    return Ok(VmSession::Pooled(lease));
                }
                let mut branch_cmd = Command::new(&layout.sandbox);
                branch_cmd
                    .env_remove("LITEVM_POOL_OWNED")
                    .env("LITEVM_EPHEMERAL", "1")
                    .arg("machine-branch")
                    .arg(&opts.seed)
                    .arg(&disk)
                    .arg(&grants)
                    .stdout(Stdio::null());
                run_checked(branch_cmd, "sandbox", None, false, HELPER_TIMEOUT)?;
                Ok(VmSession::Cold(MachineGuard::start(
                    &layout.sandbox,
                    &disk,
                    &sock,
                    true,
                )?))
            });

            let host_prep = (|| -> Result<(String, String), CliExit> {
                let (commit, tree) = resolve_commit_and_tree(&opts.repo, &opts.rev)?;
                let repo_path = opts.repo.as_path();
                let commit_ref = commit.as_str();
                let tree_ref = tree.as_str();
                let pack_path = pack.as_path();
                thread::scope(|gscope| -> Result<(), CliExit> {
                    let pack_handle = gscope.spawn(move || {
                        local_git_to_file(
                            repo_path,
                            &["pack-objects", "--revs", "--stdout", "--compression=1", "--window=0"],
                            Some(format!("{tree_ref}\n").as_bytes()),
                            pack_path,
                        )
                    });
                    let entries = local_git(repo_path, &["ls-tree", "-rz", commit_ref], None, true)?;
                    if entries
                        .split(|&b| b == 0)
                        .any(|entry| entry.starts_with(b"160000 "))
                    {
                        let _ = pack_handle.join();
                        return Err(CliExit::Error("submodule checkouts are unsupported".into()));
                    }
                    pack_handle
                        .join()
                        .map_err(|_| CliExit::Error("git pack-objects thread panicked".into()))??;
                    Ok(())
                })?;
                Ok((commit, tree))
            })();

            let (commit, tree) = match host_prep {
                Ok(v) => v,
                Err(e) => {
                    let _ = vm_handle.join();
                    return Err(e);
                }
            };

            // Prepare the isolated host review repo in parallel with VM boot and guest execution.
            let review_dir = review.as_path();
            let pack_file = pack.as_path();
            let review_tree = tree.clone();
            let review_handle = scope.spawn(move || -> Result<(), CliExit> {
                prepare_review_repo(review_dir, pack_file, &review_tree)
            });

            let machine = vm_handle
                .join()
                .map_err(|_| CliExit::Error("vm start thread panicked".into()))??;
            let vm_sock = machine.sock(&sock).to_path_buf();

            setup_guest_repo(&machine, &vm_sock, &pack, &tree)?;

            let launch = "cd /workspace/repo; export PATH=/opt/go/bin:$PATH; exec \"$@\"";
            let timeout_ms = (opts.timeout * 1000).to_string();
            let host_timeout = Duration::from_secs(opts.timeout as u64 + 20);
            let status = guest_exec_timeout(
                &machine,
                &vm_sock,
                &timeout_ms,
                launch,
                &opts.command,
                host_timeout,
            )?;
            if status != 0 {
                drop(machine);
                let _ = review_handle.join();
                return Ok((commit, tree, None, Some(status)));
            }

            let expected_raw = guest_exec(
                &machine,
                &vm_sock,
                "cd repo; git -c core.fsync=none add -A -- .; git -c core.fsync=none write-tree",
                &[],
                true,
            )?;
            let expected_tree = String::from_utf8(expected_raw)
                .map_err(|_| CliExit::Error("returned patch does not reproduce guest tree".into()))?
                .trim()
                .to_owned();
            let patch_bytes = guest_exec(
                &machine,
                &vm_sock,
                "cd repo; git diff --cached --no-ext-diff --no-textconv --binary --full-index --no-renames \"$1\" --",
                &[&tree],
                true,
            )?;
            machine.check_alive()?;

            // Kill the disposable VM in parallel with host-side patch verification.
            let teardown = scope.spawn(move || drop(machine));
            let verified = if patch_bytes.is_empty() {
                if !is_sha1_hex(&expected_tree) || expected_tree != tree {
                    let _ = teardown.join();
                    let _ = review_handle.join();
                    return Err(CliExit::Error(
                        "returned patch does not reproduce guest tree".into(),
                    ));
                }
                let _ = review_handle.join();
                expected_tree
            } else {
                let review_res = review_handle
                    .join()
                    .map_err(|_| CliExit::Error("review setup thread panicked".into()))?;
                if let Err(e) = review_res {
                    let _ = teardown.join();
                    return Err(e);
                }
                match verify_guest_patch(&review, &expected_tree, &patch_bytes) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = teardown.join();
                        return Err(e);
                    }
                }
            };
            let _ = teardown.join();
            Ok((commit, tree, Some((verified, patch_bytes)), None))
        },
    )?;

    let _ = tree;
    if let Some(status) = patch_bytes {
        return Ok((status, None));
    }
    let (verified, patch_bytes) = expected_tree.expect("verified patch on exit 0");

    check_interrupted()?;
    publish_patch_no_overwrite(&patch, &patch_bytes)?;

    let result = serde_json::json!({
        "commit": commit,
        "tree": verified,
        "patch": path_str(&patch)?,
        "sha256": format!("{:x}", Sha256::digest(&patch_bytes)),
        "bytes": patch_bytes.len(),
    });
    Ok((0, Some(result)))
}

fn run_main() -> Result<i32, CliExit> {
    install_signal_handlers();
    let layout = Layout::detect()?;
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    match parse_cli(&args, &layout.default_seed)? {
        ParsedAction::Help(text) => {
            print!("{text}");
            Ok(0)
        }
        ParsedAction::Prepare(opts) => {
            cmd_prepare(&layout, opts)?;
            Ok(0)
        }
        ParsedAction::Run(opts) => cmd_run(&layout, opts),
        ParsedAction::Replay(opts) => replay::run(&layout, opts),
        ParsedAction::Named(named) => workspace::run(named, &layout),
    }
}

fn main() -> ExitCode {
    match run_main() {
        Ok(code) => ExitCode::from((code & 0xff) as u8),
        Err(CliExit::Code(code)) => ExitCode::from((code & 0xff) as u8),
        Err(CliExit::Signal(sig)) => {
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = libc::SIG_DFL;
                libc::sigemptyset(&mut action.sa_mask);
                action.sa_flags = 0;
                libc::sigaction(sig, &action, std::ptr::null_mut());
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, sig);
                libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                libc::raise(sig);
            }
            ExitCode::from(((128 + sig) & 0xff) as u8)
        }
        Err(CliExit::Usage(msg)) => {
            eprintln!("{msg}");
            ExitCode::from(2)
        }
        Err(CliExit::Error(msg)) => {
            eprintln!("{msg}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn base64_matches_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0, 255, 128]), "AP+A");
    }

    #[test]
    fn parse_prepare_variants() {
        let seed = Path::new("/default/seed");
        assert_eq!(
            parse_cli(&os(&["prepare", "--images", "/tmp/img"]), seed).unwrap(),
            ParsedAction::Prepare(PrepareOpts {
                images: PathBuf::from("/tmp/img"),
                seed: PathBuf::from("/default/seed"),
            })
        );
        assert_eq!(
            parse_cli(&os(&["prepare", "--images=/tmp/img", "--seed=/tmp/s"]), seed).unwrap(),
            ParsedAction::Prepare(PrepareOpts {
                images: PathBuf::from("/tmp/img"),
                seed: PathBuf::from("/tmp/s"),
            })
        );
        assert!(matches!(
            parse_cli(&os(&["prepare"]), seed),
            Err(CliExit::Usage(_))
        ));
    }

    #[test]
    fn parse_run_handles_dash_dash_and_remainder() {
        let seed = Path::new("/default/seed");
        let parsed = parse_cli(
            &os(&[
                "run",
                "--repo",
                ".",
                "--patch",
                "/tmp/a.patch",
                "--timeout",
                "45",
                "--",
                "sh",
                "-ec",
                "echo --help",
            ]),
            seed,
        )
        .unwrap();
        assert_eq!(
            parsed,
            ParsedAction::Run(RunOpts {
                repo: PathBuf::from("."),
                rev: "HEAD".into(),
                patch: PathBuf::from("/tmp/a.patch"),
                timeout: 45,
                seed: PathBuf::from("/default/seed"),
                command: vec!["sh".into(), "-ec".into(), "echo --help".into()],
            })
        );

        // Without `--`, first positional starts command and `-ec` is preserved.
        let without_sep = parse_cli(
            &os(&["run", "--repo=.", "--patch=/tmp/b.patch", "sh", "-ec", "true"]),
            seed,
        )
        .unwrap();
        assert_eq!(
            without_sep,
            ParsedAction::Run(RunOpts {
                repo: PathBuf::from("."),
                rev: "HEAD".into(),
                patch: PathBuf::from("/tmp/b.patch"),
                timeout: 120,
                seed: PathBuf::from("/default/seed"),
                command: vec!["sh".into(), "-ec".into(), "true".into()],
            })
        );

    }

    #[test]
    fn version_prints_package_version() {
        let seed = Path::new("/default/seed");
        assert_eq!(VERSION, "litevm 0.1.0-alpha.6\n");
        for args in [&["--version"][..], &["--v"], &["--version", "run"]] {
            assert_eq!(parse_cli(&os(args), seed).unwrap(), ParsedAction::Help(VERSION));
        }
    }

    #[test]
    fn parse_matches_argparse_abbreviations_and_ambiguity() {
        let seed = Path::new("/default/seed");

        // Unambiguous abbreviations on top-level, prepare, and run (both separate and attached).
        assert_eq!(
            parse_cli(&os(&["--h"]), seed).unwrap(),
            ParsedAction::Help(TOP_HELP)
        );
        assert_eq!(
            parse_cli(&os(&["prepare", "--h"]), seed).unwrap(),
            ParsedAction::Help(PREPARE_HELP)
        );
        assert_eq!(
            parse_cli(&os(&["run", "--h"]), seed).unwrap(),
            ParsedAction::Help(RUN_HELP)
        );
        assert_eq!(
            parse_cli(&os(&["prepare", "--i", "/img", "--s", "/seed"]), seed).unwrap(),
            ParsedAction::Prepare(PrepareOpts {
                images: PathBuf::from("/img"),
                seed: PathBuf::from("/seed"),
            })
        );
        assert_eq!(
            parse_cli(&os(&["prepare", "--im=/img", "--se=/seed"]), seed).unwrap(),
            ParsedAction::Prepare(PrepareOpts {
                images: PathBuf::from("/img"),
                seed: PathBuf::from("/seed"),
            })
        );
        assert_eq!(
            parse_cli(
                &os(&[
                    "run",
                    "--rep",
                    ".",
                    "--pa",
                    "out.patch",
                    "--se",
                    "/seed",
                    "--time",
                    "20",
                    "--",
                    "true",
                ]),
                seed
            )
            .unwrap(),
            ParsedAction::Run(RunOpts {
                repo: PathBuf::from("."),
                rev: "HEAD".into(),
                patch: PathBuf::from("out.patch"),
                timeout: 20,
                seed: PathBuf::from("/seed"),
                command: vec!["true".into()],
            })
        );
        assert_eq!(
            parse_cli(
                &os(&["run", "--rep=.", "--pa=--help", "--t=+15", "--", "true"]),
                seed
            )
            .unwrap(),
            ParsedAction::Run(RunOpts {
                repo: PathBuf::from("."),
                rev: "HEAD".into(),
                patch: PathBuf::from("--help"),
                timeout: 15,
                seed: PathBuf::from("/default/seed"),
                command: vec!["true".into()],
            })
        );

        // Ambiguous prefixes on run must fail with usage error (exit 2).
        for argv in [
            &["run", "--r", ".", "--patch", "p", "true"][..],
            &["run", "--re", ".", "--patch", "p", "true"][..],
            &["run", "--re=.", "--patch=p", "true"][..],
            &["run", "--repo", ".", "--patch", "p", "--="][..],
            &["run", "--repo", ".", "--patch", "p", "--r", "--help"][..],
        ] {
            let err = parse_cli(&os(argv), seed).unwrap_err();
            match err {
                CliExit::Usage(msg) => assert!(
                    msg.contains("ambiguous option"),
                    "expected ambiguous option for {argv:?}, got: {msg}"
                ),
                other => panic!("expected Usage for {argv:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn parse_matches_argparse_missing_option_like_and_attached_values() {
        let seed = Path::new("/default/seed");

        // Missing or option-like separate values must fail with expected-one-argument (exit 2).
        for argv in [
            &["run", "--repo", ".", "--patch", "--help", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "-h", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "--h", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "-hx", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "-x", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "--unknown", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "--r", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "p", "--timeout", "-abc", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "p", "--rev", "-foo", "--", "true"][..],
            &["run", "--repo", ".", "--patch", "p", "--rev", "--", "true"][..],
            &["prepare", "--images", "--help"][..],
            &["prepare", "--images", "--seed", "/s"][..],
            &["prepare", "--images", "-x"][..],
            &["prepare", "--images", "--"][..],
        ] {
            let err = parse_cli(&os(argv), seed).unwrap_err();
            match err {
                CliExit::Usage(msg) => assert!(
                    msg.contains("expected one argument"),
                    "expected missing argument error for {argv:?}, got: {msg}"
                ),
                other => panic!("expected Usage for {argv:?}, got {other:?}"),
            }
        }

        // Attached option-like values and argparse non-option exceptions (-, -1, -.5, -1abc, spaces).
        let attached = parse_cli(
            &os(&[
                "run",
                "--repo=-r",
                "--rev=-foo",
                "--patch=--help",
                "--timeout=-1",
                "--",
                "true",
            ]),
            seed,
        )
        .unwrap();
        assert_eq!(
            attached,
            ParsedAction::Run(RunOpts {
                repo: PathBuf::from("-r"),
                rev: "-foo".into(),
                patch: PathBuf::from("--help"),
                timeout: -1,
                seed: PathBuf::from("/default/seed"),
                command: vec!["true".into()],
            })
        );

        for val in ["-", "-1", "-.5", "-1abc", "-foo bar", "--foo bar"] {
            let parsed = parse_cli(
                &os(&["run", "--repo", ".", "--patch", val, "--", "true"]),
                seed,
            )
            .unwrap();
            match parsed {
                ParsedAction::Run(opts) => assert_eq!(opts.patch, PathBuf::from(val)),
                other => panic!("unexpected parse result for {val:?}: {other:?}"),
            }
        }

        // Negative int timeout passes argparse (rejected later by cmd_run with exit 1),
        // while float/non-int fails argparse (exit 2), and huge int clamps to i64::MAX (exit 1 later).
        let neg_timeout = parse_cli(
            &os(&["run", "--repo", ".", "--patch", "p", "--timeout", "-1", "--", "true"]),
            seed,
        )
        .unwrap();
        assert!(matches!(neg_timeout, ParsedAction::Run(RunOpts { timeout: -1, .. })));

        let huge_timeout = parse_cli(
            &os(&[
                "run",
                "--repo",
                ".",
                "--patch",
                "p",
                "--timeout",
                "99999999999999999999999999",
                "--",
                "true",
            ]),
            seed,
        )
        .unwrap();
        assert!(matches!(
            huge_timeout,
            ParsedAction::Run(RunOpts {
                timeout: i64::MAX,
                ..
            })
        ));

        assert!(matches!(
            parse_cli(
                &os(&["run", "--repo", ".", "--patch", "p", "--timeout", "-1.5", "--", "true"]),
                seed
            ),
            Err(CliExit::Usage(_))
        ));

        // Explicit argument attached to -h/--help is rejected (exit 2).
        for argv in [&["--help=1"][..], &["-h=1"][..], &["prepare", "--h=1"][..], &["run", "--help=1"][..]] {
            assert!(matches!(parse_cli(&os(argv), seed), Err(CliExit::Usage(_))));
        }
    }

    #[test]
    fn parse_matches_argparse_double_dash_and_remainder_edges() {
        let seed = Path::new("/default/seed");

        // Top-level `--` before subcommand works for prepare, run, and named verbs.
        assert!(matches!(
            parse_cli(&os(&["--", "prepare", "--images", "/a"]), seed).unwrap(),
            ParsedAction::Prepare(PrepareOpts { .. })
        ));
        assert!(matches!(
            parse_cli(&os(&["--", "run", "--repo", ".", "--patch", "p", "true"]), seed).unwrap(),
            ParsedAction::Run(RunOpts { .. })
        ));
        assert!(matches!(
            parse_cli(&os(&["--", "create", "ws"]), seed).unwrap(),
            ParsedAction::Named(_)
        ));
        assert!(matches!(
            parse_cli(&os(&["--", "--help"]), seed),
            Err(CliExit::Usage(_))
        ));

        // Prepare has no positionals, so `--` is unrecognized.
        assert!(matches!(
            parse_cli(&os(&["prepare", "--images", "/a", "--"]), seed),
            Err(CliExit::Usage(_))
        ));
        assert!(matches!(
            parse_cli(&os(&["prepare", "--", "-h"]), seed),
            Err(CliExit::Usage(_))
        ));

        // Run preserves options/ambiguous tokens/double-dash after guest command starts.
        let parsed = parse_cli(
            &os(&["run", "--repo", ".", "--patch", "p", "sh", "--repo", "x", "--r", "y", "--help"]),
            seed,
        )
        .unwrap();
        match parsed {
            ParsedAction::Run(opts) => assert_eq!(
                opts.command,
                vec!["sh", "--repo", "x", "--r", "y", "--help"]
            ),
            other => panic!("unexpected {other:?}"),
        }

        // Only a single leading `--` is stripped from command.
        let double = parse_cli(
            &os(&["run", "--repo", ".", "--patch", "p", "--", "--", "true"]),
            seed,
        )
        .unwrap();
        match double {
            ParsedAction::Run(opts) => assert_eq!(opts.command, vec!["--", "true"]),
            other => panic!("unexpected {other:?}"),
        }

        // Unknown option before -h still prints help; unknown option without -h fails exit 2.
        assert_eq!(
            parse_cli(&os(&["run", "--unknown", "-h"]), seed).unwrap(),
            ParsedAction::Help(RUN_HELP)
        );
        assert_eq!(
            parse_cli(&os(&["prepare", "--unknown", "-h"]), seed).unwrap(),
            ParsedAction::Help(PREPARE_HELP)
        );
        assert!(matches!(
            parse_cli(&os(&["run", "--repo", ".", "--patch", "p", "--unknown", "sh"]), seed),
            Err(CliExit::Usage(_))
        ));
        // Positional before required options is consumed by REMAINDER, leaving required options missing.
        assert!(matches!(
            parse_cli(&os(&["run", "sh", "--repo", ".", "--patch", "p"]), seed),
            Err(CliExit::Usage(_))
        ));
    }

    #[test]
    fn verify_guest_patch_rejects_tampered_and_invalid_patches() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        local_git(&src, &["init", "-q", "--template=", "--object-format=sha1"], None, false).unwrap();
        fs::write(src.join("file.txt"), b"base\n").unwrap();
        local_git(&src, &["add", "."], None, false).unwrap();
        local_git(
            &src,
            &["-c", "user.name=T", "-c", "user.email=t@local", "commit", "-qm", "base"],
            None,
            false,
        )
        .unwrap();
        let base_tree = String::from_utf8(
            local_git(&src, &["rev-parse", "HEAD^{tree}"], None, true).unwrap(),
        )
        .unwrap()
        .trim()
        .to_owned();

        fs::write(src.join("file.txt"), b"edited\n").unwrap();
        local_git(&src, &["add", "."], None, false).unwrap();
        let edited_tree = String::from_utf8(local_git(&src, &["write-tree"], None, true).unwrap())
            .unwrap()
            .trim()
            .to_owned();
        let valid_patch = local_git(
            &src,
            &[
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                "--full-index",
                "--no-renames",
                &base_tree,
                "--",
            ],
            None,
            true,
        )
        .unwrap();

        let mk_review = |name: &str| {
            let dir = tmp.path().join(name);
            fs::create_dir(&dir).unwrap();
            let pack = tmp.path().join(format!("{name}.pack"));
            local_git_to_file(
                &src,
                &["pack-objects", "--revs", "--stdout"],
                Some(format!("{base_tree}\n").as_bytes()),
                &pack,
            )
            .unwrap();
            local_git(&dir, &["init", "-q", "--template=", "--object-format=sha1"], None, false)
                .unwrap();
            local_git_from_file(&dir, &["index-pack", "--stdin"], &pack).unwrap();
            local_git(&dir, &["read-tree", &base_tree], None, false).unwrap();
            dir
        };

        // 1. Valid patch reproduces expected tree.
        assert_eq!(
            verify_guest_patch(&mk_review("ok"), &edited_tree, &valid_patch).unwrap(),
            edited_tree
        );

        // 2. Empty patch reproduces unchanged base tree, rejects mismatched expected tree.
        assert_eq!(
            verify_guest_patch(&mk_review("empty-ok"), &base_tree, b"").unwrap(),
            base_tree
        );
        assert!(verify_guest_patch(&mk_review("empty-bad"), &edited_tree, b"").is_err());

        // 3. Valid patch with forged/wrong expected tree is rejected.
        assert!(verify_guest_patch(&mk_review("wrong-tree"), &base_tree, &valid_patch).is_err());

        // 4. Non-hex or malformed expected tree is rejected.
        assert!(verify_guest_patch(&mk_review("bad-hex"), "not-a-sha1", &valid_patch).is_err());

        // 5. Corrupt patch is rejected by git apply.
        assert!(verify_guest_patch(&mk_review("corrupt"), &edited_tree, b"diff --git a/file.txt b/file.txt\n@@ -1 +1 @@\n-wrong\n+edited\n").is_err());

        // 6. Path traversal patch is rejected by git apply.
        let traversal = b"diff --git a/../escape.txt b/../escape.txt\nnew file mode 100644\nindex 0000000000000000000000000000000000000000..e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\n";
        assert!(verify_guest_patch(&mk_review("traversal"), &edited_tree, traversal).is_err());

        // 7. Patch targeting .git/config is rejected by git apply.
        let dotgit = b"diff --git a/.git/config b/.git/config\nnew file mode 100644\nindex 0000000000000000000000000000000000000000..e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\n";
        assert!(verify_guest_patch(&mk_review("dotgit"), &edited_tree, dotgit).is_err());
    }

    #[test]
    fn prepare_review_repo_isolates_from_other_branch_blobs() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        local_git(
            &src,
            &["init", "-q", "--template=", "--object-format=sha1"],
            None,
            false,
        )
        .unwrap();
        fs::write(src.join("a.bin"), b"\x00\x01base\n").unwrap();
        local_git(&src, &["add", "."], None, false).unwrap();
        local_git(
            &src,
            &["-c", "user.name=T", "-c", "user.email=t@local", "commit", "-qm", "base"],
            None,
            false,
        )
        .unwrap();
        let base_tree = String::from_utf8(
            local_git(&src, &["rev-parse", "HEAD^{tree}"], None, true).unwrap(),
        )
        .unwrap()
        .trim()
        .to_owned();
        let base_blob = String::from_utf8(
            local_git(&src, &["rev-parse", "HEAD:a.bin"], None, true).unwrap(),
        )
        .unwrap()
        .trim()
        .to_owned();

        // Commit a secret binary blob on another branch that must never be reachable in review.
        local_git(&src, &["checkout", "-qb", "secret"], None, false).unwrap();
        fs::write(src.join("a.bin"), b"\x00\x01TOPSECRET\n").unwrap();
        local_git(&src, &["add", "."], None, false).unwrap();
        local_git(
            &src,
            &["-c", "user.name=T", "-c", "user.email=t@local", "commit", "-qm", "secret"],
            None,
            false,
        )
        .unwrap();
        let secret_blob = String::from_utf8(
            local_git(&src, &["rev-parse", "secret:a.bin"], None, true).unwrap(),
        )
        .unwrap()
        .trim()
        .to_owned();
        let secret_tree = String::from_utf8(
            local_git(&src, &["rev-parse", "secret^{tree}"], None, true).unwrap(),
        )
        .unwrap()
        .trim()
        .to_owned();

        // Pack only the base tree (same pack sent to the guest).
        let pack = tmp.path().join("tree.pack");
        local_git_to_file(
            &src,
            &["pack-objects", "--revs", "--stdout"],
            Some(format!("{base_tree}\n").as_bytes()),
            &pack,
        )
        .unwrap();

        let mk_isolated_review = |name: &str| {
            let dir = tmp.path().join(name);
            fs::create_dir(&dir).unwrap();
            prepare_review_repo(&dir, &pack, &base_tree).unwrap();
            dir
        };

        // 1. Review repo has no alternates and cannot see the secret branch's blob.
        let rev_check = mk_isolated_review("rev-check");
        assert!(!rev_check.join("objects/info/alternates").exists());
        assert!(local_git(&rev_check, &["cat-file", "-e", &secret_blob], None, false).is_err());

        // 2. Forged binary patch header pointing at secret_blob with fake payload must be rejected.
        let forged_literal = format!(
            "diff --git a/a.bin b/a.bin\n\
             index {base_blob}..{secret_blob} 100644\n\
             GIT binary patch\n\
             literal 0\n\
             HcmV?d00001\n\
             \n\
             literal 0\n\
             HcmV?d00001\n\n"
        );
        assert!(verify_guest_patch(
            &mk_isolated_review("rev-forged-lit"),
            &secret_tree,
            forged_literal.as_bytes()
        )
        .is_err());

        // 3. Forged header-only binary diff referencing secret_blob must be rejected.
        let forged_header = format!(
            "diff --git a/a.bin b/a.bin\n\
             index {base_blob}..{secret_blob} 100644\n\
             Binary files a/a.bin and b/a.bin differ\n"
        );
        assert!(verify_guest_patch(
            &mk_isolated_review("rev-forged-hdr"),
            &secret_tree,
            forged_header.as_bytes()
        )
        .is_err());

        // 4. An honest full binary diff still verifies cleanly in the isolated review repo.
        let honest_patch = local_git(
            &src,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                "--full-index",
                "--no-renames",
                &base_tree,
                &secret_tree,
                "--",
            ],
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            verify_guest_patch(&mk_isolated_review("rev-honest"), &secret_tree, &honest_patch)
                .unwrap(),
            secret_tree
        );
    }

    #[test]
    fn publish_patch_refuses_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out.patch");
        publish_patch_no_overwrite(&dest, b"first").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"first");
        assert!(publish_patch_no_overwrite(&dest, b"second").is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"first");
    }

    #[test]
    fn parse_timeout_matches_python_int_rules() {
        // Table invariant: strictly sorted, non-overlapping 10-digit blocks.
        for pair in UNICODE_DECIMAL_ZERO_CODEPOINTS.windows(2) {
            assert!(
                pair[0] + 10 <= pair[1],
                "overlapping or unsorted Nd block: 0x{:X} vs 0x{:X}",
                pair[0],
                pair[1]
            );
        }

        // Valid spellings: underscores, Unicode decimal digits, whitespace, signs.
        let valid_cases = [
            ("0", 0),
            ("+0", 0),
            ("-0", 0),
            ("0_0", 0),
            ("0_5", 5),
            ("+0_5", 5),
            ("-0_5", -5),
            ("1_000", 1000),
            ("+1_000", 1000),
            ("-1_000", -1000),
            ("1_2_3", 123),
            (" 1_000 ", 1000),
            ("\t\n\r\x0b\x0c 42 \u{00a0}\u{3000}", 42),
            ("３０", 30),
            ("３_０", 30),
            ("٣_0", 30),
            ("+３_０", 30),
            ("-３_０", -30),
            ("２_１４７_４８３", 2_147_483),
            ("２_１４７_４８４", 2_147_484),
            ("𝟙_𝟚", 12),
            ("9223372036854775807", i64::MAX),
            ("-9223372036854775808", i64::MIN),
            ("99999999999999999999999999", i64::MAX),
            ("-99999999999999999999999999", i64::MIN),
        ];
        for (raw, expected) in valid_cases {
            assert_eq!(parse_timeout_int(raw).unwrap(), expected, "raw={raw:?}");
        }
        assert_eq!(parse_timeout_int(&"9".repeat(4300)).unwrap(), i64::MAX);
        assert_eq!(parse_timeout_int(&format!("-{}", "9".repeat(4300))).unwrap(), i64::MIN);
        assert_eq!(parse_timeout_int(&format!("{}1", "0".repeat(4299))).unwrap(), 1);

        // Invalid spellings: exit 2 Usage errors.
        let invalid_cases = [
            "",
            "   ",
            "+",
            "-",
            "_",
            "+_",
            "-_",
            "_1",
            "1_",
            "1__0",
            "+_1",
            "-_1",
            "+ 1",
            "- 1",
            "1 2",
            "1\u{00a0}2",
            "\x1c1",
            "1\x1f",
            "²",
            "①",
            "Ⅴ",
            "−1",
            "－1",
            "＋1",
            "0x10",
            "0o10",
            "0b10",
            "1e2",
            "1.0",
            "1_000.0",
            "３０_",
            "_３０",
            "３__０",
        ];
        for raw in invalid_cases {
            assert!(
                matches!(parse_timeout_int(raw), Err(CliExit::Usage(_))),
                "expected Usage error for {raw:?}"
            );
        }
        assert!(matches!(
            parse_timeout_int(&"9".repeat(4301)),
            Err(CliExit::Usage(_))
        ));
        assert!(matches!(
            parse_timeout_int(&"0".repeat(4301)),
            Err(CliExit::Usage(_))
        ));

        // CLI-level parsing accepts separate/attached underscores and negative Unicode digits.
        let seed = Path::new("/default/seed");
        for (argv, expected) in [
            (&["run", "--repo", ".", "--patch", "p", "--timeout", "1_000", "--", "true"][..], 1000),
            (&["run", "--repo", ".", "--patch", "p", "--timeout", "３０", "--", "true"][..], 30),
            (&["run", "--repo", ".", "--patch", "p", "--timeout", "-1_000", "--", "true"][..], -1000),
            (&["run", "--repo", ".", "--patch", "p", "--timeout", "-３０", "--", "true"][..], -30),
            (&["run", "--repo", ".", "--patch", "p", "--timeout=٣_٠", "--", "true"][..], 30),
        ] {
            match parse_cli(&os(argv), seed).unwrap() {
                ParsedAction::Run(opts) => assert_eq!(opts.timeout, expected, "argv={argv:?}"),
                other => panic!("unexpected {other:?} for {argv:?}"),
            }
        }
        // `-.５` is classified as a positional value (negative-number-like) and rejected as invalid int.
        let err = parse_cli(
            &os(&["run", "--repo", ".", "--patch", "p", "--timeout", "-.５", "--", "true"]),
            seed,
        )
        .unwrap_err();
        match err {
            CliExit::Usage(msg) => assert!(msg.contains("invalid int value"), "got: {msg}"),
            other => panic!("expected Usage, got {other:?}"),
        }
    }
}
