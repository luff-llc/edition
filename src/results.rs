//! Verified results, and when an equivalent request reuses one instead of running again.
//!
//! A check is the same check when these match: the bytes of every file the command can
//! see in the repository (tracked files as they are on disk, draft changes, untracked
//! files git does not ignore, the bytes behind links, submodules' files, and the declared
//! `[reuse] inputs`), where in the repository it runs, the toolchain, the platform, the
//! declared environment, the command, and what Edition tells the command (its line and
//! commit). Their digest is the result's key. Every run writes a result under that key,
//! pass or fail, and every request (run or reused) is appended to the key's request log,
//! so both requests and their decisions stay.
//!
//! The rules, each held by a scenario test in `tests/reuse.rs`:
//! - Only a passing, unstopped result is reused. A failure is recorded and run again.
//! - `--fresh` always runs (a fresh repeat, a probe of a target, a device observation).
//! - `--independent-of WHO` never reuses a result WHO (or an unnamed producer) made, and
//!   refuses when the caller is WHO or unnamed.
//! - Equivalent requests on one machine run once: a second request waits on the key's
//!   lock (a kernel file lock) and then reuses the first one's result.
//! - A result is kept only if the source is unchanged when the run ends.
//! - A release tag needs a passing `edition check` on the tag commit at its line's tip,
//!   from a clean checkout, and none of it running. Deciding that runs nothing.
//!
//! Results live per machine and user (`$EDITION_RESULTS`, else
//! `$XDG_STATE_HOME/edition/results`, else `~/.local/state/edition/results`), so every
//! checkout and worktree of a repository on the machine shares them. That is one trust
//! boundary: anything that can write there can already run as you.

use crate::config::Loaded;
use crate::git::Git;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Changes whenever the meaning of a key changes, so older results never match.
pub const FORMAT: u32 = 3;
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_KEEP: usize = 4096;
const SUBMODULE_DEPTH: usize = 4;
const SHOWN: usize = 12;

/// What a key is made of. Its digest is SHA-256 over its JSON, fields in this order.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Parts {
    pub format: u32,
    pub product: String,
    /// Where the command runs, relative to the repository's top.
    pub dir: String,
    /// The digest of every file the command can see, as bytes on disk.
    pub files: String,
    /// The declared ignored inputs, whose bytes are in `files`.
    pub inputs: Vec<String>,
    /// Each toolchain probe, and the command's own program, with what it answered.
    pub toolchain: BTreeMap<String, String>,
    /// OS, architecture and each platform probe.
    pub platform: BTreeMap<String, String>,
    /// Each declared variable: the digest of its value, or `unset`.
    pub env: BTreeMap<String, String>,
    /// The digest of the exact argument list.
    pub command: String,
    /// What Edition tells the command: `EDITION_RUN_LINE` and `EDITION_RUN_COMMIT`.
    pub context: BTreeMap<String, String>,
    /// Whether the checkout was exactly HEAD.
    pub clean: bool,
}

impl Parts {
    pub fn digest(&self) -> String {
        crate::util::sha256_hex(serde_json::to_string(self).unwrap_or_default().as_bytes())
    }

    /// The parts that differ from `other`, with the first differing entry of each.
    pub fn differences(&self, other: &Parts) -> Vec<String> {
        fn first(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> String {
            let names: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            names
                .into_iter()
                .find(|k| a.get(*k) != b.get(*k))
                .map(|k| {
                    let show = |v: Option<&String>| v.cloned().unwrap_or_else(|| "absent".into());
                    format!("{k}: {} then, {} now", show(b.get(k)), show(a.get(k)))
                })
                .unwrap_or_default()
        }
        let mut out = Vec::new();
        if self.format != other.format {
            out.push(format!("result format {} then, {} now", other.format, self.format));
        }
        if self.files != other.files {
            out.push(format!("source files {} then, {} now", short(&other.files), short(&self.files)));
        }
        if self.dir != other.dir {
            out.push(format!("directory {} then, {} now", other.dir, self.dir));
        }
        if self.inputs != other.inputs {
            out.push("declared inputs".into());
        }
        if self.clean != other.clean {
            out.push(format!("clean checkout {} then, {} now", other.clean, self.clean));
        }
        for (what, a, b) in [
            ("toolchain", &self.toolchain, &other.toolchain),
            ("platform", &self.platform, &other.platform),
            ("environment", &self.env, &other.env),
            ("line or commit", &self.context, &other.context),
        ] {
            if a != b {
                out.push(format!("{what} ({})", first(a, b)));
            }
        }
        out
    }
}

/// One run's outcome under its key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Outcome {
    pub format: u32,
    pub key: String,
    /// This run's own id; earlier runs of the key stay under theirs.
    pub run: String,
    pub parts: Parts,
    /// The command as it may be shown (URL credentials removed).
    pub argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    pub seconds: f64,
    pub started: String,
    /// Who ran it (`--by`, `$EDITION_ACTOR`, git `user.name`).
    pub by: String,
    pub machine: String,
    /// The commit checked out, and whether the checkout was exactly that commit.
    pub commit: String,
    pub clean: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
}

