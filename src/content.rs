//! The content check: internal coordination text (notes addressed to a person, local
//! home-directory paths, private-key headers) should not reach a public remote. It
//! reports; it never rewrites history.

use crate::config::{glob_match, Loaded};
use crate::git::Git;
use crate::verify::Report;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, IsTerminal, Read};
use std::os::unix::ffi::OsStrExt;

/// A deny pattern: literal text where `<word>` matches one run of `[A-Za-z0-9._-]`.
#[derive(Clone, Debug)]
pub struct Pattern {
    source: String,
    parts: Vec<Option<String>>,
}

impl Pattern {
    pub fn parse(s: &str) -> Pattern {
        let mut parts = Vec::new();
        let mut rest = s;
        while let Some(i) = rest.find('<') {
            match rest[i..].find('>') {
                Some(j) if j > 1 && rest[i + 1..i + j].chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
                    if i > 0 {
                        parts.push(Some(rest[..i].to_string()));
                    }
                    parts.push(None);
                    rest = &rest[i + j + 1..];
                }
                _ => {
                    parts.push(Some(rest[..=i].to_string()));
                    rest = &rest[i + 1..];
                }
            }
        }
        if !rest.is_empty() {
            parts.push(Some(rest.to_string()));
        }
        Pattern { source: s.to_string(), parts }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    fn word(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
    }

    fn match_at(&self, s: &str) -> bool {
        let mut pos = 0;
        for p in &self.parts {
            match p {
                Some(lit) => {
                    if !s[pos..].starts_with(lit.as_str()) {
                        return false;
                    }
                    pos += lit.len();
                }
                None => {
                    let n: usize = s[pos..].chars().take_while(|c| Self::word(*c)).map(char::len_utf8).sum();
                    if n == 0 {
                        return false;
                    }
                    pos += n;
                }
            }
        }
        true
    }

    fn names_a_path(before: &str) -> bool {
        let ends = |s: &str| {
            before.len() >= s.len() && before.as_bytes()[before.len() - s.len()..].eq_ignore_ascii_case(s.as_bytes())
        };
        let mut back = before.chars().rev();
        let option = back.next().is_some_and(|c| c.is_ascii_alphabetic())
            && back.next() == Some('-')
            && !back.next().is_some_and(Self::word);
        option || ends("file:") || ends("file://")
    }

    /// False when a text lacks one of the pattern's literal parts, so no line can match.
    fn may_match(&self, text: &str) -> bool {
        self.parts.iter().flatten().all(|lit| text.contains(lit.as_str()))
    }

    /// A pattern that starts with `/` is a path: it must start a token (not continue a
    /// URL or a relative path such as `data/home/...`). `file:` URLs and a path joined to a
    /// one-letter option (`-I/...`) name one too.
    pub fn is_match(&self, line: &str) -> bool {
        let path_like = matches!(self.parts.first(), Some(Some(l)) if l.starts_with('/'));
        let mut prev: Option<char> = None;
        for (i, c) in line.char_indices() {
            let boundary = !path_like
                || prev.is_none_or(|p| !(Self::word(p) || matches!(p, '/' | ':' | '}' | '$' | '~')))
                || Self::names_a_path(&line[..i]);
            if boundary && self.match_at(&line[i..]) {
                return true;
            }
            prev = Some(c);
        }
        false
    }
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub place: String,
    pub pattern: String,
    pub excerpt: String,
    /// A short stable id, for `--allow-finding`.
    pub id: String,
}

/// Gives each finding its id and drops exact repeats.
pub fn identify(git: &Git, found: Vec<Finding>) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    for mut f in found {
        if out.iter().any(|o| o.place == f.place && o.pattern == f.pattern && o.excerpt == f.excerpt) {
            continue;
        }
        let _ = git;
        let h = crate::util::sha256_hex(format!("{}\0{}\0{}", f.place, f.pattern, f.excerpt).as_bytes());
        f.id = h.chars().take(10).collect();
        out.push(f);
    }
    out
}

fn finding(place: &str, pattern: &str, line: &str) -> Finding {
    let excerpt = line.trim().chars().take(100).collect();
    Finding { place: place.to_string(), pattern: pattern.to_string(), excerpt, id: String::new() }
}

/// What a scan found in one file: `(pattern, line)` for each match, or why it was not read.
struct Hits {
    unread: Option<&'static str>,
    lines: Vec<(String, String)>,
}

/// A file as a commit leaves it, and as each parent that has it does.
struct Change {
    path: String,
    new: String,
    old: Vec<String>,
}

