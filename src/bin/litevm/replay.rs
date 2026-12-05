//! `replay` and `trial`: check a returned patch in a fresh clone and a fresh guest.
use super::{
    check_interrupted, classify_token, format_extras, local_git, os_to_utf8, parse_timeout_int,
    path_from_argparse_arg, path_str, resolve_commit, run_job, make_absolute,
    store::{fail, Result},
    take_opt_value,
    workspace::{opt, HELP},
    CliExit, Layout, OptDef, OptKind, ParsedAction, RunOpts, TokenClass, SIGNAL_RECEIVED,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::{fs::DirBuilderExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    Replay { patch: PathBuf, receipt: PathBuf },
    Trial { assertion: String, edit: PathBuf },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Opts {
    repo: PathBuf,
    rev: String,
    seed: PathBuf,
    timeout: i64,
    out: PathBuf,
    command: Vec<String>,
    check: Check,
}

const V: OptKind = OptKind::Value;
static REPLAY_OPTS: [OptDef; 8] = [
    HELP, opt("--repo", V), opt("--rev", V), opt("--seed", V), opt("--timeout", V), opt("--out", V),
    opt("--patch", V), opt("--receipt", V),
];
static TRIAL_OPTS: [OptDef; 8] = [
    HELP, opt("--repo", V), opt("--rev", V), opt("--seed", V), opt("--timeout", V), opt("--out", V),
    opt("--assertion", V), opt("--edit", V),
];

const REPLAY_HELP: &str = "\
usage: litevm replay [-h] --repo REPO [--rev REV] [--seed SEED] [--timeout TIMEOUT] --out OUT --patch PATCH --receipt RECEIPT [--] COMMAND [ARGS...]

Commit a patch from `litevm run` in a fresh clone of REPO at REV, then run COMMAND
in a fresh guest. COMMAND must pass and leave the committed tree unchanged.

options:
  -h, --help         show this help message and exit
  --repo REPO        source Git repository path
  --rev REV          commit the patch was made against (default: HEAD)
  --seed SEED        prepared VM seed directory (default: out/litevm-seed)
  --timeout TIMEOUT  guest deadline in seconds (default: 120)
  --out OUT          new private evidence directory
  --patch PATCH      patch written by `litevm run`
  --receipt RECEIPT  JSON that `litevm run` printed for PATCH
";

const TRIAL_HELP: &str = "\
usage: litevm trial [-h] --repo REPO [--rev REV] [--seed SEED] [--timeout TIMEOUT] --out OUT --assertion ASSERTION --edit EDIT [--] COMMAND [ARGS...]

Run COMMAND on REPO at REV: it must exit 1 and print ASSERTION as a stderr line.
Run the EDIT script and then COMMAND: it must pass. Then replay the returned patch.

options:
  -h, --help             show this help message and exit
  --repo REPO            source Git repository path
  --rev REV              commit-ish to test (default: HEAD)
  --seed SEED            prepared VM seed directory (default: out/litevm-seed)
  --timeout TIMEOUT      guest deadline in seconds for each run (default: 120)
  --out OUT              new private evidence directory
  --assertion ASSERTION  exact stderr line the unedited COMMAND must print
  --edit EDIT            shell script that makes the edit in the guest
";

/// Parse `replay` or `trial` with argparse semantics, or return `None` for any other verb.
pub fn parse(verb: &str, args: &[OsString], default_seed: &Path) -> Result<Option<ParsedAction>> {
    let (opts, help, needed): (&'static [OptDef], &'static str, [&str; 2]) = match verb {
        "replay" => (&REPLAY_OPTS, REPLAY_HELP, ["--patch", "--receipt"]),
        "trial" => (&TRIAL_OPTS, TRIAL_HELP, ["--assertion", "--edit"]),
        _ => return Ok(None),
    };
    let prog = format!("litevm {verb}");
    let usage = |msg: String| CliExit::Usage(format!("{prog}: error: {msg}"));
    let mut values: BTreeMap<&str, OsString> = BTreeMap::new();
    let mut extras = Vec::new();
    let mut command: &[OsString] = &[];
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        match classify_token(arg, opts) {
            // argparse REMAINDER: `--` or the first positional starts the guest command.
            TokenClass::DoubleDash => {
                command = &args[idx + 1..];
                break;
            }
            TokenClass::Arg => {
                command = &args[idx..];
                break;
            }
            TokenClass::Option { opt, explicit } if opt.kind == OptKind::Help => {
                if let Some(val) = explicit {
                    return Err(usage(format!(
                        "argument -h/--help: ignored explicit argument '{}'",
                        val.to_string_lossy()
                    )));
                }
                return Ok(Some(ParsedAction::Help(help)));
            }
            TokenClass::Option { opt, explicit } => {
                let val = take_opt_value(args, &mut idx, explicit, opt.long, opts, &prog)?;
                values.insert(opt.long, val);
            }
            TokenClass::Ambiguous { matches } => {
                return Err(usage(format!(
                    "ambiguous option: {} could match {}",
                    arg.to_string_lossy(),
                    matches.join(", ")
                )));
            }
            TokenClass::UnknownOption => extras.push(arg.clone()),
        }
        idx += 1;
    }

    let missing: Vec<&str> =
        ["--repo", "--out", needed[0], needed[1]].into_iter().filter(|k| !values.contains_key(k)).collect();
    if !missing.is_empty() {
        return Err(usage(format!("the following arguments are required: {}", missing.join(", "))));
    }
    if !extras.is_empty() {
        return Err(CliExit::Usage(format!("litevm: error: unrecognized arguments: {}", format_extras(&extras))));
    }
    if command.is_empty() {
        return Err(usage("supply the guest check command after --".into()));
    }
    let mut command_strings = Vec::with_capacity(command.len());
    for item in command {
        let s = os_to_utf8(item, "command argument")?;
        if s.contains('\0') {
            return fail("guest command arguments cannot contain NUL bytes");
        }
        command_strings.push(s);
    }

    let mut take = |key: &str| values.remove(key);
    let mut path = |key: &str| take(key).map(path_from_argparse_arg);
    let (repo, out) = (path("--repo").unwrap_or_default(), path("--out").unwrap_or_default());
    let seed = path("--seed").unwrap_or_else(|| default_seed.to_path_buf());
    let check = match verb {
        "replay" => Check::Replay {
            patch: path("--patch").unwrap_or_default(),
            receipt: path("--receipt").unwrap_or_default(),
        },
        _ => Check::Trial {
            edit: path("--edit").unwrap_or_default(),
            assertion: os_to_utf8(&values.remove("--assertion").unwrap_or_default(), "--assertion")?,
        },
    };
    let rev = match values.remove("--rev") {
        Some(v) => os_to_utf8(&v, "--rev")?,
        None => "HEAD".into(),
    };
    let timeout = match values.remove("--timeout") {
        Some(v) => parse_timeout_int(&os_to_utf8(&v, "--timeout")?)?,
        None => 120,
    };
    Ok(Some(ParsedAction::Replay(Opts { repo, rev, seed, timeout, out, command: command_strings, check })))
}

pub fn run(layout: &Layout, opts: Opts) -> Result<i32> {
    let out = make_absolute(&opts.out)?;
    fs::DirBuilder::new().mode(0o700).create(&out)?;
    let result = match &opts.check {
        Check::Replay { patch, receipt } => replay(layout, &opts, &out, patch, receipt)?,
        Check::Trial { assertion, edit } => trial(&opts, &out, assertion, edit)?,
    };
    fs::write(out.join("result.json"), serde_json::to_string_pretty(&result)?)?;
    println!("{result}");
    Ok(0)
}

fn replay(layout: &Layout, opts: &Opts, out: &Path, patch: &Path, receipt: &Path) -> Result<Value> {
    let receipt: Value = serde_json::from_slice(&fs::read(receipt)?)?;
    let base = resolve_commit(&opts.repo, &opts.rev)?;
    let review = out.join("review");
    let commit = stage(&opts.repo, &base, patch, &receipt, &review)?;
    let empty = out.join("replay.patch");
    let job = RunOpts {
        repo: review,
        rev: commit.clone(),
        patch: empty.clone(),
        timeout: opts.timeout,
        seed: opts.seed.clone(),
        command: opts.command.clone(),
    };
    let (status, result) = run_job(layout, &job)?;
    let Some(result) = result.filter(|_| status == 0) else {
        return fail(format!("committed replay assertion failed with exit {status}"));
    };
    if result["commit"] != commit.as_str()
        || result["tree"] != receipt["tree"]
        || result["bytes"] != 0
        || !fs::read(&empty)?.is_empty()
    {
        return fail("fresh guest changed the committed replay");
    }
    Ok(result)
}

/// Clone REPO into REVIEW, apply PATCH on BASE with `git apply --index` and commit the tree
/// the receipt attests. Every Git call is logged to `stage.jsonl` beside REVIEW.
fn stage(repo: &Path, base: &str, patch: &Path, receipt: &Value, review: &Path) -> Result<String> {
    let data = fs::read(patch)?;
    if data.is_empty() || receipt["commit"] != base {
        return fail("nonempty patch against the selected base required");
    }
    if receipt["bytes"] != data.len() || receipt["sha256"] != format!("{:x}", Sha256::digest(&data)) {
        return fail("patch digest or size mismatch");
    }
    let source = fs::canonicalize(repo)?;
    fs::create_dir(review)?;
    let log_path = review.parent().unwrap_or(Path::new(".")).join("stage.jsonl");
    let mut log = OpenOptions::new().create(true).append(true).open(log_path)?;
    let mut git = |args: &[&str], input: Option<&[u8]>| -> Result<String> {
        let started = Instant::now();
        let stdout = String::from_utf8_lossy(&local_git(review, args, input, true)?).into_owned();
        let event = json!({"argv": args, "seconds": started.elapsed().as_secs_f64(), "stdout": stdout, "exit": 0});
        writeln!(log, "{event}")?;
        Ok(stdout.trim().to_owned())
    };
    git(&["clone", "-q", "--no-local", "--no-checkout", "--template=", "--", path_str(&source)?, "."], None)?;
    git(&["checkout", "-q", "--detach", base], None)?;
    git(&["apply", "--index", "--binary", "-"], Some(&data))?;
    if receipt["tree"] != git(&["write-tree"], None)?.as_str() {
        return fail("staged tree differs from the guest receipt");
    }
    git(&["-c", "user.name=LiteVM replay", "-c", "user.email=replay@local", "commit", "-qm", "Verify guest patch"], None)?;
    git(&["rev-parse", "HEAD"], None)
}

fn trial(opts: &Opts, out: &Path, assertion: &str, edit: &Path) -> Result<Value> {
    let base = resolve_commit(&opts.repo, &opts.rev)?;
    let edit = fs::read_to_string(edit)?;
    let os = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };
    let common: Vec<OsString> = [
        os(&["--repo"]),
        vec![fs::canonicalize(&opts.repo)?.into()],
        os(&["--rev", &base, "--seed"]),
        vec![fs::canonicalize(&opts.seed)?.into()],
        os(&["--timeout", &opts.timeout.to_string()]),
    ]
    .concat();
    let test: Vec<OsString> = opts.command.iter().map(OsString::from).collect();
    let run = |patch: &Path| [os(&["run"]), common.clone(), os(&["--patch"]), vec![patch.into()], os(&["--"])].concat();

    let red_patch = out.join("red.patch");
    let red = record(out, "red", [run(&red_patch), test.clone()].concat())?;
    require_red(red.code, &red.stderr, assertion, red_patch.exists())?;

    let patch = out.join("edit.patch");
    let wrapper = os(&["sh", "-ec", "sh -ec \"$1\"; shift; exec \"$@\"", "edit", &edit]);
    let green = record(out, "green", [run(&patch), wrapper, test.clone()].concat())?;
    if green.code != 0 {
        return fail(format!("edited guest failed with exit {}", green.code));
    }

    let replay_args = [
        os(&["replay"]),
        common.clone(),
        os(&["--out"]),
        vec![out.join("independent").into()],
        os(&["--patch"]),
        vec![patch.into()],
        os(&["--receipt"]),
        vec![out.join("green.stdout").into()],
        os(&["--"]),
        test,
    ]
    .concat();
    let replay = record(out, "replay", replay_args)?;
    if replay.code != 0 {
        return fail(format!("independent replay failed (see {})", out.join("replay.stderr").display()));
    }
    Ok(json!({
        "base": base,
        "green": serde_json::from_slice::<Value>(&green.stdout)?,
        "replay": serde_json::from_slice::<Value>(&replay.stdout)?,
    }))
}

