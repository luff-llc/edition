//! Release notes, build numbers from the ledger, features and their planned version, and
//! an app whose main carries a plain version.

mod common;
use common::*;
use std::path::{Path, PathBuf};

const UPLOAD_SH: &str = "#!/bin/sh\nprintf 'build %s\\n%s\\n--\\n' \"$1\" \"$NOTES\" >> \"$2\"\n[ ! -e \"$2.fail\" ]\n";

struct App {
    root: PathBuf,
    work: PathBuf,
}

impl App {
    fn uploads(&self) -> String {
        std::fs::read_to_string(self.root.join("uploads.txt")).unwrap_or_default()
    }

    /// The text of the last upload.
    fn last(&self) -> String {
        self.uploads().trim_end().trim_end_matches("--").rsplit("--\n").next().unwrap_or("").trim().to_string()
    }

    fn note(&self, name: &str, text: &str) {
        write(&self.work, &format!("changes/{name}.toml"), text);
    }

    fn push(&self, msg: &str) {
        commit_all(&self.work, msg);
        git(&self.work, &["push", "-q", "origin", "main"]);
    }

    fn deploy(&self, channel: &str) -> Out {
        apply(&self.work, &["deploy", channel, "main"])
    }

    fn refused(&self, args: &[&str], why: &str) {
        let out = edition(&self.work, args);
        assert_eq!(out.code, 1, "{}", out.all());
        assert!(out.stderr.contains(why), "{}", out.stderr);
    }
}

/// An app at `1.3.0` on main (no suffix) with an iOS and an Android test channel.
fn app(name: &str, extra: &str) -> App {
    let root = tmp(&format!("{name}-out"));
    let channel = |name: &str, kind: &str, platform: &str| {
        format!(
            "\n[channels.{name}]\ntier = \"staging\"\nkind = \"{kind}\"\ntarget = \"{name}\"\nplatform = \"{platform}\"\nrun = [\"scripts/upload.sh\", \"{{build}}\", \"{}\"]\nenv = {{ NOTES = \"{{notes}}\" }}\n",
            root.join("uploads.txt").display()
        )
    };
    let cfg = format!(
        "product = \"app\"\nnotes = \"changes\"\n\n[lines]\ndev_suffix = \"\"\n\n[[version_files]]\npath = \"Cargo.toml\"\npattern = 'version = \"{{version}}\"'\n\n[platforms.ios]\nbuild_after = 78\n\n[platforms.android]\nbuild_after = 0\n{}{}{}{extra}",
        channel("ios-internal", "testflight", "ios"),
        channel("ios-friends", "testflight", "ios"),
        channel("play-internal", "play-testing", "android"),
    );
    let (_r, work) = project(name, &cfg, "1.3.0");
    executable(&work, "scripts/upload.sh", UPLOAD_SH);
    let app = App { root, work };
    app.push("Upload script");
    app
}

fn fix(text: &str) -> String {
    format!("kind = \"fix\"\nnote = \"{text}\"\n")
}

fn feature(text: &str, plan: &str) -> String {
    format!("kind = \"feature\"\nnote = \"{text}\"\n{plan}\n")
}

