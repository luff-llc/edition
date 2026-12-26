//! Release notes: one small file per change, collected per build.
//!
//! `notes = "changes"` in `edition.toml` names a folder of TOML files, one per change,
//! written in the same pull request as the change. `Note` is the whole format: any other
//! key, value or file in the folder is refused.
//!
//! Nothing is moved or deleted when a build is made. A note is new to a channel when no
//! build that channel got before (per the ledger) had its file, so every channel gets what
//! its own readers have not seen: a TestFlight build the fixes since the last one, an App
//! Store release everything since the last App Store release.
//!
//! A feature names its plan. It ships only in a build of the version it is planned for, or
//! in a later one once a build of that version has shipped it; so a feature cannot slip
//! into a build meant for fixes.

use crate::concordance::Release;
use crate::config::Loaded;
use crate::git::Git;
use crate::ledger::Entry;
use crate::util::short;
use crate::version::Version;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Work that waits for the version it is planned for.
    Feature,
    /// Anything that may go in the next build, small improvements included.
    Fix,
}

/// One change, as its file states it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Note {
    pub kind: Kind,
    /// One line for the person who gets the build.
    pub note: String,
    /// A feature's Concordance id: the release Concordance has for the build's version
    /// must carry it.
    pub item: Option<String>,
    /// A feature's planned version, when it has no Concordance entry.
    pub version: Option<String>,
    /// Keys of `[platforms]`; without it the note is for every platform.
    pub platforms: Option<Vec<String>>,
}

/// The longest a note may be, in characters.
pub const MAX_NOTE: usize = 300;

/// What a build with no new notes says.
pub const NOTHING_NEW: &str = "No changes to note in this build.";

impl Note {
    pub fn parse(l: &Loaded, text: &str) -> Result<Note, String> {
        let n: Note = toml::from_str(text).map_err(|e| e.to_string().trim().to_string())?;
        if n.note.trim().is_empty() || n.note.trim() != n.note || n.note.chars().any(char::is_control) {
            return Err("`note` is one line of text, with no spaces around it".into());
        }
        if n.note.chars().count() > MAX_NOTE {
            return Err(format!("`note` is over {MAX_NOTE} characters"));
        }
        match (n.kind, &n.item, &n.version) {
            (Kind::Fix, None, None) => {}
            (Kind::Fix, _, _) => return Err("a fix goes in the next build, so it takes no `item` or `version`".into()),
            (Kind::Feature, Some(i), None) if l.cfg.concordance.is_some() && !i.trim().is_empty() => {}
            (Kind::Feature, Some(_), None) => return Err(
                "`item` names a Concordance entry, and needs [concordance] in edition.toml; use `version` without one"
                    .into(),
            ),
            (Kind::Feature, None, Some(v)) => {
                if !Version::parse(v)?.is_final() {
                    return Err(format!("`version` is a release version such as 1.4.0, not {v}"));
                }
            }
            (Kind::Feature, _, _) => {
                return Err(
                    "a feature names its plan with one of `item` (its Concordance id) or `version` (such as \"1.4.0\")"
                        .into(),
                )
            }
        }
        if let Some(ps) = &n.platforms {
            if ps.is_empty() {
                return Err("`platforms` must not be empty; leave it out for every platform".into());
            }
            if let Some(p) = ps.iter().find(|p| !l.cfg.platforms.contains_key(*p)) {
                return Err(format!("`platforms` names {p}, which is not in [platforms]"));
            }
        }
        Ok(n)
    }

    fn is_for(&self, platform: Option<&str>) -> bool {
        match (&self.platforms, platform) {
            (Some(ps), Some(p)) => ps.iter().any(|x| x == p),
            _ => true,
        }
    }

    /// Whether this feature is planned for `base` (`X.Y.Z`).
    fn planned_for(&self, l: &Loaded, releases: &[Release], base: &str) -> bool {
        match (&self.item, &self.version) {
            (Some(item), _) => crate::concordance::release_id(l, base)
                .and_then(|id| releases.iter().find(|r| r.id == id))
                .is_some_and(|r| r.carries.iter().any(|c| c.id == *item)),
            (None, Some(v)) => v == base,
            (None, None) => true,
        }
    }

    fn plan(&self, releases: &[Release]) -> String {
        let Some(item) = &self.item else { return format!("for {}", self.version.clone().unwrap_or_default()) };
        let ids: Vec<&str> =
            releases.iter().filter(|r| r.carries.iter().any(|c| c.id == *item)).map(|r| r.id.as_str()).collect();
        if ids.is_empty() {
            format!("in no Concordance release ({item})")
        } else {
            format!("for {} ({item}, per Concordance)", ids.join(", "))
        }
    }
}

