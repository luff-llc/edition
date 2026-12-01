//! Read-only release evidence reconciliation. A project-selected manifest anchors
//! *separate* bytes from the builder, Galley and a destination observer. A caller
//! that trusts the candidate to select its own evidence has no independent proof.
use crate::{commands::Ctx, ledger, safefs, util};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    repository: String,
    work_item: String,
    work_revision: String,
    pub commit: String,
    tree: String,
    platform: String,
    pub version: String,
    pub build: String,
    artifact_sha256: String,
    pub channel: String,
    destination: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePin {
    file: String,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    gate: FilePin,
    baseline: FilePin,
    candidate: FilePin,
    manifest: FilePin,
    baseline_id: String,
    candidate_id: String,
    lane: String,
    runner: String,
    executable_revision: String,
    // Independent collector's binding of the gate invocation to a build artifact.
    run_receipt: FilePin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    format: String,
    subject: Subject,
    builder: String,
    observer: String,
    max_age_seconds: u64,
    observation: Option<FilePin>,
    ledger_entry: Option<String>,
    ledger_sha256: Option<String>,
    project: Option<ProjectEvidence>,
    register: Option<Register>,
    register_export: Option<FilePin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectEvidence {
    bundle: FilePin,
    claim: String,
    check: String,
    request: String,
    decision: String,
    checker: String,
    decider: String,
}

#[derive(Serialize)]
pub struct Report {
    pub subject: Subject,
    pub selection_sha256: String,
    ledger_tip: Option<String>,
    evidence: Vec<Value>,
    missing: Vec<String>,
    failures: Vec<String>,
    pub verdict: &'static str,
}

fn digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn actor(s: &str) -> bool {
    util::valid_actor(s) && s.trim() == s && s.is_ascii() && !s.eq_ignore_ascii_case("unknown")
}

fn distinct(a: &str, b: &str) -> bool {
    actor(a) && actor(b) && !a.eq_ignore_ascii_case(b)
}

fn check_subject(s: &Subject) -> Result<(), String> {
    if !s.repository.starts_with("https://")
        || crate::git::forge_repo(&s.repository).is_none()
        || !util::valid_commit(&s.commit)
        || !util::valid_commit(&s.tree)
        || s.commit != s.commit.to_ascii_lowercase()
        || s.tree != s.tree.to_ascii_lowercase()
        || !digest(&s.artifact_sha256)
        || !util::valid_build(&s.build)
        || [&s.work_item, &s.work_revision, &s.platform, &s.version, &s.channel, &s.destination]
            .iter()
            .any(|s| s.trim().is_empty() || s.trim() != s.as_str() || s.chars().any(char::is_control))
    {
        return Err("release subject needs the exact work item/revision, repository/commit/tree, platform, version, build, artifact digest, channel and destination".into());
    }
    Ok(())
}

fn artifact_digest(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    if !f.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("expected a regular artifact file".into());
    }
    let mut hash = util::StreamHash::new(true);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let size = f.read(&mut buffer).map_err(|e| e.to_string())?;
        if size == 0 {
            break;
        }
        hash.update(&buffer[..size]);
    }
    Ok(hash.finish())
}

fn bounded(path: &Path) -> Result<Vec<u8>, String> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut data = Vec::new();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::steps::NOFOLLOW)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("expected a regular evidence file".into());
    }
    file.take(LIMIT + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
    if data.len() as u64 > LIMIT {
        return Err("evidence file exceeds 8 MiB".into());
    }
    Ok(data)
}

