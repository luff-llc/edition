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

/// An app at `1.3.1` on main (no suffix) with an iOS and an Android test channel.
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
    let (_r, work) = project(name, &cfg, "1.3.1");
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
    a.note("speed", &feature("Listen faster.", "version = \"1.3.1\""));
    a.note("sleep", "kind = \"better\"\nnote = \"The timer fades out.\"\n");
    a.note("widget", "kind = \"fix\"\nnote = \"The widget fits.\"\nplatforms = [\"android\"]\n");
    a.push("Three changes");
    let preview = edition(&a.work, &["notes", "ios-internal"]);
    assert_eq!(
        preview.stdout.trim(),
        "New\n• Listen faster.\n\nBetter\n• The timer fades out.\n\nFixed\n• Search keeps your place."
    );
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(
        a.last(),
        "build 79\nNew\n• Listen faster.\n\nBetter\n• The timer fades out.\n\nFixed\n• Search keeps your place."
    );

    a.note("covers", &fix("Covers load again."));
    a.push("One more");
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(a.last(), "build 80\nFixed\n• Covers load again.");
    // Friends skipped the first build, so theirs brings everything; it is the same build.
    assert_eq!(a.deploy("ios-friends").code, 0);
    assert_eq!(a.last(), "build 80\nNew\n• Listen faster.\n\nBetter\n• The timer fades out.\n\nFixed\n• Covers load again.\n• Search keeps your place.");
    assert_eq!(a.deploy("play-internal").code, 0);
    assert!(a.last().starts_with("build 1\n") && a.last().contains("• The widget fits."), "{}", a.last());

    let log = edition(&a.work, &["changelog", "ios-internal"]).stdout;
    let (new, old) = log.split_once("## 1.3.1 (79)").expect("two builds, newest first");
    assert!(new.starts_with("## 1.3.1 (80), ") && new.contains("- Covers load again."), "{log}");
    assert!(old.contains("- Search keeps your place.") && !old.contains("Covers") && !log.contains("widget"), "{log}");
    assert!(ledger_text(&a.work).contains("fix covers: Covers load again."));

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
    // Another clone takes 79 after this one has seen it free and before it pushes.
    let theirs = other_clone(a.work.parent().expect("root"), "other");
    let asked = std::cell::Cell::new(0);
    let raced = store.append_if(&url, &url, &entry("mine"), &|entries| {
        asked.set(asked.get() + 1);
        let ok = free(entries);
        if asked.get() == 1 {
            let git = Git::new(&theirs);
            Store::new(&git, "edition/ledger").append(&url, &url, &entry("theirs")).expect("the other claim");
        }
        ok
    });
    assert_eq!((raced.err().as_deref(), asked.get()), (Some("taken, next 80"), 2));
    let text = ledger_text(&a.work);
    assert!(text.contains("\"theirs\"") && !text.contains("\"mine\""), "{text}");
}

#[test]
fn a_number_taken_while_the_plan_is_made_stops_the_build() {
    // Edition asks Concordance about the feature after it has read the ledger and chosen 79;
    // this one lets another build take 79 at that moment.
    let bins = tmp("claim-late-bin");
    executable(
        &bins,
        "concordance",
        "#!/bin/sh\nhere=\"$(dirname \"$0\")\"\nif [ -e \"$here/now\" ]; then rm \"$here/now\"; git --git-dir=\"$here/theirs.git\" push -q \"$(cat \"$here/url\")\" edition/ledger; fi\nwhile [ $# -gt 0 ]; do case \"$1\" in --out) shift; out=\"$1\";; esac; shift; done\nprintf '%s' '{\"releases\":[{\"id\":\"1.3.1\",\"state\":\"planned\",\"carries\":[{\"id\":\"player.speed\"}]}]}' > \"$out\"\n",
    );
    let bin = bins.join("concordance");
    let a = app("claim-late", &format!("\n[concordance]\ncatalog = \"spec\"\nbin = \"{}\"\n", bin.display()));
    a.note("speed", &feature("Listen faster.", "item = \"player.speed\""));
    a.push("A feature");
    let origin = a.work.parent().expect("root").join("origin.git").display().to_string();
    let theirs = bins.join("theirs.git").display().to_string();
    git(&bins, &["clone", "-q", "--bare", &origin, &theirs]);
    let other = other_clone(a.work.parent().expect("root"), "other");
    {
        use edition::{git::Git, ledger::Entry, ledger_store::Store};
        let claim = Entry {
            id: "theirs".into(),
            action: "claim-build".into(),
            platform: Some("ios".into()),
            build: Some("79".into()),
            ..Default::default()
        };
        Store::new(&Git::new(&other), "edition/ledger").append(&theirs, &theirs, &claim).expect("their claim");
    }
    write(&bins, "url", &origin);
    let dry = edition(&a.work, &["deploy", "ios-internal", "main"]);
    assert!(dry.stdout.contains("claim ios build 79"), "{}", dry.all());
    write(&bins, "now", "");
    let ran = edition(&a.work, &["deploy", "ios-internal", "main", "--apply", "--confirm", &dry.receipt()]);
    assert_ne!(ran.code, 0, "{}", ran.all());
    assert!(ran.stderr.contains("ios build 79 was taken since the dry run (the next is 80)"), "{}", ran.stderr);
    assert_eq!(a.uploads(), "", "nothing was built");
}