/// The files each of `commits` leaves with content that no parent has at that path. Deleted
/// files and submodules bring no content.
fn changes(git: &Git, commits: &[String]) -> Result<HashMap<String, Vec<Change>>, String> {
    let mut out: HashMap<String, Vec<Change>> = HashMap::new();
    if commits.is_empty() {
        return Ok(out);
    }
    let args = ["diff-tree", "--stdin", "-r", "-c", "--root", "--raw", "--no-abbrev", "--no-renames", "-z"];
    let bytes = git.run_input_bytes(&args, &commits.iter().map(|c| format!("{c}\n")).collect::<String>())?;
    let odd = || "unexpected git diff-tree output".to_string();
    let known: BTreeSet<&String> = commits.iter().collect();
    let mut commit = None;
    let mut fields = bytes.strip_suffix(b"\0").unwrap_or(&bytes).split(|b| *b == 0).filter(|_| !bytes.is_empty());
    while let Some(f) = fields.next() {
        let head = std::str::from_utf8(f).map_err(|_| odd())?;
        let entry = head.trim_start_matches(':');
        let parents = head.len() - entry.len();
        if parents == 0 {
            commit = Some(head.to_string()).filter(|c| known.contains(c));
            commit.as_ref().ok_or_else(odd)?;
            continue;
        }
        // `:` for each parent, their modes and the new mode, their ids and the new id, status.
        let path = String::from_utf8_lossy(fields.next().ok_or_else(odd)?).to_string();
        let f: Vec<&str> = entry.split(' ').collect();
        if f.len() != 2 * parents + 3 {
            return Err(odd());
        }
        let (modes, ids) = f[..2 * parents + 2].split_at(parents + 1);
        let holds = |i: usize| modes[i] != "000000" && modes[i] != "160000";
        if holds(parents) {
            let old: Vec<String> = (0..parents).filter(|i| holds(*i)).map(|i| ids[i].to_string()).collect();
            let new = ids[parents].to_string();
            let list = out.entry(commit.clone().ok_or_else(odd)?).or_default();
            // The same content under another mode is nothing new.
            if !old.contains(&new) {
                list.push(Change { path, new, old });
            }
        }
    }
    Ok(out)
}

pub struct Scanner {
    patterns: Vec<Pattern>,
    allow: Vec<String>,
}

impl Scanner {
    pub fn new(l: &Loaded) -> Scanner {
        Scanner {
            patterns: l.cfg.content.deny.iter().map(|p| Pattern::parse(p)).collect(),
            allow: l.cfg.content.allow_paths.clone(),
        }
    }

    pub fn allowed(&self, path: &str) -> bool {
        self.allow.iter().any(|g| glob_match(g, path))
    }

    pub fn scan_line(&self, place: &str, line: &str, out: &mut Vec<Finding>) {
        for p in &self.patterns {
            if p.is_match(line) {
                out.push(finding(place, p.source(), line));
            }
        }
    }

    /// A finding for content that could not be read as text. It blocks like any other
    /// finding unless its path is exempt or it is allowed by id.
    fn unscanned(&self, place: String, why: &str, out: &mut Vec<Finding>) {
        out.push(Finding { place, pattern: UNSCANNED.into(), excerpt: why.into(), id: String::new() });
    }

    /// The lines of a file's or message's exact bytes that match, or that it is binary.
    fn hits(&self, bytes: &[u8]) -> Hits {
        if bytes.contains(&0) {
            return Hits { unread: Some("binary file"), lines: Vec::new() };
        }
        let text = String::from_utf8_lossy(bytes);
        let near: Vec<&Pattern> = self.patterns.iter().filter(|p| p.may_match(&text)).collect();
        let mut lines = Vec::new();
        if !near.is_empty() {
            for line in text.lines() {
                for p in near.iter().filter(|p| p.is_match(line)) {
                    lines.push((p.source.clone(), line.to_string()));
                }
            }
        }
        Hits { unread: None, lines }
    }

    /// The findings of a commit's or an annotated tag's message, from the raw object.
    fn scan_message(&self, place: &str, object: &[u8], out: &mut Vec<Finding>) {
        let end = object.windows(2).position(|w| w == b"\n\n").unwrap_or(object.len());
        let (headers, message) = object.split_at(end);
        let encoding = headers.split(|b| *b == b'\n').find_map(|h| h.strip_prefix(b"encoding "));
        if encoding.is_some_and(|e| ![&b"utf-8"[..], b"utf8", b"us-ascii"].contains(&&*e.to_ascii_lowercase())) {
            return self.unscanned(place.to_string(), "text in another encoding", out);
        }
        let hits = self.hits(message);
        if hits.unread.is_some() {
            return self.unscanned(place.to_string(), "binary text", out);
        }
        out.extend(hits.lines.iter().map(|(p, line)| finding(place, p, line)));
    }

