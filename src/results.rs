//! Verified results, and when an equivalent request reuses one instead of running again.
//!
//! A check is the same check when five things match: the source tree the command sees
//! (tracked files, draft changes, untracked files git does not ignore, and the declared
//! `[reuse] inputs`), the toolchain, the platform, the declared environment, and the
//! command itself. Their digest is the result's key. Every run writes a result under
//! that key, pass or fail, and every request (run or reused) is appended to the key's
//! request log, so both requests and their decisions stay.
//!
//! The rules, each held by a scenario test:
//! - Only a passing, unstopped result is reused. A failure is recorded and run again.
//! - `--fresh` always runs (a fresh repeat, a probe of a target, a device observation).
//! - `--independent-of WHO` never reuses a result WHO produced, and refuses when the
//!   caller is WHO: an independent check by the builder says nothing new.
//! - Equivalent requests on one machine run once: a second request waits for the
//!   first and then reuses its result instead of taking a second slot on the machine.
//! - A release tag needs a passing result for the tag commit's own tree.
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
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Changes whenever the meaning of a key changes, so older results never match.
pub const FORMAT: u32 = 1;
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const SHOWN: usize = 12;

/// What a key is made of. Its digest is SHA-256 over its JSON, fields in this order.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Parts {
    pub format: u32,
    pub product: String,
    /// The git tree of what the command sees.
    pub tree: String,
    /// The declared ignored inputs whose contents are in `tree`.
    pub inputs: Vec<String>,
    /// Each toolchain probe, and the command's own program, with what it answered.
    pub toolchain: BTreeMap<String, String>,
    /// OS, architecture and each platform probe.
    pub platform: BTreeMap<String, String>,
    /// Each declared variable: the digest of its value, or `unset`.
    pub env: BTreeMap<String, String>,
    /// The command, exactly.
    pub argv: Vec<String>,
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
        if self.tree != other.tree {
            out.push(format!("source tree {} then, {} now", short(&other.tree), short(&self.tree)));
        }
        if self.inputs != other.inputs {
            out.push("declared inputs".into());
        }
        for (what, a, b) in [
            ("toolchain", &self.toolchain, &other.toolchain),
            ("platform", &self.platform, &other.platform),
            ("environment", &self.env, &other.env),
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
    pub parts: Parts,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    pub seconds: f64,
    pub started: String,
    /// Who ran it (`--by`, `$EDITION_ACTOR`, git `user.name`).
    pub by: String,
    pub machine: String,
    /// The commit checked out, and whether the tree was exactly that commit's.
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
    /// For a reuse: the run it reused.
    #[serde(skip_serializing_if = "Option::is_none")]
    reused: Option<String>,
}

/// Where the source comes from.
#[derive(Clone, Copy)]
pub enum Source<'a> {
    /// This checkout as it is, draft changes included.
    Worktree,
    /// A commit's own tree (a release tag's evidence).
    Commit(&'a str),
}

/// What a caller asks of the reuse rules.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub fresh: bool,
    pub independent_of: Option<String>,
    pub request: Option<String>,
    pub by: String,
}

impl Ask {
    /// Refuses an independent check asked of the member it must be independent of.
    pub fn validate(&self) -> Result<(), String> {
        match &self.independent_of {
            Some(who) if who.is_empty() => Err("--independent-of needs the builder's name".into()),
            Some(who) if *who == self.by => Err(format!(
                "you are {who}: an independent check must be run by someone other than {who}. Ask another member to run it"
            )),
            _ => Ok(()),
        }
    }

    pub fn accepts(&self, outcome: &Outcome) -> bool {
        outcome.passed() && self.independent_of.as_ref().is_none_or(|who| outcome.by != *who)
    }
}

/// The request id: `--request`, else `$GALLEY_REQUEST` (a Galley ask's id).
pub fn request_id(flag: Option<String>) -> Option<String> {
    flag.or_else(|| std::env::var("GALLEY_REQUEST").ok())
        .filter(|s| !s.is_empty() && s.len() <= 200 && !s.chars().any(char::is_control))
}

// ---------------------------------------------------------------- the key