impl FilePin {
    fn read(&self, root: &Path) -> Result<Value, String> {
        if !digest(&self.sha256) {
            return Err("invalid selected evidence digest".into());
        }
        let path = safefs::checked(root, &self.file)?;
        let bytes = bounded(&path)?;
        if util::sha256_hex(&bytes) != self.sha256 {
            return Err(format!("{}: selected bytes changed", self.file));
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: invalid evidence JSON: {e}", self.file))
    }

    fn reference(&self, kind: &str) -> Value {
        json!({"kind":kind,"file":self.file,"sha256":self.sha256})
    }
}

fn row<'a>(value: &'a Value, list: &str, id: &str) -> Result<&'a Value, String> {
    let rows = value[list].as_array().ok_or_else(|| format!("missing {list} array"))?;
    let mut matches = rows.iter().filter(|r| r["id"].as_str() == Some(id));
    let result = matches.next().ok_or_else(|| format!("missing {list} record {id}"))?;
    if matches.next().is_some() {
        return Err(format!("ambiguous {list} record {id}"));
    }
    Ok(result)
}

fn repo_eq(value: &Value, expected: &str) -> bool {
    let Some(v) = value.as_str() else { return false };
    let canonical = if v.contains("://") { v.to_owned() } else { format!("https://github.com/{v}") };
    crate::git::forge_repo(&canonical) == crate::git::forge_repo(expected)
}

fn reconcile_project(
    s: &Selection,
    p: &ProjectEvidence,
    bundle: &Value,
    missing: &mut Vec<String>,
    failures: &mut Vec<String>,
) -> Result<(), String> {
    let subject = &s.subject;
    if bundle["format"] != "typeset-project/v1"
        || bundle["source"]["revision"] != subject.commit
        || !repo_eq(&bundle["source"]["repository"], &subject.repository)
    {
        return Err("bundle source mismatch".into());
    }
    let claim = row(bundle, "claims", &p.claim)?;
    let check = row(bundle, "checks", &p.check)?;
    let decision = row(bundle, "decisions", &p.decision)?;
    let request = row(bundle, "requests", &p.request)?;
    if claim["record"] != "claim"
        || check["record"] != "check"
        || claim["commit"] != subject.commit
        || !repo_eq(&claim["repository"], &subject.repository)
        || claim["attribution"]["author"]["id"] != s.builder
        || check["commit"] != subject.commit
        || !repo_eq(&check["repository"], &subject.repository)
        || check["claim"] != p.claim
        || check["attribution"]["author"]["id"] != p.checker
        || !distinct(&s.builder, &p.checker)
        || !distinct(&p.decider, &p.checker)
        || decision["actor"] != p.decider
        || decision["revision"] != subject.commit
        || !repo_eq(&decision["repository"], &subject.repository)
        || decision["claim"] != p.claim
        || decision["checkId"] != p.check
        || decision["requestId"] != p.request
        || request["claim"] != p.claim
        || request["revision"] != subject.commit
        || !repo_eq(&request["repository"], &subject.repository)
        || request["state"] != "returned"
        || request["response"]["checkId"] != p.check
        || request["response"]["revision"] != subject.commit
        || decision["contribution"].is_null()
        || decision["contribution"] != request["response"]["contribution"]
        || request["response"]["actor"] != request["to"]
        || request["response"]["actor"] == decision["actor"]
        || subject.work_item != p.request
        || request["version"].as_u64().map(|v| v.to_string()).as_deref() != Some(subject.work_revision.as_str())
    {
        return Err("project source, returned request, decision, claim, check or authority mismatch".into());
    }
    let assessment = &bundle["assessments"][&p.check];
    let units = claim["units"].as_array().ok_or("claim units missing")?;
    let results = assessment["units"].as_object().ok_or("Concordance assessment units missing")?;
    // Separate attempts can disagree. A newer claim or any unresolved failing
    // check stays visible even when a selected earlier check passed.
    let claims = bundle["claims"].as_array().ok_or("claims array missing")?;
    if claims.iter().any(|other| other["supersedes"] == p.claim) {
        missing.push("selected claim has been superseded".into());
    }
    let checks = bundle["checks"].as_array().ok_or("checks array missing")?;
    for other in checks.iter().filter(|other| other["claim"] == p.claim && other["id"] != p.check) {
        let id = other["id"].as_str().ok_or("missing check ID")?;
        if checks.iter().any(|later| {
            later["claim"] == p.claim
                && later["supersedes"] == id
                && later["attribution"]["author"]["id"] == other["attribution"]["author"]["id"]
        }) {
            continue;
        }
        let status = &bundle["assessments"][id];
        if status["outcome"] == "failed" && status["independent"] == true {
            failures.push(format!("outstanding independent failure from check {id}"));
        }
    }
    if checks.iter().any(|other| other["claim"] == p.claim && other["supersedes"] == p.check) {
        missing.push("selected check has been superseded".into());
    }
    let complete = !units.is_empty()
        && units.len() == results.len()
        && units.iter().all(|u| u["id"].as_str().and_then(|id| results.get(id)).is_some_and(|v| v == "passed"));
    if assessment["outcome"] == "failed" || decision["decision"] == "rejected" {
        failures.push("a selected independent check or project decision failed".into());
    } else if !complete
        || assessment["outcome"] != "passed"
        || assessment["independent"] != true
        || assessment["verifies"] != true
        || decision["decision"] != "accepted"
    {
        missing.push("current work lacks complete independent evidence and acceptance".into());
    }
    Ok(())
}