#[test]
fn a_claim_alone_puts_nothing_on_a_channel() {
    let a = app("claim-only", "");
    write(&a.root, "uploads.txt.fail", "");
    assert_eq!(a.deploy("ios-internal").code, 1);
    let ledger = ledger_text(&a.work);
    let claim = ledger.split("[[entry]]").find(|e| e.contains("claim-build")).expect("the claim");
    assert!(claim.contains("build = \"79\"") && !claim.contains("channel") && !claim.contains("tier"), "{claim}");
    let status = edition(&a.work, &["status"]).stdout;
    let row = status.lines().find(|l| l.trim().starts_with("ios-internal")).expect("a row");
    assert!(row.contains("nothing recorded") && !status.contains("(79)"), "{status}");
    // Nothing went out, so 1.4.0 would still be the first release.
    set_version(&a.work, "1.4.0");
    a.push("1.4.0");
    assert_eq!(edition(&a.work, &["notes"]).code, 0);
    a.refused(&["promote", "ios-internal", "ios-friends"], "the ledger records nothing on ios-internal");
    assert!(!edition(&a.work, &["changelog", "ios-internal"]).stdout.contains("79"));
}

#[test]
fn a_dev_deploy_takes_no_number() {
    let dev = "\n[channels.phone]\ntier = \"dev\"\nkind = \"local\"\ntarget = \"phone\"\nplatform = \"ios\"\nrun = [\"true\", \"{build}\"]\n";
    let a = app("build-dev", dev);
    a.refused(&["deploy", "phone", "main"], "{build} has no value for this deploy; pass --build <label>");
    assert_eq!(edition(&a.work, &["deploy", "phone", "main", "--build", "local", "--apply"]).code, 0);
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert!(a.last().starts_with("build 79"), "{}", a.last());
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
    let why = "changes/video.toml: \"Video books.\" is planned for 1.4.0, and this build is 1.3.1";
    a.refused(&["deploy", "ios-internal", "main"], why);
    a.refused(&["notes", "ios-internal"], why);
    set_version(&a.work, "1.4.0");
    a.push("1.4.0");
    assert_eq!(a.deploy("ios-internal").code, 0);

    // Out in 1.4.0 does not let an earlier version have it.
    set_version(&a.work, "1.3.1");
    a.push("Back to 1.3.1");
    let early = "changes/video.toml: \"Video books.\" is planned for 1.4.0, and this build is 1.3.1";
    a.refused(&["deploy", "ios-friends", "main"], early);

    // Friends get it later: it went out in its own version, so 1.4.1 may carry it.
    a.note("late", &feature("Late work.", "version = \"1.4.0\""));
    set_version(&a.work, "1.4.1");
    a.push("1.4.1, and a feature that missed 1.4.0");
    let out = edition(&a.work, &["deploy", "ios-friends", "main"]);
    assert_eq!(out.code, 1, "{}", out.all());
    assert!(out.stderr.contains("changes/late.toml") && !out.stderr.contains("changes/video.toml"), "{}", out.stderr);
}

#[test]
fn a_fixes_build_may_follow_test_builds_of_the_next_version() {
    let a = app("version-down", "");
    a.note("video", &feature("Video books.", "version = \"1.4.0\""));
    set_version(&a.work, "1.4.0");
    a.push("1.4.0 for testers");
    assert_eq!(a.deploy("ios-internal").code, 0);

    // The version goes back for fixes. With the feature still in it, the build is refused,
    // on the channel that was told about it too.
    a.note("search", &fix("Search keeps your place."));
    set_version(&a.work, "1.3.2");
    a.push("1.3.2, with the feature still in");
    let why = "changes/video.toml: \"Video books.\" is planned for 1.4.0, and this build is 1.3.2";
    a.refused(&["deploy", "ios-internal", "main"], why);
    a.refused(&["deploy", "ios-friends", "main"], why);
    std::fs::remove_file(a.work.join("changes/video.toml")).expect("rm");
    a.push("1.3.2, fixes only");
    for channel in ["ios-internal", "ios-friends"] {
        assert_eq!(a.deploy(channel).code, 0);
        assert_eq!(a.last(), "build 80\nFixed\n• Search keeps your place.");
    }
    let v = edition(&a.work, &["verify", "--online"]);
    assert_eq!(v.code, 0, "{}", v.all());
}

#[test]
fn a_new_minor_version_waits_for_its_feature() {
    let a = app("version-opens", "");
    a.note("search", &fix("Search keeps your place."));
    // Nothing went out before, so there is nothing 1.3.0 could be a patch of.
    set_version(&a.work, "1.3.0");
    a.push("The first release");
    assert_eq!(a.deploy("ios-friends").code, 0);
    a.note("later", &feature("Later.", "version = \"1.5.0\"\nplatforms = [\"android\"]"));
    set_version(&a.work, "1.4.0");
    a.push("1.4.0 with a fix");
    let why = "1.4.0 opens a new version, and changes/ has no new feature planned for it";
    a.refused(&["deploy", "ios-internal", "main"], why);
    set_version(&a.work, "1.4.0-rc.1");
    a.push("A candidate");
    a.refused(&["deploy", "ios-internal", "main"], why);
    set_version(&a.work, "1.4.0");
    a.refused(&["notes", "ios-internal"], why);
    // The version is shared, so a feature on one platform opens it for all.
    a.note("video", &feature("Video books.", "version = \"1.4.0\"\nplatforms = [\"android\"]"));
    std::fs::remove_file(a.work.join("changes/later.toml")).expect("rm");
    a.push("Its feature");
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(a.last(), "build 80\nFixed\n• Search keeps your place.");
    // The next build of 1.4.0 brings a fix alone.
    a.note("covers", &fix("Covers load again."));
    a.push("A fix");
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(a.deploy("play-internal").code, 0);
    // A feature that is out opens nothing more under a new plan.
    a.note("video", &feature("Video books.", "version = \"1.5.0\"\nplatforms = [\"android\"]"));
    set_version(&a.work, "1.5.0");
    a.push("An old feature under a new plan");
    a.refused(&["deploy", "ios-internal", "main"], "1.5.0 opens a new version");
    // Without its feature 1.4.0 is held again, though builds of it went out.
    std::fs::remove_file(a.work.join("changes/video.toml")).expect("rm");
    set_version(&a.work, "1.4.0");
    a.push("1.4.0 without its feature");
    a.refused(&["deploy", "ios-internal", "main"], why);
    a.refused(&["deploy", "ios-friends", "main"], why);
}

