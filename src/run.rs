use crate::config::Loaded;
use crate::git::{Git, Refs};
use crate::policy::RemoteView;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(50);
const GRACE: Duration = Duration::from_secs(10);
const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;
static INTERRUPTION: AtomicI32 = AtomicI32::new(0);

extern "C" fn remember_interruption(signal: i32) {
    let _ = INTERRUPTION.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

fn catch_interruptions() -> Result<(), String> {
    extern "C" {
        #[link_name = "signal"]
        fn set_handler(signal: i32, handler: extern "C" fn(i32)) -> usize;
    }
    for signal in [SIGTERM, SIGINT, SIGHUP] {
        // SAFETY: the handler has the C ABI and performs only a lock-free atomic operation.
        if unsafe { set_handler(signal, remember_interruption) } == usize::MAX {
            return Err(format!("cannot handle signal {signal}: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn interruption_exit() -> Option<i32> {
    let signal = INTERRUPTION.load(Ordering::Relaxed);
    (signal != 0).then_some(128 + signal)
}

#[derive(Deserialize, Serialize)]
struct RunRecord {
    line: String,
    commit: String,
    argv: Vec<String>,
    started: String,
    seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped: Option<String>,
}

const RUNS_DIR: &str = ".edition/runs";

fn record_name(commit: &str) -> String {
    format!("{RUNS_DIR}/{commit}.json")
}

fn record_path(root: &Path, git: &Git, commit: &str) -> Result<PathBuf, String> {
    let state = root.join(".edition");
    crate::steps::ensure_private_dir(&state)?;
    let name = record_name(commit);
    let ignore = state.join(".gitignore");
    if !git.ok(&["check-ignore", "-q", "--", &name])
        && ignore.symlink_metadata().is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        crate::steps::write_private(&ignore, "*\n")?;
    }
    if !git.ok(&["check-ignore", "-q", "--", &name]) || git.is_tracked(&name) {
        return Err(format!("{name} must be ignored by git; add /{RUNS_DIR}/ to .gitignore"));
    }
    crate::steps::ensure_private_dir(&root.join(RUNS_DIR))?;
    let path = root.join(&name);
    if path.symlink_metadata().is_ok() {
        crate::safefs::checked(root, &name)?;
    }
    Ok(path)
}

/// Returns the start time of the passing check for this exact branch, commit and argv.
pub fn passing_check(root: &Path, git: &Git, line: &str, commit: &str, expected: &[String]) -> Option<String> {
    let name = record_name(commit);
    let path = crate::safefs::checked(root, &name).ok()?;
    let uid = crate::config::current_uid().ok()?;
    for rel in [".edition", RUNS_DIR] {
        crate::steps::ensure_private_dir(&root.join(rel)).ok()?;
    }
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.permissions().mode() & 0o077 != 0
        || !git.ok(&["check-ignore", "-q", "--", &name])
    {
        return None;
    }
    let raw = crate::safefs::read(root, &name).ok()?;
    let run: RunRecord = serde_json::from_str(&raw).ok()?;
    (run.line == line && run.commit == commit && run.argv == expected && run.exit == Some(0) && run.stopped.is_none())
        .then_some(run.started)
}

pub fn on_line(config: &Loaded, git: Git, name: Option<String>, every: u64, command: &[String]) -> Result<i32, String> {
    let head = git.resolve("HEAD").ok_or("cannot resolve HEAD")?;
    let remote = &config.cfg.remote;
    let view = RemoteView::build(&git, remote, true)?;
    let line = resolve_line(&git, name, &view.branches, remote, &head)?;
    let tip = view.branch(&line).ok_or_else(|| format!("{line} has no tip on {remote}"))?;
    if head != tip {
        let (head, tip) = (&head[..8], &tip[..8]);
        return Err(format!(
            "{line} is at {tip} now; this checkout is {head}, which it replaced. Check out {tip} and run again."
        ));
    }
    let product = &config.cfg.product;
    if !crate::util::valid_ref(&line)
        || product.is_empty()
        || !product.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-/".contains(&c))
        || head.len() != 40
    {
        return Err("this product and branch must form a Pressroom line and HEAD must be a 40-digit commit".into());
    }
    let dirty =
        git.run(&["status", "--porcelain=v1", "--untracked-files=no", "--ignore-submodules=untracked", "-z"])?;
    if !dirty.is_empty() {
        return Err(format!("{line} is at {} and this checkout has tracked changes. Commit and push them or restore the tracked tree and run again.", &head[..8]));
    }

    let path = record_path(&config.root, &git, &head)?;
    catch_interruptions()?;
    if let Some(code) = interruption_exit() {
        return Ok(code);
    }
    let started = crate::util::now_utc();
    let start = Instant::now();
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(&config.root)
        .env("EDITION_RUN_LINE", format!("{product}:{line}"))
        .env("EDITION_RUN_COMMIT", &head)
        .process_group(0)
        .spawn()
        .map_err(|err| format!("cannot start {}: {err}", command[0]))?;

    let interval = Duration::from_secs(every);
    let mut last_read = Instant::now();
    let mut read: Option<mpsc::Receiver<Result<Option<String>, String>>> = None;
    let mut warned = false;
    let (exit, stopped) = loop {
        if let Some(code) = interruption_exit() {
            end_group(&mut child)?;
            break (Some(code), None);
        }
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            break (Some(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))), None);
        }
        if let Some(result) = read.as_ref().and_then(|rx| rx.try_recv().ok()) {
            read = None;
            match result {
                Ok(Some(tip)) if tip != head => {
                    let subject = read_subject(git.clone(), view.fetch_url, tip.clone());
                    end_group(&mut child)?;
                    let subject =
                        subject.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| "subject unavailable".into());
                    crate::warn!("stopped: {line} moved to {} ({subject}); run again on it", &tip[..8]);
                    break (None, Some(format!("stopped: superseded by {tip}")));
                }
                Ok(None) => {
                    end_group(&mut child)?;
                    crate::warn!("stopped: {line} was removed from {remote}; restore it and run again");
                    break (None, Some(format!("stopped: {line} was removed from {remote}")));
                }
                Err(reason) if !warned => {
                    crate::warn!("edition: cannot read {line} from {remote}; continuing: {reason}");
                    warned = true;
                }
                _ => {}
            }
        }
        if read.is_none() && last_read.elapsed() >= interval {
            last_read = Instant::now();
            let (tx, rx) = mpsc::channel();
            let (git, url, line) = (git.clone(), view.fetch_url.clone(), line.clone());
            thread::spawn(move || {
                let result = crate::gitcfg::audit(&git)
                    .and_then(|_| git.ls_remote(&url))
                    .map(|(heads, _)| heads.into_iter().find_map(|(name, sha)| (name == line).then_some(sha)));
                let _ = tx.send(result);
            });
            read = Some(rx);
        }
        thread::sleep(TICK);
    };
    let interrupted = interruption_exit();
    let run = RunRecord {
        line,
        commit: head,
        argv: command.to_vec(),
        started,
        seconds: start.elapsed().as_secs_f64(),
        exit: interrupted.or(exit),
        stopped: stopped.filter(|_| interrupted.is_none()),
    };
    let text = serde_json::to_string_pretty(&run).map_err(|e| e.to_string())?;
    // The run may have changed its checkout. Recheck the ignored path and private directories.
    let saved = record_path(&config.root, &git, &run.commit)
        .and_then(|_| crate::steps::write_private(&path, &format!("{text}\n")));
    if let Some(code) = interruption_exit() {
        if let Err(error) = saved {
            crate::warn!("edition: could not save the interrupted run: {error}");
        }
        return Ok(code);
    }
    saved?;
    Ok(exit.unwrap_or(3))
}