/// Resolve nested pins relative to Register's own exported directory, keeping every
/// reference in the final report relative to the authority's selection.
fn imported_register(root: &Path, fragment: &FilePin) -> Result<Register, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Export { register: Register }
    let export: Export = serde_json::from_value(fragment.read(root)?)
        .map_err(|e| format!("invalid Register export: {e}"))?;
    let mut reg = export.register;
    let parent = Path::new(&fragment.file).parent().ok_or("invalid Register export path")?;
    for pin in [&mut reg.gate, &mut reg.manifest, &mut reg.baseline, &mut reg.candidate, &mut reg.run_receipt] {
        safefs::checked(&root.join(parent), &pin.file)?;
        pin.file = parent.join(&pin.file).to_str().ok_or("expected a UTF-8 evidence path")?.to_owned();
    }
    Ok(reg)
}

fn attach_register(selection: &Path, file: &str, expected: &str) -> Result<Value, String> {
    let path = selection.canonicalize().map_err(|e| e.to_string())?;
    let root = path.parent().ok_or("selection path has no parent")?;
    let path_bytes = bounded(&path)?;
    let original: Selection = serde_json::from_slice(&path_bytes).map_err(|e| e.to_string())?;
    if original.format != "edition.release-selection/v1" || original.register.is_some() || original.register_export.is_some() {
        return Err("select a v1 release with no existing Register input".into());
    }
    check_subject(&original.subject)?;
    let pin = FilePin { file: file.to_owned(), sha256: expected.to_owned() };
    let reg = imported_register(root, &pin)?;
    reconcile_register(root, &original, &reg, &mut Vec::new(), &mut Vec::new())?;
    let mut value: Value = serde_json::from_slice(&path_bytes).map_err(|e| e.to_string())?;
    value["register_export"] = json!({"file":file,"sha256":expected});
    Ok(value)
}

