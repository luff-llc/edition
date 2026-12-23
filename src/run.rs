use crate::config::Loaded;
use crate::git::{Git, Refs};
use crate::policy::RemoteView;
use crate::results::{Ask, Decision, Plan};
use std::os::unix::process::{CommandExt, ExitStatusExt};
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

/// `edition run` and `edition check`: the command runs only while this checkout is the
/// live tip of its line or commits added on top of it that are not pushed yet, and is
/// answered by an equivalent passing result when there is one.
pub fn on_line(
    config: &Loaded,
    git: Git,
    name: Option<String>,
    every: u64,
    command: &[String],
    ask: Ask,
    release: bool,
) -> Result<i32, String> {
    let head = git.resolve("HEAD").ok_or("cannot resolve HEAD")?;
    let remote = &config.cfg.remote;
    let view = RemoteView::build(&git, remote, true)?;
    let line = resolve_line(&git, name, &view.branches, remote, &head)?;
    if git.resolve("HEAD").as_deref() != Some(head.as_str()) {
        return Err("HEAD moved while the remote was read; run again".into());
    }
    let tip = view.branch(&line).ok_or_else(|| format!("{line} has no tip on {remote}"))?;
    let tip = tip.to_string();
    if head != tip && !git.is_ancestor(&tip, &head) {
        let diverged = git.resolve(&tip).is_some() && !git.is_ancestor(&head, &tip);
        let (head, tip) = (&head[..8], &tip[..8]);
        return Err(if diverged {
            format!("{line} is at {tip} now; this checkout is {head}, which does not contain it. Bring {tip} into this checkout and run again.")
        } else {
            format!(
                "{line} is at {tip} now; this checkout is {head}, which it replaced. Check out {tip} and run again."
            )
        });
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
        return Err(format!("{line} is at {} and this checkout has tracked changes. Commit them or restore the tracked tree and run again.", &head[..8]));
    }
    if head != tip {
        crate::warn!("edition: {} is not pushed; it is ahead of {line} at {}", &head[..8], &tip[..8]);
    }
    let watch = Watch { line: line.clone(), tip, url: view.fetch_url.clone(), remote: remote.clone(), every };
    supervise(config, git, &head, Some(watch), command, ask, release)
}

/// `edition reuse -- COMMAND`: any checkout, draft changes included; the command runs
/// unless an equivalent passing result answers it.
pub fn anywhere(config: &Loaded, git: Git, command: &[String], ask: Ask) -> Result<i32, String> {
    let head = git.resolve("HEAD").unwrap_or_default();
    supervise(config, git, &head, None, command, ask, false)
}

/// What an enclosing `edition run` told this process, which the command inherits.
fn inherited_context() -> std::collections::BTreeMap<String, String> {
    ["EDITION_RUN_LINE", "EDITION_RUN_COMMIT"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok().map(|v| (name.to_string(), v)))
        .collect()
}

struct Watch {
    line: String,
    /// The line's tip when the run was allowed: `HEAD`, or an ancestor of it.
    tip: String,
    url: String,
    remote: String,
    every: u64,
}

impl Watch {
    /// True when `tip` replaces the commit being run. Pushing that commit does not.
    fn moved(&self, tip: &str, head: &str) -> bool {
        tip != self.tip && tip != head
    }
}