fn resolve_line(git: &Git, name: Option<String>, heads: &Refs, remote: &str, head: &str) -> Result<String, String> {
    if let Some(name) = name {
        return Ok(name);
    }
    if let Ok(branch) = git.run(&["symbolic-ref", "--quiet", "HEAD"]) {
        if let Some(branch) = branch.strip_prefix("refs/heads/") {
            return Ok(branch.to_string());
        }
    }
    let matches: Vec<_> = heads.iter().filter(|(_, sha)| sha == head).map(|(branch, _)| branch.as_str()).collect();
    let branches = if matches.is_empty() { "none".into() } else { matches.join(", ") };
    Err(format!("HEAD is detached; pass --line <branch>. Branches on {remote} at {}: {branches}", &head[..8]))
}

fn read_subject(git: Git, url: String, tip: String) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if git.resolve(&tip).is_none() && crate::gitcfg::audit(&git).is_ok() {
            // Fetch the commit object without moving a local ref or writing FETCH_HEAD.
            let _ =
                git.run(&["fetch", "--no-tags", "--no-write-fetch-head", "--no-auto-maintenance", "--", &url, &tip]);
        }
        if let Ok(subject) = git.run(&["show", "-s", "--format=%s", &tip, "--"]) {
            let _ = tx.send(crate::util::redact(&subject));
        }
    });
    rx
}

fn end_group(child: &mut Child) -> Result<(), String> {
    let group = -(child.id() as i32);
    signal(group, SIGTERM);
    let started = Instant::now();
    loop {
        if child.try_wait().map_err(|err| err.to_string())?.is_some() && !signal(group, 0) {
            return Ok(());
        }
        if started.elapsed() >= GRACE {
            signal(group, SIGKILL);
            return child.wait().map(|_| ()).map_err(|err| err.to_string());
        }
        thread::sleep(TICK);
    }
}

fn signal(group: i32, signal: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: the PID is the negative process group of the child just spawned.
    unsafe { kill(group, signal) == 0 }
}
