//! The reuse rules for verified results (src/results.rs), one scenario each.

mod common;
use common::*;
use std::path::Path;

/// `[release] check` appends a line to `count` outside the repository, so the source
/// tree is the same each time and the count says how often the command really ran.
fn counted(root: &Path, extra: &str) -> String {
    let count = root.join("count");
    format!(
        "{BASE_CONFIG}\n[release]\ncheck = [\"sh\", \"-c\", \"echo ran >> {}; exit $(cat {} 2>/dev/null || echo 0)\"]\n{extra}",
        count.display(),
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
    assert!(draft.stderr.contains("source tree"), "{}", draft.stderr);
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
fn a_release_tag_needs_a_passing_result_for_the_tag_commits_own_tree() {
    let (root, work) = configured("reuse-release", "");
    line_with_version(&work, "0.6", "0.6.0");
    git(&work, &["checkout", "-q", "release/0.6"]);
    // A pass on a draft of the line is not evidence for the commit.
    write(&work, "notes.md", "draft\n");
    assert_eq!(
        edition(
            &work,
            &[
                "reuse",
                "--",
                "sh",
                "-c",
                &format!(
                    "echo ran >> {}; exit $(cat {} 2>/dev/null || echo 0)",
                    root.join("count").display(),
                    root.join("fail").display()
                )
            ]
        )
        .code,
        0
    );
    std::fs::remove_file(work.join("notes.md")).expect("rm");
    let refused = edition(&work, &["tag", "0.6.0"]);
    assert_eq!(refused.code, 1, "{}", refused.all());
    assert!(refused.stderr.contains("the last result does not apply: source tree"), "{}", refused.stderr);

    std::fs::write(root.join("fail"), "1").expect("fail");
    assert_eq!(edition(&work, &["check"]).code, 1);
    let failed = edition(&work, &["tag", "0.6.0"]);
    assert!(failed.stderr.contains("its last result failed"), "{}", failed.stderr);

    std::fs::remove_file(root.join("fail")).expect("pass");
    assert_eq!(edition(&work, &["check"]).code, 0);
    let plan = edition(&work, &["tag", "0.6.0"]);
    assert_eq!(plan.code, 0, "{}", plan.all());
    assert!(
        plan.stdout.contains("edition check passed on") && plan.stdout.contains("by test-agent"),
        "{}",
        plan.stdout
    );
}

#[test]
fn the_key_is_printed_with_what_it_is_made_of() {
    let (_root, work) = configured("reuse-key", "");
    let out = edition(&work, &["reuse", "key", "--", "cargo", "test"]);
    assert_eq!(out.code, 0, "{}", out.all());
    let v: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
    assert_eq!(v["key"].as_str().map(str::len), Some(64));
    assert_eq!(v["clean"], true);
    assert_eq!(v["parts"]["tree"], git(&work, &["rev-parse", "HEAD^{tree}"]));
    assert!(v["parts"]["toolchain"]["rustc -Vv"].as_str().is_some_and(|s| s.starts_with("rustc ")), "{v}");
    assert_eq!(v["parts"]["env"]["RUSTFLAGS"].as_str().map(|s| s == "unset" || s.starts_with("sha256:")), Some(true));
    assert_eq!(v["parts"]["argv"], serde_json::json!(["cargo", "test"]));
}
