//! A running service has one owner at a time: its deploy runs inside the channel's owner
//! check, which refuses (and runs nothing) unless the caller owns the target. Each
//! protection has a test that fails without it.

mod common;
use common::*;

const OWNER_SH: &str = "#!/bin/sh\n\
printf '%s %s\\n' \"$1\" \"${OWNER_SESSION:-none}\" >> owner-deploys.txt\n\
[ \"$OWNER_SESSION\" = owner-1 ] || { echo \"refused: owner-1 owns $1\" >&2; exit 3; }\n\
shift; [ \"$1\" = -- ] && shift\n\
exec \"$@\"\n";

fn owned_config() -> String {
    BASE_CONFIG.replacen(
        "probe = [\"true\"]\nowner = { none = \"a test fixture with one writer\" }",
        "probe = [\"true\"]\nowner = { run = [\"scripts/owner.sh\", \"{target_host}\", \"--\"], pass = [\"OWNER_SESSION\"] }",
        1,
    )
}

fn owned_project(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let config = owned_config();
    assert!(config.contains("scripts/owner.sh"), "the fixture moved: {config}");
    let (root, work) = project(name, &config, "0.6.0-dev");
    executable(&work, "scripts/owner.sh", OWNER_SH);
    commit_all(&work, "Owner check");
    git(&work, &["push", "-q", "origin", "main"]);
    (root, work)
}

#[test]
fn the_owner_deploys_through_the_check_with_the_target_host_and_who_it_is() {
    let (_root, work) = owned_project("owner-ok");
    let tip = git(&work, &["rev-parse", "HEAD"]);
    let dry = edition_env(&work, &["deploy", "staging-home", "main"], &[("OWNER_SESSION", "owner-1")]);
    assert_eq!(dry.code, 0, "{}", dry.all());
    assert!(dry.stdout.contains("scripts/owner.sh staging.example.com -- scripts/record.sh"), "{}", dry.stdout);
    let ok = apply_env(&work, &["deploy", "staging-home", "main"], &[("OWNER_SESSION", "owner-1")]);
    assert_eq!(ok.code, 0, "{}", ok.all());
    assert_eq!(std::fs::read_to_string(work.join("staging-deploys.txt")).expect("deployed").trim(), tip.trim());
    assert_eq!(
        std::fs::read_to_string(work.join("owner-deploys.txt")).expect("checked").trim(),
        "staging.example.com owner-1"
    );
}

#[test]
fn a_caller_that_does_not_own_the_target_changes_nothing() {
    let (_root, work) = owned_project("owner-refused");
    let out = apply_env(&work, &["deploy", "staging-home", "main"], &[("OWNER_SESSION", "someone-else")]);
    assert_ne!(out.code, 0, "{}", out.all());
    assert!(out.all().contains("refused: owner-1 owns staging.example.com"), "{}", out.all());
    assert!(!work.join("staging-deploys.txt").exists(), "the deploy never ran");
    // Without the variable passed, the check cannot tell who calls, and refuses too.
    let blind = apply(&work, &["deploy", "staging-home", "main"]);
    assert_ne!(blind.code, 0, "{}", blind.all());
    assert!(!work.join("staging-deploys.txt").exists());
}

#[test]
fn a_running_service_names_its_owner_check_or_why_it_needs_none() {
    let missing = BASE_CONFIG.replacen(
        "probe = [\"true\"]\nowner = { none = \"a test fixture with one writer\" }",
        "probe = [\"true\"]",
        1,
    );
    let (_r, work) = project("owner-missing", &missing, "0.6.0-dev");
    let out = edition(&work, &["deploy", "staging-home", "main"]);
    assert_eq!(out.code, 2, "{}", out.all());
    assert!(out.stderr.contains("a staging home has one owner at a time"), "{}", out.stderr);
    // It gives the lines to add, and one of them, added as printed, is enough.
    let line = out.stderr.lines().find(|l| l.trim().starts_with("owner = { none")).expect("the line to add");
    write(&work, "edition.toml", &missing.replacen("probe = [\"true\"]", &format!("probe = [\"true\"]\n{line}"), 1));
    assert_ne!(edition(&work, &["status"]).code, 2, "{line}");

    for (name, owner, says) in [
        ("owner-both", "owner = { run = [\"true\"], none = \"x\" }", "either `run` or `none"),
        ("owner-empty", "owner = { none = \" \" }", "owner.none says why"),
        ("owner-pass", "owner = { run = [\"true\"], pass = [\"PATH\"] }", "owner.pass `PATH`"),
        ("owner-pass-loader", "owner = { run = [\"true\"], pass = [\"LD_PRELOAD\"] }", "owner.pass `LD_PRELOAD`"),
        ("owner-pass-token", "owner = { run = [\"true\"], pass = [\"GITHUB_TOKEN\"] }", "owner.pass `GITHUB_TOKEN`"),
    ] {
        let cfg = BASE_CONFIG.replacen("owner = { none = \"a test fixture with one writer\" }", owner, 1);
        let (_r, work) = project(name, &cfg, "0.6.0-dev");
        let out = edition(&work, &["deploy", "staging-home", "main"]);
        assert_eq!(out.code, 2, "{name}: {}", out.all());
        assert!(out.stderr.contains(says), "{name}: {}", out.stderr);
    }
}