const STORE: &str = "\n[channels.review]\ntier = \"prod\"\nkind = \"testflight\"\ntarget = \"review\"\nallow_prerelease = true\nrun = [\"true\"]\n\n[channels.store]\ntier = \"prod\"\nkind = \"app-store\"\ntarget = \"store\"\nrun = [\"true\"]\n";

/// Commits `version` to main, and tags it on its release line.
fn release(a: &App, version: &str) {
    let base = version.split('-').next().expect("a version");
    set_version(&a.work, version);
    a.push(version);
    let line = base.rsplit_once('.').expect("a version").0;
    git(&a.work, &["push", "-q", "-f", "origin", &format!("main:refs/heads/release/{line}")]);
    git(&a.work, &["tag", "-a", &format!("v{version}"), "-m", version]);
    git(&a.work, &["push", "-q", "origin", &format!("v{version}")]);
}

#[test]
fn leaving_out_the_first_build_of_a_version_is_no_way_around() {
    let a = app("skip-zero", STORE);
    release(&a, "1.3.4");
    release(&a, "1.4.0");
    release(&a, "1.4.1");
    assert_eq!(apply(&a.work, &["deploy", "store", "v1.3.4"]).code, 0);
    for v in ["1.4.0", "1.4.1"] {
        a.refused(&["deploy", "store", &format!("v{v}")], &format!("{v} opens a new version"));
    }
    a.note("video", &feature("Video books.", "version = \"1.4.2\""));
    // A candidate that reviewers had with its feature is not the version being out.
    release(&a, "1.4.2-rc.1");
    assert_eq!(apply(&a.work, &["deploy", "review", "v1.4.2-rc.1"]).code, 0);
    std::fs::remove_file(a.work.join("changes/video.toml")).expect("rm");
    release(&a, "1.4.4");
    a.refused(&["deploy", "store", "v1.4.4"], "1.4.4 opens a new version");
    assert_eq!(edition(&a.work, &["deploy", "review", "v1.4.4"]).code, 0);
    a.note("video", &feature("Video books.", "version = \"1.4.2\""));
    release(&a, "1.4.2");
    assert_eq!(apply(&a.work, &["deploy", "store", "v1.4.2"]).code, 0);
    // Its patches bring what they bring.
    std::fs::remove_file(a.work.join("changes/video.toml")).expect("rm");
    release(&a, "1.4.3");
    assert_eq!(apply(&a.work, &["deploy", "store", "v1.4.3"]).code, 0);
    release(&a, "2.0.1");
    a.refused(&["deploy", "store", "v2.0.1"], "2.0.1 opens a new version");
}

#[test]
fn testers_having_a_version_does_not_open_it_for_everyone() {
    let platforms = "\n[channels.app-store]\ntier = \"prod\"\nkind = \"app-store\"\ntarget = \"a\"\nplatform = \"ios\"\nrun = [\"true\"]\n\n[channels.play]\ntier = \"prod\"\nkind = \"app-store\"\ntarget = \"p\"\nplatform = \"android\"\nrun = [\"true\"]\n";
    let a = app("testers-first", platforms);
    let goes = |channel: &str, r: &str| {
        let out = apply(&a.work, &["deploy", channel, r]);
        assert_eq!(out.code, 0, "{channel} {r}: {}", out.all());
    };
    release(&a, "1.3.4");
    goes("app-store", "v1.3.4");
    goes("play", "v1.3.4");
    a.note("video", &feature("Video books.", "version = \"1.4.0\""));
    release(&a, "1.4.0");
    goes("ios-internal", "main");
    // The feature is put off: what testers had, or the other platform, opens nothing here.
    std::fs::remove_file(a.work.join("changes/video.toml")).expect("rm");
    release(&a, "1.4.1");
    a.refused(&["deploy", "app-store", "v1.4.1"], "1.4.1 opens a new version");
    let head = git(&a.work, &["rev-parse", "HEAD"]);
    goes("play", "v1.4.0");
    had(&a, "play", "prod", "1.4.1", &head);
    a.refused(&["deploy", "app-store", "v1.4.1"], "1.4.1 opens a new version");
    // Testers are past it.
    assert_eq!(edition(&a.work, &["deploy", "ios-friends", "main"]).code, 0);
    // 1.4.0 never reached the store, so its feature may come with a later patch.
    a.note("video", &feature("Video books.", "version = \"1.4.0\""));
    release(&a, "1.4.2");
    goes("app-store", "v1.4.2");
    std::fs::remove_file(a.work.join("changes/video.toml")).expect("rm");
    release(&a, "1.4.3");
    goes("app-store", "v1.4.3");
    // Android's feature is no reason for a new version on iOS, except for testers, who get main.
    a.note("widget", &feature("A widget.", "version = \"1.5.0\"\nplatforms = [\"android\"]"));
    release(&a, "1.5.0");
    a.refused(&["deploy", "app-store", "v1.5.0"], "1.5.0 opens a new version");
    goes("ios-internal", "main");
    goes("play", "v1.5.0");
    // When it comes to iOS it is new there, though Android had it.
    a.note("widget", &feature("A widget.", "version = \"1.6.0\""));
    release(&a, "1.6.0");
    goes("app-store", "v1.6.0");
}

#[test]
fn each_platform_has_its_own_first_release() {
    let a = app("first-android", "");
    assert_eq!(a.deploy("ios-internal").code, 0);
    set_version(&a.work, "1.4.0");
    a.push("1.4.0");
    assert_eq!(edition(&a.work, &["deploy", "play-internal", "main"]).code, 0);
    a.refused(&["deploy", "ios-internal", "main"], "1.4.0 opens a new version");
}