/// The key for `argv` run on `source`, from the configuration and this machine.
pub fn key(l: &Loaded, git: &Git, argv: &[String], source: Source) -> Result<(Parts, bool), String> {
    let cfg = &l.cfg.reuse;
    let (tree, clean) = tree(git, source, &cfg.inputs)?;
    let program = argv.first().ok_or("no command")?;
    let mut toolchain = BTreeMap::new();
    let probes = if cfg.toolchain.is_empty() { default_toolchain(program) } else { cfg.toolchain.clone() };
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
    let parts = Parts {
        format: FORMAT,
        product: l.cfg.product.clone(),
        tree,
        inputs: cfg.inputs.clone(),
        toolchain,
        platform,
        env,
        argv: argv.to_vec(),
    };
    Ok((parts, clean))
}

/// The tree of what the command sees, through a private index so the real one is
/// untouched, and whether it is exactly HEAD's tree.
fn tree(git: &Git, source: Source, inputs: &[String]) -> Result<(String, bool), String> {
    let index = git.run(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        &format!("edition-index-{}", crate::util::random_hex(8)?),
    ])?;
    let _gone = Remove(vec![PathBuf::from(&index), PathBuf::from(format!("{index}.lock"))]);
    let mut g = git.clone();
    g.env.push(("GIT_INDEX_FILE".into(), index.clone()));
    let clean = match source {
        Source::Worktree => {
            // Start from the real index so unchanged files are not hashed again.
            let real = git.run(&["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
            if std::fs::copy(&real, &index).is_err() {
                g.run(&["read-tree", "--empty"])?;
            }
            g.run(&["add", "--all", "--", ":/"])?;
            let worktree = g.run(&["write-tree"])?;
            git.tree("HEAD").is_some_and(|head| head == worktree)
        }
        Source::Commit(commit) => {
            g.run(&["read-tree", &format!("{commit}^{{tree}}")])?;
            true
        }
    };
    if !inputs.is_empty() {
        let mut args = vec!["add", "--force", "--"];
        args.extend(inputs.iter().map(String::as_str));
        g.run(&args).map_err(|e| format!("a declared input is missing ({e})"))?;
    }
    Ok((g.run(&["write-tree"])?, clean))
}

struct Remove(Vec<PathBuf>);
impl Drop for Remove {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Toolchain probes for well-known programs when `[reuse] toolchain` is not set.
fn default_toolchain(program: &str) -> Vec<Vec<String>> {
    let base = Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or(program);
    let v = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    match base {
        "cargo" | "rustc" | "cargo-nextest" => vec![v(&["rustc", "-Vv"]), v(&["cargo", "-V"])],
        "bun" | "bunx" => vec![v(&["bun", "--version"])],
        "node" | "npm" | "npx" | "pnpm" | "yarn" => vec![v(&["node", "--version"])],
        "swift" | "xcodebuild" | "xcrun" => vec![v(&["xcodebuild", "-version"]), v(&["swift", "--version"])],
        "go" => vec![v(&["go", "version"])],
        "python" | "python3" | "uv" | "pytest" => vec![v(&["python3", "--version"])],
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

/// What a probe answers: its first line and the digest of all of its output.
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
    let mut out = child.stdout.take().ok_or("no probe output")?;
    let mut err = child.stderr.take().ok_or("no probe output")?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        bytes
    });
    let errors = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = err.read_to_end(&mut bytes);
        bytes
    });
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
    let stdout = reader.join().unwrap_or_default();
    let stderr = errors.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("probe `{label}` failed ({status})"));
    }
    let bytes = if stdout.iter().all(u8::is_ascii_whitespace) { stderr } else { stdout };
    let text = String::from_utf8_lossy(&bytes);
    let first: String = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(100).collect();
    Ok(format!("{first} sha256:{}", &crate::util::sha256_hex(&bytes)[..16]))
}