fn reconcile_register(
    root: &Path,
    s: &Selection,
    reg: &Register,
    missing: &mut Vec<String>,
    failures: &mut Vec<String>,
) -> Result<(), String> {
    let gate = reg.gate.read(root)?;
    let manifest = reg.manifest.read(root)?;
    let baseline = reg.baseline.read(root)?;
    let candidate = reg.candidate.read(root)?;
    let receipt = reg.run_receipt.read(root)?;
    let subject = &s.subject;
    let run = &candidate["run"];
    if !digest(&reg.baseline_id)
        || !digest(&reg.candidate_id)
        || reg.baseline_id == reg.candidate_id
        || baseline["sha256"] != reg.baseline_id
        || candidate["sha256"] != reg.candidate_id
        || gate["schema"] != 1
        || gate["baseline_sha256"] != reg.baseline_id
        || gate["candidate_sha256"] != reg.candidate_id
        || gate["lane"] != reg.lane
        || gate["commit"] != subject.commit
        || gate["build"] != subject.build
        || gate["version"] != subject.version
        || run["commit"] != subject.commit
        || run["version"] != subject.version
        || run["lane"] != reg.lane
        || run["build"] != subject.build
        || baseline["run"]["lane"] != reg.lane
        || !distinct(&s.builder, &reg.runner)
        || !util::valid_commit(&reg.executable_revision)
        || receipt["format"] != "edition.register-run/v1"
        || receipt["runner"] != reg.runner
        || receipt["executable_revision"] != reg.executable_revision
        || receipt["command"] != "register gate"
        || receipt["manifest_file_sha256"] != reg.manifest.sha256
        || receipt["gate_file_sha256"] != reg.gate.sha256
        || receipt["subject"] != serde_json::to_value(subject).map_err(|e| e.to_string())?
    {
        return Err("Register receipt, lane, executable, artifact, manifest, anchor or candidate mismatch".into());
    }
    let trials = run["trial_ids"].as_array().ok_or("missing Register trial IDs")?;
    let trial_evidence = run["evidence"].as_object().ok_or("missing Register per-trial evidence")?;
    let minimum = manifest["lanes"][&reg.lane]["min_samples"].as_u64().ok_or("missing minimum sample count")?;
    let mut unique = std::collections::BTreeSet::new();
    if minimum < 5 || trials.len() < minimum as usize || trials.len() != trial_evidence.len() {
        return Err("Register trial coverage differs from the selected lane".into());
    }
    let mut unbound = false;
    for trial in trials {
        let id = trial.as_str().filter(|s| !s.trim().is_empty()).ok_or("invalid Register trial ID")?;
        let evidence = trial_evidence.get(id).and_then(Value::as_object).ok_or("missing Register trial evidence")?;
        if !unique.insert(id) { return Err("duplicate Register trial ID".into()); }
        match evidence.get("measured-artifact") {
            Some(v) if v.as_str() == Some(subject.artifact_sha256.as_str()) => {}
            Some(_) => return Err("a Register trial measured a different artifact".into()),
            None => unbound = true,
        }
    }
    if unbound { missing.push("some Register trials have no sealed measured-artifact digest".into()); }
    let metrics = gate["metrics"].as_object().ok_or("Register metrics missing")?;
    let rules = manifest["lanes"][&reg.lane]["metrics"].as_object().ok_or("Register lane missing from manifest")?;
    if rules.is_empty() || metrics.len() != rules.len() || rules.keys().any(|name| !metrics.contains_key(name)) {
        return Err("Register report does not cover the selected manifest metrics".into());
    }
    for (name, rule) in rules {
        let metric = &metrics[name];
        if !rule["unit"].is_string() || metric["unit"] != rule["unit"] {
            return Err(format!("Register metric unit mismatch for {name}"));
        }
        for (label, record) in [("baseline", &baseline), ("candidate", &candidate)] {
            let samples = record["run"]["samples"].get(name).and_then(Value::as_array)
                .ok_or_else(|| format!("missing {label} samples for {name}"))?;
            let trials = record["run"]["trial_ids"].as_array().ok_or("missing Register trial IDs")?;
            if samples.len() != trials.len() || (samples.len() as u64) < minimum
                || metric[label]["n"].as_u64() != Some(samples.len() as u64) {
                return Err(format!("Register metric coverage differs from sealed {label} records for {name}"));
            }
        }
    }
    if gate["verdict"] == "regression" || metrics.values().any(|metric| metric["verdict"] == "regression") {
        failures.push("performance regression".into());
    } else if gate["verdict"] != "pass"
        || metrics.values().any(|m| !matches!(m["verdict"].as_str(), Some("improvement" | "within-budget")))
    {
        missing.push("performance evidence is noisy or inconclusive".into());
    }
    Ok(())
}

