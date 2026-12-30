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
//! or deleted when a build is made. A file is one change: a channel that was told about it is
//! not told again, whatever its words are now. `edition notes` refuses other words, where a
//! pull request can still give a new change its own file; a build does not, since a tag or
//! an older commit cannot be edited.
//!
//! A feature names its plan. It ships in a build of the version it is planned for, or in a
//! later one once it is out; so it cannot slip into a build meant for fixes. What is called
//! a fix is for the reviewer of the pull request to judge.

use crate::concordance::Release;
use crate::config::{Loaded, Tier};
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
    /// Something that was there and is better now. It goes in the next build, like a fix.
    Better,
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

/// The longest a note may be, in UTF-16 units: one alone fits the smallest store limit.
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
    /// Every kind, in the order a build lists them.
    const ALL: [Kind; 3] = [Kind::Feature, Kind::Better, Kind::Fix];

    fn name(self) -> &'static str {
        match self {
            Kind::Feature => "feature",
            Kind::Better => "better",
            Kind::Fix => "fix",
        }
    }

    fn heading(self) -> &'static str {
        match self {
            Kind::Feature => "New",
            Kind::Better => "Better",
            Kind::Fix => "Fixed",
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
        if n.note.encode_utf16().count() > MAX_NOTE {
            return Err(format!("`note` is over {MAX_NOTE} characters (an emoji counts as two or more)"));
        }
        if crate::util::redact(&n.note) != n.note {
            return Err("`note` holds a link with a login or a query, which the ledger never keeps".into());
        }
        match (n.kind, &n.item, &n.version) {
            (Kind::Fix | Kind::Better, None, None) => {}
            (Kind::Fix | Kind::Better, _, _) => {
                return Err("only a feature waits for a version, so this takes no `item` or `version`".into())
            }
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

    /// Whether this feature is planned for a version that `fits`.
    fn planned_for(&self, l: &Loaded, releases: &[Release], fits: impl Fn(&Version) -> bool) -> bool {
        match (&self.item, &self.version) {
            (Some(item), _) => releases
                .iter()
                .filter(|r| r.carries.iter().any(|c| c.id == *item))
                .filter_map(|r| crate::concordance::release_version(l, &r.id))
                .any(|v| fits(&v)),
            (None, Some(v)) => Version::parse(v).is_ok_and(|v| fits(&v)),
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
    let kind = Kind::ALL.into_iter().find(|k| k.name() == kind)?;
    let (name, text) = rest.split_once(": ")?;
    Some((kind, name, text))
}

/// The notes a ledger entry keeps, each with its line. A line that is no note is reported and
/// left out: an entry cannot be edited, so it must not stop every later build.
fn told_by(e: &Entry) -> Vec<(Kind, &str, &str)> {
    let read = |line| {
        let note = told(line);
        if note.is_none() {
            crate::warn!("edition: ledger {}: {line:?} is not a note; left out", e.id);
        }
        note
    };
    e.notes.iter().filter_map(|line| read(line)).collect()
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
    if texts.len() != names.len() {
        return Err(format!("read {} of {} notes at {commit}", texts.len(), names.len()));
    }
    let mut named = Vec::new();
    for (name, text) in names.into_iter().zip(texts) {
        match text {
            Ok(t) => named.push((name, t)),
            Err(e) => bad.push(format!("{dir}/{name}.toml {e}")),
        }
    }
    Ok((named, bad))
}

/// The note in a file. The configuration moves on (a platform is renamed), so what a note
/// names is checked only until it is out.
fn note(l: &Loaded, text: &str, is_out: bool) -> Result<Note, String> {
    let n = Note::parse(text)?;
    if !is_out {
        n.check_names(l)?;
    }
    Ok(n)
}

/// Every note at `commit`, given the ledger's entries. All the files that are not
/// well-formed notes are named.
pub fn read(l: &Loaded, git: &Git, entries: &[Entry], commit: &str) -> Result<Notes, Vec<String>> {
    let Some(dir) = l.cfg.notes.as_deref() else { return Ok(Notes::new()) };
    let (named, mut bad) = files(git, commit, dir).map_err(|e| vec![e])?;
    let out: Vec<&str> = entries.iter().filter(|e| e.shipped()).flat_map(told_by).map(|(_, name, _)| name).collect();
    let mut notes = Notes::new();
    for (name, text) in named {
        match note(l, &text, out.contains(&name.as_str())) {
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
    /// Files whose words are not the ones the channel was told.
    pub reworded: Vec<String>,
}

impl Bundle {
    /// What the build's ledger entry keeps, given how many notes its text had room for: the
    /// notes shown, so the rest are still new to the next build, and every feature, since
    /// the build carries it.
    pub fn told(&self, shown: usize) -> Vec<String> {
        let in_order = Kind::ALL.iter().flat_map(|k| self.new.iter().filter(move |(_, n)| n.kind == *k));
        in_order
            .enumerate()
            .filter(|(i, (_, n))| *i < shown || n.kind == Kind::Feature)
            .map(|(_, (name, n))| n.told(name))
            .collect()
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
    let mut out: BTreeMap<&str, Vec<(&Entry, Kind, &str)>> = BTreeMap::new();
    for e in entries.iter().filter(|e| e.shipped()) {
        for (kind, name, text) in told_by(e) {
            out.entry(name).or_default().push((e, kind, text));
        }
    }
    let (named, mut bad) = files(git, commit, dir).map_err(|e| vec![e])?;
    let mut new = Notes::new();
    // Every feature in the build's commit, told or not. What went out as a feature is one,
    // whatever its file calls it now.
    let mut features = Notes::new();
    let mut reworded = Vec::new();
    for (name, text) in named {
        let before = out.get(name.as_str()).map(Vec::as_slice).unwrap_or_default();
        let here = before.iter().find(|(e, _, _)| e.channel.as_deref() == Some(channel));
        let note = note(l, &text, !before.is_empty());
        let was_feature = before.iter().any(|(_, kind, _)| *kind == Kind::Feature);
        match &note {
            Ok(n) if n.kind == Kind::Feature || was_feature => drop(features.insert(name.clone(), n.clone())),
            // A file that cannot be read any more still marks the feature that went out.
            Err(_) if was_feature => {
                let was = before.iter().map(|(_, _, text)| text.to_string()).next_back().unwrap_or_default();
                let n = Note { kind: Kind::Better, note: was, item: None, version: None, platforms: None };
                features.insert(name.clone(), n);
            }
            _ => {}
        }
        match (note, here) {
            (Ok(n), _) if !n.is_for(platform) => {}
            (Ok(n), Some((_, kind, was))) if (n.kind, n.note.as_str()) != (*kind, *was) => reworded.push(format!(
                "{dir}/{name}.toml: {channel} was already told \"{was}\" and will not be told the new words; rename the file if it should be"
            )),
            (_, Some(_)) => {}
            (Ok(n), None) => drop(new.insert(name, n)),
            (Err(e), None) => bad.push(format!("{dir}/{name}.toml: {e}")),
        }
    }
    if !bad.is_empty() {
        return Err(bad);
    }
    let one = |e: String| vec![e];
    let base = |v: &str| Version::parse(v).map(|v| v.base());
    let suffix = Some(l.cfg.lines.dev_suffix.as_str()).filter(|s| !s.is_empty());
    let unnamed = |v: &str| Version::parse(v).is_ok_and(|v| v.pre.is_some() && v.pre.as_deref() == suffix);
    // The version of an entry that counts as a release: a dev build is none, should one
    // ever be on the ledger.
    let release = |e: &Entry| -> Option<Version> {
        e.version.as_deref().filter(|_| e.tier.as_deref() != Some("dev")).and_then(|v| base(v).ok())
    };
    let shipped = || entries.iter().filter(|e| e.shipped());
    // What main ships under its development suffix is no version yet.
    let named_release = |e: &Entry| release(e).filter(|_| !e.version.as_deref().is_some_and(unnamed));
    let before_edition = l.cfg.lines.released.as_deref().and_then(|v| base(v).ok());
    let ch = l.cfg.channels.get(channel);
    let prod = ch.is_some_and(|c| c.tier == Tier::Prod);
    // Whether an entry's readers are at least the ones this channel has, on any platform.
    let as_public =
        |e: &Entry| e.tier.as_deref() == Some(Tier::Prod.name()) || (!prod && e.tier.as_deref() != Some("dev"));
    // A channel that names no platform is for all of them.
    let same_platform = |e: &Entry| {
        let known = e.channel.as_deref().and_then(|c| l.cfg.channels.get(c));
        let theirs = known.map_or(e.platform.as_deref(), |c| c.platform.as_deref());
        platform.is_none() || theirs.is_none() || theirs == platform
    };
    // Whether what an entry put out is no news to this channel's readers.
    let reached = |e: &Entry| as_public(e) && same_platform(e);
    // The versions a feature went out in.
    let out_in = |name: &str| -> Vec<Version> {
        let told = out.get(name).into_iter().flatten();
        told.filter(|(_, kind, _)| *kind == Kind::Feature).filter_map(|(e, _, _)| release(e)).collect()
    };
    let here = || shipped().filter(|e| e.channel.as_deref() == Some(channel));
    // A commit this channel had may always be put back: what is in it cannot be changed.
    let mut refused = Vec::new();
    if here().any(|e| e.commit == commit) {
        return Ok(Bundle { new, refused, reworded });
    }
    if !version.is_empty() && ch.is_some_and(|c| c.tier != Tier::Dev) {
        base(version).map_err(one)?;
    }
    // The version of an entry that shipped under a final tag.
    let final_tag = |e: &Entry| {
        crate::policy::classify_tag(&l.final_tag, &l.pre_tag, &e.ref_).filter(|(_, pre)| pre.is_none()).map(|(v, _)| v)
    };
    // A new X.Y is there for a feature. Every build of X.Y.0 needs one planned for it, and so
    // does a later patch when these readers had no build of that X.Y before it: neither leaving
    // out X.Y.0 nor giving it to testers alone is a way around. A first release has nothing
    // before it to be a patch of.
    let earlier = |b: &Version, among: &dyn Fn(&Entry) -> bool, fits: &dyn Fn(&Version) -> bool| {
        let had = shipped().filter(|e| among(e)).filter_map(named_release).chain(before_edition.clone());
        had.into_iter().any(|v| v < *b && fits(&v))
    };
    // A candidate opens it for the channels that take candidates, not for the store.
    let counts = |e: &Entry| reached(e) && (!prod || ch.is_some_and(|c| c.allow_prerelease) || final_tag(e).is_some());
    let new_line = |b: &Version| {
        earlier(b, &same_platform, &|_| true) && (b.patch == 0 || !earlier(b, &counts, &|v| v.line() == b.line()))
    };
    // A tag cannot be edited, so one that is put back is not held: what these readers had, or
    // on a prod channel a release older than a final one it had or people had before the ledger.
    let put_back = |b: &Version| {
        shipped().any(|e| e.commit == commit && reached(e))
            || (prod
                && (here().filter_map(final_tag).any(|v| v > *b) || before_edition.as_ref().is_some_and(|v| v >= b)))
    };
    let named = base(version).ok().filter(|_| !unnamed(version));
    let opens = named.as_ref().is_some_and(|b| new_line(b) && !put_back(b));
    if let Some(b) =
        named.filter(|b| b.patch == 0 && before_edition.is_none() && ch.is_some_and(|c| c.tier != Tier::Dev))
    {
        if !shipped().any(|e| same_platform(e) && named_release(e).is_some()) {
            crate::warn!(
                "edition: {channel}: {b} counts as a first release, for the ledger has none before it; if people had one, set `released` under [lines]"
            );
        }
    }
    if opens || !features.is_empty() {
        let build = base(version).map_err(|e| one(format!("features need a build version: {e}")))?;
        let is_out = |name: &str| out_in(name).iter().any(|v| *v <= build);
        // Out where the readers are at least this channel's: testers having it is not enough to
        // give it to everyone unasked.
        let is_known = |name: &str| {
            let told = out.get(name).into_iter().flatten();
            told.filter(|(e, kind, _)| *kind == Kind::Feature && reached(e))
                .filter_map(|(e, _, _)| named_release(e))
                .any(|v| v <= build)
        };
        let unsure = |(name, n): (&String, &Note)| n.item.is_some() && n.is_for(platform) && !is_known(name);
        let releases = if features.values().any(|n| n.item.is_some()) {
            match crate::concordance::releases(l) {
                Ok(r) => r,
                // It decides about a feature that is not out. For the others it could only say
                // that one was put off since, which is no reason to hold up a fix.
                Err(e) if opens || features.iter().any(unsure) => return Err(one(e)),
                Err(e) => {
                    crate::warn!("edition: features that are out were not checked against Concordance: {e}");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let planned = |n: &Note| n.kind == Kind::Feature && n.planned_for(l, &releases, |v| *v == build);
        // When this build opens X.Y as a patch, what was planned for an X.Y before it that these
        // readers never got.
        let opening = |n: &Note| {
            let line = |v: &Version| v.line() == build.line() && *v <= build;
            opens && n.kind == Kind::Feature && n.planned_for(l, &releases, line)
        };
        // Whether what the file says now is due by this build. Concordance lists its latest
        // releases only, so an item in none of them was carried by an older one.
        let due = |n: &Note| {
            let unlisted = |item: &String| !releases.iter().any(|r| r.carries.iter().any(|c| c.id == *item));
            n.item.as_ref().is_some_and(unlisted) || n.planned_for(l, &releases, |v| *v <= build)
        };
        // Out in this version or an earlier one and still planned for no later one, a
        // feature is no surprise in this build. The gate looks at all the build carries, so
        // an earlier version is refused even where its channel already has the feature.
        for (name, n) in features.iter().filter(|(_, n)| n.is_for(platform)) {
            if planned(n) || opening(n) || (due(n) && is_out(name)) {
                continue;
            }
            let (plan, instead) = match (n.kind, out_in(name).iter().min()) {
                (Kind::Feature, _) => (format!("is planned {}", n.plan(&releases)), "change its plan"),
                (_, Some(v)) => (format!("went out as a feature of {v}"), "ship that version"),
                (_, None) => continue,
            };
            refused.push(format!(
                "{dir}/{name}.toml: \"{}\" {plan}, and this build is {build}; take it out of this build or {instead}",
                n.note
            ));
        }
        // Fixes go out as patches; the next minor version waits for what it is for. A feature
        // that people had in an earlier X.Y is not it, whatever its plan says now. Testers get
        // main, whose version all platforms share, so there a feature of any platform will do;
        // what everyone gets needs one of its own.
        let had_before = |name: &str| {
            let told = out.get(name).into_iter().flatten();
            told.filter(|(e, kind, _)| *kind == Kind::Feature && if prod { reached(e) } else { as_public(e) })
                .filter_map(|(e, _, _)| release(e))
                .any(|v| v < build && v.line() != build.line())
        };
        if opens && !features.iter().any(|(name, n)| opening(n) && (!prod || n.is_for(platform)) && !had_before(name)) {
            let before = if build.patch == 0 {
                String::new()
            } else {
                let line = build.line();
                format!("; if people had a {line} before the ledger, set `released` under [lines] to the latest version they had")
            };
            refused.push(format!(
                "{build} opens a new version, and {dir}/ has no new feature planned for it; ship this as a patch of the version before, or add the feature's note{before}"
            ));
        }
    }
    Ok(Bundle { new, refused, reworded })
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

/// The notes as text: a heading for each kind there is, and a line for each note. Notes
/// that do not fit in `limit` are counted on the last line. The limit is held in UTF-16
/// units, the largest count a store may use.
///
/// Returns how many notes are shown with it.
pub fn fit(notes: &[(Kind, &str)], bullet: &str, limit: Option<usize>) -> (String, usize) {
    if notes.is_empty() {
        return (NOTHING_NEW.to_string(), 0);
    }
    let render = |shown: usize| {
        let mut out: Vec<String> = Vec::new();
        let mut left = shown;
        for kind in Kind::ALL {
            let lines: Vec<String> =
                notes.iter().filter(|(k, _)| *k == kind).take(left).map(|(_, n)| format!("{bullet} {n}")).collect();
            left -= lines.len();
            if !lines.is_empty() {
                out.push(format!("{}\n{}", kind.heading(), lines.join("\n")));
            }
        }
        if shown < notes.len() {
            out.push(format!("And {} more.", notes.len() - shown));
        }
        out.join("\n\n")
    };
    let fits = |(t, _): &(String, usize)| limit.is_none_or(|max| t.encode_utf16().count() <= max);
    (0..=notes.len()).rev().map(|n| (render(n), n)).find(fits).unwrap_or_default()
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

/// The reason in a `Note: none, WHY` line, with a comma, a dash or the like between the two.
fn no_note(line: &str) -> Option<&str> {
    let after = |s: &'_ str, word: &str| s.get(..word.len()).is_some_and(|w| w.eq_ignore_ascii_case(word));
    let line = line.trim();
    let rest = after(line, "note:").then(|| line["note:".len()..].trim_start())?;
    let rest = after(rest, "none").then(|| &rest["none".len()..])?;
    let why = rest.trim_start();
    let spaced = why.len() < rest.len();
    let parted = why.starts_with([',', ';', ':', '.', '(', '\u{2013}', '\u{2014}']) || (spaced && why.starts_with('-'));
    let why = why.trim_start_matches(|c: char| !c.is_alphanumeric());
    (parted && !why.is_empty() && why != "WHY").then_some(why)
}

/// Whether the change from where it left `base` to HEAD says what it brings: a new note, or
/// a line `Note: none, WHY` anywhere in the message of its last commit that is no merge
/// (attribution lines may follow it).
pub fn stated(l: &Loaded, git: &Git, base: &str) -> Result<Result<String, String>, String> {
    let dir = l.cfg.notes.as_deref().ok_or("set `notes`, the folder of release notes, in edition.toml first")?;
    let base = git.resolve(base).ok_or_else(|| format!("{base} is not a commit here"))?;
    // A file that only got another name is the note it was.
    let (range, folder) = (format!("{base}...HEAD"), format!("{dir}/"));
    let added = git.run(&["diff", "--name-only", "-M100%", "--diff-filter=A", "-z", &range, "--", &folder])?;
    let (named, _) = files(git, "HEAD", dir)?;
    let mut brings = Vec::new();
    for (name, text) in &named {
        let path = format!("{dir}/{name}.toml");
        if added.split('\0').any(|p| p == path) {
            if let Err(e) = note(l, text, false) {
                return Ok(Err(format!("{path}: {e}")));
            }
            brings.push(path);
        }
    }
    if !brings.is_empty() {
        return Ok(Ok(format!("this change brings {}", brings.join(", "))));
    }
    let last = git.run(&["log", "-1", "--no-merges", "--topo-order", "--format=%B", &format!("{base}..HEAD"), "--"])?;
    Ok(match last.lines().find_map(no_note) {
        Some(why) => Ok(format!("no note: {why}")),
        None => Err(format!(
            "this change brings no new note in {dir}/; add one, or put a line `Note: none, WHY` in the message of its last commit if nobody would see a difference"
        )),
    })
}

/// What every build on `channel` brought, newest first, as Markdown, from the ledger alone.
pub fn changelog(entries: &[Entry], channel: &str) -> String {
    let mut parts = Vec::new();
    for e in entries.iter().filter(|e| e.shipped() && e.channel.as_deref() == Some(channel)) {
        let notes: Vec<(Kind, String)> = told_by(e).into_iter().map(|(k, _, t)| (k, markdown(t))).collect();
        let notes: Vec<(Kind, &str)> = notes.iter().map(|(k, t)| (*k, t.as_str())).collect();
        let version = e.version.clone().unwrap_or_default();
        let version = Version::parse(&version).map(|v| v.base().to_string()).unwrap_or(version);
        let build = e.build.as_ref().filter(|b| **b != version).map(|b| format!(" ({b})")).unwrap_or_default();
        let day = e.at.split('T').next().unwrap_or("");
        parts.push(format!("## {version}{build}, {day}\n\n{}\n", fit(&notes, "-", None).0));
    }
    parts.reverse();
    parts.join("\n")
}
