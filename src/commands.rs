//! The commands. Every mutating command builds a plan, prints it, and runs it only with
//! `--apply`; a plan with outward steps also needs the receipt its dry run issued.

use crate::config::{whole_placeholder, Approval, Loaded, Tier};
use crate::git::Git;
use crate::ledger::{self, Entry};
use crate::policy::{self, RemoteView};
use crate::steps::{self, Kind, Mode, Plan, Ran, Step};
use crate::util::{now_utc, short, valid_actor, valid_build, valid_commit, valid_ref};
use crate::version::{parse_line, FilePattern, Version};

pub struct Ctx {
    pub l: Loaded,
    pub git: Git,
    pub mode: Mode,
    pub by: String,
    pub online: bool,
    pub build: Option<String>,
    pub approved_by: Option<String>,
    pub at: Option<String>,
    pub note: Option<String>,
    /// Content-check findings explicitly allowed for this run (`--allow-finding`).
    pub allow_findings: Vec<String>,
    /// In-flight work explicitly left out of this release (`--allow-in-flight`).
    pub allow_in_flight: Vec<String>,
}

pub type Res = Result<i32, String>;

/// Content findings for a ledger entry: the allowed ones as `(id, description)`, and the
/// blocking ones as messages.
type Findings = (Vec<(String, String)>, Vec<String>);

/// In-flight work for a line. `prs_checked` is `None` offline, `Some(false)` when the
/// remote names no forge repository.
struct InFlight {
    items: Vec<crate::inflight::Item>,
    prs_checked: Option<bool>,
}

/// A ledger entry to write for the outward step at `index` once the plan has run.
#[derive(Clone)]
struct Record {
    index: usize,
    entry: Entry,
}

/// A build number to take on the ledger before a plan's first step.
struct Claim {
    platform: String,
    /// `build_after` for the platform.
    after: u64,
    build: u64,
    entry: Entry,
}

impl Ctx {
    /// The remote as remote-tracking refs say (read-only commands; unverified).
    fn view(&self) -> Result<RemoteView, String> {
        RemoteView::build(&self.git, &self.l.cfg.remote, self.online)
    }

    /// The remote's live heads and tags. Every plan with outward steps uses this; if the
    /// remote cannot be read, the plan is refused.
    fn live_view(&self) -> Result<RemoteView, String> {
        RemoteView::build(&self.git, &self.l.cfg.remote, true)
            .map_err(|e| format!("the remote state cannot be verified ({e}); outward steps are refused while offline"))
    }

    fn config_digest(&self) -> Result<String, String> {
        self.git.hash(&self.l.raw)
    }

    fn git_step(&self, kind: Kind, what: &str, args: &[&str]) -> Step {
        let mut argv = vec!["git".to_string()];
        argv.extend(crate::git::SAFE_CONFIG.iter().map(|s| s.to_string()));
        argv.extend(args.iter().map(|s| s.to_string()));
        Step::plain(kind, what, argv, &self.l.root)
    }

    /// Binds a plan to the remote's resolved URLs: reads and re-checks go to the fetch
    /// URL, pushes to the push URL, and all three URLs are part of the plan hash.
    fn bind(&self, plan: &mut Plan, view: &RemoteView) -> Result<(), String> {
        let pending = crate::pending::Pending::at(&self.l.root).list()?;
        if let Some((_, _, entries)) = pending.first() {
            let what: Vec<String> = entries
                .iter()
                .map(|e| format!("{} ({}, {})", e.id, e.channel.as_deref().unwrap_or(&e.action), e.result))
                .collect();
            return Err(format!(
                "an earlier run's outcome is not yet on the ledger: {}. Publish it with `edition ledger reconcile` (or record it as abandoned with `edition ledger reconcile --abandon`) before running another outward plan",
                what.join(", ")
            ));
        }
        self.bind_unchecked(plan, view)
    }

    /// Binds the audited git configuration chain in the plan: every file's identity
    /// and every setting that changes how git reaches a remote or signs.
    fn bind_config(&self, plan: &mut Plan, view: &RemoteView) -> Result<(), String> {
        let chain = view.config.clone().ok_or("the git configuration was not audited")?;
        for f in &chain.files {
            plan.fact("git-config-file", &format!("{} {} {}", f.scope, f.path, f.identity));
        }
        for (scope, key, value) in &chain.sensitive {
            plan.fact("git-config", &format!("{scope} {key}={value}"));
        }
        plan.git_config = chain;
        Ok(())
    }

    fn bind_unchecked(&self, plan: &mut Plan, view: &RemoteView) -> Result<(), String> {
        self.bind_config(plan, view)?;
        plan.remote = view.fetch_url.clone();
        plan.fact("fetch-url", &view.fetch_url);
        plan.fact("push-url", &view.push_url);
        plan.fact("configured-url", &view.raw_url);
        // The ledger is read from, and will be pushed to, the same remote.
        self.store().sync(&view.fetch_url)?;
        plan.record_to = Some((self.l.cfg.ledger_branch.clone(), view.push_url.clone()));
        Ok(())
    }