fn require_red(code: i32, stderr: &[u8], expected: &str, published: bool) -> Result<()> {
    let stderr = String::from_utf8_lossy(stderr);
    if code != 1 || expected.trim().is_empty() || !stderr.lines().any(|line| line == expected) || published {
        return fail("original guest did not reach the expected assertion");
    }
    Ok(())
}

struct Recorded {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Run this `litevm` with ARGS and keep its argv, time, exit code and output in OUT/NAME.*.
fn record(out: &Path, name: &str, args: Vec<OsString>) -> Result<Recorded> {
    let exe = env::current_exe()?;
    let (stdout_path, stderr_path) = (out.join(format!("{name}.stdout")), out.join(format!("{name}.stderr")));
    let started = Instant::now();
    let mut child = Command::new(&exe)
        .args(&args)
        .stdout(File::create(&stdout_path)?)
        .stderr(File::create(&stderr_path)?)
        .spawn()?;
    let status = wait_forwarding(&mut child)?;
    let code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(0));
    let argv: Vec<String> =
        std::iter::once(exe.into_os_string()).chain(args).map(|a| a.to_string_lossy().into_owned()).collect();
    let summary = json!({"argv": argv, "seconds": started.elapsed().as_secs_f64(), "exit": code});
    fs::write(out.join(format!("{name}.json")), serde_json::to_string_pretty(&summary)?)?;
    check_interrupted()?;
    Ok(Recorded { code, stdout: fs::read(stdout_path)?, stderr: fs::read(stderr_path)? })
}