#[test]
fn each_channel_gets_the_notes_its_readers_have_not_seen() {
    let a = app("notes-new", "");
    a.note("search", &fix("Search keeps your place."));
    a.note("speed", &feature("Listen faster.", "version = \"1.3.0\""));
    a.note("widget", "kind = \"fix\"\nnote = \"The widget fits.\"\nplatforms = [\"android\"]\n");
    a.push("Three changes");
    let preview = edition(&a.work, &["notes", "ios-internal"]);
    assert_eq!(preview.stdout.trim(), "New\n• Listen faster.\n\nFixed\n• Search keeps your place.");
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(a.last(), "build 79\nNew\n• Listen faster.\n\nFixed\n• Search keeps your place.");

    a.note("covers", &fix("Covers load again."));
    a.push("One more");
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(a.last(), "build 80\nFixed\n• Covers load again.");
    // Friends skipped the first build, so theirs brings everything; it is the same build.
    assert_eq!(a.deploy("ios-friends").code, 0);
    assert_eq!(a.last(), "build 80\nNew\n• Listen faster.\n\nFixed\n• Covers load again.\n• Search keeps your place.");
    assert_eq!(a.deploy("play-internal").code, 0);
    assert!(a.last().starts_with("build 1\n") && a.last().contains("• The widget fits."), "{}", a.last());

    let log = edition(&a.work, &["changelog", "ios-internal"]).stdout;
    let (new, old) = log.split_once("## 1.3.0 (79)").expect("two builds, newest first");
    assert!(new.starts_with("## 1.3.0 (80), ") && new.contains("- Covers load again."), "{log}");
    assert!(old.contains("- Search keeps your place.") && !old.contains("Covers") && !log.contains("widget"), "{log}");
    assert!(ledger_text(&a.work).contains("notes: changes/covers.toml"));

    // Nothing new to say is said; the checkout is as clean as it was.
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(a.last(), "build 81\nNo changes to note in this build.");
    assert_eq!(git(&a.work, &["status", "--porcelain"]), "");
}

#[test]
fn a_build_that_never_arrived_leaves_its_notes_for_the_next_and_its_number_spent() {
    let a = app("notes-failed", "");
    a.note("search", &fix("Search keeps your place."));
    a.push("A fix");
    write(&a.root, "uploads.txt.fail", "");
    assert_eq!(a.deploy("ios-internal").code, 1);
    std::fs::remove_file(a.root.join("uploads.txt.fail")).expect("rm");
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(a.last(), "build 80\nFixed\n• Search keeps your place.");
}

#[test]
fn two_builds_planned_with_one_number_cannot_both_be_made() {
    let a = app("build-race", "");
    let args = ["deploy", "ios-internal", "main"];
    let other = other_clone(a.work.parent().expect("root"), "other");
    let (mine, theirs) = (edition(&a.work, &args), edition(&other, &args));
    assert!(mine.stdout.contains("claim ios build 79") && theirs.stdout.contains("claim ios build 79"));
    let confirm = |dir: &Path, r: &str| edition(dir, &["deploy", "ios-internal", "main", "--apply", "--confirm", r]);
    assert_eq!(confirm(&a.work, &mine.receipt()).code, 0);
    let late = confirm(&other, &theirs.receipt());
    assert_ne!(late.code, 0, "{}", late.all());
    assert_eq!(a.uploads().matches("build 79").count(), 1, "{}", a.uploads());

    // While an upload is still running only its claim is on the ledger, and it is enough.
    executable(
        &a.work,
        "scripts/upload.sh",
        "#!/bin/sh\ngit fetch -q origin edition/ledger\ngit show FETCH_HEAD:ledger.toml > \"$2.during\"\n",
    );
    a.push("Look at the ledger from inside an upload");
    assert_eq!(a.deploy("ios-internal").code, 0);
    let during = std::fs::read_to_string(a.root.join("uploads.txt.during")).expect("ledger during the upload");
    let last = during.rsplit("[[entry]]").next().unwrap_or("");
    assert!(last.contains("action = \"claim-build\"") && last.contains("build = \"80\""), "{last}");
    assert_eq!(
        edition(&a.work, &["verify", "--online"]).code,
        0,
        "{}",
        edition(&a.work, &["verify", "--online"]).all()
    );
}