    pub fn store(&self) -> crate::ledger_store::Store<'_> {
        crate::ledger_store::Store::new(&self.git, &self.l.cfg.remote, &self.l.cfg.ledger_branch)
    }

    /// Ledger entries: synchronised with the remote when online, else as last seen.
    fn entries(&self, view: Option<&RemoteView>) -> Result<Vec<Entry>, String> {
        if let Some(v) = view.filter(|v| v.online()) {
            self.store().sync(&v.fetch_url)?;
        }
        self.store().load_local()
    }

    /// Outward plans run from a clean checkout on a branch, so the configuration and
    /// version files are exactly what was committed.
    fn clean_problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if self.git.is_detached() {
            p.push(format!(
                "HEAD is detached; check out a branch first (a branch at the same commit as the remote tip is enough, for example `git switch -c release-run {}/{}`)",
                self.l.cfg.remote, self.l.cfg.main
            ));
        }
        let dirty: Vec<String> = self.git.dirty_paths();
        if !dirty.is_empty() {
            p.push(format!("the working tree has uncommitted changes: {}", dirty.join(", ")));
        }
        p
    }

    /// Refuses a checkout that says for itself what main or a release line is: main is what
    /// this machine knows it as, and a release line is what main's own configuration says.
    fn same_names_as_main(&self, view: &RemoteView) -> Result<(), String> {
        #[derive(serde::Deserialize)]
        struct Names {
            #[serde(default)]
            lines: BranchName,
        }
        #[derive(Default, serde::Deserialize)]
        struct BranchName {
            branch: Option<String>,
        }
        let l = &self.l;
        let (remote, main) = &l.known_main;
        if (&l.cfg.remote, &l.cfg.main) != (remote, main) {
            return Err(format!(
                "{} takes {}/{} as main, and this machine takes {remote}/{main}; if the file is right, set `remote` and `main` in {} here",
                l.path.display(),
                l.cfg.remote,
                l.cfg.main,
                crate::config::LOCAL_FILE
            ));
        }
        // A file from outside this repository is one the operator chose, not the checkout.
        let dir = l.path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        let there = Git::with_env(dir, &l.run_path(), &l.cfg.run.tool_env);
        let repository = |g: &Git| g.run(&["rev-parse", "--absolute-git-dir"]).ok();
        if repository(&there) != repository(&self.git) {
            return Ok(());
        }
        let tip = view.branch(main).ok_or(format!("{remote}/{main} is not known here (fetch first)"))?;
        let name = l.path.file_name().unwrap_or_default().to_string_lossy();
        let text = there
            .show(tip, &format!("./{name}"))
            .ok_or(format!("{remote}/{main} at {} has no {name} that can be read here (merge it there first, or fetch if this clone is behind)", short(tip)))?;
        let names: Names = toml::from_str(&text).map_err(|e| format!("{name} on {remote}/{main}: {e}"))?;
        let lines = names.lines.branch.unwrap_or_else(|| crate::config::Lines::default().branch);
        if lines != l.cfg.lines.branch {
            return Err(format!(
                "this checkout says release lines are `{}`, and {remote}/{main} says `{lines}`; use a checkout of {remote}/{main}",
                l.cfg.lines.branch
            ));
        }
        Ok(())
    }

    /// HEAD's commit and where the remote has it: on main, on a release line, or as the
    /// commit being deployed. Anything else is a branch nobody merged, whose rules (what may
    /// be tagged, which check a release needs) and scripts nothing outward may follow.
    fn merged_checkout(&self, view: &RemoteView, deployed: &str) -> Result<String, String> {
        self.same_names_as_main(view)?;
        let head = self.git.resolve("HEAD").ok_or("there is no commit yet")?;
        let l = &self.l;
        let merged = view
            .branches
            .iter()
            .filter(|(name, _)| {
                let line = l.line_branch.matches(name);
                let line = line.as_deref().and_then(|c| crate::version::Template::get(c, "line"));
                *name == l.cfg.main || line.is_some_and(|line| parse_line(line).is_ok())
            })
            .find(|(_, tip)| self.git.is_ancestor(&head, tip));
        match merged {
            Some((name, _)) => Ok(format!("{head} on {name}")),
            None if head == deployed => Ok(format!("{head}, the deployed commit")),
            None => Err(format!(
                "this checkout ({}) is on neither {}/{} nor a release line, and its scripts and rules would be the ones used; check out one of them (fetch first if it moved)",
                short(&head),
                l.cfg.remote,
                l.cfg.main
            )),
        }
    }

    fn input_problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if !valid_actor(&self.by) {
            p.push("the actor name (--by or EDITION_ACTOR) must be one printable line".into());
        }
        if let Some(a) = &self.approved_by {
            if !valid_actor(a) {
                p.push("--approved-by must be one printable line".into());
            }
        }
        if let Some(b) = &self.build {
            if !valid_build(b) {
                p.push(format!("build label {b:?} may use only letters, digits and dots"));
            }
        }
        if let Some(a) = &self.at {
            if !valid_ref(a) {
                p.push(format!("--at {a:?} is not a valid ref name"));
            }
        }
        p
    }

    /// Blocks a push to a public remote while what it would publish matches the
    /// deny-list, unless each finding is named with `--allow-finding`.
    fn content_gate(&self, view: &RemoteView, tips: &[String], plan: &mut Plan) -> (Vec<String>, Vec<String>) {
        if !self.l.is_public(&view.remote) {
            return (Vec::new(), Vec::new());
        }
        let found = match crate::content::Scanner::new(&self.l).scan_publish(&self.git, tips, &view.tips()) {
            Ok(f) => f,
            Err(e) => return (vec![format!("{e}; the plan is refused (the scan fails closed)")], Vec::new()),
        };
        let mut problems = Vec::new();
        let mut overrides = Vec::new();
        for f in found {
            if self.allow_findings.contains(&f.id) {
                overrides.push(format!("{} {} [{}]", f.id, f.place, f.pattern));
                plan.fact("allowed-finding", &f.id);
            } else {
                problems.push(format!(
                    "content {}: {} [{}] {} (allow it for this run with --allow-finding {})",
                    f.id, f.place, f.pattern, f.excerpt, f.id
                ));
            }
        }
        if problems.is_empty() {
            plan.fact("content-check", &format!("{} clean", view.remote));
        }
        (problems, overrides)
    }

    /// Everything in flight for `version`'s line: open pull requests (from the forge)
    /// and the changelog and version files at the line's tip. `Err` when the forge
    /// cannot be read; the message says so.
    fn in_flight(&self, view: &RemoteView, version: &Version, line_tip: Option<&str>) -> Result<InFlight, String> {
        let line = version.line();
        let released = self.tag_exists(view, &self.l.final_tag_name(&version.to_string()));
        let mut items = Vec::new();
        let mut prs_checked = None;
        if view.online() {
            match crate::inflight::pull_requests(&self.l, &self.git, view, &line) {
                Ok(crate::inflight::Prs::Read(prs)) => {
                    items.extend(prs);
                    prs_checked = Some(true);
                }
                Ok(crate::inflight::Prs::NoForge) => prs_checked = Some(false),
                Err(e) => return Err(format!("in-flight work for the {line} line cannot be checked: {e}")),
            }
        }
        if let Some(tip) = line_tip {
            items.extend(crate::inflight::on_line(&self.l, &self.git, tip, version, released));
        }
        Ok(InFlight { items, prs_checked })
    }

    /// Refuses a release while more work for its line is in flight, unless every item
    /// is named with `--allow-in-flight`. Allowed items are bound in the plan (so in its
    /// receipt) and returned as ledger overrides. Fails closed when the forge cannot be
    /// read.
    fn in_flight_gate(&self, view: &RemoteView, t: &TagParts, plan: &mut Plan) -> (Vec<String>, Vec<String>) {
        let Ok(version) = Version::parse(&t.version) else { return (Vec::new(), Vec::new()) };
        let line = version.line();
        let found = match self.in_flight(view, &version, Some(&t.line_tip)) {
            Ok(f) => f,
            Err(e) => {
                return (
                    vec![format!("{e}; the release is refused while it cannot be checked (fail closed)")],
                    Vec::new(),
                )
            }
        };
        if found.prs_checked == Some(false) {
            plan.remarks
                .push(format!("in-flight pull requests: not checked, {}'s URL names no forge repository", view.remote));
            plan.fact("in-flight-prs", "no-forge");
        }
        let mut problems = Vec::new();
        let mut overrides = Vec::new();
        for item in &found.items {
            if self.allow_in_flight.iter().any(|a| item.allowed_by(a)) {
                plan.remarks.push(format!("allowing in-flight work: {}", item.what));
                plan.fact("allowed-in-flight", &item.id);
                overrides.push(format!("in-flight {} allowed for {}", item.id, t.name));
            } else {
                problems.push(format!(
                    "in flight for {line}: {} (fold it into this release, or leave it out with --allow-in-flight {})",
                    item.what, item.id
                ));
            }
        }
        for a in &self.allow_in_flight {
            if !found.items.iter().any(|i| i.allowed_by(a)) {
                problems.push(format!("--allow-in-flight {a} names nothing in flight for {line}"));
            }
        }
        if !problems.is_empty() && found.items.iter().any(|i| !self.allow_in_flight.iter().any(|a| i.allowed_by(a))) {
            problems.insert(
                0,
                format!(
                    "more work is heading for the {line} line, so {} would be replaced right away; fold it in and release the combined tree once",
                    t.name
                ),
            );
        }
        if problems.is_empty() {
            plan.fact("in-flight", &format!("{line} clear"));
        }
        (problems, overrides)
    }

    fn all_tags(&self, view: &RemoteView) -> Vec<(String, String)> {
        let mut tags = view.local_tags.clone();
        if let Some(rt) = &view.remote_tags {
            for t in rt {
                if !tags.iter().any(|(n, _)| n == &t.0) {
                    tags.push(t.clone());
                }
            }
        }
        tags
    }

    /// Final tags on a line, newest first.
    fn finals_on_line(&self, view: &RemoteView, line: &str) -> Vec<(String, Version)> {
        let mut out: Vec<(String, Version)> = self
            .all_tags(view)
            .iter()
            .filter_map(|(n, _)| match policy::classify_tag(&self.l.final_tag, &self.l.pre_tag, n) {
                Some((v, None)) if v.line() == line => Some((n.clone(), v)),
                _ => None,
            })
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1));
        out
    }

    /// The next candidate number, compared numerically (rc.10 follows rc.9).
    fn next_pre(&self, view: &RemoteView, version: &Version) -> u32 {
        self.all_tags(view)
            .iter()
            .filter_map(|(n, _)| match policy::classify_tag(&self.l.final_tag, &self.l.pre_tag, n) {
                Some((v, Some(k))) if v == *version => Some(k),
                _ => None,
            })
            .max()
            .map_or(1, |k| k + 1)
    }

    fn tag_exists(&self, view: &RemoteView, name: &str) -> bool {
        self.all_tags(view).iter().any(|(n, _)| n == name)
    }

    fn base_entry(&self, action: &str, r: &str, commit: &str) -> Entry {
        let at = now_utc();
        Entry {
            id: format!("{at}/{action}/{}", short(commit)),
            at,
            by: self.by.clone(),
            action: action.into(),
            product: self.l.cfg.product.clone(),
            ref_: r.into(),
            commit: commit.into(),
            tree: self.git.tree(commit),
            result: "failed".into(),
            note: self.note.clone(),
            ..Entry::default()
        }
    }

    fn record(&self, e: &Entry, plan: &Plan) -> Result<Entry, String> {
        // Nothing that reaches the ledger may carry credentials from a URL.
        let r = crate::util::redact;
        let mut e = e.clone();
        for v in [&mut e.command, &mut e.evidence, &mut e.notes, &mut e.steps, &mut e.pins, &mut e.overrides] {
            for x in v.iter_mut() {
                *x = r(x);
            }
        }
        e.target = e.target.as_deref().map(r);
        e.note = e.note.as_deref().map(r);
        let e = &e;
        let Some((branch, push_url)) = &plan.record_to else {
            return Err("this plan has no ledger destination".into());
        };
        // The ledger branch goes to the same remote: a public one gets the same scan.
        // Only findings allowed when the plan was made (and so bound in its receipt) may
        // pass; anything new blocks and the outcome stays pending.
        // Every finding in the final entry must have been allowed in the plan the receipt
        // was issued for; an id given on this command line counts for nothing here.
        let blocked: Vec<String> = self
            .ledger_finding_list(std::slice::from_ref(e))
            .into_iter()
            .filter(|f| !plan.allowed_findings.contains(&f.id))
            .map(|f| format!("{} {} [{}] {} (not allowed when the plan was made)", f.id, f.place, f.pattern, f.excerpt))
            .collect();
        if !blocked.is_empty() {
            return Err(format!("the ledger entry matches the content deny-list: {}", blocked.join("; ")));
        }
        let written = self.store().append(&plan.remote, push_url, e)?;
        let _ = branch;
        let kind = if e.action == "deploy" { "channel-updated" } else { "ref-published" };
        crate::util::emit_event(
            kind,
            &[
                ("id", &e.id),
                ("channel", e.channel.as_deref().unwrap_or("")),
                ("ref", &e.ref_),
                ("commit", &e.commit),
                ("result", &e.result),
                ("by", &e.by),
            ],
        );
        crate::say!("recorded {} ({}) on the {} branch", e.id, e.result, self.l.cfg.ledger_branch);
        Ok(written)
    }

    /// Scans ledger entries bound for a public remote. Returns the findings allowed by
    /// `--allow-finding` as `(id, description)` and the blocking ones as messages. The
    /// finding's place names the action and channel, not the entry id, so it is the
    /// same when planned and when applied.
    /// Every content finding in ledger entries bound for a public remote, with no
    /// allowance applied.
    fn ledger_finding_list(&self, entries: &[Entry]) -> Vec<crate::content::Finding> {
        if !self.l.is_public(&self.l.cfg.remote) {
            return Vec::new();
        }
        let scanner = crate::content::Scanner::new(&self.l);
        let mut found = Vec::new();
        for e in entries {
            let place = format!("ledger entry ({} {})", e.action, e.channel.as_deref().unwrap_or(&e.ref_));
            // `overrides` is Edition's own record of the findings allowed; it quotes the
            // patterns, so it is not scanned itself.
            let mut scanned = ledger::redacted(e);
            scanned.overrides.clear();
            for line in ledger::render(&scanned).lines() {
                scanner.scan_line(&place, line, &mut found);
            }
        }
        crate::content::identify(&self.git, found)
    }

    fn ledger_findings(&self, plan: &Plan, entries: &[Entry]) -> Result<Findings, String> {
        let _ = plan;
        let mut allowed = Vec::new();
        let mut blocked = Vec::new();
        for f in self.ledger_finding_list(entries) {
            if self.allow_findings.contains(&f.id) {
                allowed.push((f.id.clone(), format!("{} {} [{}]", f.id, f.place, f.pattern)));
            } else {
                blocked.push(format!(
                    "{} {} [{}] {} (allow it for this run with --allow-finding {})",
                    f.id, f.place, f.pattern, f.excerpt, f.id
                ));
            }
        }
        Ok((allowed, blocked))
    }

    fn receipt_used(&self) -> impl Fn(&str) -> bool {
        let entries = self.store().load_local().unwrap_or_default();
        move |r: &str| entries.iter().any(|e| e.receipt.as_deref() == Some(r))
    }

    /// Runs a plan and writes one ledger entry per record. An entry is `ok` when its
    /// step and everything after it succeeded, `partial` when its step succeeded and a
    /// later one failed, and `failed` when its step failed or never ran.
    fn run(&self, plan: &Plan, records: Vec<Record>, overrides: &[String]) -> Res {
        self.run_claiming(plan, records, overrides, None)
    }

    /// Publishes a claim with the run's receipt, or says the number is gone. Its fields
    /// all come from the prospective entry the content check has already read.
    fn claim(&self, plan: &Plan, c: &Claim, receipt: &str) -> Result<(), String> {
        let (_, push_url) = plan.record_to.as_ref().ok_or("this plan has no ledger to claim a build on")?;
        let mut e = c.entry.clone();
        e.id = format!("{}/{}", e.id, &receipt[..8.min(receipt.len())]);
        e.receipt = Some(receipt.to_string());
        self.store().append_if(&plan.remote, push_url, &e, &|entries| {
            let next = ledger::next_build(entries, &c.platform, c.after)?;
            if next == c.build {
                return Ok(());
            }
            Err(format!(
                "{} build {} was taken since the dry run (the next is {next}); nothing was run. Run the dry run again",
                c.platform, c.build
            ))
        })?;
        crate::say!("claimed {} build {} on the {} branch", c.platform, c.build, self.l.cfg.ledger_branch);
        Ok(())
    }

    fn run_claiming(&self, plan: &Plan, records: Vec<Record>, overrides: &[String], claim: Option<Claim>) -> Res {
        let digest = self.config_digest()?;
        let used = self.receipt_used();
        let mut plan = plan.clone();
        plan.run_path = self.l.run_path();
        plan.tool_env = self.git.env.clone();
        plan.trusted_dirs = self.l.trusted_dirs.clone();
        plan.skipped_dirs = self.l.skipped_dirs.clone();
        plan.local_dirs = self.l.local_dirs.clone();
        if let Err(e) = plan.resolve() {
            return refuse(&[e]);
        }
        // The prospective ledger entries are scanned while the plan is made, so every
        // override is part of the receipt.
        let mut overrides = overrides.to_vec();
        if plan.record_to.is_some() && !records.is_empty() {
            let prospective = finalize(&plan, &records, &[], None, None, &overrides, true);
            match self.ledger_findings(&plan, &prospective) {
                Ok((allowed, blocked)) => {
                    if !blocked.is_empty() {
                        return refuse(&blocked);
                    }
                    for (id, text) in allowed {
                        plan.fact("allowed-ledger-finding", &id);
                        plan.allowed_findings.push(id);
                        overrides.push(text);
                    }
                }
                Err(e) => return refuse(&[e]),
            }
        }
        let overrides = &overrides[..];
        let plan = &plan;
        let pending = crate::pending::Pending::at(&self.l.root);
        // Run state is created only once the receipt has been validated and spent (the
        // first call of `on_step`), and only from that validated receipt. Then it is
        // rewritten after every step, so an outcome survives a crash or an outage.
        let records_apply = self.mode.apply && !records.is_empty();
        let created = std::cell::RefCell::new(None::<String>);
        let mut on_step = |outcomes: &[steps::Outcome]| -> Result<(), String> {
            if !records_apply {
                return Ok(());
            }
            let Some(k) = self.mode.confirm.as_deref().filter(|k| crate::util::valid_receipt(k)) else {
                return Err("no validated receipt for the pending record".into());
            };
            if let Some(c) = claim.as_ref().filter(|_| created.borrow().is_none()) {
                self.claim(plan, c, k)?;
            }
            pending.write(k, &finalize(plan, &records, outcomes, None, Some(k), overrides, true))?;
            *created.borrow_mut() = Some(k.to_string());
            Ok(())
        };
        let ran = steps::execute(
            plan,
            &self.mode,
            &self.git,
            &self.l.root,
            &digest,
            self.l.receipt_ttl(),
            &used,
            &mut on_step,
        );
        let key = created.borrow().clone();
        let (outcomes, receipt, stopped) = match ran {
            Err(e) => {
                // A refused receipt created nothing; a later failure keeps the record.
                return Err(e);
            }
            Ok(Ran::DryRun) => return Ok(0),
            Ok(Ran::Ran { outcomes, receipt, stopped }) => (outcomes, receipt, stopped),
        };
        let entries = finalize(plan, &records, &outcomes, stopped.as_deref(), receipt.as_deref(), overrides, false);
        if let Some(k) = &key {
            pending.write(k, &entries)?;
        }
        for e in &entries {
            if let Err(err) = self.record(e, plan) {
                return Err(format!(
                    "{err}\nThe outcome is kept in .edition/pending and nothing will be re-run: publish it with `edition ledger reconcile`."
                ));
            }
        }
        if let Some(k) = &key {
            pending.remove(k)?;
        }
        let all_ok = stopped.is_none() && outcomes.iter().all(|o| o.ok());
        Ok(if all_ok { 0 } else { 1 })
    }
}