fn supervise(
    config: &Loaded,
    git: Git,
    head: &str,
    watch: Option<Watch>,
    command: &[String],
    ask: Ask,
    release: bool,
) -> Result<i32, String> {
    let mut context = inherited_context();
    if let Some(w) = &watch {
        context.insert("EDITION_RUN_LINE".to_string(), format!("{}:{}", config.cfg.product, w.line));
        context.insert("EDITION_RUN_COMMIT".to_string(), head.to_string());
    }
    let plan = Plan::new(config, &git, command, context.clone(), ask, release)?;
    catch_interruptions()?;
    let decision = match plan.decide(config, &git, config.cfg.reuse.off, &|| interruption_exit().is_some()) {
        Ok(d) => d,
        Err(e) => {
            plan.settle_release(false)?;
            return Err(e);
        }
    };
    let _held = match decision {
        Decision::Reuse(found) => {
            plan.reused(&found, head)?;
            if let Some(code) = interruption_exit() {
                return Ok(code);
            }
            plan.restore_release(&found)?;
            return Ok(0);
        }
        Decision::Interrupted => return Ok(interruption_exit().unwrap_or(130)),
        Decision::Run { held } => held,
    };
    if let Some(code) = interruption_exit() {
        return Ok(code);
    }
    // The line may have moved while an equivalent run was waited for.
    if let Some(w) = &watch {
        match crate::gitcfg::audit(&git)
            .and_then(|_| git.ls_remote(&w.url))
            .map(|(heads, _)| heads.into_iter().find_map(|(name, sha)| (name == w.line).then_some(sha)))
        {
            Ok(Some(tip)) if w.moved(&tip, head) => {
                plan.settle_release(false)?;
                return Err(format!("{} moved to {} while this waited; run again on it", w.line, &tip[..8]));
            }
            Ok(None) => {
                plan.settle_release(false)?;
                return Err(format!("{} was removed from {} while this waited", w.line, w.remote));
            }
            _ => {}
        }
    }
    let started = crate::util::now_utc();
    let start = Instant::now();
    let mut child = Command::new(&command[0]);
    child.args(&command[1..]).current_dir(&config.root).process_group(0);
    if !plan.stdin_data {
        child.stdin(std::process::Stdio::null());
    }
    for (name, value) in &context {
        child.env(name, value);
    }
    if let Some(key) = plan.key() {
        child.env("EDITION_RESULT_KEY", key);
    }
    let mut child = match child.spawn() {
        Ok(c) => c,
        Err(err) => {
            plan.settle_release(false)?;
            return Err(format!("cannot start {}: {err}", command[0]));
        }
    };

    let interval = Duration::from_secs(watch.as_ref().map_or(60, |w| w.every));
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
        let Some(w) = &watch else {
            thread::sleep(TICK);
            continue;
        };
        if let Some(result) = read.as_ref().and_then(|rx| rx.try_recv().ok()) {
            read = None;
            match result {
                Ok(Some(tip)) if w.moved(&tip, head) => {
                    let subject = read_subject(git.clone(), w.url.clone(), tip.clone());
                    end_group(&mut child)?;
                    let subject =
                        subject.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| "subject unavailable".into());
                    crate::warn!("stopped: {} moved to {} ({subject}); run again on it", w.line, &tip[..8]);
                    break (None, Some(format!("stopped: superseded by {tip}")));
                }
                Ok(None) => {
                    end_group(&mut child)?;
                    crate::warn!("stopped: {} was removed from {}; restore it and run again", w.line, w.remote);
                    break (None, Some(format!("stopped: {} was removed from {}", w.line, w.remote)));
                }
                Err(reason) if !warned => {
                    crate::warn!("edition: cannot read {} from {}; continuing: {reason}", w.line, w.remote);
                    warned = true;
                }
                _ => {}
            }
        }
        if read.is_none() && last_read.elapsed() >= interval {
            last_read = Instant::now();
            let (tx, rx) = mpsc::channel();
            let (git, url, line) = (git.clone(), w.url.clone(), w.line.clone());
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
    let saved = plan.ran(
        config,
        &git,
        head,
        watch.map(|w| w.line),
        started,
        start.elapsed().as_secs_f64(),
        interrupted.or(exit),
        stopped.filter(|_| interrupted.is_none()),
    );
    let kept_pass = matches!(&saved, Ok(Some(o)) if o.passed());
    plan.settle_release(kept_pass)?;
    // A signal during the save still ends the run as interrupted.
    if let Some(code) = interrupted.or_else(interruption_exit) {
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