    /// Commits in `range` (git rev-list arguments): their messages, and every line of a file
    /// they changed that is not in a parent's version of that file. Files and messages are
    /// read whole as git stores them and every list is NUL-separated, so nothing in the
    /// content, a path, or an attribute decides what is scanned. A file moved out of an
    /// allowed path is scanned in full. A merge is scanned where it differs from every parent.
    /// Binary files are reported as unscanned. Any error fails the scan.
    pub fn scan_commits(&self, git: &Git, range: &[String]) -> Result<Vec<Finding>, String> {
        self.scan_range(git, range).map_err(|e| format!("content scan failed: {e}"))
    }

    fn scan_range(&self, git: &Git, range: &[String]) -> Result<Vec<Finding>, String> {
        let mut args = vec!["rev-list"];
        args.extend(range.iter().map(String::as_str));
        args.push("--");
        let commits: Vec<String> = git.run(&args)?.lines().map(str::to_string).collect();
        let mut messages = Vec::new();
        git.cat_objects("commit", &commits, &mut |oid, _, data| {
            let mut object = Vec::new();
            data.read_to_end(&mut object).map_err(|e| e.to_string())?;
            let mut found = Vec::new();
            self.scan_message(&format!("commit {} message", crate::util::short(oid)), &object, &mut found);
            messages.push(found);
            Ok(())
        })?;
        let mut changes = changes(git, &commits)?;
        for list in changes.values_mut() {
            list.retain(|c| !self.allowed(&c.path));
        }
        let mut read: HashMap<String, Hits> = HashMap::new();
        self.read_blobs(git, changes.values().flatten().map(|c| &c.new), &mut read)?;
        // What a file held before matters only where it holds a match now.
        let matched = |c: &&Change| read.get(&c.new).is_some_and(|h| !h.lines.is_empty());
        let before: Vec<String> =
            changes.values().flatten().filter(matched).flat_map(|c| c.old.iter().cloned()).collect();
        self.read_blobs(git, before.iter(), &mut read)?;

        let mut found = Vec::new();
        for (commit, message) in commits.iter().zip(messages) {
            found.extend(message);
            for c in changes.get(commit).into_iter().flatten() {
                let place = format!("commit {} {}", crate::util::short(commit), c.path);
                let hits = read.get(&c.new).ok_or("a changed file was not read")?;
                if let Some(why) = hits.unread {
                    self.unscanned(place, why, &mut found);
                    continue;
                }
                let was_there = |hit| c.old.iter().any(|o| read.get(o).is_some_and(|h| h.lines.contains(hit)));
                found.extend(hits.lines.iter().filter(|h| !was_there(h)).map(|(p, line)| finding(&place, p, line)));
            }
        }
        Ok(identify(git, found))
    }