/// The ledger entries for a run so far. An entry is `ok` when its step and everything
/// after it succeeded, `partial` when its step succeeded and a later one failed, and
/// `failed` when its step failed or never ran. While the run is still going
/// (`in_progress`), an entry whose step has not finished is `unknown`.
fn finalize(
    plan: &Plan,
    records: &[Record],
    outcomes: &[steps::Outcome],
    stopped: Option<&str>,
    receipt: Option<&str>,
    overrides: &[String],
    in_progress: bool,
) -> Vec<Entry> {
    let ran: Vec<String> = outcomes.iter().map(|o| o.describe()).collect();
    records
        .iter()
        .map(|r| {
            let mut e = r.entry.clone();
            let own = outcomes.iter().find(|o| o.index == r.index);
            let later_failed = outcomes.iter().any(|o| o.index > r.index && !o.ok());
            e.result = match own {
                None if in_progress => "unknown".into(),
                Some(o) if o.ok() && (later_failed || stopped.is_some()) => "partial".into(),
                Some(o) if o.ok() => "ok".into(),
                _ => "failed".into(),
            };
            e.command = vec![plan.steps[r.index].description()];
            e.steps = ran.clone();
            if let Some(why) = stopped {
                e.steps.push(format!("stopped: {why}"));
            }
            if let Some(rc) = receipt {
                e.id = format!("{}/{}", e.id, &rc[..8.min(rc.len())]);
            }
            e.receipt = receipt.map(str::to_string);
            e.overrides = overrides.to_vec();
            e
        })
        .collect()
}

fn refuse(problems: &[String]) -> Res {
    let problems: Vec<String> = problems.iter().map(|p| crate::util::redact(p)).collect();
    for p in &problems {
        crate::warn!("refused: {p}");
    }
    crate::util::emit_event("refused", &[("reason", &problems.join("; "))]);
    Ok(1)
}
// ---------------------------------------------------------------- status