#[test]
fn a_feature_whose_version_was_never_out_comes_with_the_next_patch() {
    let a = app("never-out", STORE);
    release(&a, "1.3.4");
    assert_eq!(apply(&a.work, &["deploy", "store", "v1.3.4"]).code, 0);
    a.note("video", &feature("Video books.", "version = \"1.4.0\""));
    release(&a, "1.4.1");
    assert_eq!(apply(&a.work, &["deploy", "store", "v1.4.1"]).code, 0);
    // One that missed a version people have is planned again.
    a.note("late", &feature("Late.", "version = \"1.4.0\""));
    release(&a, "1.4.2");
    a.refused(&["deploy", "store", "v1.4.2"], "is planned for 1.4.0, and this build is 1.4.2");
}

#[test]
fn what_people_had_before_the_ledger_is_named() {
    let a = app("before-ledger", STORE);
    for v in ["1.2.9", "1.3.0", "1.3.5", "1.4.0"] {
        release(&a, v);
    }
    assert_eq!(apply(&a.work, &["deploy", "store", "v1.2.9"]).code, 0);
    for v in ["v1.3.5", "v1.3.0"] {
        a.refused(&["deploy", "store", v], "opens a new version");
    }
    a.refused(&["deploy", "store", "v1.3.5"], "set `released` under [lines]");
    let cfg = std::fs::read_to_string(a.work.join("edition.toml")).expect("config");
    write(&a.work, "edition.toml", &cfg.replace("[lines]\n", "[lines]\nreleased = \"1.3.4\"\n"));
    a.push("Say what people had");
    for v in ["v1.3.5", "v1.3.0"] {
        let out = edition(&a.work, &["deploy", "store", v]);
        assert_eq!(out.code, 0, "{v}: {}", out.all());
    }
    a.refused(&["deploy", "store", "v1.4.0"], "1.4.0 opens a new version");
}

#[test]
fn a_release_can_be_put_back() {
    let a = app("put-back", STORE);
    for v in ["1.2.0", "1.3.4", "1.4.0"] {
        release(&a, v);
    }
    a.note("video", &feature("Video books.", "version = \"1.5.0\""));
    release(&a, "1.5.0-rc.1");
    release(&a, "1.5.0");
    assert_eq!(apply(&a.work, &["deploy", "store", "v1.3.4"]).code, 0);
    assert_eq!(apply(&a.work, &["deploy", "review", "v1.5.0-rc.1"]).code, 0);
    // A candidate of a later version does not make 1.4.0 an old release, a final one does.
    for channel in ["review", "store"] {
        a.refused(&["deploy", channel, "v1.4.0"], "1.4.0 opens a new version");
        // What a promote puts there counts like a deploy.
        let to = if channel == "review" { ["deploy", "review", "v1.5.0"] } else { ["promote", "review", "store"] };
        assert_eq!(apply(&a.work, &to).code, 0);
        for old in ["v1.4.0", "v1.2.0"] {
            let out = edition(&a.work, &["deploy", channel, old]);
            assert_eq!(out.code, 0, "{channel} {old}: {}", out.all());
        }
    }
}

/// Puts a deploy of `commit` on the ledger that no rule has seen.
fn had(a: &App, channel: &str, tier: &str, version: &str, commit: &str) {
    use edition::{git::Git, ledger::Entry, ledger_store::Store};
    let url = a.work.parent().expect("root").join("origin.git").display().to_string();
    let e = Entry {
        id: format!("{channel} {version} {commit}"),
        action: "deploy".into(),
        result: "ok".into(),
        channel: Some(channel.into()),
        tier: Some(tier.into()),
        version: Some(version.into()),
        commit: commit.into(),
        ..Default::default()
    };
    Store::new(&Git::new(&a.work), "edition/ledger").append(&url, &url, &e).expect("append");
}

#[test]
fn a_commit_that_is_out_may_go_where_it_is_no_news() {
    let a = app("same-commit", STORE);
    release(&a, "1.4.0");
    let head = git(&a.work, &["rev-parse", "HEAD"]);
    had(&a, "ios-internal", "staging", "1.3.1", &"a".repeat(40));
    had(&a, "ios-internal", "staging", "1.4.0", &"b".repeat(40));
    let why = "1.4.0 opens a new version";
    a.refused(&["deploy", "ios-internal", "main"], why);
    had(&a, "ios-internal", "staging", "1.4.0", &head);
    for channel in ["ios-internal", "ios-friends"] {
        let out = edition(&a.work, &["deploy", channel, "main"]);
        assert_eq!(out.code, 0, "{channel}: {}", out.all());
    }
    // Testers having had it from before the rule does not open the store to it.
    a.refused(&["promote", "ios-internal", "store"], why);
    a.refused(&["deploy", "store", "v1.4.0"], why);
    had(&a, "review", "prod", "1.4.0", &head);
    assert_eq!(edition(&a.work, &["deploy", "store", "v1.4.0"]).code, 0);
}

#[test]
fn an_app_that_joins_says_what_people_had() {
    for (name, released, code) in [("joins-new", "", 0), ("joins-old", "released = \"1.2.1\"\n", 1)] {
        let a = app(name, "");
        let cfg = std::fs::read_to_string(a.work.join("edition.toml")).expect("config");
        write(&a.work, "edition.toml", &cfg.replace("[lines]\n", &format!("[lines]\n{released}")));
        set_version(&a.work, "1.3.0");
        a.push("1.3.0");
        let out = edition(&a.work, &["deploy", "ios-internal", "main"]);
        assert_eq!(out.code, code, "{name}: {}", out.all());
        assert_eq!(out.stderr.contains("1.3.0 counts as a first release"), code == 0, "{}", out.stderr);
        set_version(&a.work, "1.2.2");
        a.push("1.2.2");
        assert_eq!(a.deploy("ios-internal").code, 0);
        set_version(&a.work, "1.3.0");
        a.push("1.3.0 again");
        a.refused(&["deploy", "ios-internal", "main"], "1.3.0 opens a new version");
    }
}