    fn read_blobs<'a>(
        &self,
        git: &Git,
        oids: impl Iterator<Item = &'a String>,
        read: &mut HashMap<String, Hits>,
    ) -> Result<(), String> {
        let new: BTreeSet<&String> = oids.filter(|o| !read.contains_key(*o)).collect();
        let new: Vec<String> = new.into_iter().cloned().collect();
        git.cat_blobs(&new, &mut |oid, size, data| {
            if size > MAX_SCAN_BYTES as u64 {
                read.insert(oid.to_string(), Hits { unread: Some("larger than the scan limit"), lines: Vec::new() });
                return Ok(());
            }
            let mut bytes = Vec::new();
            data.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            read.insert(oid.to_string(), self.hits(&bytes));
            Ok(())
        })
    }

    /// The messages of the annotated tags `oid` names, down to the commit they mark.
    fn scan_tags(&self, git: &Git, oid: &str) -> Result<Vec<Finding>, String> {
        let mut found = Vec::new();
        let mut at = oid.to_string();
        while git.run(&["cat-file", "-t", &at])? == "tag" {
            let object = git.run_bytes(&["cat-file", "tag", &at])?;
            self.scan_message(&format!("tag {} message", crate::util::short(&at)), &object, &mut found);
            let first = object.split(|b| *b == b'\n').next().unwrap_or_default();
            at = String::from_utf8_lossy(first.strip_prefix(b"object ").ok_or("a tag names no object")?).to_string();
            if !crate::util::valid_commit(&at) {
                return Err("a tag names no object".into());
            }
        }
        Ok(identify(git, found))
    }

    /// Exactly what a push would publish: every commit reachable from `tips` and from
    /// none of the commits the remote already has.
    pub fn scan_publish(&self, git: &Git, tips: &[String], remote_has: &[String]) -> Result<Vec<Finding>, String> {
        let mut range: Vec<String> = tips.to_vec();
        range.push("--not".into());
        range.extend(remote_has.iter().filter(|c| git.resolve(c).is_some()).cloned());
        self.scan_commits(git, &range)
    }

    /// Every tracked file in the working tree. Binary and oversize files are reported as
    /// unscanned; any error fails the scan.
    pub fn scan_tree(&self, l: &Loaded, git: &Git) -> Result<Vec<Finding>, String> {
        let mut found = Vec::new();
        let list = git.run_bytes(&["ls-files", "-z"]).map_err(|e| format!("content scan failed: {e}"))?;
        for raw in list.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let path = &*String::from_utf8_lossy(raw);
            if self.allowed(path) {
                continue;
            }
            let full = l.root.join(std::ffi::OsStr::from_bytes(raw));
            // A tracked link is scanned as git stores it (its target text), never followed.
            if std::fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink()) {
                if let Ok(target) = std::fs::read_link(&full) {
                    self.scan_line(&format!("{path} (link)"), &target.display().to_string(), &mut found);
                }
                continue;
            }
            // A submodule: its content is another repository's.
            if full.is_dir() {
                continue;
            }
            // Read one extra byte to detect overflow even if a tracked file grows during the scan.
            let mut bytes = Vec::new();
            match std::fs::File::open(&full).and_then(|f| f.take(MAX_SCAN_BYTES as u64 + 1).read_to_end(&mut bytes)) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("content scan failed: cannot read {path}: {e}")),
            };
            if bytes.len() > MAX_SCAN_BYTES {
                self.unscanned(path.to_string(), "larger than the scan limit", &mut found);
                continue;
            }
            if bytes.contains(&0) {
                self.unscanned(path.to_string(), "binary file", &mut found);
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            for (n, line) in text.lines().enumerate() {
                self.scan_line(&format!("{path}:{}", n + 1), line, &mut found);
            }
        }
        Ok(identify(git, found))
    }
}

/// The pattern name of findings for content that could not be scanned.
pub const UNSCANNED: &str = "unscanned";

/// Larger tracked files are reported as unscanned. Leave room for generated conformance data.
pub const MAX_SCAN_BYTES: usize = 16_000_000;

fn summarize(found: &[Finding], limit: usize) -> String {
    found
        .iter()
        .take(limit)
        .map(|f| format!("{} [{}] {}", f.place, f.pattern, f.excerpt))
        .collect::<Vec<_>>()
        .join("\n        ")
}

/// `verify`: the tracked tree, and commits not yet on each public remote.
pub fn verify(l: &Loaded, git: &Git, r: &mut Report) {
    let public: Vec<&String> = l.cfg.remotes.iter().filter(|(_, c)| c.public).map(|(n, _)| n).collect();
    if public.is_empty() {
        return;
    }
    let s = Scanner::new(l);
    let block = l.cfg.content.action == "block";
    let push = |r: &mut Report, msg: String| if block { r.errors.push(msg) } else { r.warnings.push(msg) };
    let tree = match s.scan_tree(l, git) {
        Ok(t) => t,
        Err(e) => {
            r.errors.push(e);
            return;
        }
    };
    let mut clean = tree.is_empty();
    if !tree.is_empty() {
        push(
            r,
            format!(
                "content: {} line(s) in tracked files match the deny-list:\n        {}",
                tree.len(),
                summarize(&tree, 10)
            ),
        );
    }
    for remote in public {
        let range = vec!["HEAD".to_string(), "--not".to_string(), format!("--remotes={remote}")];
        let commits = match s.scan_commits(git, &range) {
            Ok(c) => c,
            Err(e) => {
                clean = false;
                r.errors.push(e);
                continue;
            }
        };
        if !commits.is_empty() {
            clean = false;
            push(
                r,
                format!(
                    "content: {} finding(s) in commits not yet on public remote {remote}:\n        {}",
                    commits.len(),
                    summarize(&commits, 10)
                ),
            );
        }
    }
    if clean {
        r.ok.push("content: nothing on the deny-list in the tracked tree or unpushed commits".into());
    }
}