impl Outcome {
    pub fn passed(&self) -> bool {
        self.exit == Some(0) && self.stopped.is_none()
    }
}

/// One request and what was decided for it: a line of the key's request log.
#[derive(Serialize, Deserialize)]
struct Request {
    at: String,
    by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<String>,
    decision: String,
    commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit: Option<i32>,
    /// The run that ran, or the run whose result was reused.
    run: String,
}

/// What a caller asks of the reuse rules.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub fresh: bool,
    pub independent_of: Option<String>,
    pub request: Option<String>,
    pub by: String,
}

/// The name Edition records when nobody is named; it never counts as independent.
pub const UNNAMED: &str = "unknown";

impl Ask {
    /// Refuses an independent check asked of the member it must be independent of.
    pub fn validate(&self) -> Result<(), String> {
        match &self.independent_of {
            Some(who) if who.is_empty() => Err("--independent-of needs the builder's name".into()),
            Some(_) if self.by.trim().is_empty() || self.by == UNNAMED => {
                Err("an independent check needs your name: pass --by or set EDITION_ACTOR".into())
            }
            Some(who) if *who == self.by => Err(format!(
                "you are {who}: an independent check must be run by someone other than {who}. Ask another member to run it"
            )),
            _ => Ok(()),
        }
    }

    pub fn accepts(&self, outcome: &Outcome) -> bool {
        outcome.passed()
            && self
                .independent_of
                .as_ref()
                .is_none_or(|who| outcome.by != *who && outcome.by != UNNAMED && !outcome.by.trim().is_empty())
    }
}

/// The request id: `--request`, else `$GALLEY_REQUEST` (a Galley ask's id).
pub fn request_id(flag: Option<String>) -> Option<String> {
    flag.or_else(|| std::env::var("GALLEY_REQUEST").ok())
        .filter(|s| !s.is_empty() && s.len() <= 200 && !s.chars().any(char::is_control))
}

// ---------------------------------------------------------------- the key

fn repo_dir(l: &Loaded, git: &Git) -> Result<(PathBuf, String), String> {
    use std::os::unix::ffi::OsStrExt;
    // Only git's own line end is removed: a folder name may end in spaces.
    let out = git.run_bytes(&["rev-parse", "--show-toplevel"])?;
    let out = out.strip_suffix(b"\n").unwrap_or(&out);
    let top = PathBuf::from(std::ffi::OsStr::from_bytes(out));
    let top = top.canonicalize().unwrap_or(top);
    let dir = l.root.strip_prefix(&top).unwrap_or(Path::new("")).to_string_lossy().into_owned();
    Ok((top, dir))
}

/// The key for `argv`, run in this checkout with `context` set, on this machine.
pub fn key(l: &Loaded, git: &Git, argv: &[String], context: &BTreeMap<String, String>) -> Result<Parts, String> {
    let cfg = &l.cfg.reuse;
    let (top, dir) = repo_dir(l, git)?;
    for input in &cfg.inputs {
        if git.ok(&["ls-files", "--error-unmatch", "--", input]) {
            return Err(format!("declared input {input} is tracked by git; list only ignored files"));
        }
    }
    let files = files_digest(git, &top, &l.root, &cfg.inputs)?;
    let program = argv.first().ok_or("no command")?;
    let mut toolchain = BTreeMap::new();
    let probes = if cfg.toolchain.is_empty() { default_toolchain(argv) } else { cfg.toolchain.clone() };
    for probe in &probes {
        toolchain.insert(crate::util::shell_line(probe), run_probe(&l.root, probe)?);
    }
    toolchain.insert(format!("program {program}"), program_digest(&l.root, program)?);
    let mut platform = BTreeMap::new();
    platform.insert("os".into(), std::env::consts::OS.into());
    platform.insert("arch".into(), std::env::consts::ARCH.into());
    for probe in &cfg.platform {
        platform.insert(crate::util::shell_line(probe), run_probe(&l.root, probe)?);
    }
    let mut env = BTreeMap::new();
    let names = if cfg.env.is_empty() { default_env(program) } else { cfg.env.clone() };
    for name in names {
        let value = match std::env::var_os(&name) {
            Some(v) => format!("sha256:{}", &crate::util::sha256_hex(v.as_encoded_bytes())[..16]),
            None => "unset".into(),
        };
        env.insert(name, value);
    }
    Ok(Parts {
        format: FORMAT,
        product: l.cfg.product.clone(),
        dir,
        files,
        inputs: cfg.inputs.clone(),
        toolchain,
        platform,
        env,
        command: command_id(argv),
        context: context.clone(),
        clean: clean(git),
    })
}