/// Notes by path.
pub type Notes = BTreeMap<String, Note>;

/// `(path, blob)` of every file in the notes folder at `commit`.
fn files(git: &Git, commit: &str, dir: &str) -> Result<Vec<(String, String)>, String> {
    let out = git.run(&["ls-tree", "-r", "-z", "--full-tree", commit, "--", &format!("{dir}/")])?;
    out.split('\0')
        .filter(|r| !r.is_empty())
        .map(|rec| {
            let (meta, path) = rec.split_once('\t').ok_or("unexpected ls-tree output")?;
            let f: Vec<&str> = meta.split(' ').collect();
            let [mode, _, oid] = f.as_slice() else { return Err("unexpected ls-tree output".to_string()) };
            // Only plain files can be notes; anything else is reported under its path.
            Ok((path.to_string(), if mode.starts_with("100") { oid.to_string() } else { String::new() }))
        })
        .collect()
}

/// Every note at `commit`. All the files that are not well-formed notes are named.
pub fn read(l: &Loaded, git: &Git, commit: &str) -> Result<Notes, Vec<String>> {
    let Some(dir) = l.cfg.notes.as_deref() else { return Ok(Notes::new()) };
    let (notes, bad) = read_each(l, git, commit, dir).map_err(|e| vec![e])?;
    if bad.is_empty() {
        Ok(notes)
    } else {
        Err(bad)
    }
}

/// The well-formed notes at `commit`, and what is wrong with every other file there.
fn read_each(l: &Loaded, git: &Git, commit: &str, dir: &str) -> Result<(Notes, Vec<String>), String> {
    let mut bad = Vec::new();
    let mut named = Vec::new();
    for (path, oid) in files(git, commit, dir)? {
        let name = path.strip_prefix(&format!("{dir}/")).and_then(|n| n.strip_suffix(".toml")).unwrap_or("");
        let plain = name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if oid.is_empty() || name.is_empty() || !plain {
            bad.push(format!(
                "{path} is not a note: {dir}/ holds one NAME.toml per change (lowercase letters, digits and hyphens)"
            ));
        } else {
            named.push((path, oid));
        }
    }
    let oids: Vec<String> = named.iter().map(|(_, oid)| oid.clone()).collect();
    let mut texts = Vec::new();
    git.cat_blobs(&oids, &mut |_, _, data| {
        let mut bytes = Vec::new();
        data.take(64 * 1024).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        texts.push(String::from_utf8_lossy(&bytes).to_string());
        Ok(())
    })?;
    let mut notes = Notes::new();
    for ((path, _), text) in named.into_iter().zip(&texts) {
        match Note::parse(l, text) {
            Ok(n) => {
                notes.insert(path, n);
            }
            Err(e) => bad.push(format!("{path}: {e}")),
        }
    }
    Ok((notes, bad))
}

fn not_here(commit: &str) -> String {
    format!("{} is on the ledger but not in this clone; fetch first", short(commit))
}

/// The note files each shipped commit had, read once per commit.
struct Shipped<'a> {
    git: &'a Git,
    dir: &'a str,
    seen: BTreeMap<String, BTreeSet<String>>,
}

impl Shipped<'_> {
    fn paths(&mut self, commit: &str) -> Result<&BTreeSet<String>, String> {
        if !self.seen.contains_key(commit) {
            if self.git.resolve(commit).is_none() {
                return Err(not_here(commit));
            }
            let paths = files(self.git, commit, self.dir)?.into_iter().map(|(p, _)| p).collect();
            self.seen.insert(commit.to_string(), paths);
        }
        Ok(&self.seen[commit])
    }
}

/// What one build brings to a channel.
#[derive(Clone, Debug, Default)]
pub struct Bundle {
    pub new: Notes,
    /// Features this build may not carry.
    pub refused: Vec<String>,
}

