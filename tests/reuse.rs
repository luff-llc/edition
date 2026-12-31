//! The reuse rules for verified results (src/results.rs), one scenario each.

mod common;
use common::*;
use std::path::Path;

/// `[release] check` appends a line to `count` outside the repository, so the source
/// tree is the same each time and the count says how often the command really ran.
fn counted(root: &Path, extra: &str) -> String {
    let count = root.join("count");
    format!(
        "{BASE_CONFIG}\n[release]\ncheck = [\"sh\", \"-c\", \"echo ran >> {}; sleep $(cat {} 2>/dev/null || echo 0); exit $(cat {} 2>/dev/null || echo 0)\"]\n{extra}",
        count.display(),
        root.join("pause").display(),
        root.join("fail").display()
    )
}

fn runs(root: &Path) -> usize {
    std::fs::read_to_string(root.join("count")).map(|t| t.lines().count()).unwrap_or(0)
}

fn configured(name: &str, extra: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let (root, work) = project(name, BASE_CONFIG, "0.6.0-dev");
    write(&work, "edition.toml", &counted(&root, extra));
    commit_all(&work, "Count runs");
    git(&work, &["push", "-q", "origin", "main"]);
    (root, work)
}

#[test]
fn an_equivalent_check_reuses_the_passing_result_and_fresh_runs_again() {
    let (root, work) = configured("reuse-same", "");
    let first = edition(&work, &["check"]);
    assert_eq!(first.code, 0, "{}", first.all());
    let again = edition(&work, &["check"]);
    assert_eq!(again.code, 0, "{}", again.all());
    assert!(again.stderr.contains("reused the passing result"), "{}", again.stderr);
    assert!(again.stderr.contains("by test-agent"), "{}", again.stderr);
    assert_eq!(runs(&root), 1);

    // Another checkout of the same commit on this machine shares the result.
    let other = other_clone(&root, "other");
    let shared = edition(&other, &["check"]);
    assert_eq!(shared.code, 0, "{}", shared.all());
    assert!(shared.stderr.contains("reused"), "{}", shared.stderr);
    assert_eq!(runs(&root), 1);

    let fresh = edition(&work, &["check", "--fresh"]);
    assert_eq!(fresh.code, 0, "{}", fresh.all());
    assert_eq!(runs(&root), 2);
}

#[test]
fn a_failure_is_recorded_and_never_reused() {
    let (root, work) = configured("reuse-fail", "");
    std::fs::write(root.join("fail"), "1").expect("fail");
    assert_eq!(edition(&work, &["check"]).code, 1);
    std::fs::remove_file(root.join("fail")).expect("pass");
    let second = edition(&work, &["check"]);
    assert_eq!(second.code, 0, "{}", second.all());
    assert!(second.stderr.contains("not reusable: it did not pass"), "{}", second.stderr);
    assert_eq!(runs(&root), 2);
}

#[test]
fn draft_changes_untracked_files_and_declared_inputs_are_part_of_the_source() {
    let (root, work) = configured("reuse-draft", "\n[reuse]\ninputs = [\"review.txt\"]\n");
    write(&work, "review.txt", "generated 1\n");
    let argv = ["reuse", "--", "sh", "-c", &format!("echo ran >> {}", root.join("count").display())];
    assert_eq!(edition(&work, &argv).code, 0);
    assert_eq!(edition(&work, &argv).code, 0);
    assert_eq!(runs(&root), 1, "same source, one run");

    write(&work, "Cargo.toml", "[package]\nname = \"lib\"\nversion = \"0.6.0-dev\"\n# draft\n");
    let draft = edition(&work, &argv);
    assert!(draft.stderr.contains("source files"), "{}", draft.stderr);
    assert_eq!(runs(&root), 2, "a draft change is a different source");

    write(&work, "notes.md", "untracked\n");
    assert_eq!(edition(&work, &argv).code, 0);
    assert_eq!(runs(&root), 3, "an untracked file git does not ignore is part of the source");

    write(&work, "review.txt", "generated 2\n");
    assert_eq!(edition(&work, &argv).code, 0);
    assert_eq!(runs(&root), 4, "a declared ignored input is part of the source");

    // Back to an earlier source: its result answers again.
    write(&work, "review.txt", "generated 1\n");
    std::fs::remove_file(work.join("notes.md")).expect("rm");
    git(&work, &["checkout", "--", "Cargo.toml"]);
    let back = edition(&work, &argv);
    assert!(back.stderr.contains("reused"), "{}", back.stderr);
    assert_eq!(runs(&root), 4);

    std::fs::remove_file(work.join("review.txt")).expect("rm");
    let missing = edition(&work, &argv);
    assert_eq!(missing.code, 0, "{}", missing.all());
    assert!(missing.stderr.contains("a declared input is missing"), "{}", missing.stderr);
    assert_eq!(runs(&root), 5, "no key: it runs and nothing is reused");
}

