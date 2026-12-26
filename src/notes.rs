//! Release notes: one small file per change, collected per build.
//!
//! `notes = "changes"` in `edition.toml` names a folder of TOML files, one per change,
//! written in the same pull request as the change. `Note` is the whole format: any other
//! key, value or file in the folder is refused.
//!
//! The ledger entry of a build keeps the notes it told its channel, text included. That
//! record alone says what is new, so every channel gets what its own readers have not seen
//! (a TestFlight build the fixes since the last one, an App Store release everything since
//! the last App Store release), and no old commit has to be in the clone. Nothing is moved
//! or deleted when a build is made. A file a channel was told about is spent there: the same
//! file with other words is refused, because its readers would never see them.
//!
//! A feature names its plan. It ships in a build of the version it is planned for, or in a
//! later one once it is out; so it cannot slip into a build meant for fixes. What is called
//! a fix is for the reviewer of the pull request to judge.

use crate::concordance::Release;
use crate::config::Loaded;
use crate::git::Git;
use crate::ledger::Entry;
use crate::version::Version;
use serde::Deserialize;
use std::collections::BTreeMap;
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

/// The largest a note's file may be, in bytes.
const MAX_FILE: u64 = 4096;

/// What a build with no new notes says.
pub const NOTHING_NEW: &str = "No changes to note in this build.";

/// Characters a reader cannot see that break a line or reorder what is around them. The
/// joiners that emoji and some scripts need are not among them.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Feature => "feature",
            Kind::Fix => "fix",
        }
    }
}