pub fn reconcile(c: &Ctx, selection_path: &Path) -> Result<Report, String> {
    let path = selection_path.canonicalize().map_err(|e| format!("release selection: {e}"))?;
    let root = path.parent().ok_or("selection path has no parent")?;
    let bytes = bounded(&path)?;
    let s: Selection = serde_json::from_slice(&bytes).map_err(|e| format!("release selection: {e}"))?;
    check_subject(&s.subject)?;
    if s.format != "edition.release-selection/v1" || s.max_age_seconds == 0 || !distinct(&s.builder, &s.observer) {
        return Err(
            "expected v1 evidence policy, positive observation lifetime and distinct known builder and observer".into(),
        );
    }
    let channel = c.l.cfg.channels.get(&s.subject.channel).ok_or("selected source channel is not configured")?;
    if channel.target != s.subject.destination || channel.platform.as_ref().is_some_and(|p| p != &s.subject.platform) {
        return Err("selected destination or platform differs from the Edition channel".into());
    }
    let (_, _, remote) = c.git.remote_urls(&c.l.cfg.remote)?;
    if crate::git::forge_repo(&remote) != crate::git::forge_repo(&s.subject.repository) {
        return Err("selected repository differs from the Edition repository".into());
    }
    let mut missing = Vec::new();
    let mut failures = Vec::new();
    let mut evidence = Vec::new();
    match c.git.tree(&s.subject.commit) {
        Some(tree) if tree != s.subject.tree => return Err("selected tree does not belong to the commit".into()),
        None => missing.push("selected commit is unavailable in this checkout".into()),
        _ => {}
    }

    let store = c.store();
    let tip = store.cached();
    let entries = match tip.as_ref() {
        Some(pin) => {
            let text = c.git.show(pin, crate::ledger_store::FILE).ok_or("cached ledger tree has no ledger.toml")?;
            let entries = ledger::parse_ledger(&text)?;
            ledger::check_chain(&c.git, &entries).map_err(|(_, message)| message)?;
            entries
        }
        None => Vec::new(),
    };
    let mut observed_after = None;
    match (&s.ledger_entry, &s.ledger_sha256) {
        (Some(id), Some(pin)) => {
            let mut matches = entries.iter().filter(|e| &e.id == id);
            if let Some(entry) = matches.next() {
                if matches.next().is_some() || !digest(pin) || &ledger::entry_hash(&c.git, entry)? != pin {
                    return Err("ambiguous or substituted Edition ledger entry".into());
                }
                if entry.action != "deploy"
                    || entry.product != c.l.cfg.product
                    || entry.channel.as_ref() != Some(&s.subject.channel)
                    || entry.target.as_ref() != Some(&s.subject.destination)
                    || entry.commit != s.subject.commit
                    || entry.tree.as_ref().is_some_and(|v| v != &s.subject.tree)
                    || entry.platform.as_ref().is_some_and(|v| v != &s.subject.platform)
                    || entry.version.as_ref().is_some_and(|v| v != &s.subject.version)
                    || entry.build.as_ref().is_some_and(|v| v != &s.subject.build)
                {
                    return Err("Edition entry is for another destination, revision, version or build".into());
                }
                if entry.tree.is_none() || entry.platform.is_none() || entry.version.is_none() || entry.build.is_none()
                {
                    missing.push("ledger entry lacks tree, platform, version or build identity".into());
                }
                if !distinct(&entry.by, &s.observer) {
                    return Err("release actor and observer must be independently identified".into());
                }
                if entry.result == "failed" {
                    failures.push("Edition recorded a failed release".into());
                } else if entry.result != "ok" {
                    missing.push("Edition recorded a partial release".into());
                }
                if entries.iter().rev().find(|e| e.action == "deploy" && e.channel == entry.channel).map(|e| &e.id)
                    != Some(id)
                {
                    missing.push("a later attempt exists on the selected channel".into());
                }
                observed_after = Some(util::parse_utc(&entry.at).ok_or("invalid Edition entry time")?);
                evidence.push(json!({"kind":"edition-ledger","id":id,"sha256":pin}));
            } else {
                missing.push("selected Edition entry unavailable in the cached ledger".into());
            }
        }
        (None, None) => missing.push("no contemporaneous Edition ledger entry selected".into()),
        _ => return Err("select both the ledger entry ID and its canonical SHA-256".into()),
    }

    let mut observed = false;
    if let Some(pin) = &s.observation {
        let v = pin.read(root)?;
        if v["format"] != "edition.destination-observation/v1"
            || v["observer"] != s.observer
            || v["subject"] != serde_json::to_value(&s.subject).map_err(|e| e.to_string())?
            || v["ledger_entry"] != serde_json::to_value(&s.ledger_entry).map_err(|e| e.to_string())?
            || v["provider_reference"].as_str().is_none_or(|r| r.trim().is_empty())
        {
            return Err(
                "destination observation does not match the independent observer, release event and subject".into()
            );
        }
        let at = v["observed_at"].as_str().and_then(util::parse_utc).ok_or("invalid destination observation time")?;
        let now = util::now_secs();
        if v["observed_sha256"] != s.subject.artifact_sha256 {
            failures.push("artifact bytes observed at the destination differ from the selected artifact".into());
        } else if at > now || now - at > s.max_age_seconds || observed_after.is_some_and(|event| at < event) {
            missing.push("destination observation is stale, premature or in the future".into());
        } else {
            observed = true;
        }
        evidence.push(pin.reference("destination-observation"));
    } else {
        missing.push("independent destination observation missing".into());
    }

    if let Some(p) = &s.project {
        let b = p.bundle.read(root)?;
        reconcile_project(&s, p, &b, &mut missing, &mut failures)?;
        evidence.push(p.bundle.reference("typeset-project"));
    } else {
        missing.push("project acceptance missing".into());
    }
    if s.register.is_some() && s.register_export.is_some() {
        return Err("select either a Register export or inline Register evidence".into());
    }
    let imported = s.register_export.as_ref().map(|pin| imported_register(root, pin)).transpose()?;
    if let Some(pin) = &s.register_export {
        evidence.push(pin.reference("register-export"));
    }
    if let Some(reg) = imported.as_ref().or(s.register.as_ref()) {
        reconcile_register(root, &s, reg, &mut missing, &mut failures)?;
        evidence.extend([
            reg.gate.reference("register-gate"),
            reg.manifest.reference("register-manifest"),
            reg.baseline.reference("register-baseline"),
            reg.candidate.reference("register-candidate"),
            reg.run_receipt.reference("register-origin"),
        ]);
    }
    let verdict = if !failures.is_empty() {
        "failed"
    } else if missing.is_empty() {
        "reconciled"
    } else if observed && s.ledger_entry.is_none() && s.project.is_none() {
        "historical-observation"
    } else {
        "partial"
    };
    Ok(Report {
        subject: s.subject,
        selection_sha256: util::sha256_hex(&bytes),
        ledger_tip: tip,
        evidence,
        missing,
        failures,
        verdict,
    })
}