/// Whether the checkout is exactly HEAD: nothing changed, staged, untracked, hidden by
/// `assume-unchanged` or `skip-worktree`, or changed in a submodule.
pub fn clean(git: &Git) -> bool {
    let status = git.run(&["status", "--porcelain=v1", "-z", "--untracked-files=normal", "--ignore-submodules=none"]);
    let flags = git.run(&["ls-files", "-v"]);
    // Index flags inside submodules hide changes from their status too.
    let nested = git.run(&["submodule", "foreach", "--quiet", "--recursive", "git ls-files -v"]);
    // A submodule that is not checked out but holds files is not the recorded commit.
    let exported = git.run(&["submodule", "status", "--recursive"]).map(|out| {
        out.lines().filter_map(|l| l.strip_prefix('-')).any(|l| {
            let path = l.split_once(' ').map_or("", |(_, p)| p);
            std::fs::read_dir(git.dir.join(path)).is_ok_and(|mut d| d.next().is_some())
        })
    });
    if exported != Ok(false) {
        return false;
    }
    matches!((status, flags, nested), (Ok(s), Ok(f), Ok(n)) if s.is_empty()
        && f.lines().chain(n.lines()).all(|l| l.starts_with("H ")))
}

/// SHA-256 over every path the command can see and the bytes on disk behind it. Git
/// only names the paths (tracked, plus untracked it does not ignore); the bytes are read
/// here, so no filter, line-ending rule or index flag can hide a change, and nothing is
/// written to the repository.
fn files_digest(git: &Git, top: &Path, root: &Path, inputs: &[String]) -> Result<String, String> {
    let mut hash = crate::util::StreamHash::new(true);
    walk_repo(git, top, &mut hash, 0)?;
    for input in inputs {
        frame(&mut hash, b"input");
        let path = root.join(input);
        if std::fs::symlink_metadata(&path).is_err() {
            return Err(format!("a declared input is missing ({input})"));
        }
        walk_path(&path, Path::new(input), &mut hash)?;
    }
    Ok(hash.finish())
}

fn frame(hash: &mut crate::util::StreamHash, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn walk_repo(git: &Git, top: &Path, hash: &mut crate::util::StreamHash, depth: usize) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let here = Git { dir: top.to_path_buf(), env: git.env.clone() };
    // Tracked paths with their mode and object, then untracked ones, each listed alone so
    // no file name can be read as the other kind of record.
    let tracked = here.run_bytes(&["ls-files", "-z", "--cached", "--stage"])?;
    let untracked = here.run_bytes(&["ls-files", "-z", "--others", "--exclude-standard"])?;
    let mut entries: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
    for record in tracked.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let tab = record.iter().position(|&b| b == b'\t').ok_or("git ls-files printed a record without a path")?;
        let (meta, path) = (&record[..tab], &record[tab + 1..]);
        let gitlink = meta.starts_with(b"160000 ").then(|| meta.to_vec());
        let slot = entries.entry(path.to_vec()).or_insert(None);
        if gitlink.is_some() {
            *slot = gitlink;
        }
    }
    for path in untracked.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        entries.entry(path.to_vec()).or_insert(None);
    }
    for (path, gitlink) in entries {
        let rel = Path::new(std::ffi::OsStr::from_bytes(&path));
        let full = top.join(rel);
        if let Some(meta) = gitlink {
            frame(hash, b"submodule");
            frame(hash, &path);
            frame(hash, &meta);
            if full.join(".git").exists() {
                if depth >= SUBMODULE_DEPTH {
                    return Err(format!("submodules nest deeper than {SUBMODULE_DEPTH} at {}", rel.display()));
                }
                let sub = Git { dir: full.clone(), env: git.env.clone() };
                frame(hash, sub.run(&["rev-parse", "HEAD"]).unwrap_or_default().as_bytes());
                walk_repo(git, &full, hash, depth + 1)?;
            } else {
                // Not initialised: whatever is there is still what the command reads.
                walk_path(&full, rel, hash)?;
            }
            frame(hash, b"end submodule");
            continue;
        }
        walk_path(&full, rel, hash)?;
    }
    Ok(())
}