#[test]
fn a_claim_lands_only_while_the_number_is_still_free() {
    use edition::{git::Git, ledger, ledger_store::Store};
    let a = app("claim-cas", "");
    let git = Git::new(&a.work);
    let store = Store::new(&git, "edition/ledger");
    let url = a.work.parent().expect("root").join("origin.git").display().to_string();
    let entry = |id: &str| ledger::Entry {
        id: id.into(),
        action: "claim-build".into(),
        platform: Some("ios".into()),
        build: Some("79".into()),
        ..Default::default()
    };
    let free = |entries: &[ledger::Entry]| match ledger::next_build(entries, "ios", 78) {
        79 => Ok(()),
        n => Err(format!("taken, next {n}")),
    };
    assert!(store.append_if(&url, &url, &entry("one"), &free).is_ok());
    assert_eq!(store.append_if(&url, &url, &entry("two"), &free).err().as_deref(), Some("taken, next 80"));
}

#[test]
fn the_ledger_gives_the_number_so_nobody_types_one() {
    let a = app("build-typed", "");
    a.refused(&["deploy", "ios-internal", "main", "--build", "79"], "build numbers come from the ledger");
}

#[test]
fn a_feature_ships_only_in_the_version_it_is_planned_for() {
    let a = app("feature-plan", "");
    a.note("search", &fix("Search keeps your place."));
    a.note("video", &feature("Video books.", "version = \"1.4.0\""));
    a.push("A fix and a big feature");
    let why = "changes/video.toml: \"Video books.\" is planned for 1.4.0, and this build is 1.3.0";
    a.refused(&["deploy", "ios-internal", "main"], why);
    a.refused(&["notes", "ios-internal"], why);
    set_version(&a.work, "1.4.0");
    a.push("1.4.0");
    assert_eq!(a.deploy("ios-internal").code, 0);

    // Friends get it later: it went out in its own version, so 1.4.1 may carry it.
    a.note("late", &feature("Late work.", "version = \"1.4.0\""));
    set_version(&a.work, "1.4.1");
    a.push("1.4.1, and a feature that missed 1.4.0");
    let out = edition(&a.work, &["deploy", "ios-friends", "main"]);
    assert_eq!(out.code, 1, "{}", out.all());
    assert!(out.stderr.contains("changes/late.toml") && !out.stderr.contains("changes/video.toml"), "{}", out.stderr);
}

#[test]
fn concordance_says_which_version_a_feature_is_planned_for() {
    let bins = tmp("feature-item-bin");
    executable(
        &bins,
        "concordance",
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --out) shift; out=\"$1\";; esac; shift; done\nprintf '%s' '{\"releases\":[{\"id\":\"1.3.0\",\"state\":\"planned\",\"carries\":[{\"id\":\"player.speed\"}]},{\"id\":\"1.4.0\",\"state\":\"idea\",\"carries\":[{\"id\":\"player.video\"}]}]}' > \"$out\"\n",
    );
    let bin = bins.join("concordance");
    let a = app("feature-item", &format!("\n[concordance]\ncatalog = \"spec\"\nbin = \"{}\"\n", bin.display()));
    a.note("speed", &feature("Listen faster.", "item = \"player.speed\""));
    a.push("Planned for now");
    assert_eq!(a.deploy("ios-internal").code, 0);
    a.note("video", &feature("Video books.", "item = \"player.video\""));
    a.note("lost", &feature("Nobody planned this.", "item = \"player.lost\""));
    a.push("Not for now");
    a.refused(&["deploy", "ios-internal", "main"], "is planned for 1.4.0 (player.video, per Concordance)");
    a.refused(&["deploy", "ios-internal", "main"], "is planned in no Concordance release (player.lost)");
}