/// The notes `commit` brings to `channel`, given every ledger entry before it, and the
/// features among them that are not planned for `version`.
pub fn bundle(
    l: &Loaded,
    git: &Git,
    entries: &[Entry],
    channel: &str,
    commit: &str,
    version: &str,
) -> Result<Bundle, Vec<String>> {
    let one = |e: String| vec![e];
    let Some(dir) = l.cfg.notes.as_deref() else { return Ok(Bundle::default()) };
    let platform = l.cfg.channels.get(channel).and_then(|c| c.platform.as_deref());
    let mut new = read(l, git, commit)?;
    new.retain(|_, n| n.is_for(platform));
    let mut shipped = Shipped { git, dir, seen: BTreeMap::new() };
    for e in entries.iter().filter(|e| e.shipped() && e.channel.as_deref() == Some(channel)) {
        let had = shipped.paths(&e.commit).map_err(one)?;
        new.retain(|p, _| !had.contains(p));
    }
    let base = |v: &str| Version::parse(v).map(|v| v.base().to_string());
    let mut refused = Vec::new();
    if new.values().any(|n| n.kind == Kind::Feature) {
        let build = base(version).map_err(|e| one(format!("features need a build version: {e}")))?;
        let releases = if new.values().any(|n| n.item.is_some()) {
            crate::concordance::releases(l).map_err(one)?
        } else {
            Vec::new()
        };
        for (path, n) in new.iter().filter(|(_, n)| n.kind == Kind::Feature) {
            if n.planned_for(l, &releases, &build) {
                continue;
            }
            // A feature that already went out in its own version is no surprise in a
            // later one, on a channel that skipped that version.
            let mut out_already = false;
            for e in entries.iter().filter(|e| e.shipped()) {
                let in_its_version =
                    e.version.as_deref().and_then(|v| base(v).ok()).is_some_and(|v| n.planned_for(l, &releases, &v));
                if in_its_version && shipped.paths(&e.commit).map_err(one)?.contains(path) {
                    out_already = true;
                    break;
                }
            }
            if !out_already {
                refused.push(format!(
                    "{path}: \"{}\" is planned {}, and this build is {build}; take it out of this build or change its plan",
                    n.note,
                    n.plan(&releases)
                ));
            }
        }
    }
    Ok(Bundle { new, refused })
}

/// The most text a channel of this kind takes, in characters: TestFlight's "What to Test"
/// and the App Store's "What's New" take 4000, Google Play's release notes 500.
pub fn limit(kind: &str) -> Option<usize> {
    match kind {
        "testflight" | "app-store" | "store-review" => Some(4000),
        "play-testing" | "play-production" => Some(500),
        _ => None,
    }
}

/// The notes as text: features under "New", then fixes under "Fixed", a line each. Notes
/// that do not fit in `limit` characters are counted on the last line.
pub fn text(notes: &Notes, bullet: &str, limit: Option<usize>) -> String {
    if notes.is_empty() {
        return NOTHING_NEW.to_string();
    }
    let render = |shown: usize| {
        let mut out: Vec<String> = Vec::new();
        let mut left = shown;
        for (kind, head) in [(Kind::Feature, "New"), (Kind::Fix, "Fixed")] {
            let lines: Vec<String> =
                notes.values().filter(|n| n.kind == kind).take(left).map(|n| format!("{bullet} {}", n.note)).collect();
            left -= lines.len();
            if !lines.is_empty() {
                out.push(format!("{head}\n{}", lines.join("\n")));
            }
        }
        if shown < notes.len() {
            out.push(format!("And {} more.", notes.len() - shown));
        }
        out.join("\n\n")
    };
    let fits = |t: &String| limit.is_none_or(|max| t.chars().count() <= max);
    (0..=notes.len()).rev().map(render).find(fits).unwrap_or_default()
}

/// What every build on `channel` brought, newest first, as Markdown.
pub fn changelog(l: &Loaded, git: &Git, entries: &[Entry], channel: &str) -> Result<String, String> {
    let Some(dir) = l.cfg.notes.as_deref() else { return Err("set `notes` in edition.toml first".into()) };
    let mut parts = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for e in entries.iter().filter(|e| e.shipped() && e.channel.as_deref() == Some(channel)) {
        if git.resolve(&e.commit).is_none() {
            return Err(not_here(&e.commit));
        }
        // A file that is no note under today's configuration (a platform since renamed)
        // does not hide the rest of the history.
        let (mut new, _) = read_each(l, git, &e.commit, dir)?;
        new.retain(|p, n| n.is_for(e.platform.as_deref()) && !seen.contains(p));
        seen.extend(files(git, &e.commit, dir)?.into_iter().map(|(p, _)| p));
        let version = e.version.clone().unwrap_or_default();
        let version = Version::parse(&version).map(|v| v.base().to_string()).unwrap_or(version);
        let build = e.build.as_ref().filter(|b| **b != version).map(|b| format!(" ({b})")).unwrap_or_default();
        let day = e.at.split('T').next().unwrap_or("");
        parts.push(format!("## {version}{build}, {day}\n\n{}\n", text(&new, "-", None)));
    }
    parts.reverse();
    Ok(parts.join("\n"))
}