/// Create a destination observer's side of the exchange from received artifact
/// bytes and the identifying metadata supplied by its source. The operator pins
/// this file only after establishing the observer and origin through their channel.
pub fn observe(metadata: &Path, artifact: &Path, observer: &str) -> Result<Value, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Metadata {
        subject: Subject,
        provider_reference: String,
        ledger_entry: Option<String>,
        // When the destination actually yielded the artifact, rather than the time
        // this file was assembled. Repacking a download must preserve its age.
        observed_at: String,
    }
    let m: Metadata = serde_json::from_slice(&bounded(metadata)?).map_err(|e| e.to_string())?;
    check_subject(&m.subject)?;
    if !actor(observer) || m.provider_reference.trim().is_empty() || util::parse_utc(&m.observed_at).is_none() {
        return Err("an observer, provider reference and UTC observation time are required".into());
    }
    Ok(json!({"format":"edition.destination-observation/v1","subject":m.subject,"observer":observer,
        "observed_at":m.observed_at,"provider_reference":m.provider_reference,"ledger_entry":m.ledger_entry,
        "observed_sha256":artifact_digest(artifact)?}))
}

pub fn promotion_gate(
    c: &Ctx,
    gate: &crate::config::SourceEvidence,
    commit: &str,
    version: &str,
    build: Option<&str>,
    platform: Option<&str>,
) -> Result<(String, String), String> {
    let selection = Path::new(&gate.selection).canonicalize().map_err(|e| format!("selection unavailable: {e}"))?;
    if selection.starts_with(&c.l.root) {
        return Err("the candidate checkout cannot supply its own evidence selection".into());
    }
    let report = reconcile(c, &selection)?;
    if report.subject.channel != gate.channel
        || report.subject.commit != commit
        || report.subject.version != version
        || build != Some(report.subject.build.as_str())
        || platform != Some(report.subject.platform.as_str())
    {
        return Err("the proposed deployment differs from the independently selected source build".into());
    }
    if report.verdict != "reconciled" {
        return Err(format!(
            "{}: {}",
            report.verdict,
            report.failures.iter().chain(&report.missing).cloned().collect::<Vec<_>>().join("; ")
        ));
    }
    if gate.require_register && !report.evidence.iter().any(|r| r["kind"] == "register-gate") {
        return Err("this channel requires independent Register evidence".into());
    }
    let summary = format!(
        "source-evidence/v1 {} selection_sha256={} artifact_sha256={}",
        gate.channel, report.selection_sha256, report.subject.artifact_sha256
    );
    Ok((report.selection_sha256, summary))
}