/// `check-push <remote>`: a git pre-push hook. Reads `<local ref> <local sha> <remote ref>
/// <remote sha>` lines from standard input (or checks HEAD when there are none).
pub fn check_push(l: &Loaded, git: &Git, remote: &str) -> Result<i32, String> {
    if !l.is_public(remote) {
        crate::say!("edition: {remote} is not marked public; content not checked");
        if let Err(e) = crate::policy::agreed_version(l, git, Some("HEAD")) {
            crate::warn!("edition: versions (reported, not blocking): {e}");
        }
        return Ok(0);
    }
    let zero = |s: &str| s.chars().all(|c| c == '0');
    let mut ranges: Vec<Vec<String>> = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        for line in stdin.lock().lines() {
            let line = line.map_err(|e| e.to_string())?;
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.is_empty() || (f.len() == 4 && zero(f[1])) {
                continue;
            }
            if f.len() != 4 || !crate::util::valid_commit(f[1]) || git.resolve(f[1]).is_none() {
                crate::warn!("edition: cannot tell what `{}` would push; push blocked", line.trim());
                return Ok(1);
            }
            tags.push(f[1].to_string());
            if zero(f[3]) || git.resolve(f[3]).is_none() {
                ranges.push(vec![f[1].to_string(), "--not".into(), format!("--remotes={remote}")]);
            } else {
                ranges.push(vec![format!("{}..{}", f[3], f[1])]);
            }
        }
    }
    if ranges.is_empty() {
        ranges.push(vec!["HEAD".into(), "--not".into(), format!("--remotes={remote}")]);
    }
    let s = Scanner::new(l);
    let mut found = Vec::new();
    let tagged = tags.iter().map(|t| s.scan_tags(git, t).map_err(|e| format!("content scan failed: {e}")));
    for scan in ranges.iter().map(|r| s.scan_commits(git, r)).chain(tagged) {
        match scan {
            Ok(f) => found.extend(f),
            Err(e) => {
                crate::warn!("edition: {e}; push blocked (the scan fails closed)");
                return Ok(1);
            }
        }
    }
    // Version agreement and pins at what is being pushed (HEAD when run by hand).
    let mut other = Vec::new();
    if let Err(e) = crate::policy::agreed_version(l, git, Some("HEAD")) {
        other.push(format!("versions: {e}"));
    }
    for p in crate::policy::pins(l, git, Some("HEAD"), false) {
        if let Some(v) = p.prod_violation() {
            other.push(v);
        }
    }
    if found.is_empty() && other.is_empty() {
        crate::say!("edition: content, version and pin checks passed for {remote}");
        return Ok(0);
    }
    for o in &other {
        crate::warn!("edition: {o} (reported, not blocking)");
    }
    if found.is_empty() {
        return Ok(0);
    }
    crate::warn!("edition: {} line(s) about to go to public remote {remote} match the deny-list:", found.len());
    for f in &found {
        crate::warn!("  {} {} [{}] {}", f.id, f.place, f.pattern, f.excerpt);
    }
    if l.cfg.content.action == "block" {
        crate::warn!("edition: push blocked (content.action = \"block\"); edit the commits or the deny-list");
        Ok(1)
    } else {
        crate::warn!("edition: reported only (content.action = \"report\")");
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::Pattern;

    #[test]
    fn patterns() {
        let p = Pattern::parse("Decisions for <name>");
        assert!(p.is_match(&format!("## 12. Decisions {} Alex", "for")));
        assert!(!p.is_match("Decisions for "));
        let u = Pattern::parse("/Users/<name>/");
        assert!(u.is_match(&format!("see /{}/someone/projects/x", "Users")));
        assert!(!u.is_match("/Users/"));
        assert!(!Pattern::parse("/home/<name>/").is_match("let p = root.join(\"data/home/records/x\")"));
        assert!(!Pattern::parse("/home/<name>/").is_match("http://h/v1/libraries/home/records/batch"));
        assert!(Pattern::parse("/home/<name>/").is_match(&format!("cd /{}/ci/build", "home")));
        assert!(Pattern::parse("/home/<name>/").is_match(&format!("file:///{}/ci/build", "home")));
        for before in ["FILE://", "file:", "cc -I", "-L"] {
            assert!(Pattern::parse("/home/<name>/").is_match(&format!("{before}/{}/ci/build", "home")), "{before}");
        }
        assert!(!Pattern::parse("/home/<name>/").is_match("a-b/home/records/x"));
        let lit = Pattern::parse("a <b c");
        assert!(lit.is_match("x a <b c y"));
    }
}