pub fn status(c: &Ctx) -> Res {
    let l = &c.l;
    let view = c.view()?;
    crate::say!("Edition: {} ({})", l.cfg.product, l.root.display());
    for (_, _, entries) in crate::pending::Pending::at(&l.root).list()? {
        for e in entries {
            crate::say!(
                "UNRECONCILED  {} ({}, {}): not yet on the ledger; run `edition ledger reconcile`",
                e.id,
                e.channel.as_deref().unwrap_or(&e.action),
                e.result
            );
        }
    }
    if !l.local_dirs.is_empty() {
        crate::say!("local path entries: {}", l.local_dirs.join(", "));
    }
    let main = &l.cfg.main;
    match view.branch(main) {
        Some(tip) => {
            let v = policy::agreed_version(l, &c.git, Some(tip))
                .map(|v| v.unwrap_or_else(|| "-".into()))
                .unwrap_or_else(|e| e);
            crate::say!("main   {}/{main} {} builds as {v}", l.cfg.remote, short(tip));
        }
        None => crate::say!("main   {}/{main} unknown (fetch first)", l.cfg.remote),
    }
    let mut any = false;
    for (name, tip) in &view.branches {
        let Some(caps) = l.line_branch.matches(name) else { continue };
        let Some(line) = crate::version::Template::get(&caps, "line") else { continue };
        if parse_line(line).is_err() {
            continue;
        }
        any = true;
        let last =
            c.finals_on_line(&view, line).first().map(|(n, _)| n.clone()).unwrap_or_else(|| "no final tag".into());
        let unmerged = view.branch(main).map(|m| c.git.log_range(&format!("{m}..{tip}")).len()).unwrap_or(0);
        crate::say!(
            "line   {}/{name} {} latest {last}; {}",
            l.cfg.remote,
            short(tip),
            if unmerged == 0 {
                "merged forward".to_string()
            } else {
                format!("{unmerged} commit(s) not merged forward")
            }
        );
    }
    if !any {
        crate::say!("line   none");
    }
    let entries = c.entries(Some(&view))?;
    let current = ledger::current_by_channel(&entries);
    let unread = c.store().unread(view.online());
    if unread {
        crate::say!("\n{} is not read in this clone yet (pass --online)", l.cfg.ledger_branch);
    }
    crate::say!("\nchannels:");
    for (name, ch) in &l.cfg.channels {
        let held = current
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, e)| {
                let freshness = match (ch.tier, view.branch(&l.cfg.main)) {
                    (Tier::Staging, Some(tip)) if tip == e.commit => ", current",
                    (Tier::Staging, Some(_)) => ", behind main",
                    _ => "",
                };
                let failed = if e.result == "ok" { "" } else { ", a step after the deploy failed" };
                format!("{} ({}) {}{freshness}{failed}", e.ref_, short(&e.commit), e.at)
            })
            .unwrap_or_else(|| match ch.tier {
                Tier::Dev => "not recorded (dev)".into(),
                _ if unread => "not read here yet".into(),
                _ => "nothing recorded".into(),
            });
        crate::say!("  {name:<22} {:<8} {:<10} {:<40} {held}", ch.tier.name(), ch.kind, ch.target);
    }
    if !l.cfg.platforms.is_empty() {
        let names: Vec<&String> = l.cfg.platforms.keys().collect();
        crate::say!("\nplatforms (version, build) per tier, from the ledger:");
        crate::say!("  {:<10} {}", "", names.iter().map(|n| format!("{n:<24}")).collect::<String>());
        for tier in [Tier::Staging, Tier::Prod] {
            let cells: String = names
                .iter()
                .map(|p| {
                    let latest = entries.iter().rev().find(|e| {
                        e.action == "deploy"
                            && e.result == "ok"
                            && e.tier.as_deref() == Some(tier.name())
                            && e.platform.as_deref() == Some(p.as_str())
                    });
                    let cell = latest
                        .map(|e| {
                            format!(
                                "{} ({})",
                                e.version.clone().unwrap_or_else(|| "-".into()),
                                e.build.clone().unwrap_or_else(|| "-".into())
                            )
                        })
                        .unwrap_or_else(|| "-".into());
                    format!("{cell:<24}")
                })
                .collect();
            crate::say!("  {:<10} {cells}", tier.name());
        }
    }
    if !l.todos.is_empty() {
        crate::say!("\n{} open to-do marker(s) in {}:", l.todos.len(), crate::config::FILE_NAME);
        for t in &l.todos {
            crate::say!("  {t}");
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------- plan

pub fn plan(c: &Ctx, version: &str) -> Res {
    let l = &c.l;
    let v = Version::parse(version)?;
    if !v.is_final() {
        return Err("plan takes a final version such as 0.6.0".into());
    }
    let view = c.view()?;
    let line = v.line();
    let branch = l.line_branch_name(&line);
    crate::say!("Release {} {v}", l.cfg.product);
    if !l.trusted_dirs.is_empty() {
        crate::say!("  trusting group-writable PATH directories: {}", l.trusted_dirs.join(", "));
    }
    let tip = view.branch(&branch).map(str::to_string);
    match &tip {
        Some(t) => {
            let fv = policy::agreed_version(l, &c.git, Some(t)).map(|x| x.unwrap_or_default()).unwrap_or_else(|e| e);
            crate::say!("  line {branch}: cut, tip {} builds as {fv}", short(t));
        }
        None => crate::say!("  line {branch}: not cut (edition cut {line})"),
    }
    let final_name = l.final_tag_name(&v.to_string());
    crate::say!("  final tag {final_name}: {}", if c.tag_exists(&view, &final_name) { "exists" } else { "not yet" });
    let next = c.next_pre(&view, &v);
    crate::say!(
        "  pre-release tags: {}",
        if next == 1 {
            "none".to_string()
        } else {
            format!("{} so far, next {}", next - 1, l.pre_tag_name(&v.to_string(), next))
        }
    );
    // In-flight work for the line: what would replace this release right after it.
    let mut code = 0;
    let mut held = false;
    match c.in_flight(&view, &v, tip.as_deref()) {
        Ok(f) => {
            if f.items.is_empty() {
                crate::say!("  in flight for {line}: nothing");
            } else {
                held = true;
                crate::say!(
                    "  in flight for {line} (rc, tag and hotfix finish refuse until each is folded in or allowed):"
                );
                for i in &f.items {
                    crate::say!("    {:<22} {}", i.id, i.what);
                }
            }
            match f.prs_checked {
                None => crate::say!("    pull requests: not checked offline (pass --online to read them with gh)"),
                Some(false) => {
                    crate::say!("    pull requests: not checked, {}'s URL names no forge repository", view.remote)
                }
                Some(true) => {}
            }
        }
        Err(e) => {
            crate::say!("  in flight for {line}: {e}");
            code = 1;
        }
    }
    if let Some(m) = view.branch(&l.cfg.main) {
        let since = c.finals_on_line(&view, &format!("{}.{}", v.major, v.minor.saturating_sub(1)));
        if let Some((prev, _)) = since.first() {
            let n = c.git.log_range(&format!("{prev}..{m}")).len();
            crate::say!("  {}/{} is {n} commit(s) ahead of {prev}", l.cfg.remote, l.cfg.main);
        }
    }
    match &l.cfg.concordance {
        None => {
            crate::say!(
                "  carries: Edition keeps no feature list; no [concordance] catalog is configured for this repo"
            )
        }
        Some(_) => match crate::concordance::releases(l) {
            Ok(rs) => {
                let rid = crate::concordance::release_id(l, &v.to_string()).unwrap_or_default();
                match rs.iter().find(|r| r.id == rid) {
                    Some(r) => {
                        let ready = r.carries.iter().filter(|x| x.ready).count();
                        crate::say!(
                            "  Concordance {rid}: {} \"{}\", {ready}/{} carried items ready, builds {:?}",
                            r.state,
                            r.title.clone().unwrap_or_default(),
                            r.carries.len(),
                            r.builds
                        );
                        for x in r.carries.iter().filter(|x| !x.ready) {
                            crate::say!("    not ready: {}", x.id);
                        }
                    }
                    None => {
                        crate::say!("  Concordance: no release {rid} in the tracker (add it to tracker/releases.yaml)")
                    }
                }
            }
            Err(e) => crate::say!("  Concordance: {e}"),
        },
    }
    crate::say!("\n  channels:");
    for (name, ch) in &l.cfg.channels {
        let takes = match ch.tier {
            Tier::Dev => "any ref (local only)".to_string(),
            Tier::Staging => format!("the tip of {}/{}", l.cfg.remote, l.cfg.main),
            Tier::Prod if ch.allow_prerelease => format!("{final_name} or a pre-release tag of it"),
            Tier::Prod => final_name.clone(),
        };
        crate::say!("    {name:<22} {:<8} takes {takes}", ch.tier.name());
    }
    crate::say!("\n  steps:");
    if tip.is_none() {
        crate::say!("    edition cut {line}");
    }
    if held {
        crate::say!("    fold the in-flight work into {v} (or name each item with --allow-in-flight)");
    }
    crate::say!("    edition rc {v}        # optional, for store review builds");
    crate::say!("    edition tag {v}");
    crate::say!("    edition deploy <prod channel> {final_name}");
    Ok(code)
}

// ---------------------------------------------------------------- bump

pub fn bump(c: &Ctx, version: &str) -> Res {
    let l = &c.l;
    let v = Version::parse(version)?;
    if l.cfg.version_files.is_empty() {
        return Err("no version_files configured".into());
    }
    let mut changes: Vec<(std::path::PathBuf, String, usize)> = Vec::new();
    for vf in &l.cfg.version_files {
        let path = l.root.join(&vf.path);
        let text = crate::safefs::read(&l.root, &vf.path)?;
        let pat = FilePattern::parse(&vf.pattern, &["version"])?;
        let base = changes.iter().rev().find(|(p, _, _)| *p == path).map(|(_, t, _)| t.clone()).unwrap_or(text);
        let (out, n) = pat.replace_all(&base, vf.after.as_deref(), &v.to_string());
        if n == 0 {
            return Err(format!("{}: pattern `{}` not found", vf.path, vf.pattern));
        }
        let before = changes.iter().find(|(p, _, _)| *p == path).map_or(0, |(_, _, k)| *k);
        changes.retain(|(p, _, _)| *p != path);
        changes.push((path, out, before + n));
    }
    crate::say!("Set version {v} in:");
    for (p, _, n) in &changes {
        crate::say!("  [local] {} ({n} occurrence(s))", p.strip_prefix(&l.root).unwrap_or(p).display());
    }
    // A version commit is one somebody is making anyway, so the catalog catches up in it.
    let uploads = match l.cfg.concordance {
        Some(_) => c.store().load_local().and_then(|e| crate::concordance::unrecorded(l, &e)).unwrap_or_else(|e| {
            crate::warn!("edition: uploads not recorded in Concordance: {e}");
            Vec::new()
        }),
        None => Vec::new(),
    };
    for u in &uploads {
        crate::say!("  [local] record in Concordance: {}", u.what);
    }
    if !c.mode.apply {
        crate::say!("\nDry run: nothing was written. To write it: --apply");
        return Ok(0);
    }
    for (p, out, _) in &changes {
        let rel = p.strip_prefix(&l.root).map(|r| r.display().to_string()).unwrap_or_default();
        crate::safefs::replace(&l.root, &rel, out)?;
    }
    for u in &uploads {
        // The version is written either way; `edition record` tries again.
        if let Err(e) = crate::concordance::record(l, u) {
            crate::warn!("edition: not recorded in Concordance: {e}");
        }
    }
    crate::say!("written; review with git diff, then commit (lock files may need regenerating by their tool)");
    Ok(0)
}

// ---------------------------------------------------------------- record

/// Writes the ledger's uploads that the Concordance catalog lacks into its log: a local
/// change, committed like any other.
pub fn record_uploads(c: &Ctx) -> Res {
    let l = &c.l;
    if l.cfg.concordance.is_none() {
        return refuse(&["no [concordance] catalog is configured".into()]);
    }
    let view = c.view()?;
    let uploads = crate::concordance::unrecorded(l, &c.entries(Some(&view))?)?;
    if uploads.is_empty() {
        crate::say!("The Concordance catalog has every upload on the ledger.");
        return Ok(0);
    }
    for u in &uploads {
        crate::say!("  [local] record in Concordance: {}", u.what);
    }
    if !c.mode.apply {
        crate::say!("\nDry run: nothing was written. To write it: --apply");
        return Ok(0);
    }
    let failed: Vec<String> = uploads.iter().filter_map(|u| crate::concordance::record(l, u).err()).collect();
    crate::say!("recorded {} of {}; commit the catalog's log", uploads.len() - failed.len(), uploads.len());
    if failed.is_empty() {
        Ok(0)
    } else {
        refuse(&failed)
    }
}

// ---------------------------------------------------------------- notes

/// What the next build of HEAD would bring to a channel (to each, when none is named): the
/// text its command gets, and every reason the notes would refuse it. Run it on a pull
/// request to learn that early.
pub fn notes(c: &Ctx, channel: Option<&str>) -> Res {
    let l = &c.l;
    if let Some(name) = channel {
        known_channel(l, name)?;
    }
    if l.cfg.notes.is_none() {
        return refuse(&["set `notes`, the folder of release notes, in edition.toml first".into()]);
    }
    let view = c.view()?;
    let entries = c.entries(Some(&view))?;
    let Some(head) = c.git.resolve("HEAD") else { return refuse(&["there is no commit yet".into()]) };
    let version = policy::agreed_version(l, &c.git, Some(&head))?.unwrap_or_default();
    let mut problems: Vec<String> = Vec::new();
    for (name, ch) in l.cfg.channels.iter().filter(|(n, ch)| match channel {
        Some(one) => *n == one,
        None => ch.tier != Tier::Dev,
    }) {
        let found = match crate::notes::bundle(l, &c.git, &entries, name, &head, &version) {
            Err(bad) => bad,
            Ok(b) => {
                if channel.is_none() {
                    crate::say!("{name}:");
                }
                crate::say!("{}", crate::notes::fit(&b.lines(), "\u{2022}", crate::notes::limit(&ch.kind)).0);
                if channel.is_none() {
                    crate::say!();
                }
                [b.refused, b.reworded].concat()
            }
        };
        // Most reasons hold for every channel; each is said once.
        for p in found {
            if !problems.contains(&p) {
                problems.push(p);
            }
        }
    }
    if problems.is_empty() {
        Ok(0)
    } else {
        refuse(&problems)
    }
}

/// Checks that the change since `base` brings a note or says why it needs none, for a
/// pull request.
pub fn noted(c: &Ctx, base: &str) -> Res {
    match crate::notes::stated(&c.l, &c.git, base)? {
        Ok(what) => {
            crate::say!("{what}");
            Ok(0)
        }
        Err(why) => refuse(&[why]),
    }
}

/// Every build a channel got and what each one brought, as Markdown.
pub fn changelog(c: &Ctx, channel: &str) -> Res {
    known_channel(&c.l, channel)?;
    let view = c.view()?;
    crate::say!("{}", crate::notes::changelog(&c.entries(Some(&view))?, channel).trim_end());
    Ok(0)
}

fn known_channel<'a>(l: &'a Loaded, channel: &str) -> Result<&'a crate::config::Channel, String> {
    l.cfg.channels.get(channel).ok_or_else(|| {
        format!(
            "no channel `{channel}` (configured: {})",
            l.cfg.channels.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })
}

// ---------------------------------------------------------------- cut

pub fn cut(c: &Ctx, line: &str) -> Res {
    let l = &c.l;
    let (ma, mi) = parse_line(line)?;
    let mut problems = c.input_problems();
    problems.extend(c.clean_problems());
    let view = c.live_view()?;
    let branch = l.line_branch_name(line);
    if view.branch(&branch).is_some() {
        problems.push(format!("{}/{branch} already exists", l.cfg.remote));
    }
    if c.git.local_branch_exists(&branch) {
        problems.push(format!("a local branch {branch} already exists"));
    }
    problems.extend(c.merged_checkout(&view, "").err());
    let Some(main_tip) = view.branch(&l.cfg.main).map(str::to_string) else {
        return refuse(&[format!("{} has no {} branch", l.cfg.remote, l.cfg.main)]);
    };
    if c.git.resolve(&main_tip).is_none() {
        return refuse(&[format!(
            "{}/{} is at {}, which is not in this clone; fetch first",
            l.cfg.remote,
            l.cfg.main,
            short(&main_tip)
        )]);
    }
    let from_commit = match &c.at {
        Some(a) => match c.git.resolve(a) {
            Some(x) => x,
            None => return refuse(&[format!("{a} is not a commit")]),
        },
        None => main_tip.clone(),
    };
    if !c.git.is_ancestor(&from_commit, &main_tip) {
        problems.push(format!(
            "{} is not on {}/{}: a line is cut from main",
            short(&from_commit),
            l.cfg.remote,
            l.cfg.main
        ));
    }
    let want_dev = l.dev_version(ma, mi);
    match policy::agreed_version(l, &c.git, Some(&from_commit)) {
        Ok(Some(v)) if v == want_dev => {}
        Ok(Some(v)) => crate::say!("warning: main builds as {v}, not {want_dev}; check you are cutting the right line"),
        Ok(None) => {}
        Err(e) => problems.push(e),
    }
    let mut plan = Plan::new(&format!("Cut the {line} line from {}", short(&from_commit)), &l.cfg.remote);
    if let Err(e) = c.bind(&mut plan, &view) {
        return refuse(&[e]);
    }
    let (content, overrides) = c.content_gate(&view, std::slice::from_ref(&from_commit), &mut plan);
    problems.extend(content);
    if !problems.is_empty() {
        return refuse(&problems);
    }
    plan.fact("action", "cut");
    plan.fact("commit", &from_commit);
    let next_dev = l.dev_version(ma, mi + 1);
    plan.steps = vec![
        c.git_step(
            Kind::Local,
            &format!("create {branch} at {}", short(&from_commit)),
            &["branch", "--no-track", &branch, &from_commit],
        ),
        Step::note(&format!("on {branch}: edition bump {line}.0 --apply, commit, and land it on {branch}")),
        Step::note(&format!("on {}: edition bump {next_dev} --apply and land it through the usual review", l.cfg.main)),
        c.git_step(
            Kind::Outward,
            &format!("publish {branch}"),
            &[
                "push",
                "--atomic",
                &format!("--force-with-lease=refs/heads/{branch}:"),
                &view.push_url,
                &format!("{from_commit}:refs/heads/{branch}"),
            ],
        )
        .to(&view.push_url)
        .expecting(&format!("refs/heads/{branch}"), None)
        .expecting(&format!("refs/heads/{}", l.cfg.main), Some(&main_tip)),
    ];
    let mut e = c.base_entry("push-branch", &branch, &from_commit);
    e.note = Some(c.note.clone().unwrap_or_else(|| format!("cut the {line} line")));
    c.run(&plan, vec![Record { index: 3, entry: e }], &overrides)
}

// ---------------------------------------------------------------- rc / tag

/// The steps that make and publish a tag, or the reasons they cannot be built.
struct TagParts {
    name: String,
    /// The release version (`X.Y.Z`, never a pre-release).
    version: String,
    commit: String,
    line_branch: String,
    line_tip: String,
}

fn release_check(c: &Ctx, t: &TagParts, plan: &mut Plan, problems: &mut Vec<String>) {
    let Some(argv) = c.l.cfg.release.as_ref().and_then(|release| release.check.as_deref()) else { return };
    if t.commit != t.line_tip {
        problems.push(format!(
            "no passing `edition check` on {}: it is not the tip of {}",
            short(&t.commit),
            t.line_branch
        ));
        return;
    }
    match crate::results::passing_for_commit(&c.l, &c.git, argv, &t.line_branch, &t.commit) {
        Ok(found) => {
            plan.remarks.push(format!(
                "edition check passed on {} (result {}, {} by {} on {})",
                short(&t.commit),
                &found.key[..12],
                found.started,
                found.by,
                found.machine
            ));
            plan.fact("release-check", &format!("{} {} {}", t.commit, found.key, found.started));
        }
        Err(why) => problems.push(format!("no passing `edition check` on {} ({why}); run it", short(&t.commit))),
    }
}

/// `edition reuse key -- COMMAND`: the key this checkout and machine give the command.
pub fn reuse_key(l: &Loaded, git: &Git, argv: &[String]) -> Result<i32, String> {
    let parts = crate::results::key(l, git, argv, &Default::default())?;
    let out = serde_json::json!({ "key": parts.digest(), "clean": crate::results::clean(git), "parts": parts });
    crate::say!("{}", serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?);
    Ok(0)
}

/// `edition reuse show KEY`: a result and every request it answered.
pub fn reuse_show(l: &Loaded, prefix: &str) -> Result<i32, String> {
    let store = crate::results::Store::open(&l.cfg.product)?;
    let found = store.find(prefix)?;
    let requests: Vec<serde_json::Value> =
        store.requests(&found.key).iter().filter_map(|line| serde_json::from_str(line).ok()).collect();
    let out = serde_json::json!({ "result": found, "requests": requests });
    crate::say!("{}", serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?);
    Ok(0)
}

fn tag_parts(c: &Ctx, view: &RemoteView, version: &str, pre: bool, problems: &mut Vec<String>) -> Option<TagParts> {
    let l = &c.l;
    let v = match Version::parse(version) {
        Ok(v) if v.is_final() => v,
        Ok(v) => {
            problems.push(format!("give the release version (for example {}), not a pre-release", v.base()));
            return None;
        }
        Err(e) => {
            problems.push(e);
            return None;
        }
    };
    let line = v.line();
    let branch = l.line_branch_name(&line);
    let Some(line_tip) = view.branch(&branch).map(str::to_string) else {
        problems.push(format!("{}/{branch} does not exist (edition cut {line})", l.cfg.remote));
        return None;
    };
    if c.git.resolve(&line_tip).is_none() {
        problems.push(format!(
            "{}/{branch} is at {}, which is not in this clone; fetch first",
            l.cfg.remote,
            short(&line_tip)
        ));
        return None;
    }
    let commit = match &c.at {
        Some(a) => match c.git.resolve(a) {
            Some(x) => x,
            None => {
                problems.push(format!("{a} is not a commit"));
                return None;
            }
        },
        None => line_tip.clone(),
    };
    if !c.git.is_ancestor(&commit, &line_tip) {
        problems.push(format!(
            "{} is not on {}/{branch}: tags are made on the release line",
            short(&commit),
            l.cfg.remote
        ));
    }
    let (name, want) = if pre {
        let n = c.next_pre(view, &v);
        let want = if l.cfg.tags.prerelease_files == "full" { format!("{v}-rc.{n}") } else { v.to_string() };
        (l.pre_tag_name(&v.to_string(), n), want)
    } else {
        (l.final_tag_name(&v.to_string()), v.to_string())
    };
    if c.tag_exists(view, &name) {
        problems.push(format!("tag {name} already exists"));
    }
    if !pre {
        if let Some((newest, nv)) = c.finals_on_line(view, &line).first() {
            if *nv >= v {
                problems.push(format!("{newest} already exists on this line; {v} must be newer"));
            }
        }
    }
    match policy::agreed_version(l, &c.git, Some(&commit)) {
        Ok(Some(fv)) if fv == want => {}
        Ok(Some(fv)) => {
            problems.push(format!("the version files at {} say {fv}, not {want} (edition bump {want})", short(&commit)))
        }
        Ok(None) => {}
        Err(e) => problems.push(e),
    }
    Some(TagParts { name, version: v.to_string(), commit, line_branch: branch, line_tip })
}

fn push_tag_steps(c: &Ctx, t: &TagParts, push_url: &str) -> Vec<Step> {
    let msg = format!("{} {}", c.l.cfg.product, t.name);
    vec![
        c.git_step(
            Kind::Local,
            &format!("tag {} as {}", short(&t.commit), t.name),
            &["tag", "-a", &t.name, &t.commit, "-m", &msg],
        ),
        c.git_step(
            Kind::Outward,
            &format!("publish {}", t.name),
            &[
                "push",
                "--atomic",
                &format!("--force-with-lease=refs/tags/{}:", t.name),
                push_url,
                &format!("refs/tags/{}", t.name),
            ],
        )
        .to(push_url)
        .expecting(&format!("refs/tags/{}", t.name), None)
        .expecting(&format!("refs/heads/{}", t.line_branch), Some(&t.line_tip)),
    ]
}

fn tag_plan(c: &Ctx, version: &str, pre: bool) -> Res {
    let mut problems = c.input_problems();
    problems.extend(c.clean_problems());
    let view = c.live_view()?;
    problems.extend(c.merged_checkout(&view, "").err());
    let Some(t) = tag_parts(c, &view, version, pre, &mut problems) else { return refuse(&problems) };
    let title = format!("{} {} at {}", if pre { "Pre-release" } else { "Release" }, t.name, short(&t.commit));
    let mut plan = Plan::new(&title, &c.l.cfg.remote);
    release_check(c, &t, &mut plan, &mut problems);
    if let Err(e) = c.bind(&mut plan, &view) {
        return refuse(&[e]);
    }
    let (content, mut overrides) = c.content_gate(&view, std::slice::from_ref(&t.commit), &mut plan);
    problems.extend(content);
    let (in_flight, allowed) = c.in_flight_gate(&view, &t, &mut plan);
    problems.extend(in_flight);
    overrides.extend(allowed);
    if !problems.is_empty() {
        return refuse(&problems);
    }
    plan.fact("action", "tag");
    plan.fact("tag", &t.name);
    plan.fact("commit", &t.commit);
    plan.steps = push_tag_steps(c, &t, &view.push_url);
    let e = c.base_entry("push-tag", &t.name, &t.commit);
    c.run(&plan, vec![Record { index: 1, entry: e }], &overrides)
}

pub fn rc(c: &Ctx, version: &str) -> Res {
    tag_plan(c, version, true)
}

pub fn tag(c: &Ctx, version: &str) -> Res {
    tag_plan(c, version, false)
}

// ---------------------------------------------------------------- hotfix

pub fn hotfix_start(c: &Ctx, line: &str) -> Res {
    let l = &c.l;
    parse_line(line)?;
    let view = c.view()?;
    let branch = l.line_branch_name(line);
    let Some(tip) = view.branch(&branch).map(str::to_string) else {
        return refuse(&[format!("{}/{branch} does not exist", l.cfg.remote)]);
    };
    let next = match c.finals_on_line(&view, line).first() {
        Some((_, v)) => Version { patch: v.patch + 1, ..v.clone() },
        None => return refuse(&[format!("no final tag on {line} yet; tag {line}.0 before hotfixing it")]),
    };
    let work = l.hotfix_branch.render(&[("version", &next.to_string())])?;
    if c.git.local_branch_exists(&work) {
        return refuse(&[format!("a local branch {work} already exists")]);
    }
    let mut plan = Plan::new(&format!("Hotfix {next} on the {line} line"), &l.cfg.remote);
    plan.steps = vec![
        c.git_step(
            Kind::Local,
            &format!("start {work} from {}/{branch}", l.cfg.remote),
            &["branch", "--no-track", &work, &tip],
        ),
        Step::note(&format!(
            "fix on {work}; edition bump {next} --apply; open a pull request into {branch} (never into {})",
            l.cfg.main
        )),
        Step::note(&format!("once it is merged into {branch}: edition hotfix finish {next}, from {branch} or {} (a squash merge leaves {work} unmerged)", l.cfg.main)),
    ];
    c.run(&plan, Vec::new(), &[])
}

/// One plan, one receipt: tag the hotfix on its line, publish the tag, and open the
/// forward merge into main. Every step's remote expectations are checked before it runs.
pub fn hotfix_finish(c: &Ctx, version: &str) -> Res {
    let l = &c.l;
    let v = Version::parse(version)?;
    if v.patch == 0 {
        return Err(format!("{v} is not a hotfix version (its patch number is 0)"));
    }
    let mut problems = c.input_problems();
    problems.extend(c.clean_problems());
    let view = c.live_view()?;
    problems.extend(c.merged_checkout(&view, "").err());
    let Some(t) = tag_parts(c, &view, version, false, &mut problems) else { return refuse(&problems) };
    let Some(main_tip) = view.branch(&l.cfg.main).map(str::to_string) else {
        return refuse(&[format!("{} has no {} branch", l.cfg.remote, l.cfg.main)]);
    };
    let mut plan = Plan::new(&format!("Finish hotfix {} at {}", t.name, short(&t.commit)), &l.cfg.remote);
    release_check(c, &t, &mut plan, &mut problems);
    if let Err(e) = c.bind(&mut plan, &view) {
        return refuse(&[e]);
    }
    let (content, mut overrides) = c.content_gate(&view, std::slice::from_ref(&t.commit), &mut plan);
    problems.extend(content);
    let (in_flight, allowed) = c.in_flight_gate(&view, &t, &mut plan);
    problems.extend(in_flight);
    overrides.extend(allowed);
    if !problems.is_empty() {
        return refuse(&problems);
    }
    plan.fact("action", "hotfix-finish");
    plan.fact("tag", &t.name);
    plan.fact("commit", &t.commit);
    plan.steps = push_tag_steps(c, &t, &view.push_url);
    let tag_index = plan.steps.len() - 1;
    let pr = match forward_step(c, &view, &t.line_branch, &t.line_tip, &main_tip) {
        Ok(step) => step.expecting(&format!("refs/tags/{}", t.name), Some(&t.commit)),
        Err(e) => return refuse(&[e]),
    };
    plan.steps.push(pr);
    let pr_index = plan.steps.len() - 1;
    let tag_entry = c.base_entry("push-tag", &t.name, &t.commit);
    let mut pr_entry = c.base_entry("open-pr", &t.line_branch, &t.line_tip);
    pr_entry.note = Some(format!("forward merge of {} into {}", t.line_branch, l.cfg.main));
    c.run(
        &plan,
        vec![Record { index: tag_index, entry: tag_entry }, Record { index: pr_index, entry: pr_entry }],
        &overrides,
    )
}

// ---------------------------------------------------------------- forward

/// The pull request goes to the repository named by the remote's configured URL, on
/// that host, explicitly (`--repo host/owner/name`, `GH_HOST`).
fn forward_step(c: &Ctx, view: &RemoteView, branch: &str, tip: &str, main_tip: &str) -> Result<Step, String> {
    let l = &c.l;
    // The effective URL first (it is where pushes go); the configured URL covers a
    // remote that git rewrites to a local path.
    let Some((host, repo)) = crate::git::forge_repo(&view.fetch_url).or_else(|| crate::git::forge_repo(&view.raw_url))
    else {
        return Err(format!(
            "cannot tell which repository gh should open the pull request in from {}'s URL ({})",
            view.remote,
            crate::util::redact(&view.fetch_url)
        ));
    };
    let title = format!("Merge {branch} forward into {}", l.cfg.main);
    let body = format!(
        "Brings the commits shipped on {branch} into {}, as of {tip}. Release lines merge forward only; {} is never merged into {branch}.\n\nOpened by edition.",
        l.cfg.main, l.cfg.main
    );
    let mut step = Step::plain(
        Kind::Outward,
        &format!("open a pull request merging {branch} into {}", l.cfg.main),
        vec![
            "gh".into(),
            "pr".into(),
            "create".into(),
            "--repo".into(),
            format!("{host}/{repo}"),
            "--base".into(),
            l.cfg.main.clone(),
            "--head".into(),
            branch.to_string(),
            "--title".into(),
            title,
            "--body".into(),
            body,
        ],
        &l.root,
    )
    .expecting(&format!("refs/heads/{branch}"), Some(tip))
    .expecting(&format!("refs/heads/{}", l.cfg.main), Some(main_tip))
    .to(&format!("https://{host}/{repo}"));
    step.env.push(("GH_HOST".into(), host.clone()));
    Ok(step)
}

pub fn forward(c: &Ctx) -> Res {
    let l = &c.l;
    let mut problems = c.input_problems();
    problems.extend(c.clean_problems());
    let view = c.live_view()?;
    let Some(main_tip) = view.branch(&l.cfg.main).map(str::to_string) else {
        return refuse(&[format!("{} has no {} branch", l.cfg.remote, l.cfg.main)]);
    };
    if let Err(e) = c.merged_checkout(&view, "") {
        problems.push(e);
        return refuse(&problems);
    }
    let mut plan = Plan::new("Forward merges", &l.cfg.remote);
    if let Err(e) = c.bind(&mut plan, &view) {
        return refuse(&[e]);
    }
    plan.fact("action", "forward");
    let mut records = Vec::new();
    for (name, tip) in &view.branches {
        let Some(caps) = l.line_branch.matches(name) else { continue };
        if crate::version::Template::get(&caps, "line").is_none_or(|x| parse_line(x).is_err()) {
            continue;
        }
        if c.git.resolve(tip).is_none() || c.git.resolve(&main_tip).is_none() {
            problems.push(format!(
                "{}/{name} or {}/{} is not in this clone; fetch first",
                l.cfg.remote, l.cfg.remote, l.cfg.main
            ));
            continue;
        }
        let missing = c.git.log_range(&format!("{main_tip}..{tip}"));
        if missing.is_empty() {
            crate::say!("{}/{name}: merged forward", l.cfg.remote);
            continue;
        }
        crate::say!("{}/{name}: {} commit(s) not in {}:", l.cfg.remote, missing.len(), l.cfg.main);
        for m in &missing {
            crate::say!("    {m}");
        }
        match forward_step(c, &view, name, tip, &main_tip) {
            Ok(step) => plan.steps.push(step),
            Err(e) => return refuse(&[e]),
        }
        let mut e = c.base_entry("open-pr", name, tip);
        e.note = Some(format!("forward merge of {name} into {}", l.cfg.main));
        records.push(Record { index: plan.steps.len() - 1, entry: e });
    }
    if !problems.is_empty() {
        return refuse(&problems);
    }
    if plan.steps.is_empty() {
        crate::say!("Every release line is merged forward.");
        return Ok(0);
    }
    crate::say!();
    c.run(&plan, records, &[])
}

// ---------------------------------------------------------------- deploy / promote

/// Expands a configured command. A placeholder is always a whole argument, so no value
/// is ever spliced into other text; values from the environment are printed by name.
fn expand_cmd(c: &Ctx, template: &[String], vals: &[(&str, &str)]) -> Result<(Vec<String>, Vec<String>), String> {
    let mut argv = Vec::new();
    let mut shown = Vec::new();
    for a in template {
        match whole_placeholder(a) {
            Some(n) if n.starts_with("var.") => {
                let name = &n[4..];
                let Some((v, secret)) = c.l.var(name) else {
                    return Err(format!(
                        "needs EDITION_VAR_{} set for this machine",
                        name.to_ascii_uppercase().replace('-', "_")
                    ));
                };
                if v.starts_with('-') || v.chars().any(|ch| ch.is_control()) {
                    return Err(format!(
                        "the value of var.{name} must not start with `-` or contain control characters"
                    ));
                }
                let v = c.l.expand(&v);
                shown.push(if secret { format!("<var.{name}>") } else { v.clone() });
                argv.push(v);
            }
            Some(n) => {
                let v = vals.iter().find(|(k, _)| *k == n).map(|(_, v)| *v).unwrap_or("");
                if v.is_empty() {
                    let hint = if n == "build" { "; pass --build <label>" } else { "" };
                    return Err(format!("{{{n}}} has no value for this deploy{hint}"));
                }
                argv.push(v.to_string());
                shown.push(v.to_string());
            }
            None => {
                let v = c.l.expand(a);
                argv.push(v.clone());
                shown.push(v);
            }
        }
    }
    Ok((argv, shown))
}

fn cmd_step(
    c: &Ctx,
    kind: Kind,
    what: &str,
    template: &[String],
    env: &std::collections::BTreeMap<String, String>,
    vals: &[(&str, &str)],
) -> Result<Step, String> {
    let (argv, shown) = expand_cmd(c, template, vals)?;
    let mut env_out = Vec::new();
    for (k, v) in env {
        let (vs, _) = expand_cmd(c, std::slice::from_ref(v), vals)?;
        env_out.push((k.clone(), vs.into_iter().next().unwrap_or_default()));
    }
    Ok(Step {
        kind,
        what: what.to_string(),
        argv,
        shown,
        template: template.to_vec(),
        env: env_out,
        cwd: c.l.root.clone(),
        expects: Vec::new(),
        isolated: true,
        program: std::path::PathBuf::new(),
        dest: None,
        in_tree: false,
        history: false,
    })
}
/// The build label a registry channel takes from its version: only a well-formed final
/// version (`1.4.0`, never `abc`, `01.2.3`, `1.2.3.4` or `1.4.0-rc.1`) qualifies.
pub fn registry_build(version: &str) -> Option<String> {
    let v = Version::parse(version).ok().filter(Version::is_final)?;
    let label = v.to_string();
    (label == version && valid_build(&label)).then_some(label)
}

/// A platform's build number at a commit, from its configured build file.
fn platform_build(l: &Loaded, git: &Git, platform: &str, commit: &str) -> Option<String> {
    let p = l.cfg.platforms.get(platform)?;
    let text = git.show(commit, p.build_file.as_deref()?)?;
    let pat = FilePattern::parse(p.build_pattern.as_deref()?, &["build"]).ok()?;
    pat.find_all(&text, None).into_iter().next().map(|(_, b)| b)
}

/// The parity gate: Concordance must report every item the release carries as ready on
/// the platforms the release builds. Accepted differences are recorded in Concordance
/// (`not-applicable`, or the item moved out of `carries`), never in Edition.
fn parity_gate(l: &Loaded, version: &str) -> Result<String, String> {
    let base = Version::parse(version).map(|v| v.base().to_string()).map_err(|e| format!("no release version: {e}"))?;
    let rid = crate::concordance::release_id(l, &base).ok_or("no [concordance] release template")?;
    let releases = crate::concordance::releases(l)?;
    let rel = releases.iter().find(|r| r.id == rid).ok_or_else(|| format!("Concordance has no release {rid}"))?;
    let gaps: Vec<&str> = rel.carries.iter().filter(|x| !x.ready).map(|x| x.id.as_str()).collect();
    if gaps.is_empty() {
        Ok(format!(
            "Concordance {rid}: {}/{} carried items ready on every platform",
            rel.carries.len(),
            rel.carries.len()
        ))
    } else {
        for g in &gaps {
            crate::util::emit_event("parity-gap", &[("release", &rid), ("item", g)]);
        }
        Err(format!(
            "Concordance {rid}: {} of {} carried items not ready: {}",
            gaps.len(),
            rel.carries.len(),
            gaps.join(", ")
        ))
    }
}

pub fn deploy(c: &Ctx, channel: &str, r: &str) -> Res {
    let l = &c.l;
    let ch = known_channel(l, channel)?;
    let mut problems = c.input_problems();
    if !valid_ref(r) {
        return refuse(&[format!("{r:?} is not a valid ref name")]);
    }
    let dev = ch.tier == Tier::Dev;
    if !dev {
        problems.extend(c.clean_problems());
    }
    // Every recorded tier reads the remote live; dev never needs the remote.
    let view = if dev { c.view()? } else { c.live_view()? };
    let commit = match ch.tier {
        Tier::Staging if r == l.cfg.main => view.branch(&l.cfg.main).map(str::to_string),
        _ => c.git.resolve(r),
    };
    let Some(commit) = commit else { return refuse(&[format!("{r} is not a commit here")]) };
    if !valid_commit(&commit) || c.git.resolve(&commit).is_none() {
        return refuse(&[format!("{} is not in this clone; fetch first", short(&commit))]);
    }
    // The channel's command, its checks' configuration and the rules themselves come from this
    // checkout, so it must be one that was merged.
    let mut checkout = None;
    if !dev {
        match c.merged_checkout(&view, &commit) {
            Ok(at) => checkout = Some(at),
            Err(e) => problems.push(e),
        }
    }
    let mut verdict = policy::check_tier(l, &c.git, &view, ch.tier, ch.allow_prerelease, r, &commit);
    problems.extend(verdict.violations.clone());
    if [ch.run.join(" "), ch.probe.join(" "), ch.target.clone()].iter().any(|t| t.contains(crate::config::TODO_MARK)) {
        problems
            .push(format!("channel {channel} is not fully configured (a to-do marker is in its run, probe or target)"));
    }
    if ch.approval != Approval::None && c.approved_by.is_none() {
        problems.push(format!(
            "channel {channel} needs an approval: pass --approved-by <name>{}",
            if ch.approval == Approval::Touch { " (the command will also ask for a hardware key touch)" } else { "" }
        ));
    }
    let entries = match c.entries((!dev).then_some(&view)) {
        Ok(e) => e,
        Err(e) => return refuse(&[e]),
    };
    // A platform whose builds the ledger counts: a commit moving on from another channel
    // keeps its build; anything else takes the next number, claimed before the upload. A dev
    // deploy leaves nothing on the ledger, so it cannot take a number: its label is --build's.
    let counted = ch.platform.as_deref().and_then(|p| Some((p, l.cfg.platforms.get(p)?.build_after?)));
    let mut claimed = None;
    let mut build = match counted {
        Some(_) if dev => c.build.clone(),
        Some((p, after)) => {
            if c.build.is_some() {
                problems.push(format!(
                    "{p} build numbers come from the ledger, so --build is not taken (raise platforms.{p}.build_after past numbers used elsewhere)"
                ));
            }
            match (ledger::build_to_move(&entries, p, channel, &commit), ledger::next_build(&entries, p, after)) {
                (Some(moved), _) => Some(moved),
                (None, Ok(next)) => {
                    claimed = Some((p.to_string(), after, next));
                    Some(next.to_string())
                }
                (None, Err(e)) => return refuse(&[e]),
            }
        }
        None => c.build.clone().or_else(|| ch.platform.as_deref().and_then(|p| platform_build(l, &c.git, p, &commit))),
    };
    if let Some(b) = &build {
        if !valid_build(b) {
            problems.push(format!("build label {b:?} read from the build file may use only letters, digits and dots"));
        }
    }
    // A library published to a registry has no build number of its own: its version is
    // the build, unless --build or a build file says otherwise.
    if build.is_none() && ch.is_registry() && !dev {
        if let Some(v) = verdict.version.as_deref().and_then(registry_build) {
            verdict.notes.push(format!("build: {v} (a registry channel's build is its version)"));
            build = Some(v);
        }
    }
    if ch.platform.is_some() && l.cfg.concordance.is_some() && !dev && build.is_none() {
        problems.push(format!(
            "channel {channel} ships the {} platform: pass --build <label> (or configure its build_file{})",
            ch.platform.clone().unwrap_or_default(),
            if ch.is_registry() { "; a registry channel uses the version only when it is a final one" } else { "" }
        ));
    }
    // Readiness gate: channels that must already hold this commit, per the ledger.
    if !ch.requires.is_empty() {
        for req in &ch.requires {
            let held = entries.iter().any(|e| {
                e.action == "deploy"
                    && e.result == "ok"
                    && e.commit == commit
                    && e.channel.as_deref() == Some(req.as_str())
            });
            if held {
                verdict.notes.push(format!("gate: {req} already holds {} (ledger)", short(&commit)));
            } else {
                problems.push(format!("gate: {req} has not held {} yet; deploy it there first", short(&commit)));
            }
        }
    }
    let version_now = verdict.version.clone().unwrap_or_default();
    let mut gate_evidence = Vec::new();
    for name in &ch.checks {
        let Some(ck) = l.cfg.checks.get(name) else { continue };
        if ck.kind != "parity" {
            continue;
        }
        match parity_gate(l, &version_now) {
            Ok(msg) => {
                verdict.notes.push(format!("gate {name}: {msg}"));
                gate_evidence.push(format!("gate {name}: {msg}"));
            }
            Err(msg) => {
                crate::util::emit_event("gate-failed", &[("gate", name), ("channel", channel), ("reason", &msg)]);
                problems.push(format!("gate {name}: {msg}"));
            }
        }
    }
    let brings = match crate::notes::bundle(l, &c.git, &entries, channel, &commit, &version_now) {
        Ok(b) => {
            // Dev takes any ref, so a feature that is not due is only pointed out there.
            if dev { &mut verdict.notes } else { &mut problems }.extend(b.refused.iter().cloned());
            verdict.notes.extend(b.reworded.iter().cloned());
            b
        }
        Err(bad) => {
            problems.extend(bad);
            Default::default()
        }
    };
    if !view.online() {
        verdict.notes.push(format!("remote state unverified: {} was not read (dev tier only)", l.cfg.remote));
    }
    for n in &verdict.notes {
        crate::say!("policy: {n}");
    }
    if !problems.is_empty() {
        return refuse(&problems);
    }
    let version = verdict.version.take().unwrap_or_default();
    let tag = verdict.tag.clone().unwrap_or_default();
    let build_label = build.clone();
    let build = build.unwrap_or_default();
    let host = crate::config::target_host(&ch.target).unwrap_or_default();
    let (notes, shown) = crate::notes::fit(&brings.lines(), "\u{2022}", crate::notes::limit(&ch.kind));
    let vals: Vec<(&str, &str)> = vec![
        ("commit", &commit),
        ("version", &version),
        ("build", &build),
        ("channel", channel),
        ("target", &ch.target),
        ("target_host", &host),
        ("notes", &notes),
    ];
    let title = format!("Deploy {r} ({}) to {channel} [{} tier, {}]", short(&commit), ch.tier.name(), ch.target);
    let mut plan = Plan::new(&title, &l.cfg.remote);
    if !dev {
        if let Err(e) = c.bind(&mut plan, &view) {
            return refuse(&[e]);
        }
    }
    for (k, v) in [
        ("action", "deploy"),
        ("channel", channel),
        ("tier", ch.tier.name()),
        ("ref", r),
        ("commit", &commit),
        ("tag", &tag),
        ("version", &version),
        ("build", &build),
    ] {
        plan.fact(k, v);
    }
    if let Some(a) = &c.approved_by {
        plan.fact("approved-by", a);
    }
    if let Some(at) = &checkout {
        plan.fact("checkout", at);
        gate_evidence.push(format!("run from checkout {at}"));
    }
    if l.cfg.notes.is_some() {
        plan.fact("notes", &notes);
        plan.remarks.push(format!("release notes, {} new to {channel}:", brings.new.len()));
        plan.remarks.extend(notes.lines().map(|n| format!("  {n}")));
    }
    match ch.owner.as_ref() {
        Some(o) if !o.run.is_empty() => plan.fact("owner-check", &o.run.join(" ")),
        Some(o) => plan.fact("owner", &format!("none: {}", o.none.clone().unwrap_or_default())),
        None => {}
    }
    let pins = policy::pins(l, &c.git, Some(&commit), view.online());
    for p in &pins {
        plan.fact("pin", &format!("{}={}", p.name, p.commit.clone().unwrap_or_default()));
    }
    // Checks run on the deployed commit's tree, never on this checkout: Edition writes
    // that tree into a directory of its own once the receipt is spent (see `checktree`).
    let has_command_checks = ch.checks.iter().any(|n| l.cfg.checks.get(n).is_some_and(|ck| ck.kind == "command"));
    let tree_entries = if has_command_checks {
        let Some(tree) = c.git.tree(&commit) else {
            return refuse(&[format!("cannot read the tree of {}", short(&commit))]);
        };
        let limits = l.cfg.check_tree.limits();
        let history = if ch.checks.iter().any(|n| l.cfg.checks.get(n).is_some_and(|ck| ck.history)) {
            let tags = c.git.tags_on(&commit)?;
            plan.fact("checks-history", &tags);
            Some(tags)
        } else {
            None
        };
        let listed = match crate::checktree::list(&c.git, &tree, &limits) {
            Ok(e) => e,
            Err(e) => return refuse(&[format!("channel {channel}: the checks cannot run on {}: {e}", short(&commit))]),
        };
        let base = match crate::checktree::base_dir() {
            Ok(b) => b,
            Err(e) => return refuse(&[e]),
        };
        plan.fact("checks-tree", &tree);
        plan.fact("checks-method", crate::checktree::METHOD);
        plan.fact("checks-dir", &base.display().to_string());
        plan.check_tree =
            Some(steps::CheckTree { commit: commit.clone(), tree, base, limits, listed: listed.clone(), history });
        Some(listed)
    } else {
        None
    };
    let built: Result<Vec<Step>, String> = (|| {
        let mut steps = Vec::new();
        if let Some(ct) = &plan.check_tree {
            steps.push(Step::note(&format!(
                "each check runs in a fresh copy of the tree of {} ({}), written by Edition into {}/<receipt>-<n>/tree after the receipt is spent and removed when the check ends; not on this checkout, and without its untracked or ignored files, submodules or filters, and with git history only for a check that sets `history` (elsewhere git finds no repository)",
                short(&commit),
                short(&ct.tree),
                ct.base.display()
            )));
        }
        for name in &ch.checks {
            if let Some(ck) = l.cfg.checks.get(name).filter(|ck| ck.kind == "command") {
                let mut s = cmd_step(c, Kind::Check, &format!("check {name}"), &ck.run, &ck.env, &vals)?;
                s.in_tree = true;
                s.history = ck.history;
                let prog = s.argv.first().cloned().unwrap_or_default();
                if prog.contains('/') && !std::path::Path::new(&prog).is_absolute() {
                    let ok = tree_entries.as_ref().is_some_and(|e| crate::checktree::is_executable(e, &prog));
                    if !ok {
                        return Err(format!(
                            "check {name}: {prog} is not an executable file in the tree of {}",
                            short(&commit)
                        ));
                    }
                }
                steps.push(s);
            }
        }
        if let Some((p, _, n)) = &claimed {
            steps.push(Step::note(&format!(
                "before anything runs, claim {p} build {n} on the {} branch (refused if another build took it)",
                l.cfg.ledger_branch
            )));
        }
        let kind = if dev { Kind::Local } else { Kind::Outward };
        let mut run =
            cmd_step(c, kind, &format!("{} {} to {}", ch.kind, short(&commit), ch.target), &ch.run, &ch.env, &vals)?;
        run.dest = Some(ch.target.clone());
        // The deploy runs inside the owner check: it refuses, and nothing runs, unless this
        // caller is the target's owner. The check sees who the caller is through `pass`.
        if let Some(o) = ch.owner.as_ref().filter(|o| !o.run.is_empty()) {
            let (argv, shown) = expand_cmd(c, &o.run, &vals)?;
            run.argv = argv.into_iter().chain(run.argv).collect();
            run.shown = shown.into_iter().chain(run.shown).collect();
            run.template = o.run.iter().cloned().chain(run.template).collect();
            for k in &o.pass {
                if let Ok(v) = std::env::var(k) {
                    run.env.push((k.clone(), v));
                }
            }
        }
        match ch.tier {
            Tier::Staging => run
                .expects
                .push(steps::Expect { refname: format!("refs/heads/{}", l.cfg.main), oid: Some(commit.clone()) }),
            Tier::Prod => {
                run.expects.push(steps::Expect { refname: format!("refs/tags/{tag}"), oid: Some(commit.clone()) });
                if let Ok(v) = Version::parse(&version) {
                    let line = l.line_branch_name(&v.line());
                    if let Some(tip) = view.branch(&line) {
                        run.expects
                            .push(steps::Expect { refname: format!("refs/heads/{line}"), oid: Some(tip.to_string()) });
                    }
                }
            }
            Tier::Dev => {}
        }
        steps.push(run);
        if !ch.probe.is_empty() {
            let what = if ch.probe_shares_env() { "probe (with the channel's env)" } else { "probe" };
            steps.push(cmd_step(c, Kind::After, what, &ch.probe, &ch.probe_env(), &vals)?);
        }
        Ok(steps)
    })();
    let mut steps_list = match built {
        Ok(s) => s,
        Err(e) => return refuse(&[format!("channel {channel}: {e}")]),
    };
    let run_index =
        steps_list.iter().position(|s| s.kind == Kind::Outward || (dev && s.kind == Kind::Local)).unwrap_or(0);
    if !dev {
        steps_list.push(Step::note(&format!("append an entry to the {} branch", l.cfg.ledger_branch)));
        if ch.platform.is_some() && l.cfg.concordance.is_some() {
            steps_list.push(Step::note(&format!(
                "build {build} reaches the Concordance catalog with the next `edition bump` (or `edition record`)"
            )));
        }
    }
    plan.steps = steps_list;
    if dev {
        return c.run(&plan, Vec::new(), &[]);
    }
    let pin_text: Vec<String> = pins
        .iter()
        .map(|p| {
            format!(
                "{}={}{}",
                p.name,
                p.commit.clone().unwrap_or_else(|| p.value.clone().unwrap_or_default()),
                p.release_tag.as_ref().map(|t| format!(" ({t})")).unwrap_or_default()
            )
        })
        .collect();
    let mut e = c.base_entry("deploy", if tag.is_empty() { r } else { &tag }, &commit);
    e.id = format!("{}/{channel}/{}", e.at, short(&commit));
    e.channel = Some(channel.into());
    e.tier = Some(ch.tier.name().into());
    e.target = Some(ch.target.clone());
    e.version = (!version.is_empty()).then(|| version.clone());
    e.platform = ch.platform.clone();
    e.build = build_label;
    e.approved_by = c.approved_by.clone();
    e.evidence = gate_evidence;
    e.pins = pin_text;
    e.notes = brings.told(shown);
    let claim = claimed.map(|(platform, after, build)| {
        let mut entry = e.clone();
        entry.id = format!("{}/claim-build/{channel}/{}", e.at, short(&commit));
        entry.action = "claim-build".into();
        entry.result = "ok".into();
        // It says a number is taken, not that a channel got anything.
        (entry.channel, entry.tier, entry.target) = (None, None, None);
        (entry.evidence, entry.notes, entry.pins) = Default::default();
        Claim { platform, after, build, entry }
    });
    c.run_claiming(&plan, vec![Record { index: run_index, entry: e }], &[], claim)
}

/// Deploys what `from` holds (per the ledger) to `to`. For a prod target the held
/// commit must carry a release tag; promote never tags anything itself.
pub fn promote(c: &Ctx, from: &str, to: &str) -> Res {
    let l = &c.l;
    let view = c.view()?;
    let entries = c.entries(Some(&view))?;
    let current = ledger::current_by_channel(&entries);
    let Some((_, held)) = current.iter().find(|(n, _)| n == from) else {
        return refuse(&[format!("the ledger records nothing on {from}")]);
    };
    if held.result != "ok" {
        return refuse(&[format!(
            "{from} holds {} ({}), and a step after that deploy failed; deploy it there again before it moves on",
            held.ref_,
            short(&held.commit)
        )]);
    }
    let to_ch = l.cfg.channels.get(to).ok_or_else(|| format!("no channel `{to}`"))?;
    let r = match to_ch.tier {
        Tier::Prod => {
            let view = c.live_view()?;
            let tags = c.all_tags(&view);
            let at = policy::tags_at(l, &tags, &held.commit);
            let pick = at.finals.first().map(|(n, _)| n.clone()).or_else(|| {
                if to_ch.allow_prerelease {
                    at.pres.first().map(|(n, _, _)| n.clone())
                } else {
                    None
                }
            });
            match pick {
                Some(t) => format!("refs/tags/{t}"),
                None => {
                    return refuse(&[format!(
                        "{from} holds {} ({}), which carries no release tag; tag it on its release line first (edition tag X.Y.Z)",
                        held.ref_,
                        short(&held.commit)
                    )])
                }
            }
        }
        _ => held.commit.clone(),
    };
    crate::say!("promote: {from} holds {} ({}); deploying {r} to {to}\n", held.ref_, short(&held.commit));
    deploy(c, to, &r)
}

// ---------------------------------------------------------------- ledger

pub fn ledger_cmd(c: &Ctx, channel: Option<&str>) -> Res {
    let view = c.view()?;
    let entries = c.entries(Some(&view))?;
    let mut n = 0;
    for e in entries.iter().filter(|e| channel.is_none_or(|ch| e.channel.as_deref() == Some(ch))) {
        n += 1;
        crate::say!(
            "{}  {:<11} {:<20} {:<16} {} {} by {}",
            e.at,
            e.action,
            e.channel.clone().unwrap_or_else(|| "-".into()),
            e.ref_,
            short(&e.commit),
            e.result,
            e.by
        );
    }
    if c.store().unread(view.online()) {
        crate::say!("({} is not read in this clone yet; pass --online)", c.l.cfg.ledger_branch);
    } else if n == 0 {
        crate::say!("(no entries on the {} branch)", c.l.cfg.ledger_branch);
    }
    Ok(0)
}

// ---------------------------------------------------------------- hooks

const HOOK: &str = "#!/bin/sh\n# Installed by `edition hooks install`: content, version and pin checks before a push.\nexec edition check-push \"$1\" \"$2\"\n";

pub fn hooks_install(c: &Ctx) -> Res {
    let dir = c.git.hooks_dir()?;
    let dir = c.l.root.join(dir);
    let path = dir.join("pre-push");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if existing == HOOK {
            crate::say!("pre-push hook already installed: {}", path.display());
            return Ok(0);
        }
        return refuse(&[format!(
            "{} exists and was not written by Edition; add `edition check-push \"$1\" \"$2\"` to it by hand",
            path.display()
        )]);
    }
    crate::say!(
        "Install the pre-push hook:\n  [local] write {}\n{}",
        path.display(),
        HOOK.lines().map(|l| format!("      {l}\n")).collect::<String>()
    );
    if !c.mode.apply {
        crate::say!("Dry run: nothing was written. To write it: --apply");
        return Ok(0);
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(&path, HOOK).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    crate::say!("installed");
    Ok(0)
}

// ---------------------------------------------------------------- ledger migrate

/// Moves an in-tree ledger file (from before the ledger branch) to the ledger branch:
/// one commit per entry, published with a push that requires the branch to be absent.
pub fn ledger_migrate(c: &Ctx) -> Res {
    let l = &c.l;
    let file = l.root.join(&l.cfg.ledger);
    let _ = &file;
    let text = crate::safefs::read(&l.root, &l.cfg.ledger)
        .map_err(|e| format!("there is no in-tree ledger to migrate at {} ({e})", l.cfg.ledger))?;
    let format = ledger::format_of(&text).map_err(|e| format!("{}: {e}", l.cfg.ledger))?;
    let entries = ledger::parse(&text).map_err(|e| format!("{}: {e}", l.cfg.ledger))?;
    let checked = match format {
        None => ledger::check_chain_v1(&c.git, &entries),
        Some(_) => ledger::check_chain(&c.git, &entries),
    };
    if let Err((_, m)) = checked {
        return refuse(&[format!("{}: the hash chain is broken ({m}); it cannot be migrated as it is", l.cfg.ledger)]);
    }
    // Format 1 chained entries with git object hashes; format 2 uses SHA-256. Entries
    // keep everything but `prev`, which is re-derived, and a final entry records that.
    let mut entries = entries;
    let mut prev = ledger::GENESIS.to_string();
    for e in entries.iter_mut() {
        e.prev = prev.clone();
        prev = ledger::entry_hash(&c.git, e)?;
    }
    if format.is_none() && !entries.is_empty() {
        let at = now_utc();
        entries.push(Entry {
            id: format!("{at}/migrate/{}", &crate::util::sha256_hex(text.as_bytes())[..10]),
            at,
            by: c.by.clone(),
            action: "migrate".into(),
            product: l.cfg.product.clone(),
            ref_: l.cfg.ledger_branch.clone(),
            commit: c.git.resolve("HEAD").unwrap_or_default(),
            result: "ok".into(),
            prev: prev.clone(),
            note: Some(format!(
                "re-chained {} entries from ledger format 1 (git object hashes) to format 2 (SHA-256); in-tree ledger sha256 {}",
                entries.len(),
                crate::util::sha256_hex(text.as_bytes())
            )),
            ..Entry::default()
        });
    }
    let mut problems = c.input_problems();
    problems.extend(c.clean_problems());
    let view = c.live_view()?;
    problems.extend(c.merged_checkout(&view, "").err());
    let branch = l.cfg.ledger_branch.clone();
    if view.branch(&branch).is_some() {
        problems.push(format!("{} already has a {branch} branch; nothing to migrate onto", view.remote));
    }
    if !problems.is_empty() {
        return refuse(&problems);
    }
    let staging = "refs/edition/ledger-migrate";
    let mut plan = Plan::new(
        &format!("Move {} ledger entries from {} to the {branch} branch", entries.len(), l.cfg.ledger),
        &l.cfg.remote,
    );
    plan.remote = view.fetch_url.clone();
    plan.fact("fetch-url", &view.fetch_url);
    plan.fact("push-url", &view.push_url);
    if let Err(e) = c.bind_config(&mut plan, &view) {
        return refuse(&[e]);
    }
    plan.fact("ledger-sha256", &crate::util::sha256_hex(text.as_bytes()));
    plan.steps = vec![
        Step::note(&format!(
            "build {branch} locally: one commit per entry{}",
            if format.is_none() {
                ", re-chained from format 1 with SHA-256, plus an entry recording the migration"
            } else {
                ""
            }
        )),
        c.git_step(
            Kind::Outward,
            &format!("publish {branch}"),
            &[
                "push",
                "--atomic",
                &format!("--force-with-lease=refs/heads/{branch}:"),
                &view.push_url,
                &format!("{staging}:refs/heads/{branch}"),
            ],
        )
        .expecting(&format!("refs/heads/{branch}"), None)
        .to(&view.push_url),
        Step::note(&format!("then remove {} in an ordinary commit", l.cfg.ledger)),
    ];
    if c.mode.apply {
        c.store().build_history(&entries, staging)?;
    }
    let code = c.run(&plan, Vec::new(), &[])?;
    if c.mode.apply && code == 0 {
        if let Some(tip) = c.git.resolve(staging) {
            c.store().keep(&tip)?;
        }
        crate::say!("migrated; remove {} from the tree in an ordinary commit", l.cfg.ledger);
    }
    Ok(code)
}

// ---------------------------------------------------------------- ledger reconcile

/// Publishes outcomes kept in `.edition/pending` without running anything again. With
/// `abandon`, they are published with the result `abandoned`.
pub fn ledger_reconcile(c: &Ctx, abandon: bool) -> Res {
    let l = &c.l;
    let pending = crate::pending::Pending::at(&l.root);
    let runs = pending.list()?;
    if runs.is_empty() {
        crate::say!("Nothing is pending.");
        return Ok(0);
    }
    let mut problems = c.input_problems();
    problems.extend(c.clean_problems());
    let view = c.live_view()?;
    problems.extend(c.merged_checkout(&view, "").err());
    if !problems.is_empty() {
        return refuse(&problems);
    }
    let count: usize = runs.iter().map(|(_, _, e)| e.len()).sum();
    let verb = if abandon { "Record as abandoned" } else { "Publish" };
    let mut plan = Plan::new(&format!("{verb} {count} pending ledger outcome(s)"), &l.cfg.remote);
    if let Err(e) = c.bind_unchecked(&mut plan, &view) {
        return refuse(&[e]);
    }
    plan.fact("abandon", if abandon { "yes" } else { "no" });
    // What will be published, decided now so the scan and its overrides are part of
    // the receipt.
    let mut publish: Vec<(String, Vec<Entry>)> = Vec::new();
    for (key, _, entries) in &runs {
        let mut out = Vec::new();
        for e in entries {
            let mut e = e.clone();
            if abandon {
                e.note = Some(format!("abandoned: the outcome was {} when Edition stopped", e.result));
                e.result = "abandoned".into();
                e.id = format!("{}/abandoned", e.id);
            } else if e.result == "unknown" {
                e.note = Some("Edition stopped before this step finished; its effect is unknown".into());
            }
            out.push(e);
        }
        publish.push((key.clone(), out));
    }
    let all: Vec<Entry> = publish.iter().flat_map(|(_, es)| es.clone()).collect();
    let (allowed, blocked) = match c.ledger_findings(&plan, &all) {
        Ok(x) => x,
        Err(e) => return refuse(&[e]),
    };
    if !blocked.is_empty() {
        return refuse(&blocked);
    }
    let override_text: Vec<String> = allowed.iter().map(|(_, t)| t.clone()).collect();
    for (id, _) in &allowed {
        plan.fact("allowed-ledger-finding", id);
        plan.allowed_findings.push(id.clone());
    }
    for (key, text, entries) in &runs {
        plan.fact("pending", &format!("{key} {}", crate::util::sha256_hex(text.as_bytes())));
        for e in entries {
            plan.steps.push(Step::note(&format!(
                "{} {} ({}, {})",
                if abandon { "abandon" } else { "publish" },
                e.id,
                e.channel.as_deref().unwrap_or(&e.action),
                e.result
            )));
        }
    }
    let digest = c.config_digest()?;
    let used = c.receipt_used();
    plan.run_path = l.run_path();
    plan.tool_env = c.git.env.clone();
    let mut no_steps = |_: &[steps::Outcome]| -> Result<(), String> { Ok(()) };
    match steps::execute(&plan, &c.mode, &c.git, &l.root, &digest, l.receipt_ttl(), &used, &mut no_steps)? {
        Ran::DryRun => Ok(0),
        Ran::Ran { .. } => {
            for (key, entries) in &publish {
                for e in entries {
                    let mut e = e.clone();
                    for t in &override_text {
                        if !e.overrides.contains(t) {
                            e.overrides.push(t.clone());
                        }
                    }
                    c.record(&e, &plan)?;
                }
                pending.remove(key)?;
            }
            Ok(0)
        }
    }
}