/// Frames one path: a missing file, a link (its target and, when it reaches a file, that
/// file's bytes), a file (its executable bit and bytes), or a directory's files.
fn walk_path(full: &Path, shown: &Path, hash: &mut crate::util::StreamHash) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    frame(hash, shown.as_os_str().as_encoded_bytes());
    let Ok(meta) = std::fs::symlink_metadata(full) else {
        frame(hash, b"missing");
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(full).map_err(|e| format!("{}: {e}", shown.display()))?;
        frame(hash, b"link");
        frame(hash, target.as_os_str().as_encoded_bytes());
        if std::fs::metadata(full).is_ok_and(|m| m.is_file()) {
            frame(hash, b"reaches");
            file_bytes(full, hash)?;
        }
    } else if meta.is_file() {
        frame(hash, b"file");
        hash.update(&(meta.permissions().mode() & 0o7777).to_be_bytes());
        file_bytes(full, hash)?;
    } else if meta.is_dir() {
        frame(hash, b"dir");
        let mut names: Vec<_> = std::fs::read_dir(full)
            .map_err(|e| format!("{}: {e}", shown.display()))?
            .flatten()
            .map(|e| e.file_name())
            .collect();
        names.sort();
        for name in names {
            walk_path(&full.join(&name), &shown.join(&name), hash)?;
        }
        frame(hash, b"end dir");
    } else {
        frame(hash, b"other");
    }
    Ok(())
}

fn file_bytes(path: &Path, hash: &mut crate::util::StreamHash) -> Result<(), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    hash.update(&len.to_be_bytes());
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            return Ok(());
        }
        hash.update(&buf[..n]);
    }
}

/// Toolchain probes for well-known programs when `[reuse] toolchain` is not set. A
/// rustup `+toolchain` argument is passed to the probes too.
fn default_toolchain(argv: &[String]) -> Vec<Vec<String>> {
    let program = &argv[0];
    let base = Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or(program);
    let plus: Vec<String> = argv.get(1).filter(|a| a.starts_with('+')).cloned().into_iter().collect();
    let v = |tool: &str, args: &[&str]| {
        let mut out = vec![tool.to_string()];
        out.extend(plus.iter().cloned());
        out.extend(args.iter().map(|a| a.to_string()));
        out
    };
    let p = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    match base {
        "cargo" | "rustc" | "cargo-nextest" => vec![v("rustc", &["-Vv"]), v("cargo", &["-V"])],
        "bun" | "bunx" => vec![p(&["bun", "--version"])],
        "node" | "npm" | "npx" | "pnpm" | "yarn" => vec![p(&["node", "--version"])],
        "swift" | "xcodebuild" | "xcrun" => vec![p(&["xcodebuild", "-version"]), p(&["swift", "--version"])],
        "go" => vec![p(&["go", "version"])],
        "python" | "python3" | "uv" | "pytest" => vec![p(&["python3", "--version"])],
        _ => Vec::new(),
    }
}

fn default_env(program: &str) -> Vec<String> {
    let base = Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or(program);
    let names: &[&str] = match base {
        "cargo" | "rustc" | "cargo-nextest" => {
            &["RUSTFLAGS", "RUSTDOCFLAGS", "CARGO_BUILD_TARGET", "CARGO_ENCODED_RUSTFLAGS", "RUSTUP_TOOLCHAIN"]
        }
        "bun" | "bunx" | "node" | "npm" | "npx" | "pnpm" | "yarn" => &["NODE_ENV", "NODE_OPTIONS"],
        "swift" | "xcodebuild" | "xcrun" => &["DEVELOPER_DIR"],
        _ => &[],
    };
    names.iter().map(|n| n.to_string()).collect()
}

/// Reads a stream to its end in a thread, hashing all of it and keeping only its start.
fn drain(mut from: impl Read + Send + 'static) -> mpsc::Receiver<(String, Vec<u8>)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut hash = crate::util::StreamHash::new(true);
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = from.read(&mut buf) {
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            let room = PROBE_KEEP.saturating_sub(kept.len());
            kept.extend_from_slice(&buf[..n.min(room)]);
        }
        let _ = tx.send((hash.finish(), kept));
    });
    rx
}

/// What a probe answers: the first line of its output and the digest of all of it,
/// standard output and standard error both.
fn run_probe(root: &Path, argv: &[String]) -> Result<String, String> {
    let label = crate::util::shell_line(argv);
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("probe `{label}` cannot start: {e}"))?;
    let out = drain(child.stdout.take().ok_or("no probe output")?);
    let err = drain(child.stderr.take().ok_or("no probe output")?);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if started.elapsed() > PROBE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("probe `{label}` took over {} s", PROBE_TIMEOUT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        return Err(format!("probe `{label}` failed ({status})"));
    }
    // A program it started may keep the pipes open; do not wait for that past a moment.
    let read = |rx: mpsc::Receiver<(String, Vec<u8>)>| {
        rx.recv_timeout(Duration::from_secs(2))
            .map_err(|_| format!("probe `{label}` left its output open after it ended"))
    };
    let (out_digest, out_kept) = read(out)?;
    let (err_digest, err_kept) = read(err)?;
    let kept = if out_kept.iter().all(u8::is_ascii_whitespace) { err_kept } else { out_kept };
    let text = String::from_utf8_lossy(&kept);
    let first: String = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(100).collect();
    let digest = crate::util::sha256_hex(format!("{out_digest}{err_digest}").as_bytes());
    Ok(format!("{} sha256:{}", crate::util::redact(&first), &digest[..16]))
}