#[test]
fn main_under_its_suffix_opens_nothing_yet() {
    let cfg = BASE_CONFIG.replacen("product = \"lib\"", "product = \"lib\"\nnotes = \"changes\"", 1);
    let (_r, work) = project("version-suffix", &cfg, "0.6.1-dev");
    assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0);
    set_version(&work, "0.7.0-dev");
    commit_all(&work, "Next");
    git(&work, &["push", "-q", "origin", "main"]);
    assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0);
    // And its builds are not 0.7.0 being out.
    line_with_version(&work, "0.7", "0.7.0");
    git(&work, &["tag", "-a", "v0.7.0", "-m", "0.7.0", "origin/release/0.7"]);
    git(&work, &["push", "-q", "origin", "v0.7.0"]);
    // Only builds under the suffix went out, so this is still the first release.
    assert_eq!(edition(&work, &["deploy", "store-review", "v0.7.0"]).code, 0);
    line_with_version(&work, "0.6", "0.6.1");
    git(&work, &["tag", "-a", "v0.6.1", "-m", "0.6.1", "origin/release/0.6"]);
    git(&work, &["push", "-q", "origin", "v0.6.1"]);
    assert_eq!(apply(&work, &["deploy", "store-review", "v0.6.1"]).code, 0);
    let out = edition(&work, &["deploy", "store-review", "v0.7.0"]);
    assert!(out.code == 1 && out.stderr.contains("0.7.0 opens a new version"), "{}", out.all());
    // A tag goes by its own version, so one frozen on a commit with the suffix is held as well.
    set_version(&work, "0.8.0-dev");
    let head = commit_all(&work, "Shipped under its suffix");
    git(&work, &["push", "-q", "origin", "main", "main:refs/heads/release/0.8"]);
    git(&work, &["tag", "-a", "v0.8.0", "-m", "0.8.0"]);
    git(&work, &["push", "-q", "origin", "v0.8.0"]);
    let pin = format!("{cfg}\n[verify.frozen_tags.\"v0.8.0\"]\ncommit = \"{head}\"\nversion = \"0.8.0-dev\"\n");
    write(&work, "edition.toml", &pin);
    let out = edition(&work, &["deploy", "store-review", "v0.8.0"]);
    assert!(out.code == 1 && out.stderr.contains("0.8.0 opens a new version"), "{}", out.all());
    // Nor is there a way to a prod channel for the version under its suffix itself.
    git(&work, &["tag", "-a", "v0.9.0-dev", "-m", "Under its suffix"]);
    git(&work, &["push", "-q", "origin", "v0.9.0-dev"]);
    let out = edition(&work, &["deploy", "store-review", "v0.9.0-dev"]);
    assert!(out.code == 1 && out.stderr.contains("prod takes only a release tag"), "{}", out.all());
    write(&work, "edition.toml", &cfg);
    set_version(&work, "0.9.0-dev");
    commit_all(&work, "Next again");
    git(&work, &["push", "-q", "origin", "main"]);
    git(&work, &["tag", "-f", "-a", "v0.9.0-dev", "-m", "Under its suffix"]);
    assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0);
    let out = edition(&work, &["promote", "staging-home", "store-review"]);
    assert!(out.code == 1 && out.stderr.contains("carries no release tag"), "{}", out.all());
    // The check of a pull request does not ask main for the feature of a version it only heads for.
    let out = edition(&work, &["notes"]);
    assert_eq!(out.code, 0, "{}", out.all());
}

#[test]
fn a_feature_that_is_out_is_held_to_its_plan_as_it_is_now() {
    let a = app("feature-replan", "");
    let set = |version: &str, note: &str| {
        a.note("video", note);
        set_version(&a.work, version);
        a.push(version);
    };
    set("1.9.0", &feature("Video books.", "version = \"1.9.0\""));
    assert_eq!(a.deploy("ios-internal").code, 0);
    // Put off, or its file taken for a later feature: no build before that has it.
    set("1.9.1", &feature("Video books.", "version = \"1.10.0\""));
    let why = "is planned for 1.10.0, and this build is 1.9.1";
    a.refused(&["deploy", "ios-internal", "main"], why);
    a.refused(&["deploy", "ios-friends", "main"], why);
    // Calling it something else does not get it into an earlier version.
    for kind in ["better", "fix"] {
        set("1.8.1", &format!("kind = \"{kind}\"\nnote = \"Video books.\"\n"));
        let why = "went out as a feature of 1.9.0, and this build is 1.8.1";
        a.refused(&["deploy", "ios-internal", "main"], why);
        a.refused(&["deploy", "ios-friends", "main"], why);
    }
}

#[test]
fn a_dev_entry_is_no_release() {
    use edition::{git::Git, ledger::Entry, ledger_store::Store};
    let a = app("feature-dev", "");
    a.note("video", &feature("Video books.", "version = \"1.3.0\""));
    a.push("A feature that missed 1.3.0");
    let url = a.work.parent().expect("root").join("origin.git").display().to_string();
    let git = Git::new(&a.work);
    let told = |tier: &str| Entry {
        id: tier.into(),
        action: "deploy".into(),
        result: "ok".into(),
        channel: Some("elsewhere".into()),
        tier: Some(tier.into()),
        version: Some("1.3.0".into()),
        notes: vec!["feature video: Video books.".into()],
        ..Default::default()
    };
    let add = |tier: &str| Store::new(&git, "edition/ledger").append(&url, &url, &told(tier)).expect("append");
    add("dev");
    a.refused(&["deploy", "ios-internal", "main"], "is planned for 1.3.0, and this build is 1.3.1");
    add("staging");
    assert_eq!(edition(&a.work, &["deploy", "ios-internal", "main"]).code, 0);
}