#[test]
fn toolchain_platform_and_declared_environment_are_part_of_the_key() {
    let (root, work) = configured(
        "reuse-tools",
        "\n[reuse]\ntoolchain = [[\"cat\", \"../toolchain\"]]\nplatform = [[\"cat\", \"../platform\"]]\nenv = [\"FLAVOR\"]\n",
    );
    std::fs::write(root.join("toolchain"), "tool 1.0\n").expect("tool");
    std::fs::write(root.join("platform"), "os 14\n").expect("platform");
    assert_eq!(edition(&work, &["check"]).code, 0);
    assert!(edition(&work, &["check"]).stderr.contains("reused"));

    std::fs::write(root.join("toolchain"), "tool 1.1\n").expect("tool");
    let tool = edition(&work, &["check"]);
    assert!(tool.stderr.contains("toolchain (cat ../toolchain: tool 1.0"), "{}", tool.stderr);
    assert_eq!(runs(&root), 2);

    std::fs::write(root.join("platform"), "os 15\n").expect("platform");
    let platform = edition(&work, &["check"]);
    assert!(platform.stderr.contains("platform (cat ../platform"), "{}", platform.stderr);
    assert_eq!(runs(&root), 3);

    let env = edition_env(&work, &["check"], &[("FLAVOR", "secret-value")]);
    assert!(env.stderr.contains("environment (FLAVOR: unset then"), "{}", env.stderr);
    assert!(!env.all().contains("secret-value"));
    assert_eq!(runs(&root), 4);

    std::fs::remove_file(root.join("toolchain")).expect("rm");
    let broken = edition(&work, &["check"]);
    assert!(broken.stderr.contains("probe `cat ../toolchain` failed"), "{}", broken.stderr);
    assert_eq!(runs(&root), 5, "a failed probe runs the check and reuses nothing");
}

#[test]
fn an_independent_check_never_reuses_the_builders_result() {
    let (root, work) = configured("reuse-independent", "");
    let as_ = |who: &str, args: &[&str]| edition_env(&work, args, &[("EDITION_ACTOR", who)]);
    assert_eq!(as_("builder", &["check"]).code, 0);

    let own = as_("builder", &["check", "--independent-of", "builder"]);
    assert_eq!(own.code, 1, "{}", own.all());
    assert!(own.stderr.contains("must be run by someone other than builder"), "{}", own.stderr);

    let checker = as_("checker", &["check", "--independent-of", "builder"]);
    assert_eq!(checker.code, 0, "{}", checker.all());
    assert!(checker.stderr.contains("not reusable: it was builder's"), "{}", checker.stderr);
    assert_eq!(runs(&root), 2);

    // The checker's own result is independent of the builder, so it answers a third.
    let third = as_("reviewer", &["check", "--independent-of", "builder"]);
    assert!(
        third.stderr.contains("reused the passing result") && third.stderr.contains("by checker"),
        "{}",
        third.stderr
    );
    assert_eq!(runs(&root), 2);
}

#[test]
fn equivalent_requests_at_once_run_once_and_every_request_is_kept() {
    use std::process::{Command, Stdio};
    let (root, work) = configured("reuse-together", "");
    let argv = ["reuse", "--", "sh", "-c", &format!("echo ran >> {}; sleep 2", root.join("count").display())];
    let spawn = |request: &str| {
        Command::new(env!("CARGO_BIN_EXE_edition"))
            .args(argv)
            .current_dir(&work)
            .env("EDITION_ACTOR", "test-agent")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("XDG_STATE_HOME", root.join("state"))
            .env("GALLEY_REQUEST", request)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn")
    };
    let first = spawn("ask-1");
    std::thread::sleep(std::time::Duration::from_millis(700));
    let second = spawn("ask-2");
    let (first, second) = (first.wait_with_output().expect("first"), second.wait_with_output().expect("second"));
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(first.status.success() && second.status.success(), "{said}");
    assert!(said.contains("already running on this machine") && said.contains("reused"), "{said}");
    assert_eq!(runs(&root), 1);

    let key = said.split("reused the passing result ").nth(1).and_then(|r| r.split(' ').next()).expect("key");
    let show = edition_env(&work, &["reuse", "show", key], &[]);
    assert_eq!(show.code, 0, "{}", show.all());
    let shown: serde_json::Value = serde_json::from_str(&show.stdout).expect("json");
    let requests = shown["requests"].as_array().expect("requests");
    let decided: Vec<(&str, &str)> =
        requests.iter().map(|r| (r["request"].as_str().unwrap_or(""), r["decision"].as_str().unwrap_or(""))).collect();
    assert_eq!(decided, [("ask-1", "ran"), ("ask-2", "reused")]);
    assert_eq!(shown["result"]["request"], "ask-1");
    assert_eq!(shown["result"]["clean"], true);
}