/// The digest of the program the command starts, after links.
fn program_digest(root: &Path, program: &str) -> Result<String, String> {
    let path = std::env::var("PATH").unwrap_or_default();
    let found = crate::steps::resolve_program(program, root, &path)?;
    let real = found.canonicalize().map_err(|e| format!("{}: {e}", found.display()))?;
    let mut hash = crate::util::StreamHash::new(true);
    file_bytes(&real, &mut hash)?;
    Ok(format!("sha256:{}", &hash.finish()[..16]))
}

fn command_id(argv: &[String]) -> String {
    crate::util::sha256_hex(serde_json::to_string(argv).unwrap_or_default().as_bytes())
}

// ---------------------------------------------------------------- the store

pub struct Store {
    dir: PathBuf,
}

fn valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn short(s: &str) -> &str {
    &s[..s.len().min(SHOWN)]
}

impl Store {
    /// The machine's results for `product`.
    pub fn open(product: &str) -> Result<Store, String> {
        let base = match std::env::var_os("EDITION_RESULTS").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => {
                let state = std::env::var_os("XDG_STATE_HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
                    .ok_or("set HOME or EDITION_RESULTS so results have a place")?;
                std::fs::create_dir_all(&state).map_err(|e| format!("cannot create {}: {e}", state.display()))?;
                let edition = state.join("edition");
                crate::steps::ensure_private_dir(&edition)?;
                edition.join("results")
            }
        };
        if !base.is_absolute() {
            return Err("EDITION_RESULTS must be an absolute path".into());
        }
        crate::steps::ensure_private_dir(&base)?;
        let name: String =
            product.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
        let name = format!("{name}-{}", &crate::util::sha256_hex(product.as_bytes())[..8]);
        let store = Store { dir: base.join(name) };
        store.check()?;
        Ok(store)
    }

    /// The store is still a private directory of yours, not a link; checked before each write.
    fn check(&self) -> Result<(), String> {
        crate::steps::ensure_private_dir(&self.dir)
    }

    pub fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    /// The result under `key`, when it is a private file of yours.
    pub fn get(&self, key: &str) -> Option<Outcome> {
        if !valid_key(key) {
            return None;
        }
        let text = read_private(&self.path(key)).ok()??;
        let outcome: Outcome = serde_json::from_str(&text).ok()?;
        (outcome.format == FORMAT && outcome.key == key && outcome.parts.digest() == key).then_some(outcome)
    }

