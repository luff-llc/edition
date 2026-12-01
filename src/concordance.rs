//! Reads Concordance's release entries (`concordance track --format json`). Edition keeps
//! no feature or release list of its own: what a release carries is Concordance's.

use crate::config::Loaded;
use crate::util::resolve_path;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, Deserialize)]
pub struct Carried {
    pub id: String,
    #[serde(default)]
    pub ready: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Release {
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub builds: BTreeMap<String, String>,
    #[serde(default)]
    pub carries: Vec<Carried>,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct Track<T> {
    #[serde(default)]
    releases: Vec<T>,
}

pub fn catalog_dir(l: &Loaded) -> Option<PathBuf> {
    l.cfg.concordance.as_ref().map(|c| resolve_path(&l.root, &l.expand(&c.catalog)))
}

pub fn release_id(l: &Loaded, version: &str) -> Option<String> {
    let c = l.cfg.concordance.as_ref()?;
    crate::version::Template::parse(&c.release).ok()?.render(&[("version", version)]).ok()
}

/// Runs `concordance track <catalog> --format json` into a temporary file and parses it.
pub fn releases(l: &Loaded) -> Result<Vec<Release>, String> {
    let c = l.cfg.concordance.as_ref().ok_or("no [concordance] table")?;
    let dir = catalog_dir(l).ok_or("no catalog")?;
    track(Command::new(l.expand(&c.bin)), &dir)
}

fn track<T: serde::de::DeserializeOwned>(mut cmd: Command, dir: &Path) -> Result<Vec<T>, String> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    // Concordance may run from the config directory while TMPDIR is relative to Edition's caller.
    let temp =
        std::path::absolute(std::env::temp_dir()).map_err(|e| format!("cannot resolve temporary directory: {e}"))?;
    let out = temp.join(format!("edition-track-{}-{nanos}.json", std::process::id()));
    let status = cmd
        .arg("track")
        .arg(dir)
        .args(["--format", "json", "--out"])
        .arg(&out)
        .output()
        .map_err(|e| format!("cannot run concordance track: {e}"))?;
    if !status.status.success() {
        let _ = std::fs::remove_file(&out);
        return Err(format!("concordance track failed: {}", String::from_utf8_lossy(&status.stderr).trim()));
    }
    let text = std::fs::read_to_string(&out).map_err(|e| format!("cannot read {}: {e}", out.display()));
    let _ = std::fs::remove_file(&out);
    let t: Track<T> =
        serde_json::from_str(&text?).map_err(|e| format!("cannot parse concordance track output: {e}"))?;
    Ok(t.releases)
}

// Inspection needs an explicit build matrix and carried-item list from track.
#[derive(Deserialize)]
struct InspectedRelease {
    id: String,
    builds: BTreeMap<String, String>,
    carries: Vec<InspectedItem>,
}

#[derive(Deserialize)]
struct InspectedItem {
    id: String,
    ready: bool,
    #[serde(default)]
    unverified: BTreeMap<String, String>,
    state: Option<String>,
}

pub fn inspect(l: &Loaded, version: &str) -> Result<i32, String> {
    let c = l.cfg.concordance.as_ref().ok_or("no [concordance] table")?;
    let dir = catalog_dir(l).ok_or("no catalog")?;
    let base = crate::version::Version::parse(version)?.base().to_string();
    let id = release_id(l, &base).ok_or("invalid [concordance] release template")?;
    let path = l.run_path();
    let program = crate::steps::resolve_program(&l.expand(&c.bin), &l.root, &path)?;
    let command = || {
        let mut cmd = Command::new(&program);
        cmd.current_dir(&l.root).env_clear().env("PATH", &path);
        for key in crate::steps::BASE_VARS {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd
    };
    let release = track::<InspectedRelease>(command(), &dir)?
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| format!("Concordance has no release {id}"))?;
    if release.builds.is_empty() {
        return Err(format!("{id} has no built platforms to inspect"));
    }
    for platform in release.builds.keys() {
        if !c.roots.contains_key(platform) {
            return Err(format!("{id}: missing [concordance.roots] entry for built platform {platform}"));
        }
    }

    // Validate checks the whole catalog, so also pass roots supplied for other platforms.
    let mut validate = command();
    validate.arg("validate").arg(dir).arg("--require-roots");
    for (platform, root) in &c.roots {
        if platform.is_empty() || platform.contains('=') {
            return Err(format!("invalid platform name in [concordance.roots]: {platform:?}"));
        }
        let value = l.expand(root);
        let path = resolve_path(&l.root, &value);
        if value.trim().is_empty() || !path.is_dir() {
            return Err(format!("[concordance.roots] {platform} must name an existing directory"));
        }
        let mut binding = std::ffi::OsString::from(format!("{platform}="));
        binding.push(path);
        validate.arg("--root").arg(binding);
    }
    let output = validate.output().map_err(|e| format!("cannot run concordance validate: {e}"))?;
    crate::say_raw!("{}", String::from_utf8_lossy(&output.stdout));
    crate::warn_raw!("{}", String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        crate::warn!("{id}: concordance validate failed ({})", output.status);
        return Ok(1);
    }
    crate::say!("{id}: source validation passed for {}", release.builds.keys().cloned().collect::<Vec<_>>().join(", "));
    let mut open = 0;
    for item in release.carries.iter().filter(|item| !item.ready) {
        open += 1;
        crate::say!("  {}: not ready", item.id);
        for (platform, reason) in &item.unverified {
            crate::say!("    {platform}: {reason}");
        }
        if let Some(state) = &item.state {
            crate::say!("    issue state: {state}");
        }
    }
    let total = release.carries.len();
    crate::say!("{id}: catalog reports {}/{total} carried items ready", total - open);
    Ok(i32::from(open != 0))
}

/// The command that records an uploaded build as a Concordance fact.
pub fn log_uploaded(
    l: &Loaded,
    release: &str,
    platform: &str,
    build: &str,
    commit: &str,
    key: &str,
    by: &str,
) -> Option<Vec<String>> {
    let c = l.cfg.concordance.as_ref()?;
    let dir = catalog_dir(l)?;
    Some(vec![
        l.expand(&c.bin),
        "log".into(),
        "uploaded".into(),
        release.into(),
        "--platform".into(),
        platform.into(),
        "--build".into(),
        build.into(),
        "--commit".into(),
        commit.into(),
        "--catalog".into(),
        dir.display().to_string(),
        "--key".into(),
        key.into(),
        "--by".into(),
        by.into(),
    ])
}