#[test]
fn a_note_has_one_shape() {
    let a = app("notes-shape", "");
    for (name, text, why) in [
        ("extra", "kind = \"fix\"\nnote = \"x\"\ntitle = \"y\"\n".to_string(), "unknown field `title`"),
        ("kind", "kind = \"chore\"\nnote = \"x\"\n".into(), "unknown variant `chore`"),
        ("empty", fix(""), "one line of text"),
        ("lines", fix("a\\nb"), "one line of text"),
        ("long", fix(&"x".repeat(301)), "over 300 characters"),
        ("planned-fix", format!("{}version = \"1.3.0\"\n", fix("x")), "takes no `item` or `version`"),
        ("unplanned", feature("x", ""), "names its plan with one of"),
        ("both", feature("x", "item = \"a\"\nversion = \"1.3.0\""), "names its plan with one of"),
        ("no-catalog", feature("x", "item = \"a\""), "needs [concordance]"),
        ("platform", format!("{}platforms = [\"tv\"]\n", fix("x")), "names tv, which is not in [platforms]"),
        ("Upper", fix("x"), "is not a note"),
    ] {
        a.note(name, &text);
        a.push(name);
        a.refused(&["notes", "ios-internal"], why);
        a.refused(&["deploy", "ios-internal", "main"], &format!("changes/{name}.toml"));
        let v = edition(&a.work, &["verify"]);
        assert!(v.code == 1 && v.stdout.contains(&format!("ERROR changes/{name}.toml")), "{}", v.stdout);
        std::fs::remove_file(a.work.join(format!("changes/{name}.toml"))).expect("rm");
    }
}

#[test]
fn notes_fit_the_store() {
    let a = app("notes-fit", "");
    for i in 0..12 {
        a.note(&format!("n{i:02}"), &fix(&format!("{i:02} {}", "é".repeat(90))));
    }
    a.push("Many fixes");
    assert_eq!(a.deploy("play-internal").code, 0);
    let text = a.last().replace("build 1\n", "");
    assert!(text.chars().count() <= 500 && text.contains("• 04 ") && text.ends_with("And 7 more."), "{text}");
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert!(a.last().contains("• 11 "), "TestFlight has room for all: {}", a.last());
}

#[test]
fn main_may_carry_a_plain_version_when_the_app_says_so() {
    let a = app("plain-main", "");
    let v = edition(&a.work, &["verify", "--online"]);
    assert!(v.code == 0 && v.stdout.contains("origin/main builds as 1.3.0"), "{}", v.stdout);
    let cut = edition(&a.work, &["cut", "1.3"]);
    assert!(cut.stdout.contains("edition bump 1.4.0 --apply") && !cut.stdout.contains("warning"), "{}", cut.stdout);
    // Still ahead of its lines, and still a suffix wherever one is configured.
    git(&a.work, &["push", "-q", "origin", "main:release/1.3"]);
    let v = edition(&a.work, &["verify", "--online"]);
    assert!(v.stdout.contains("not ahead of the newest release line 1.3"), "{}", v.stdout);
    let (_r, lib) = project("suffix-main", BASE_CONFIG, "0.6.0");
    let v = edition(&lib, &["verify"]);
    assert!(v
        .stdout
        .contains("main should build as the next version with -dev (for example 0.7.0-dev), or set `dev_suffix"));
}

#[test]
fn configurations_that_cannot_work_are_refused() {
    let base = "product = \"x\"\n";
    let registry =
        "[channels.r]\ntier = \"staging\"\nkind = \"registry\"\ntarget = \"t\"\nrun = [\"true\", \"{notes}\"]\n";
    for (i, (cfg, why)) in [
        (format!("{base}{registry}"), "{notes} needs `notes`"),
        (format!("{base}notes = \"../x\"\n"), "inside the repository"),
        (format!("{base}[lines]\ndev_suffix = \"a b\"\n"), "cannot be part of a version"),
        (format!("{base}notes = \"n\"\n[lines]\ndev_suffix = \"\"\n{registry}"), "a staging registry would use up"),
        (
            format!("{base}[platforms.p]\nbuild_after = 1\nbuild_file = \"f\"\nbuild_pattern = \"b={{build}}\"\n"),
            "not both",
        ),
    ]
    .iter()
    .enumerate()
    {
        let (_r, work) = project(&format!("bad-config-{i}"), cfg, "0.1.0-dev");
        let out = edition(&work, &["status"]);
        assert!(out.code == 2 && out.stderr.contains(why), "{}", out.all());
    }
}