    /// The result a key prefix names, for `edition reuse show`.
    pub fn find(&self, prefix: &str) -> Result<Outcome, String> {
        if prefix.len() < 8 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("give at least 8 hex characters of a result key".into());
        }
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&self.dir).map_err(|e| e.to_string())?.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(key) = name.strip_suffix(".json").filter(|k| k.len() == 64 && k.starts_with(prefix)) {
                found.push(key.to_string());
            }
        }
        match found.as_slice() {
            [key] => self.get(key).ok_or_else(|| format!("result {key} is unreadable")),
            [] => Err(format!("no result {prefix} for this product on this machine")),
            _ => Err(format!("{prefix} names {} results; give more of the key", found.len())),
        }
    }

    fn save(&self, outcome: &Outcome, release: bool) -> Result<(), String> {
        self.check()?;
        let text = serde_json::to_string_pretty(outcome).map_err(|e| e.to_string())? + "\n";
        // This run's own copy keeps its provenance after a later run of the key.
        crate::steps::write_private(&self.dir.join(format!("{}-{}.run", outcome.key, outcome.run)), &text)?;
        crate::steps::write_private(&self.path(&outcome.key), &text)?;
        let last = self.dir.join(format!("last-{}", &outcome.parts.command[..16]));
        crate::steps::write_private(&last, &format!("{}\n", outcome.key))?;
        if let (true, true, Some(line)) = (release, outcome.clean, &outcome.line) {
            let id =
                release_key(&outcome.parts.product, &outcome.parts.dir, line, &outcome.commit, &outcome.parts.command);
            crate::steps::write_private(&self.dir.join(format!("release-{id}")), &format!("{}\n", outcome.key))?;
        }
        Ok(())
    }

    /// The latest result of the same command, whatever its key, to say what changed.
    pub fn last_of(&self, command: &str) -> Option<Outcome> {
        let text = read_private(&self.dir.join(format!("last-{}", &command[..16]))).ok()??;
        self.get(text.trim())
    }

    fn log(&self, key: &str, request: &Request) -> Result<(), String> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        self.check()?;
        let line = serde_json::to_string(request).map_err(|e| e.to_string())? + "\n";
        let path = self.dir.join(format!("{key}.requests"));
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(crate::steps::NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        let m = f.metadata().map_err(|e| e.to_string())?;
        if !m.is_file() || m.uid() != crate::config::current_uid()? || m.permissions().mode() & 0o077 != 0 {
            return Err(format!("{} must be a private file of yours", path.display()));
        }
        f.write_all(line.as_bytes()).map_err(|e| e.to_string())
    }

    /// Every request made under `key`, oldest first.
    pub fn requests(&self, key: &str) -> Vec<String> {
        read_private(&self.dir.join(format!("{key}.requests")))
            .ok()
            .flatten()
            .map(|t| t.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn lock_file(&self, key: &str) -> Result<std::fs::File, String> {
        use std::os::unix::fs::OpenOptionsExt;
        self.check()?;
        let path = self.dir.join(format!("{key}.lock"));
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(crate::steps::NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))
    }

    /// Holds `key` on this machine so an equivalent request waits instead of running
    /// beside it. The lock is the kernel's: it ends when its holder ends, however it ends.
    pub fn hold(&self, key: &str, interrupted: &dyn Fn() -> bool) -> Result<Option<(Held, bool)>, String> {
        let file = self.lock_file(key)?;
        let mut said = false;
        loop {
            if interrupted() {
                return Ok(None);
            }
            if flock(&file, LOCK_EX | LOCK_NB)? {
                return Ok(Some((Held(file), said)));
            }
            if !said {
                crate::warn!(
                    "edition: the same check is already running on this machine; waiting for its result instead of running it twice"
                );
                said = true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// A shared hold on `key` while no run of it is in progress, kept while a record is read.
    fn idle(&self, key: &str) -> Result<Option<std::fs::File>, String> {
        let file = self.lock_file(key)?;
        Ok(flock(&file, LOCK_SH | LOCK_NB)?.then_some(file))
    }

    /// Forgets the release record of a line-bound check that did not pass and stay kept.
    fn forget_release(&self, id: &str) -> Result<(), String> {
        self.check()?;
        match std::fs::remove_file(self.dir.join(format!("release-{id}"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}

const LOCK_SH: i32 = 1;
const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;

#[cfg(target_os = "linux")]
const EWOULDBLOCK: i32 = 11;
#[cfg(target_os = "macos")]
const EWOULDBLOCK: i32 = 35;

/// Takes the lock: `Ok(true)` held, `Ok(false)` someone else holds it, `Err` when locking
/// itself fails (which must not look like waiting for someone).
fn flock(file: &std::fs::File, op: i32) -> Result<bool, String> {
    extern "C" {
        #[link_name = "flock"]
        fn sys_flock(fd: i32, operation: i32) -> i32;
    }
    // SAFETY: the descriptor belongs to `file`, which outlives the call.
    if unsafe { sys_flock(file.as_raw_fd(), op) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(EWOULDBLOCK) => Ok(false),
        _ => Err(format!("cannot lock a result: {error}")),
    }
}

/// A held key; dropping it (or the process ending) lets the next request look again.
pub struct Held(#[allow(dead_code)] std::fs::File);

fn release_key(product: &str, dir: &str, line: &str, commit: &str, command: &str) -> String {
    let fields = [FORMAT.to_string(), product.into(), dir.into(), line.into(), commit.into(), command.into()];
    crate::util::sha256_hex(serde_json::to_string(&fields).unwrap_or_default().as_bytes())[..32].to_string()
}

/// A file's text when it is a regular file you own that no one else can read or write;
/// `None` when it does not exist.
fn read_private(path: &Path) -> Result<Option<String>, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let mut f = match std::fs::OpenOptions::new().read(true).custom_flags(crate::steps::NOFOLLOW).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() || m.uid() != crate::config::current_uid()? || m.permissions().mode() & 0o077 != 0 {
        return Err(format!("{} must be a private file of yours", path.display()));
    }
    let mut text = String::new();
    f.read_to_string(&mut text).map_err(|e| e.to_string())?;
    Ok(Some(text))
}

// ---------------------------------------------------------------- deciding

/// What to do for one request.
pub enum Decision {
    /// Answer with this passing result; the command does not run.
    Reuse(Box<Outcome>),
    /// Run, holding the key (when there is one) so equivalent requests wait.
    Run { held: Option<Held> },
    /// Interrupted while waiting.
    Interrupted,
}

/// A request on this machine: the key, the store and what was decided.
pub struct Plan {
    pub parts: Option<Parts>,
    pub argv: Vec<String>,
    pub clean: bool,
    pub store: Option<Store>,
    pub ask: Ask,
    context: BTreeMap<String, String>,
    /// `edition check`: a clean pass here is a release record for the line's commit.
    release: Option<String>,
    /// Standard input carries data, decided once: it is passed through and nothing is kept.
    pub stdin_data: bool,
    product: String,
}

/// Whether standard input carries data (a pipe or a file), which no key can describe.
pub fn stdin_carries_data() -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata("/dev/stdin").is_ok_and(|m| m.file_type().is_fifo() || m.is_file() && m.len() > 0)
}

impl Plan {
    /// Works out the key. A key that cannot be made (a probe fails, a declared input is
    /// missing) means the request runs and leaves no reusable result; it says why.
    pub fn new(
        l: &Loaded,
        git: &Git,
        argv: &[String],
        context: BTreeMap<String, String>,
        ask: Ask,
        release: bool,
    ) -> Result<Plan, String> {
        ask.validate()?;
        let store = match Store::open(&l.cfg.product) {
            Ok(s) => Some(s),
            Err(e) => {
                crate::warn!("edition: results are not kept: {e}");
                None
            }
        };
        let stdin_data = stdin_carries_data();
        let parts = if stdin_data {
            crate::warn!("edition: standard input carries data, which no key describes, so nothing is reused or kept");
            None
        } else {
            match key(l, git, argv, &context) {
                Ok(p) => Some(p),
                Err(e) => {
                    crate::warn!("edition: no result key, so nothing is reused or kept: {e}");
                    None
                }
            }
        };
        let release = match (release, context.get("EDITION_RUN_LINE"), context.get("EDITION_RUN_COMMIT")) {
            (true, Some(line), Some(commit)) => {
                let line = line.split_once(':').map_or(line.as_str(), |(_, l)| l);
                let (_, dir) = repo_dir(l, git)?;
                Some(release_key(&l.cfg.product, &dir, line, commit, &command_id(argv)))
            }
            _ => None,
        };
        let clean = parts.as_ref().map_or_else(|| clean(git), |p| p.clean);
        // A new check of the line's commit supersedes its release record until it passes.
        if let (Some(id), Some(store)) = (&release, &store) {
            store.forget_release(id)?;
        }
        Ok(Plan {
            parts,
            argv: argv.to_vec(),
            clean,
            store,
            ask,
            context,
            release,
            stdin_data,
            product: l.cfg.product.clone(),
        })
    }

    /// A reused clean pass of `edition check` stands for its line's commit again. Called
    /// last, once the reuse is reported and no signal is pending.
    pub fn restore_release(&self, reused: &Outcome) -> Result<(), String> {
        if let (Some(store), Some(id), true) = (&self.store, &self.release, reused.clean) {
            store.check()?;
            crate::steps::write_private(&store.dir.join(format!("release-{id}")), &format!("{}\n", reused.key))?;
        }
        Ok(())
    }

    /// A release-bound check that did not pass and stay kept leaves no release record.
    pub fn settle_release(&self, kept_pass: bool) -> Result<(), String> {
        match (&self.release, &self.store, kept_pass) {
            (Some(id), Some(store), false) => store.forget_release(id),
            (Some(id), None, false) => Store::open(&self.product).and_then(|s| s.forget_release(id)),
            _ => Ok(()),
        }
    }

    pub fn key(&self) -> Option<String> {
        self.parts.as_ref().map(Parts::digest)
    }

    pub fn decide(
        &self,
        l: &Loaded,
        git: &Git,
        reuse_off: bool,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Decision, String> {
        let (Some(store), Some(parts)) = (&self.store, &self.parts) else { return Ok(Decision::Run { held: None }) };
        let key = parts.digest();
        // Every run holds its key, a fresh one too, so nothing reuses the older result
        // while a repeat of it is under way.
        let Some((held, waited)) = store.hold(&key, interrupted)? else { return Ok(Decision::Interrupted) };
        if waited {
            // The checkout may have changed while this waited.
            let now = key_now(l, git, &self.argv, &self.context)?;
            if now != *parts {
                return Err(format!(
                    "the checkout changed while this waited ({}); run again",
                    now.differences(parts).join("; ")
                ));
            }
        }
        if reuse_off || self.ask.fresh {
            return Ok(Decision::Run { held: Some(held) });
        }
        if let Some(found) = store.get(&key).filter(|o| self.ask.accepts(o)) {
            return Ok(Decision::Reuse(Box::new(found)));
        }
        match (store.get(&key), store.last_of(&parts.command)) {
            (Some(same), _) => {
                let why = if same.passed() { format!("it was {}'s", same.by) } else { "it did not pass".into() };
                crate::warn!("edition: running; the result for this exact key is not reusable: {why}");
            }
            (None, Some(last)) => {
                let changed = parts.differences(&last.parts);
                if !changed.is_empty() {
                    crate::warn!(
                        "edition: running; the last result of this command ({}, {}) does not apply: {}",
                        &last.key[..SHOWN],
                        last.started,
                        changed.join("; ")
                    );
                }
            }
            (None, None) => {}
        }
        Ok(Decision::Run { held: Some(held) })
    }

    /// Records that `reused` answered this request, and says so.
    pub fn reused(&self, reused: &Outcome, commit: &str) -> Result<(), String> {
        if let Some(store) = &self.store {
            store.log(
                &reused.key,
                &Request {
                    at: crate::util::now_utc(),
                    by: self.ask.by.clone(),
                    request: self.ask.request.clone(),
                    decision: "reused".into(),
                    commit: commit.to_string(),
                    exit: reused.exit,
                    run: reused.run.clone(),
                },
            )?;
        }
        crate::warn!(
            "edition: reused the passing result {} from {} by {} on {} ({:.0} s not run again); --fresh runs it again",
            &reused.key[..SHOWN],
            reused.started,
            reused.by,
            reused.machine,
            reused.seconds
        );
        Ok(())
    }

    /// Records a run's outcome under its key, if the source is still what the key says.
    #[allow(clippy::too_many_arguments)]
    pub fn ran(
        &self,
        l: &Loaded,
        git: &Git,
        commit: &str,
        line: Option<String>,
        started: String,
        seconds: f64,
        exit: Option<i32>,
        stopped: Option<String>,
    ) -> Result<Option<Outcome>, String> {
        let (Some(store), Some(parts)) = (&self.store, &self.parts) else { return Ok(None) };
        let key = parts.digest();
        let run = crate::util::random_hex(8)?;
        let after = key_now(l, git, &self.argv, &self.context);
        let head = git.resolve("HEAD").unwrap_or_default();
        let same = after.as_ref().is_ok_and(|p| *p == *parts) && head == commit;
        let outcome = Outcome {
            format: FORMAT,
            key: key.clone(),
            run: run.clone(),
            parts: parts.clone(),
            argv: self.argv.iter().map(|a| crate::util::redact(a)).collect(),
            exit,
            stopped,
            seconds,
            started: started.clone(),
            by: self.ask.by.clone(),
            machine: machine(),
            commit: commit.to_string(),
            clean: self.clean,
            line,
            request: self.ask.request.clone(),
        };
        if same {
            store.save(&outcome, self.release.is_some())?;
        }
        let decision = if same { "ran" } else { "ran, not kept: the source changed during the run" };
        store.log(
            &key,
            &Request {
                at: started,
                by: self.ask.by.clone(),
                request: self.ask.request.clone(),
                decision: decision.into(),
                commit: commit.to_string(),
                exit: outcome.exit,
                run,
            },
        )?;
        if !same {
            let what = match &after {
                Ok(_) if head != commit => format!("HEAD is {} now", &head[..head.len().min(8)]),
                Ok(p) => p.differences(parts).join("; "),
                Err(e) => e.clone(),
            };
            crate::warn!("edition: the result is not kept: the source changed while it ran ({what})");
            return Ok(None);
        }
        crate::warn!("edition: result {} recorded (edition reuse show {})", &key[..SHOWN], &key[..SHOWN]);
        Ok(Some(outcome))
    }
}

fn key_now(l: &Loaded, git: &Git, argv: &[String], context: &BTreeMap<String, String>) -> Result<Parts, String> {
    key(l, git, argv, context)
}

/// This machine's name.
pub fn machine() -> String {
    extern "C" {
        fn gethostname(name: *mut u8, len: usize) -> i32;
    }
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is writable for its whole length.
    if unsafe { gethostname(buf.as_mut_ptr(), buf.len()) } != 0 {
        return "unknown".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// The passing `edition check` of `argv` on `commit` as the tip of `line`, from a clean
/// checkout on this machine, for a release. It only reads records: no probe or program
/// of the repository runs.
pub fn passing_for_commit(l: &Loaded, git: &Git, argv: &[String], line: &str, commit: &str) -> Result<Outcome, String> {
    let (_, dir) = repo_dir(l, git)?;
    let store = Store::open(&l.cfg.product)?;
    let id = release_key(&l.cfg.product, &dir, line, commit, &command_id(argv));
    let Some(key) = read_private(&store.dir.join(format!("release-{id}")))?.map(|t| t.trim().to_string()) else {
        return Err("there is no clean `edition check` of it on this machine".into());
    };
    let Some(_idle) = store.idle(&key)? else {
        return Err("a run of it is in progress; wait for its result".into());
    };
    match store.get(&key) {
        Some(o) if o.passed() && o.clean && o.commit == commit => Ok(o),
        Some(o) if o.commit == commit => Err("its last result failed".into()),
        _ => Err("its last result is unreadable".into()),
    }
}