#[test]
fn a_release_tag_needs_a_clean_passing_check_of_the_commit_and_runs_nothing_to_decide() {
    let (root, work) = configured(
        "reuse-release",
        "\n[reuse]\ntoolchain = [[\"sh\", \"-c\", \"echo probed >> ../probed; cat ../tool\"]]\n",
    );
    let probed = || std::fs::read_to_string(root.join("probed")).map(|t| t.lines().count()).unwrap_or(0);
    std::fs::write(root.join("tool"), "tool 1\n").expect("tool");
    line_with_version(&work, "0.6", "0.6.0");
    git(&work, &["checkout", "-q", "release/0.6"]);
    // A pass of the same command outside `edition check` is not evidence for the tag.
    let check = format!(
        "echo ran >> {}; sleep $(cat {} 2>/dev/null || echo 0); exit $(cat {} 2>/dev/null || echo 0)",
        root.join("count").display(),
        root.join("pause").display(),
        root.join("fail").display()
    );
    assert_eq!(edition(&work, &["reuse", "--", "sh", "-c", &check]).code, 0);
    let before = probed();
    let refused = edition(&work, &["tag", "0.6.0"]);
    assert_eq!(refused.code, 1, "{}", refused.all());
    assert!(refused.stderr.contains("there is no clean `edition check` of it"), "{}", refused.stderr);
    assert_eq!(probed(), before, "deciding a tag runs no probe");

    // A check from a checkout with an untracked file is not clean evidence either.
    write(&work, "notes.md", "draft\n");
    assert_eq!(edition(&work, &["check"]).code, 0);
    assert!(edition(&work, &["tag", "0.6.0"]).stderr.contains("there is no clean"));
    std::fs::remove_file(work.join("notes.md")).expect("rm");

    std::fs::write(root.join("fail"), "1").expect("fail");
    assert_eq!(edition(&work, &["check"]).code, 1);
    let failed = edition(&work, &["tag", "0.6.0"]);
    assert!(failed.stderr.contains("no passing `edition check`"), "{}", failed.stderr);

    std::fs::remove_file(root.join("fail")).expect("pass");
    assert_eq!(edition(&work, &["check"]).code, 0);
    let plan = edition(&work, &["tag", "0.6.0"]);
    assert_eq!(plan.code, 0, "{}", plan.all());
    assert!(
        plan.stdout.contains("edition check passed on") && plan.stdout.contains("by test-agent"),
        "{}",
        plan.stdout
    );

    // A later check that leaves no record (its probe fails) takes the release record away.
    std::fs::remove_file(root.join("tool")).expect("rm");
    assert_eq!(edition(&work, &["check"]).code, 0);
    assert!(edition(&work, &["tag", "0.6.0"]).stderr.contains("there is no clean"));
    std::fs::write(root.join("tool"), "tool 1\n").expect("tool");
    assert_eq!(edition(&work, &["check"]).code, 0);
    assert_eq!(edition(&work, &["tag", "0.6.0"]).code, 0);

    // While a fresh repeat runs, the earlier pass answers neither a check nor a tag.
    use std::process::{Command, Stdio};
    std::fs::write(root.join("pause"), "4").expect("pause");
    let fresh = Command::new(env!("CARGO_BIN_EXE_edition"))
        .args(["check", "--fresh"])
        .current_dir(&work)
        .env("EDITION_ACTOR", "test-agent")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("XDG_STATE_HOME", root.join("state"))
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    // Asked until the repeat has begun, however long this machine takes to begin it.
    let mut during = edition(&work, &["tag", "0.6.0"]);
    for _ in 0..200 {
        if during.code == 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        during = edition(&work, &["tag", "0.6.0"]);
    }
    assert_eq!(during.code, 1, "{}", during.all());
    assert!(during.stderr.contains("no passing `edition check`"), "{}", during.all());
    assert!(fresh.wait_with_output().expect("fresh").status.success());
    assert_eq!(edition(&work, &["tag", "0.6.0"]).code, 0, "the repeat's pass is the record again");
    std::fs::remove_file(root.join("pause")).expect("rm");
}