impl Note {
    /// The note a file states, by the rules that hold in every repository.
    pub fn parse(text: &str) -> Result<Note, String> {
        let n: Note = toml::from_str(text).map_err(|e| e.to_string().trim().to_string())?;
        if n.note.trim().is_empty() || n.note.trim() != n.note || n.note.chars().any(hidden) {
            return Err("`note` is one line of text, with no spaces around it and no invisible characters".into());
        }
        if n.note.chars().count() > MAX_NOTE {
            return Err(format!("`note` is over {MAX_NOTE} characters"));
        }
        match (n.kind, &n.item, &n.version) {
            (Kind::Fix, None, None) => {}
            (Kind::Fix, _, _) => return Err("a fix goes in the next build, so it takes no `item` or `version`".into()),
            (Kind::Feature, Some(i), None) if !i.trim().is_empty() => {}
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
        if n.platforms.as_ref().is_some_and(Vec::is_empty) {
            return Err("`platforms` must not be empty; leave it out for every platform".into());
        }
        Ok(n)
    }

    /// Whether what the note names is configured here.
    fn check_names(&self, l: &Loaded) -> Result<(), String> {
        if self.item.is_some() && l.cfg.concordance.is_none() {
            return Err(
                "`item` names a Concordance entry, and needs [concordance] in edition.toml; use `version` without one"
                    .into(),
            );
        }
        match self.platforms.iter().flatten().find(|p| !l.cfg.platforms.contains_key(*p)) {
            Some(p) => Err(format!("`platforms` names {p}, which is not in [platforms]")),
            None => Ok(()),
        }
    }

    /// The note as a ledger entry keeps it.
    fn told(&self, name: &str) -> String {
        format!("{} {name}: {}", self.kind.name(), self.note)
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
            (None, Some(v)) => Version::parse(v).is_ok_and(|v| v.to_string() == base),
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

/// Notes by name: the file's, without the folder and `.toml`.
pub type Notes = BTreeMap<String, Note>;

/// `(kind, name, text)` of a note a ledger entry keeps.
fn told(line: &str) -> Option<(Kind, &str, &str)> {
    let (kind, rest) = line.split_once(' ')?;
    let kind = [Kind::Feature, Kind::Fix].into_iter().find(|k| k.name() == kind)?;
    let (name, text) = rest.split_once(": ")?;
    Some((kind, name, text))
}

type Files = Vec<(String, String)>;

/// `(name, text)` of every file in the notes folder at `commit` that is named as a note,
/// and what is wrong with the others.
fn files(git: &Git, commit: &str, dir: &str) -> Result<(Files, Vec<String>), String> {
    let out = git.run(&["ls-tree", "-r", "-z", "--full-tree", commit, "--", &format!("{dir}/")])?;
    let mut bad = Vec::new();
    let (mut names, mut oids) = (Vec::new(), Vec::new());
    for rec in out.split('\0').filter(|r| !r.is_empty()) {
        let (meta, path) = rec.split_once('\t').ok_or("unexpected ls-tree output")?;
        let f: Vec<&str> = meta.split(' ').collect();
        let [mode, _, oid] = f.as_slice() else { return Err("unexpected ls-tree output".to_string()) };
        let name = path.strip_prefix(&format!("{dir}/")).and_then(|n| n.strip_suffix(".toml")).unwrap_or("");
        let plain = name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !mode.starts_with("100") || name.is_empty() || !plain {
            bad.push(format!(
                "{path} is not a note: {dir}/ holds one NAME.toml per change (lowercase letters, digits and hyphens)"
            ));
        } else {
            names.push(name.to_string());
            oids.push(oid.to_string());
        }
    }
    let mut texts = Vec::new();
    git.cat_blobs(&oids, &mut |_, size, data| {
        let mut bytes = Vec::new();
        data.take(MAX_FILE).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        texts.push(match String::from_utf8(bytes) {
            _ if size > MAX_FILE => Err(format!("is over {MAX_FILE} bytes")),
            Ok(t) => Ok(t),
            Err(_) => Err("is not UTF-8 text".to_string()),
        });
        Ok(())
    })?;
    let mut named = Vec::new();
    for (name, text) in names.into_iter().zip(texts) {
        match text {
            Ok(t) => named.push((name, t)),
            Err(e) => bad.push(format!("{dir}/{name}.toml {e}")),
        }
    }
    Ok((named, bad))
}

/// Every note at `commit`. All the files that are not well-formed notes are named.
pub fn read(l: &Loaded, git: &Git, commit: &str) -> Result<Notes, Vec<String>> {
    let Some(dir) = l.cfg.notes.as_deref() else { return Ok(Notes::new()) };
    let (named, mut bad) = files(git, commit, dir).map_err(|e| vec![e])?;
    let mut notes = Notes::new();
    for (name, text) in named {
        match Note::parse(&text).and_then(|n| n.check_names(l).map(|()| n)) {
            Ok(n) => drop(notes.insert(name, n)),
            Err(e) => bad.push(format!("{dir}/{name}.toml: {e}")),
        }
    }
    if bad.is_empty() {
        Ok(notes)
    } else {
        Err(bad)
    }
}

/// What one build brings to a channel.
#[derive(Clone, Debug, Default)]
pub struct Bundle {
    pub new: Notes,
    /// Features this build may not carry.
    pub refused: Vec<String>,
}

impl Bundle {
    /// What the build's ledger entry keeps.
    pub fn told(&self) -> Vec<String> {
        self.new.iter().map(|(name, n)| n.told(name)).collect()
    }

    pub fn lines(&self) -> Vec<(Kind, &str)> {
        self.new.values().map(|n| (n.kind, n.note.as_str())).collect()
    }
}

/// The notes `commit` brings to `channel`, given every ledger entry before it, and the
/// features among them that a build of `version` may not carry.
pub fn bundle(
    l: &Loaded,
    git: &Git,
    entries: &[Entry],
    channel: &str,
    commit: &str,
    version: &str,
) -> Result<Bundle, Vec<String>> {
    let Some(dir) = l.cfg.notes.as_deref() else { return Ok(Bundle::default()) };
    let platform = l.cfg.channels.get(channel).and_then(|c| c.platform.as_deref());
    // Every telling of each note, on any channel.
    let mut out: BTreeMap<&str, Vec<(&Entry, &str)>> = BTreeMap::new();
    for e in entries.iter().filter(|e| e.shipped()) {
        for line in &e.notes {
            let (_, name, _) = told(line).ok_or_else(|| vec![format!("ledger {}: {line:?} is not a note", e.id)])?;
            out.entry(name).or_default().push((e, line));
        }
    }
    let (named, mut bad) = files(git, commit, dir).map_err(|e| vec![e])?;
    let mut new = Notes::new();
    for (name, text) in named {
        let before = out.get(name.as_str()).map(Vec::as_slice).unwrap_or_default();
        let here = before.iter().find(|(e, _)| e.channel.as_deref() == Some(channel));
        // The configuration moves on (a platform is renamed); a note that is out stays good.
        let note =
            Note::parse(&text).and_then(|n| if before.is_empty() { n.check_names(l).map(|()| n) } else { Ok(n) });
        match (note, here) {
            (Ok(n), _) if !n.is_for(platform) => {}
            (Ok(n), Some((_, line))) if n.told(&name) != *line => bad.push(format!(
                "{dir}/{name}.toml: {channel} was already told \"{line}\", so its readers would not see the new words; restore them and give the new change a file of its own"
            )),
            (_, Some(_)) => {}
            (Ok(n), None) => drop(new.insert(name, n)),
            (Err(e), None) => bad.push(format!("{dir}/{name}.toml: {e}")),
        }
    }
    if !bad.is_empty() {
        return Err(bad);
    }
    let mut refused = Vec::new();
    if new.values().any(|n| n.kind == Kind::Feature) {
        let one = |e: String| vec![e];
        let base = |v: &str| Version::parse(v).map(|v| v.base());
        let build = base(version).map_err(|e| one(format!("features need a build version: {e}")))?;
        let releases = if new.values().any(|n| n.item.is_some()) {
            crate::concordance::releases(l).map_err(one)?
        } else {
            Vec::new()
        };
        for (name, n) in new.iter().filter(|(_, n)| n.kind == Kind::Feature) {
            // Out on another channel in this version or an earlier one, it is no surprise
            // here; an earlier version than the one it came out in still may not carry it.
            let line = n.told(name);
            let is_out = out.get(name.as_str()).into_iter().flatten().any(|(e, told)| {
                *told == line && e.version.as_deref().is_some_and(|v| base(v).is_ok_and(|v| v <= build))
            });
            if !is_out && !n.planned_for(l, &releases, &build.to_string()) {
                refused.push(format!(
                    "{dir}/{name}.toml: \"{}\" is planned {}, and this build is {build}; take it out of this build or change its plan",
                    n.note,
                    n.plan(&releases)
                ));
            }
        }
    }
    Ok(Bundle { new, refused })
}

/// The most text a channel of this kind takes: TestFlight's "What to Test" and the App
/// Store's "What's New" take 4000 characters, Google Play's release notes 500.
pub fn limit(kind: &str) -> Option<usize> {
    match kind {
        "testflight" | "app-store" | "store-review" => Some(4000),
        "play-testing" | "play-production" => Some(500),
        _ => None,
    }
}

/// The notes as text: features under "New", then fixes under "Fixed", a line each. Notes
/// that do not fit in `limit` are counted on the last line. The limit is held in UTF-16
/// units, the largest count a store may use.
pub fn text(notes: &[(Kind, &str)], bullet: &str, limit: Option<usize>) -> String {
    if notes.is_empty() {
        return NOTHING_NEW.to_string();
    }
    let render = |shown: usize| {
        let mut out: Vec<String> = Vec::new();
        let mut left = shown;
        for (kind, head) in [(Kind::Feature, "New"), (Kind::Fix, "Fixed")] {
            let lines: Vec<String> =
                notes.iter().filter(|(k, _)| *k == kind).take(left).map(|(_, n)| format!("{bullet} {n}")).collect();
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
    let fits = |t: &String| limit.is_none_or(|max| t.encode_utf16().count() <= max);
    (0..=notes.len()).rev().map(render).find(fits).unwrap_or_default()
}

/// A note as Markdown that shows its characters and nothing else.
fn markdown(text: &str) -> String {
    text.chars().fold(String::new(), |mut out, c| {
        if "\\`*_[]<>&~|".contains(c) {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

/// What every build on `channel` brought, newest first, as Markdown, from the ledger alone.
pub fn changelog(entries: &[Entry], channel: &str) -> String {
    let mut parts = Vec::new();
    for e in entries.iter().filter(|e| e.shipped() && e.channel.as_deref() == Some(channel)) {
        let notes: Vec<(Kind, String)> =
            e.notes.iter().filter_map(|n| told(n)).map(|(k, _, t)| (k, markdown(t))).collect();
        let notes: Vec<(Kind, &str)> = notes.iter().map(|(k, t)| (*k, t.as_str())).collect();
        let version = e.version.clone().unwrap_or_default();
        let version = Version::parse(&version).map(|v| v.base().to_string()).unwrap_or(version);
        let build = e.build.as_ref().filter(|b| **b != version).map(|b| format!(" ({b})")).unwrap_or_default();
        let day = e.at.split('T').next().unwrap_or("");
        parts.push(format!("## {version}{build}, {day}\n\n{}\n", text(&notes, "-", None)));
    }
    parts.reverse();
    parts.join("\n")
}