#[test]
fn a_change_brings_a_note_or_says_why_not() {
    let a = app("noted", "");
    let missing = "this change brings no new note in changes/";
    let head = || git(&a.work, &["rev-parse", "HEAD"]);
    let commit = |msg: &str| git(&a.work, &["commit", "-q", "--allow-empty", "-m", msg]);
    let base = head();
    for silent in [
        "",
        "Note: none",
        "Note: nonesuch thing",
        "Note: none-such thing",
        "Note: none, ",
        "A Note: none, x",
        "Note: none such thing",
        "Note: none, WHY",
    ] {
        commit(&format!("Tidy up\n\n{silent}"));
        a.refused(&["noted", &base], missing);
    }
    for said in [
        "Note: none, only names",
        "Note: none - only names",
        "note: None \u{2014} only names\n\nCo-Authored-By: x <x@example.com>",
    ] {
        commit(&format!("Tidy up\n\n{said}"));
        let out = edition(&a.work, &["noted", &base]);
        assert_eq!((out.code, out.stdout.trim()), (0, "no note: only names"), "{said}: {}", out.all());
    }
    // The last commit speaks for the change, a merge of the base does not.
    commit("More");
    a.refused(&["noted", &base], missing);
    git(&a.work, &["checkout", "-q", "-b", "theirs", &base]);
    a.note("theirs", &fix("Theirs."));
    commit_all(&a.work, "Theirs\n\nNote: none, theirs");
    git(&a.work, &["checkout", "-q", "main"]);
    git(&a.work, &["merge", "-q", "--no-ff", "-m", "Merge\n\nNote: none, a merge", "theirs"]);
    a.refused(&["noted", "theirs"], missing);
    // What the base got since this change left it is not this change's.
    git(&a.work, &["checkout", "-q", "-b", "mine", &base]);
    commit("Mine");
    a.refused(&["noted", "theirs"], missing);
    git(&a.work, &["checkout", "-q", "main"]);

    let base = head();
    write(&a.work, "changes/deeper/x.toml", &fix("Deeper."));
    write(&a.work, "changes/README.md", "x");
    commit_all(&a.work, "No notes");
    a.refused(&["noted", &base], missing);
    a.note("bad", "kind = \"fix\"\n");
    commit_all(&a.work, "A bad one");
    a.refused(&["noted", &base], "changes/bad.toml: ");
    a.note("bad", &fix("Search keeps your place."));
    commit_all(&a.work, "A good one");
    assert_eq!(edition(&a.work, &["noted", &base]).stdout.trim(), "this change brings changes/bad.toml");

    // Another name, other words, or a note taken out: none is a new note.
    let base = head();
    git(&a.work, &["mv", "changes/bad.toml", "changes/search.toml"]);
    commit("Rename");
    a.refused(&["noted", &base], missing);
    a.note("search", &fix("Search holds your place."));
    commit_all(&a.work, "Reword");
    let base = git(&a.work, &["rev-parse", "HEAD~1"]);
    a.refused(&["noted", &base], missing);
    std::fs::remove_file(a.work.join("changes/search.toml")).expect("rm");
    commit_all(&a.work, "Take it out");
    a.refused(&["noted", "HEAD~1"], missing);
}

#[test]
fn versions_are_compared_as_numbers() {
    let a = app("feature-order", "");
    a.note("video", &feature("Video books.", "version = \"1.9.9\""));
    set_version(&a.work, "1.9.9");
    a.push("1.9.9");
    assert_eq!(a.deploy("ios-internal").code, 0);
    // The words of a feature that is out may be polished for the channels still to come.
    a.note("video", &feature("Watch video books.", "version = \"1.9.9\""));
    set_version(&a.work, "1.9.10");
    a.push("1.9.10");
    assert_eq!(a.deploy("ios-friends").code, 0);
    assert_eq!(a.last(), "build 80\nNew\n• Watch video books.");
}

#[test]
fn a_ledger_line_that_is_no_note_stops_nothing() {
    use edition::{git::Git, ledger::Entry, ledger_store::Store};
    let a = app("notes-odd", "");
    a.note("search", &fix("Search keeps your place."));
    a.push("A fix");
    let url = a.work.parent().expect("root").join("origin.git").display().to_string();
    let odd = Entry {
        id: "odd".into(),
        action: "deploy".into(),
        result: "ok".into(),
        channel: Some("ios-internal".into()),
        notes: vec!["something else".into()],
        ..Default::default()
    };
    Store::new(&Git::new(&a.work), "edition/ledger").append(&url, &url, &odd).expect("append");
    for args in [["notes", "ios-internal"], ["changelog", "ios-internal"]] {
        let out = edition(&a.work, &args);
        assert!(out.code == 0 && out.stderr.contains("\"something else\" is not a note; left out"), "{}", out.all());
    }
    assert_eq!(a.deploy("ios-internal").code, 0);
}

