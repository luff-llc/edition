mod common;

use common::{edition_env, run_path, tmp, Out};
use std::fs;
use std::path::{Path, PathBuf};

/// A copy of the fixture's project, with its Concordance beside it and not in it.
fn fixture() -> PathBuf {
    fn copy(from: &Path, to: &Path) {
        fs::create_dir_all(to).expect("create fixture directory");
        for entry in fs::read_dir(from).expect("read fixture").flatten() {
            let dest = to.join(entry.file_name());
            if entry.path().is_dir() {
                copy(&entry.path(), &dest);
            } else {
                fs::copy(entry.path(), dest).expect("copy fixture file");
            }
        }
    }
    let root = tmp("parity");
    let app = root.join("app");
    copy(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/parity-inspect"), &app);
    fs::create_dir(root.join("bin")).expect("create program directory");
    fs::rename(app.join("concordance"), root.join("bin/concordance")).expect("move the program out");
    for name in ["ready.toml", "missing-root.toml"] {
        let text = fs::read_to_string(app.join(name)).expect("read configuration");
        fs::write(app.join(name), text + &run_path(&root.join("bin"))).expect("write configuration");
    }
    app
}

fn inspect(config: &Path, version: &str) -> Out {
    edition_env(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        &["--config", config.to_str().expect("config path"), "parity", "inspect", version],
        &[("CONCORDANCE_ROOT_ANDROID", "/ambient-root")],
    )
}

#[test]
fn validates_source_roots_before_reporting_catalog_readiness() {
    let out = inspect(&fixture().join("ready.toml"), "1.2.0-rc.1");
    assert_eq!(out.code, 0, "{}", out.all());
    assert!(out.stdout.contains("example-1.2.0: source validation passed for android, ios"), "{}", out.all());
    assert!(out.stdout.contains("example-1.2.0: catalog reports 1/1 carried items ready"), "{}", out.all());
}

#[test]
fn reads_and_removes_tracker_with_relative_tmpdir() {
    let caller = tmp("relative-tmpdir");
    let scratch = caller.join("scratch");
    fs::create_dir(&scratch).expect("create caller's temporary directory");
    let config = fixture().join("ready.toml");
    let out = edition_env(
        &caller,
        &["--config", config.to_str().expect("config path"), "parity", "inspect", "1.2.0"],
        &[("TMPDIR", "scratch")],
    );
    assert_eq!(out.code, 0, "{}", out.all());
    assert!(out.stdout.contains("catalog reports 1/1 carried items ready"), "{}", out.all());
    fs::remove_dir(scratch).expect("tracker should have been removed");
    fs::remove_dir(caller).expect("remove caller directory");
}

#[test]
fn reports_each_open_item_and_its_reason_from_track() {
    let out = inspect(&fixture().join("ready.toml"), "1.1.0");
    assert_eq!(out.code, 1, "{}", out.all());
    for detail in [
        "feature.search: not ready",
        "ios: missing independent verification",
        "issue.search: not ready",
        "issue state: open",
        "catalog reports 0/2 carried items ready",
    ] {
        assert!(out.stdout.contains(detail), "{}", out.all());
    }
}

#[test]
fn missing_explicit_root_rejects_an_otherwise_ready_release() {
    let out = inspect(&fixture().join("missing-root.toml"), "1.2.0");
    assert_eq!(out.code, 2, "{}", out.all());
    assert!(out.stderr.contains("missing [concordance.roots] entry for built platform android"), "{}", out.all());
    assert!(out.stdout.is_empty(), "{}", out.all());
}

#[test]
fn cannot_inspect_an_unknown_release_or_one_without_a_build_matrix() {
    for (version, reason) in [("2.0.0", "no release example-2.0.0"), ("1.3.0", "no built platforms to inspect")] {
        let out = inspect(&fixture().join("ready.toml"), version);
        assert_eq!(out.code, 2, "{}", out.all());
        assert!(out.stderr.contains(reason), "{}", out.all());
    }
}

#[test]
fn ready_report_cannot_override_missing_source_evidence() {
    let dir = fixture();
    fs::remove_dir_all(dir.join("Android sources")).expect("remove a root");
    let config = dir.join("ready.toml");
    let out = inspect(&config, "1.2.0");
    assert_eq!(out.code, 2, "{}", out.all());
    assert!(out.stderr.contains("android must name an existing directory"), "{}", out.all());

    fs::create_dir(dir.join("Android sources")).expect("create empty root");
    let out = inspect(&config, "1.2.0");
    assert_eq!(out.code, 1, "{}", out.all());
    assert!(out.stderr.contains("missing evidence: feature.txt"), "{}", out.all());
    assert!(out.stderr.contains("concordance validate failed"), "{}", out.all());
    assert!(!out.stdout.contains("carried items ready"), "{}", out.all());
    fs::remove_dir_all(dir).expect("remove fixture copy");
}