/// Wait for CHILD, passing on the first SIGINT or SIGTERM so it stops its guest.
/// Never kill it: a killed `litevm run` cannot stop its guest, and it already bounds
/// its own cleanup.
fn wait_forwarding(child: &mut Child) -> Result<ExitStatus> {
    let mut forwarded = false;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let sig = SIGNAL_RECEIVED.load(Ordering::SeqCst);
        if sig != 0 && !forwarded {
            unsafe { libc::kill(child.id() as libc::pid_t, sig) };
            forwarded = true;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=Fixture", "-c", "user.email=fixture@local"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    fn text(repo: &Path, args: &[&str]) -> String {
        String::from_utf8(git(repo, args)).unwrap().trim().to_owned()
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        repo: PathBuf,
        review: PathBuf,
        patch: PathBuf,
        base: String,
        receipt: Value,
    }

    impl Fixture {
        /// A one-file repo whose staged edit is the patch, plus a private unstaged edit on top.
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("source");
            fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "-q"]);
            fs::write(repo.join("file"), "base\n").unwrap();
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-qm", "base"]);
            let base = text(&repo, &["rev-parse", "HEAD"]);
            fs::write(repo.join("file"), "edited\n").unwrap();
            git(&repo, &["add", "."]);
            let data = git(&repo, &["diff", "--cached", "--binary"]);
            let patch = tmp.path().join("edit.patch");
            fs::write(&patch, &data).unwrap();
            let receipt = json!({
                "commit": base,
                "tree": text(&repo, &["write-tree"]),
                "sha256": format!("{:x}", Sha256::digest(&data)),
                "bytes": data.len(),
            });
            fs::write(repo.join("file"), "private unstaged edit\n").unwrap();
            let review = tmp.path().join("review");
            Fixture { _tmp: tmp, repo, review, patch, base, receipt }
        }

        fn stage(&self) -> Result<String> {
            stage(&self.repo, &self.base, &self.patch, &self.receipt, &self.review)
        }

        fn rejects(&self, needle: &str) {
            match self.stage() {
                Err(CliExit::Error(msg)) => assert!(msg.contains(needle), "{msg}"),
                other => panic!("expected an error containing {needle:?}, got {other:?}"),
            }
        }

        fn source_untouched(&self) {
            assert_eq!(fs::read_to_string(self.repo.join("file")).unwrap(), "private unstaged edit\n");
        }
    }

    #[test]
    fn committed_replay_contains_only_the_published_patch() {
        let f = Fixture::new();
        let head = f.stage().unwrap();
        assert_eq!(text(&f.review, &["show", &format!("{head}:file")]), "edited");
        assert_eq!(text(&f.review, &["rev-parse", &format!("{head}^")]), f.base);
        assert_eq!(text(&f.repo, &["status", "--porcelain"]), "MM file");
        f.source_untouched();
        let log = fs::read_to_string(f.review.parent().unwrap().join("stage.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 6);
    }

    #[test]
    fn receipt_from_another_base_is_rejected() {
        let mut f = Fixture::new();
        f.receipt["commit"] = json!("0".repeat(40));
        f.rejects("base");
    }

    #[test]
    fn changed_patch_bytes_are_rejected() {
        let f = Fixture::new();
        let forged = String::from_utf8(fs::read(&f.patch).unwrap()).unwrap().replace("edited", "forged");
        fs::write(&f.patch, forged).unwrap();
        f.rejects("digest");
    }

    #[test]
    fn unstaged_only_tree_is_rejected() {
        let mut f = Fixture::new();
        f.receipt["tree"] = json!(text(&f.repo, &["rev-parse", "HEAD^{tree}"]));
        f.rejects("staged tree");
    }

    #[test]
    fn unpublished_edits_cannot_create_a_replay() {
        let f = Fixture::new();
        fs::write(&f.patch, b"").unwrap();
        f.rejects("nonempty patch");
        assert!(!f.review.exists());
    }

    #[test]
    fn conflicting_patch_fails_without_changing_input() {
        let mut f = Fixture::new();
        let data = String::from_utf8(fs::read(&f.patch).unwrap()).unwrap().replace("-base\n", "-different base\n");
        fs::write(&f.patch, &data).unwrap();
        f.receipt["bytes"] = json!(data.len());
        f.receipt["sha256"] = json!(format!("{:x}", Sha256::digest(&data)));
        f.rejects("git failed");
        f.source_untouched();
    }

    #[test]
    fn red_run_must_reach_the_exact_assertion() {
        let line = "AssertionError: expected groups";
        assert!(require_red(1, format!("noise\n{line}\n").as_bytes(), line, false).is_ok());
        assert!(require_red(1, b"different error", line, false).is_err());
        assert!(require_red(2, line.as_bytes(), line, false).is_err());
        assert!(require_red(1, line.as_bytes(), line, true).is_err());
        assert!(require_red(1, b"\n", "", false).is_err());
    }

    #[test]
    fn parse_fills_defaults_and_requires_the_check_inputs() {
        let os = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };
        let seed = Path::new("/default/seed");
        let parsed = parse("trial", &os(&["--repo", "r", "--out", "o", "--as", "boom", "--edit", "e.sh", "sh", "-ec", "x"]), seed);
        assert_eq!(
            parsed.unwrap(),
            Some(ParsedAction::Replay(Opts {
                repo: "r".into(),
                rev: "HEAD".into(),
                seed: seed.into(),
                timeout: 120,
                out: "o".into(),
                command: vec!["sh".into(), "-ec".into(), "x".into()],
                check: Check::Trial { assertion: "boom".into(), edit: "e.sh".into() },
            }))
        );
        match parse("replay", &os(&["--repo", "r", "--out", "o", "--patch", "p", "--", "true"]), seed) {
            Err(CliExit::Usage(msg)) => assert!(msg.ends_with("required: --receipt"), "{msg}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse("replay", &os(&["--re", "x"]), seed), Err(CliExit::Usage(_))));
        assert_eq!(parse("run", &[], seed).unwrap(), None);
    }
}