#[test]
fn concordance_says_which_version_a_feature_is_planned_for() {
    let bins = tmp("feature-item-bin");
    executable(
        &bins,
        "concordance",
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --out) shift; out=\"$1\";; esac; shift; done\nprintf '%s' '{\"releases\":[{\"id\":\"1.3.1\",\"state\":\"planned\",\"carries\":[{\"id\":\"player.speed\"}]},{\"id\":\"1.4.0\",\"state\":\"idea\",\"carries\":[{\"id\":\"player.video\"}]}]}' > \"$out\"\n",
    );
    let bin = bins.join("concordance");
    let catalog = format!("{STORE}\n[concordance]\ncatalog = \"spec\"\nbin = \"{}\"\n", bin.display());
    let a = app("feature-item", &catalog);
    a.note("speed", &feature("Listen faster.", "item = \"player.speed\""));
    a.push("Planned for now");
    assert_eq!(a.deploy("ios-internal").code, 0);
    a.note("video", &feature("Video books.", "item = \"player.video\""));
    a.note("lost", &feature("Nobody planned this.", "item = \"player.lost\""));
    a.push("Not for now");
    a.refused(&["deploy", "ios-internal", "main"], "is planned for 1.4.0 (player.video, per Concordance)");
    a.refused(&["deploy", "ios-internal", "main"], "is planned in no Concordance release (player.lost)");
    std::fs::remove_file(a.work.join("changes/video.toml")).expect("rm");
    std::fs::remove_file(a.work.join("changes/lost.toml")).expect("rm");
    set_version(&a.work, "1.3.2");
    a.push("A patch");
    // Concordance moves on: it lists only the latest releases, so a feature that is out may
    // be in none. One it has moved to a later release is held back again.
    let list = |releases: &str| {
        let script = std::fs::read_to_string(&bin).expect("script");
        let from = script.find("'{").expect("json");
        write(&bins, "concordance", &format!("{}'{{\"releases\":[{releases}]}}' > \"$out\"\n", &script[..from]));
    };
    let answers = std::fs::read_to_string(&bin).expect("script");
    list("");
    assert_eq!(edition(&a.work, &["deploy", "ios-friends", "main"]).code, 0);
    // One it cannot be asked about is as it was when it went out; a new one waits.
    write(&bins, "concordance", "#!/bin/sh\nexit 1\n");
    let blind = edition(&a.work, &["deploy", "ios-friends", "main"]);
    assert!(blind.code == 0 && blind.stderr.contains("were not checked against Concordance"), "{}", blind.all());
    // Testers have it; Android and the store are not given it unasked.
    a.refused(&["deploy", "play-internal", "main"], "refused: concordance track failed");
    release(&a, "1.3.3");
    a.refused(&["deploy", "store", "v1.3.3"], "refused: concordance track failed");
    // Another platform's new feature is not this build's matter.
    let item = "item = \"player.video\"\nplatforms = [\"android\"]";
    a.note("video", &feature("Video books.", item));
    a.push("A new one for Android");
    assert_eq!(edition(&a.work, &["deploy", "ios-friends", "main"]).code, 0);
    a.refused(&["deploy", "play-internal", "main"], "refused: concordance track failed");
    set_version(&a.work, "1.4.0");
    a.push("A new version");
    a.refused(&["deploy", "ios-friends", "main"], "refused: concordance track failed");
    std::fs::remove_file(a.work.join("changes/video.toml")).expect("rm");
    set_version(&a.work, "1.3.4");
    a.push("Without it");
    write(&bins, "concordance", &answers);
    list("{\"id\":\"1.4.0\",\"state\":\"idea\",\"carries\":[{\"id\":\"player.speed\"}]}");
    a.refused(&["deploy", "ios-friends", "main"], "is planned for 1.4.0 (player.speed, per Concordance)");
}

#[test]
fn a_note_has_one_shape() {
    let a = app("notes-shape", "");
    for (name, text, why) in [
        ("extra", "kind = \"fix\"\nnote = \"x\"\ntitle = \"y\"\n".to_string(), "unknown field `title`"),
        ("kind", "kind = \"chore\"\nnote = \"x\"\n".into(), "unknown variant `chore`"),
        ("empty", fix(""), "one line of text"),
        ("lines", fix("a\\nb"), "one line of text"),
        ("block", "kind = \"fix\"\nnote = \"\"\"\na\nb\"\"\"\n".into(), "one line of text"),
        ("separator", fix("a\u{2028}New"), "no invisible characters"),
        ("secret", fix("See https://me:pw@example.com/x"), "a link with a login or a query"),
        ("reordered", fix("a\u{202e}b"), "no invisible characters"),
        ("big", format!("{}# {}\n", fix("x"), "y".repeat(4096)), "is over 4096 bytes"),
        ("long", fix(&"é".repeat(301)), "over 300 characters"),
        ("wide", fix(&"\u{1f600}".repeat(151)), "over 300 characters"),
        ("planned-fix", format!("{}version = \"1.3.1\"\n", fix("x")), "takes no `item` or `version`"),
        ("unplanned", feature("x", ""), "names its plan with one of"),
        ("both", feature("x", "item = \"a\"\nversion = \"1.3.1\""), "names its plan with one of"),
        ("no-catalog", feature("x", "item = \"a\""), "needs [concordance]"),
        ("platform", format!("{}platforms = [\"tv\"]\n", fix("x")), "names tv, which is not in [platforms]"),
        ("Upper", fix("x"), "is not a note"),
        ("deeper/x", fix("x"), "is not a note"),
    ] {
        a.note(name, &text);
        a.push(name);
        a.refused(&["notes", "ios-internal"], why);
        a.refused(&["deploy", "ios-internal", "main"], &format!("changes/{name}.toml"));
        let v = edition(&a.work, &["verify"]);
        assert!(v.code == 1 && v.stdout.contains(&format!("ERROR changes/{name}.toml")), "{}", v.stdout);
        std::fs::remove_file(a.work.join(format!("changes/{name}.toml"))).expect("rm");
    }
    // Each file is judged by its own text, whatever the size of the one before it.
    a.note("big", &format!("{}# {}\n", fix("x"), "y".repeat(20_000)));
    a.note("next", "kind = \"chore\"\nnote = \"x\"\n");
    a.push("A big one first");
    a.refused(&["notes", "ios-internal"], "changes/next.toml: TOML parse error");
    a.refused(&["notes", "ios-internal"], "changes/big.toml is over 4096 bytes");
    std::fs::remove_file(a.work.join("changes/big.toml")).expect("rm");
    std::fs::remove_file(a.work.join("changes/next.toml")).expect("rm");
    write(&a.work, "changes/README.md", "x");
    a.push("Not a note");
    a.refused(&["notes", "ios-internal"], "changes/README.md is not a note");
    std::fs::remove_file(a.work.join("changes/README.md")).expect("rm");
    std::fs::write(a.work.join("changes/latin.toml"), b"kind = \"fix\"\nnote = \"caf\xe9\"\n").expect("write");
    a.push("Not UTF-8");
    a.refused(&["notes", "ios-internal"], "changes/latin.toml is not UTF-8 text");
    // The longest note, and an emoji that needs a joiner.
    write(&a.work, "changes/latin.toml", &fix(&format!("{}\u{1f469}\u{200d}\u{1f4bb}", "é".repeat(295))));
    a.push("Fine");
    assert_eq!(edition(&a.work, &["notes", "ios-internal"]).code, 0);
}