/// The digest of the program the command starts, after links.
fn program_digest(root: &Path, program: &str) -> Result<String, String> {
    let path = std::env::var("PATH").unwrap_or_default();
    let found = crate::steps::resolve_program(program, root, &path)?;
    let real = found.canonicalize().map_err(|e| format!("{}: {e}", found.display()))?;
    let mut file = std::fs::File::open(&real).map_err(|e| format!("{}: {e}", real.display()))?;
    let mut hash = crate::util::StreamHash::new(true);
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("sha256:{}", &hash.finish()[..16]))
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
        let dir = base.join(name);
        crate::steps::ensure_private_dir(&dir)?;
        Ok(Store { dir })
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
            if let Some(key) = name.strip_suffix(".json").filter(|k| k.starts_with(prefix)) {
                found.push(key.to_string());
            }
        }
        match found.as_slice() {
            [key] => self.get(key).ok_or_else(|| format!("result {key} is unreadable")),
            [] => Err(format!("no result {prefix} for this product on this machine")),
            _ => Err(format!("{prefix} names {} results; give more of the key", found.len())),
        }
    }

    pub fn save(&self, outcome: &Outcome) -> Result<(), String> {
        let text = serde_json::to_string_pretty(outcome).map_err(|e| e.to_string())?;
        crate::steps::write_private(&self.path(&outcome.key), &format!("{text}\n"))?;
        let last = self.dir.join(format!("last-{}", argv_id(&outcome.parts.argv)));
        crate::steps::write_private(&last, &format!("{}\n", outcome.key))
    }

    /// The latest result of the same command, whatever its key, to say what changed.
    pub fn last_of(&self, argv: &[String]) -> Option<Outcome> {
        let text = read_private(&self.dir.join(format!("last-{}", argv_id(argv)))).ok()??;
        self.get(text.trim())
    }

    fn log(&self, key: &str, request: &Request) -> Result<(), String> {
        use std::os::unix::fs::OpenOptionsExt;
        let line = serde_json::to_string(request).map_err(|e| e.to_string())? + "\n";
        let path = self.dir.join(format!("{key}.requests"));
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(crate::steps::NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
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

    /// Holds `key` on this machine so an equivalent request waits instead of running
    /// beside it. A holder that died leaves a lock that the next request takes over.
    pub fn hold(&self, key: &str, interrupted: &dyn Fn() -> bool) -> Result<Option<Held>, String> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.dir.join(format!("{key}.lock"));
        let mut said = false;
        loop {
            if interrupted() {
                return Ok(None);
            }
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(crate::steps::NOFOLLOW)
                .open(&path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{} {}", std::process::id(), crate::util::now_utc());
                    return Ok(Some(Held(path)));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let text = read_private(&path).ok().flatten().unwrap_or_default();
                    let pid = text.split(' ').next().and_then(|p| p.parse::<i32>().ok()).unwrap_or(0);
                    if pid <= 0 || !alive(pid) {
                        // The holder is gone; only its own lock is removed.
                        if read_private(&path).ok().flatten().unwrap_or_default() == text {
                            let _ = std::fs::remove_file(&path);
                        }
                        continue;
                    }
                    if !said {
                        let since = text.split(' ').nth(1).unwrap_or("").trim();
                        crate::warn!(
                            "edition: the same check is already running on this machine (process {pid}, since {since}); waiting for its result instead of running it twice (--fresh runs it now)"
                        );
                        said = true;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(format!("cannot hold {}: {e}", path.display())),
            }
        }
    }
}

/// A held key; dropping it lets the next equivalent request look again.
pub struct Held(PathBuf);
impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn argv_id(argv: &[String]) -> String {
    crate::util::sha256_hex(serde_json::to_string(argv).unwrap_or_default().as_bytes())[..16].to_string()
}

fn alive(pid: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { kill(pid, 0) == 0 }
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
    /// Run, holding the key (when reuse applies) so equivalent requests wait.
    Run { held: Option<Held> },
    /// Interrupted while waiting.
    Interrupted,
}

/// A request on this machine: the key, the store and what was decided.
pub struct Plan {
    pub parts: Option<Parts>,
    pub clean: bool,
    pub store: Option<Store>,
    pub ask: Ask,
}

impl Plan {
    /// Works out the key. A key that cannot be made (a probe fails, a declared input is
    /// missing) means the request runs and leaves no reusable result; it says why.
    pub fn new(l: &Loaded, git: &Git, argv: &[String], ask: Ask) -> Result<Plan, String> {
        ask.validate()?;
        let store = match Store::open(&l.cfg.product) {
            Ok(s) => Some(s),
            Err(e) => {
                crate::warn!("edition: results are not kept: {e}");
                None
            }
        };
        let (parts, clean) = match key(l, git, argv, Source::Worktree) {
            Ok((p, c)) => (Some(p), c),
            Err(e) => {
                crate::warn!("edition: no result key, so nothing is reused or kept: {e}");
                (None, false)
            }
        };
        Ok(Plan { parts, clean, store, ask })
    }

    pub fn key(&self) -> Option<String> {
        self.parts.as_ref().map(Parts::digest)
    }

    pub fn decide(&self, reuse_off: bool, interrupted: &dyn Fn() -> bool) -> Result<Decision, String> {
        let (Some(store), Some(key)) = (&self.store, self.key()) else { return Ok(Decision::Run { held: None }) };
        if reuse_off || self.ask.fresh {
            return Ok(Decision::Run { held: None });
        }
        let Some(held) = store.hold(&key, interrupted)? else { return Ok(Decision::Interrupted) };
        if let Some(found) = store.get(&key).filter(|o| self.ask.accepts(o)) {
            return Ok(Decision::Reuse(Box::new(found)));
        }
        if let (Some(parts), Some(last)) = (&self.parts, store.last_of(&parts_argv(&self.parts))) {
            if last.key != key {
                let changed = parts.differences(&last.parts);
                if !changed.is_empty() {
                    crate::warn!(
                        "edition: running; the last result of this command ({}, {}) does not apply: {}",
                        &last.key[..SHOWN],
                        last.started,
                        changed.join("; ")
                    );
                }
            } else if !self.ask.accepts(&last) {
                let why = if last.passed() { format!("it was {}'s", last.by) } else { "it did not pass".into() };
                crate::warn!("edition: running; the result for this exact key is not reusable: {why}");
            }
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
                    reused: Some(reused.started.clone()),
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

    /// Records a run's outcome under its key.
    #[allow(clippy::too_many_arguments)]
    pub fn ran(
        &self,
        commit: &str,
        line: Option<String>,
        started: String,
        seconds: f64,
        exit: Option<i32>,
        stopped: Option<String>,
    ) -> Result<Option<Outcome>, String> {
        let (Some(store), Some(parts)) = (&self.store, &self.parts) else { return Ok(None) };
        let key = parts.digest();
        let outcome = Outcome {
            format: FORMAT,
            key: key.clone(),
            parts: parts.clone(),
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
        store.save(&outcome)?;
        store.log(
            &key,
            &Request {
                at: started,
                by: self.ask.by.clone(),
                request: self.ask.request.clone(),
                decision: "ran".into(),
                commit: commit.to_string(),
                exit: outcome.exit,
                reused: None,
            },
        )?;
        crate::warn!("edition: result {} recorded (edition reuse show {})", &key[..SHOWN], &key[..SHOWN]);
        Ok(Some(outcome))
    }
}

fn parts_argv(parts: &Option<Parts>) -> Vec<String> {
    parts.as_ref().map(|p| p.argv.clone()).unwrap_or_default()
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

/// The passing result of `argv` for `commit`'s own tree on this machine, for a release.
pub fn passing_for_commit(l: &Loaded, git: &Git, argv: &[String], commit: &str) -> Result<Outcome, String> {
    let (parts, _) = key(l, git, argv, Source::Commit(commit))?;
    let store = Store::open(&l.cfg.product)?;
    let key = parts.digest();
    match store.get(&key) {
        Some(o) if o.passed() => Ok(o),
        Some(_) => Err("its last result failed".into()),
        None => match store.last_of(argv) {
            Some(last) => Err(format!("the last result does not apply: {}", parts.differences(&last.parts).join("; "))),
            None => Err("there is no result for it on this machine".into()),
        },
    }
}