#[test]
fn hidden_changes_changes_during_a_run_and_a_different_runner_are_never_the_same_check() {
    let (root, work) = configured("reuse-hidden", "");
    let count = root.join("count");
    let argv = ["reuse", "--", "sh", "-c", &format!("echo ran >> {}", count.display())];
    assert_eq!(edition(&work, &argv).code, 0);
    // A change git is told to ignore is still a change to the bytes the command reads.
    git(&work, &["update-index", "--assume-unchanged", "Cargo.toml"]);
    write(&work, "Cargo.toml", "[package]\nname = \"lib\"\nversion = \"0.6.0-dev\"\n# hidden\n");
    assert!(edition(&work, &argv).stderr.contains("source files"));
    assert_eq!(runs(&root), 2);
    git(&work, &["update-index", "--no-assume-unchanged", "Cargo.toml"]);
    git(&work, &["checkout", "--", "Cargo.toml"]);

    // Any file name git can hold is read, and so is a file's whole mode.
    use std::os::unix::ffi::OsStrExt;
    // macOS file systems refuse names that are not UTF-8.
    let odd =
        std::ffi::OsStr::from_bytes(if cfg!(target_os = "linux") { b"odd \xff name\tx y" } else { b"odd name\tx y" });
    std::fs::write(work.join(odd), "1").expect("odd");
    assert_eq!(edition(&work, &argv).code, 0);
    assert_eq!(runs(&root), 3);
    std::fs::write(work.join(odd), "2").expect("odd");
    assert!(edition(&work, &argv).stderr.contains("source files"));
    assert_eq!(runs(&root), 4);
    std::fs::remove_file(work.join(odd)).expect("rm");
    use std::os::unix::fs::PermissionsExt;
    let script = work.join("scripts/record.sh");
    assert!(edition(&work, &argv).stderr.contains("reused"));
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o775)).expect("chmod");
    assert!(edition(&work, &argv).stderr.contains("source files"));
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert_eq!(runs(&root), 5);

    // A command that changes the source leaves no result to reuse.
    let changing = ["reuse", "--", "sh", "-c", &format!("echo ran >> {}; date +%N >> notes.txt", count.display())];
    let first = edition(&work, &changing);
    assert!(first.stderr.contains("not kept: the source changed while it ran"), "{}", first.stderr);
    std::fs::remove_file(work.join("notes.txt")).expect("rm");
    assert!(!edition(&work, &changing).stderr.contains("reused"));
    std::fs::remove_file(work.join("notes.txt")).expect("rm");
    assert_eq!(runs(&root), 7);

    // `edition run` tells the command its line and commit; a plain pass does not answer it.
    let run = ["run", "--", "sh", "-c", &format!("echo ran >> {}", count.display())];
    let on_line = edition(&work, &run);
    assert!(on_line.stderr.contains("line or commit"), "{}", on_line.stderr);
    assert_eq!(runs(&root), 8);
    assert!(edition(&work, &run).stderr.contains("reused"));
    assert_eq!(runs(&root), 8);

    // An unnamed producer or caller never counts as independent.
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("home");
    let home = home.to_string_lossy().to_string();
    git(&work, &["config", "--unset", "user.name"]);
    let unnamed =
        edition_env(&work, &["check", "--independent-of", "builder"], &[("EDITION_ACTOR", ""), ("HOME", &home)]);
    assert_eq!(unnamed.code, 1);
    assert!(unnamed.stderr.contains("an independent check needs your name"), "{}", unnamed.stderr);
}

#[test]
fn the_key_is_printed_with_what_it_is_made_of() {
    let (_root, work) = configured("reuse-key", "");
    let out = edition(&work, &["reuse", "key", "--", "cargo", "test"]);
    assert_eq!(out.code, 0, "{}", out.all());
    let v: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
    assert_eq!(v["key"].as_str().map(str::len), Some(64));
    assert_eq!(v["clean"], true);
    assert_eq!(v["parts"]["files"].as_str().map(str::len), Some(64));
    assert_eq!(v["parts"]["context"], serde_json::json!({}));
    assert!(v["parts"]["toolchain"]["rustc -Vv"].as_str().is_some_and(|s| s.starts_with("rustc ")), "{v}");
    assert_eq!(v["parts"]["env"]["RUSTFLAGS"].as_str().map(|s| s == "unset" || s.starts_with("sha256:")), Some(true));
    let plus = edition(&work, &["reuse", "key", "--", "cargo", "+stable", "test"]);
    assert!(
        plus.stdout.contains("\"rustc +stable -Vv\"") || plus.stderr.contains("rustc +stable -Vv"),
        "{}",
        plus.all()
    );
}