#[test]
fn what_a_channel_was_told_comes_from_the_ledger_alone() {
    let a = app("notes-ledger", "");
    a.note("search", &fix("Search keeps *your* <b>place</b>."));
    a.note("tv", "kind = \"fix\"\nnote = \"Android only.\"\nplatforms = [\"android\"]\n");
    a.push("Two fixes");
    assert_eq!(a.deploy("ios-internal").code, 0);
    let first = git(&a.work, &["rev-parse", "HEAD"]);

    // A clone that never had the shipped commit still knows what is new.
    let url = format!("file://{}", a.work.parent().expect("root").join("origin.git").display());
    let after = |msg: &str| {
        a.push(msg);
        let dir = tmp(&format!("notes-ledger-{}", msg.replace(' ', "-")));
        git(&dir, &["clone", "-q", "--depth", "1", &url, "shallow"]);
        dir.join("shallow")
    };
    a.note("covers", &fix("Covers load again."));
    let shallow = after("one more");
    assert_eq!(edition(&shallow, &["status", "--online"]).code, 0);
    let log = edition(&shallow, &["changelog", "ios-internal"]);
    assert!(log.stdout.contains("- Search keeps \\*your\\* \\<b\\>place\\</b\\>."), "{}", log.all());
    assert_eq!(edition(&shallow, &["notes", "ios-internal"]).stdout.trim(), "Fixed\n• Covers load again.");
    assert!(!edition(&shallow, &["notes", "ios-internal"]).all().contains(&first[..10]));

    // Other words in a file that is out are refused while a pull request can change that.
    // A build of such a commit goes ahead, says so, and does not tell the channel twice.
    a.note("search", &fix("Search holds your place."));
    a.push("Reword");
    a.refused(&["notes", "ios-internal"], "was already told \"Search keeps");
    // Without a channel it asks for all of them, and one that was told is enough.
    a.refused(&["notes"], "ios-internal was already told \"Search keeps");
    let dry = edition(&a.work, &["deploy", "ios-internal", "main"]);
    assert!(dry.stdout.contains("will not be told the new words; rename the file"), "{}", dry.all());
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert_eq!(a.last(), "build 80\nFixed\n• Covers load again.");
    // A channel that was not told gets the words as they are now.
    assert!(edition(&a.work, &["notes", "play-internal"]).stdout.contains("Search holds your place."));

    // A note opened to another platform later is new there.
    a.note("tv", "kind = \"fix\"\nnote = \"Android only.\"\n");
    a.push("For everyone");
    assert!(edition(&a.work, &["notes", "ios-internal"]).stdout.contains("Android only."));
}

#[test]
fn a_platform_that_was_renamed_does_not_spoil_the_notes_that_are_out() {
    let a = app("notes-renamed", "");
    a.note("widget", "kind = \"fix\"\nnote = \"The widget fits.\"\nplatforms = [\"android\"]\n");
    a.push("For Android");
    assert_eq!(a.deploy("play-internal").code, 0);
    let cfg = std::fs::read_to_string(a.work.join("edition.toml")).expect("config");
    write(
        &a.work,
        "edition.toml",
        &cfg.replace("[platforms.android]", "[platforms.droid]").replace("\"android\"", "\"droid\""),
    );
    a.push("Rename the platform");
    for channel in ["play-internal", "ios-internal"] {
        let out = edition(&a.work, &["notes", channel]);
        assert_eq!((out.code, out.stdout.trim()), (0, "No changes to note in this build."), "{}", out.all());
    }
    let v = edition(&a.work, &["verify"]);
    assert!(v.stdout.contains("1 release note(s) on main are well formed"), "{}", v.stdout);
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
    // What was left out comes with the next build.
    assert_eq!(a.deploy("play-internal").code, 0);
    assert!(a.last().starts_with("build 2\nFixed\n• 05 ") && a.last().contains("• 09 "), "{}", a.last());
    assert!(!a.last().contains("• 04 "), "{}", a.last());
    // A store may count an emoji as two.
    for i in 0..4 {
        a.note(&format!("e{i}"), &fix(&"\u{1f600}".repeat(100)));
    }
    a.push("Emoji");
    let text = edition(&a.work, &["notes", "play-internal"]).stdout;
    assert!(text.trim_end().ends_with("And 4 more.") && text.trim_end().encode_utf16().count() <= 500, "{text}");
    assert_eq!(a.deploy("ios-internal").code, 0);
    assert!(a.last().contains("• 11 "), "TestFlight has room for all: {}", a.last());
}

#[test]
fn main_may_carry_a_plain_version_when_the_app_says_so() {
    let a = app("plain-main", "");
    set_version(&a.work, "1.3.0");
    a.push("1.3.0");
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
        "[channels.r]\ntier = \"staging\"\nkind = \"registry\"\ntarget = \"t\"\nrun = [\"true\"]\nenv = { N = \"{notes}\" }\n";
    for (i, (cfg, why)) in [
        (format!("{base}{registry}"), "{notes} needs `notes`"),
        (
            format!("{base}notes = \"n\"\n{}", registry.replace("[\"true\"]", "[\"ssh\", \"{notes}\"]")),
            "it goes in `env`, never in a command",
        ),
        (
            format!("{base}notes = \"n\"\n{}", registry.replace("\"registry\"", "\"play\"")),
            "channel r: no kind `play`; it is one of local, home, service, testflight, play-testing,",
        ),
        (
            format!("{base}notes = \"n\"\n{}", registry.replace("\"registry\"", "\"local\"")),
            "channel r: kind `local` is for the dev tier",
        ),
        (format!("{base}notes = \"../x\"\n"), "inside the repository"),
        (format!("{base}[lines]\nreleased = \"1.2\"\n"), "lines.released is a release version"),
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
