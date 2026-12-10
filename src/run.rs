use crate::config::Loaded;
use crate::git::{Git, Refs};
use crate::policy::RemoteView;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(50);
const GRACE: Duration = Duration::from_secs(10);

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

    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .env("EDITION_RUN_LINE", format!("{product}:{line}"))
        .env("EDITION_RUN_COMMIT", &head)
        .process_group(0)
        .spawn()
        .map_err(|err| format!("cannot start {}: {err}", command[0]))?;

    let interval = Duration::from_secs(every);
    let mut last_read = Instant::now();
    let mut read: Option<mpsc::Receiver<Result<Option<String>, String>>> = None;
    let mut warned = false;
    loop {
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            return Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)));
        }
        if let Some(result) = read.as_ref().and_then(|rx| rx.try_recv().ok()) {
            read = None;
            match result {
                Ok(Some(tip)) if tip != head => {
                    let subject = read_subject(git, view.fetch_url, tip.clone());
                    end_group(&mut child)?;
                    let subject =
                        subject.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| "subject unavailable".into());
                    crate::warn!("stopped: {line} moved to {} ({subject}); run again on it", &tip[..8]);
                    return Ok(3);
                }
                Ok(None) => {
                    end_group(&mut child)?;
                    crate::warn!("stopped: {line} was removed from {remote}; restore it and run again");
                    return Ok(3);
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
    }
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
    signal(group, 15);
    let started = Instant::now();
    loop {
        if child.try_wait().map_err(|err| err.to_string())?.is_some() && !signal(group, 0) {
            return Ok(());
        }
        if started.elapsed() >= GRACE {
            signal(group, 9);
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