pub fn command(c: &Ctx, args: &[String]) -> Result<i32, String> {
    let (value, code) = match args {
        [verb, channel] if verb == "ledger" => {
            let store = c.store();
            let tip = store.cached();
            let entries = store.load_local()?;
            ledger::check_chain(&c.git, &entries).map_err(|(_, message)| message)?;
            let mut events = Vec::new();
            for e in entries.iter().filter(|e| e.action == "deploy" && e.channel.as_ref() == Some(channel)) {
                events.push(json!({"ledger_entry":e.id,"ledger_sha256":ledger::entry_hash(&c.git, e)?,
                    "at":e.at,"product":e.product,"channel":e.channel,"destination":e.target,"platform":e.platform,
                    "commit":e.commit,"tree":e.tree,"version":e.version,"build":e.build,"result":e.result}));
            }
            (json!({"source":"cached-edition-ledger","ledger_tip":tip,"events":events}), 0)
        }
        [verb, selection] if verb == "reconcile" => {
            let report = reconcile(c, Path::new(selection))?;
            let code = i32::from(report.verdict != "reconciled");
            (serde_json::to_value(&report).map_err(|e| e.to_string())?, code)
        }
        [verb, selection, file, sha] if verb == "attach-register" => (attach_register(Path::new(selection), file, sha)?, 0),
        [verb, metadata, artifact] if verb == "observe" => (observe(Path::new(metadata), Path::new(artifact), &c.by)?, 0),
        _ => return Err("usage: edition evidence ledger CHANNEL | edition evidence reconcile SELECTION.json | edition evidence attach-register SELECTION.json EXPORT.json SHA256 | edition evidence observe METADATA.json ARTIFACT --by OBSERVER".into()),
    };
    crate::say!("{}", serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?);
    Ok(code)
}
