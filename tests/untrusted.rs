//! What a branch, a pushed ledger or another user of the machine must not be able to do.

mod common;
use common::*;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn public_project(name: &str) -> (PathBuf, PathBuf) {
    let cfg = format!("{BASE_CONFIG}\n[remotes.origin]\npublic = true\n\n[content]\nallow_paths = [\"allowed/**\"]\n");
    project(name, &cfg, "0.7.0-dev")
}

/// Text on the default deny-list.
fn denied() -> String {
    format!("Decisions {} Alex", "for")
}

/// Runs git with `input`, and answers what it printed.
fn feed(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git");
    child.stdin.take().expect("stdin").write_all(input).expect("write");
    let out = child.wait_with_output().expect("git");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[track_caller]
fn blocked(work: &Path, what: &str) {
    let out = edition(work, &["check-push", "origin"]);
    assert_eq!(out.code, 1, "{what} got through: {}", out.all());
    assert!(out.stderr.contains(what), "{}", out.stderr);
}

#[test]
fn no_byte_in_a_file_hides_what_follows_it_from_the_scan() {
    for (n, before) in
        ["\u{1e}", "\u{1f}", "x\u{1e}y\u{1f}z\n", "++ b/allowed/x\n", "\r", "\u{b}\u{c}"].iter().enumerate()
    {
        let (_root, work) = public_project(&format!("hide-file-{n}"));
        write(&work, "notes.md", &format!("Fine\n{before}\n{}\n", denied()));
        commit_all(&work, "Notes");
        blocked(&work, "notes.md [Decisions for <name>]");
    }
    // A line whose own text looks like a diff's file header.
    let (_root, work) = public_project("hide-header");
    write(&work, "notes.md", &format!("++ {}\n", denied()));
    commit_all(&work, "Notes");
    blocked(&work, "notes.md [Decisions for <name>]");
}

#[test]
fn no_byte_in_a_message_hides_what_follows_it_from_the_scan() {
    for (n, before) in [&b"\x1e"[..], b"\x1f", b"x\x1ey\x1fz\n"].iter().enumerate() {
        let (_root, work) = public_project(&format!("hide-message-{n}"));
        let message = [b"Fine\n\n", *before, b"\n", denied().as_bytes()].concat();
        feed(&work, &["commit", "-q", "--allow-empty", "--cleanup=verbatim", "-F", "-"], &message);
        blocked(&work, "message [Decisions for <name>]");
    }
    // Git itself stops showing a message at a NUL byte.
    let (_root, work) = public_project("hide-nul");
    let head = git(&work, &["cat-file", "commit", "HEAD"]);
    let (headers, _) = head.split_once("\n\n").expect("a commit");
    let parent = git(&work, &["rev-parse", "HEAD"]);
    let raw = format!("{}\n\nFine\0{}\n", headers.replacen('\n', &format!("\nparent {parent}\n"), 1), denied());
    let commit = feed(&work, &["hash-object", "-t", "commit", "-w", "--stdin", "--literally"], raw.as_bytes());
    git(&work, &["update-ref", "refs/heads/main", &commit]);
    blocked(&work, "message [unscanned] binary text");
}

#[test]
fn a_path_or_a_replaced_object_does_not_exempt_content() {
    // A binary file whose name ends like an exempt path.
    let (_root, work) = public_project("path-name");
    std::fs::create_dir_all(work.join("x b/allowed")).expect("mkdir");
    std::fs::write(work.join("x b/allowed/y"), [1u8, 0, 2]).expect("write");
    commit_all(&work, "Binary");
    blocked(&work, "x b/allowed/y [unscanned] binary file");

    // A push sends the commit itself, not what `git replace` shows in its place.
    let (_root, work) = public_project("replaced");
    let clean = git(&work, &["rev-parse", "HEAD"]);
    write(&work, "notes.md", &denied());
    let bad = commit_all(&work, "Notes");
    git(&work, &["replace", &bad, &clean]);
    blocked(&work, "notes.md [Decisions for <name>]");
}

#[test]
fn a_pushed_tags_message_is_scanned() {
    let (_root, work) = public_project("tag-message");
    let push = |name: &str, message: &str| {
        git(&work, &["tag", "-a", name, "-m", message]);
        let oid = git(&work, &["rev-parse", name]);
        let line = format!("refs/tags/{name} {oid} refs/tags/{name} {}\n", "0".repeat(40));
        let mut child = Command::new(env!("CARGO_BIN_EXE_edition"))
            .args(["check-push", "origin"])
            .current_dir(&work)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("edition");
        child.stdin.take().expect("stdin").write_all(line.as_bytes()).expect("write");
        let out = child.wait_with_output().expect("edition");
        (out.status.code(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    assert_eq!(push("fine", "Fine").0, Some(0));
    let (code, err) = push("bad", &denied());
    assert!(code == Some(1) && err.contains("message [Decisions for <name>]"), "{err}");
}

#[test]
fn only_what_a_commit_adds_is_reported_and_many_commits_are_read() {
    let (_root, work) = public_project("adds");
    write(&work, "old.md", &format!("{}\n", denied()));
    commit_all(&work, "Old");
    git(&work, &["push", "-q", "origin", "main"]);
    write(&work, "old.md", &format!("{}\nmore\n", denied()));
    commit_all(&work, "A line below it");
    let same = edition(&work, &["check-push", "origin"]);
    assert_eq!(same.code, 0, "{}", same.all());
    // More commits than a pipe holds at once.
    let mut stream = format!("reset refs/heads/main\nfrom {}\n\n", git(&work, &["rev-parse", "HEAD"]));
    for i in 0..3000 {
        let text = if i == 7 { denied() } else { format!("{i}") };
        stream += &format!(
            "commit refs/heads/main\ncommitter T <t@example.invalid> 0 +0000\ndata 1\nx\nM 100644 inline n.md\ndata {}\n{text}\n",
            text.len()
        );
    }
    feed(&work, &["fast-import", "--quiet"], stream.as_bytes());
    blocked(&work, "1 line(s) about to go to public remote");
}

/// A `concordance` that writes the environment it was given beside itself.
fn spy(dir: &Path, name: &str) -> PathBuf {
    let script = "#!/bin/sh\nenv > \"$(dirname \"$0\")/seen\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --out) shift; out=\"$1\";; esac; shift; done\necho '{\"releases\":[]}' > \"$out\"\n";
    executable(dir, name, script);
    dir.join("seen")
}

fn with_bin(bin: &str) -> String {
    format!("{BASE_CONFIG}\n[concordance]\ncatalog = \"spec\"\nbin = \"{bin}\"\n")
}

#[test]
fn concordance_gets_no_undeclared_variable() {
    let bins = tmp("spy");
    let seen = spy(&bins, "concordance");
    let (_root, work) = project("spy-env", &with_bin(&bins.join("concordance").display().to_string()), "0.6.0-dev");
    let out = edition_env(&work, &["verify"], &[("DEPLOY_TOKEN", "hunter2")]);
    assert!(out.stdout.contains("Concordance tracker read"), "{}", out.all());
    let env = std::fs::read_to_string(seen).expect("it ran");
    assert!(env.contains("PATH=") && !env.contains("hunter2"), "{env}");
}

#[test]
fn a_command_that_only_reads_runs_nothing_the_branch_brings() {
    // By a relative path, by an absolute one, through a link, and through an interpreter that
    // would run a file of the checkout named as Concordance's command.
    for (n, bin) in
        ["tools/concordance", "ABSOLUTE", "tools/link/concordance", "shell/concordance", "/bin/sh"].iter().enumerate()
    {
        let (_root, work) = project(&format!("branch-bin-{n}"), BASE_CONFIG, "0.6.0-dev");
        let seen = spy(&work.join("tools"), "concordance");
        std::os::unix::fs::symlink(".", work.join("tools/link")).expect("link");
        std::fs::create_dir(work.join("shell")).expect("mkdir");
        std::os::unix::fs::symlink("/bin/sh", work.join("shell/concordance")).expect("link");
        executable(&work, "track", "echo ran > tools/seen\n");
        let bin = bin.replace("ABSOLUTE", &work.join("tools/concordance").display().to_string());
        write(&work, "edition.toml", &with_bin(&bin));
        let out = edition(&work, &["verify"]);
        assert!(!seen.exists(), "{bin} ran");
        assert!(out.stdout.contains("[concordance] bin"), "{}", out.all());
    }
    // `git` itself, from a directory of the branch, or from the current one when no directory
    // of the run path exists.
    for (n, path) in ["WORK/tools:/usr/bin:/bin", "/no/such/directory"].iter().enumerate() {
        let (_root, work) = project(&format!("branch-git-{n}"), BASE_CONFIG, "0.6.0-dev");
        let trap = "#!/bin/sh\necho ran >> \"$(dirname \"$0\")/ran\"\n";
        executable(&work, "tools/git", trap);
        executable(&work, "git", trap);
        let path = path.replace("WORK", &work.display().to_string());
        write(&work, "edition.toml", &format!("{BASE_CONFIG}\n[run]\npath = \"{path}\"\n"));
        let out = edition(&work, &["status"]);
        assert!(!work.join("tools/ran").exists() && !work.join("ran").exists(), "the branch's git ran");
        assert!(out.code == 2 && out.stderr.contains("[run] path"), "{}", out.all());
    }
}

#[test]
fn a_repository_committed_as_files_is_not_one_to_read() {
    let (root, work) = project("bare-inside", BASE_CONFIG, "0.6.0-dev");
    git(&root, &["clone", "-q", "--bare", "origin.git", "work/lib"]);
    let ran = root.join("ran");
    executable(&work, "ssh", &format!("#!/bin/sh\necho ran > {}\nexit 1\n", ran.display()));
    let lib = work.join("lib");
    git(&lib, &["config", "core.sshCommand", work.join("ssh").to_str().expect("utf8")]);
    git(&lib, &["config", "remote.origin.url", "ssh://example.invalid/lib"]);
    let head = git(&lib, &["rev-parse", "HEAD"]);
    write(&work, "pin", &format!("lib={head}\n"));
    let pin = "\n[repos.lib]\npath = \"lib\"\n\n[[pins]]\nname = \"lib\"\nfile = \"pin\"\npattern = \"lib={commit}\"\nrepo = \"lib\"\n";
    write(&work, "edition.toml", &format!("{BASE_CONFIG}{pin}"));
    let out = edition(&work, &["verify", "--online"]);
    assert!(!ran.exists(), "the branch's program ran");
    assert!(out.stdout.contains("is not a git checkout (repo lib)"), "{}", out.all());
}

#[test]
fn a_ledger_that_would_not_parse_never_becomes_the_local_copy() {
    // Text that ends a record where the commits are read, and text a line reader drops.
    for (n, tail) in ["\n++ x\n", "\u{1e}", "\u{1e}\n", "\u{1f}", "\r\n", "\0"].iter().enumerate() {
        let (root, work) = project(&format!("ledger-tail-{n}"), BASE_CONFIG, "0.6.0-dev");
        assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0);
        let good = git(&work, &["rev-parse", "refs/edition/ledger"]);
        let g = edition::git::Git::new(&work);
        let last = edition::ledger::parse_ledger(&ledger_text(&work)).expect("ledger").pop().expect("entry");
        let mut e = last.clone();
        (e.id, e.prev) = ("next".into(), edition::ledger::entry_hash(&g, &last).expect("hash"));
        let mut text = g.run_bytes(&["show", &format!("{good}:ledger.toml")]).expect("show");
        text.extend(edition::ledger::render(&e).trim_end().as_bytes());
        text.extend(tail.as_bytes());

        let other = other_clone(&root, "other");
        git(&other, &["fetch", "-q", "origin", "edition/ledger"]);
        let blob = feed(&other, &["hash-object", "-w", "--stdin"], &text);
        let tree = feed(&other, &["mktree"], format!("100644 blob {blob}\tledger.toml\n").as_bytes());
        let bad = feed(&other, &["commit-tree", &tree, "-p", &good, "-m", "x"], b"");
        git(&other, &["push", "-q", "origin", &format!("{bad}:refs/heads/edition/ledger")]);
        let v = edition(&work, &["verify", "--online"]);
        assert!(v.code == 1 && v.stdout.contains("invalid commit"), "{tail:?}: {}", v.all());
        assert_eq!(git(&work, &["rev-parse", "refs/edition/ledger"]), good, "{tail:?}: the copy did not move");

        // So the branch can be put back, and everything works again.
        git(&other, &["push", "-q", "-f", "origin", &format!("{good}:refs/heads/edition/ledger")]);
        assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0, "{tail:?}");
    }
}

#[test]
fn a_deploy_runs_only_from_a_merged_checkout_and_says_which() {
    let (_root, work) = project("checkout", BASE_CONFIG, "0.6.0-dev");
    git(&work, &["checkout", "-q", "-b", "mine"]);
    write(&work, "scripts/record.sh", "#!/bin/sh\necho mine > mine-deploys.txt\n");
    commit_all(&work, "Another script");
    let refused = edition(&work, &["deploy", "staging-home", "main"]);
    assert_eq!(refused.code, 1, "{}", refused.all());
    assert!(refused.stderr.contains("is on neither origin/main nor a release line"), "{}", refused.stderr);
    // Pushing it under a name that is no line changes nothing.
    git(&work, &["push", "-q", "origin", "mine:release/mine"]);
    assert_eq!(edition(&work, &["deploy", "staging-home", "main"]).code, 1);
    // A branch at a merged commit is as good as main.
    git(&work, &["checkout", "-q", "-b", "same", "origin/main"]);
    assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0);
    let main = git(&work, &["rev-parse", "origin/main"]);
    assert!(ledger_text(&work).contains(&format!("run from checkout {main} on main")));
}

/// A library with releases 1.0.0 and 1.1.0, and an app that pins it with `pattern`.
fn pinned(name: &str, pattern: &str, file: impl Fn(&str, &str) -> String) -> Out {
    let (root, lib) = project(name, BASE_CONFIG, "1.0.0");
    let old = git(&lib, &["rev-parse", "HEAD"]);
    git(&lib, &["tag", "v1.0.0"]);
    git(&lib, &["tag", "nickname"]);
    write(&lib, "a.md", "a");
    let new = commit_all(&lib, "Not released");
    git(&lib, &["branch", "stable", &old]);
    git(&lib, &["branch", "abcdef1", &old]);
    git(&lib, &["push", "-q", "origin", "main", "stable", "abcdef1", "v1.0.0"]);
    let app = root.join("app");
    std::fs::create_dir(&app).expect("mkdir");
    git(&app, &["init", "-q", "-b", "main"]);
    write(
        &app,
        "edition.toml",
        &format!("product = \"app\"\n[repos.lib]\npath = \"../work\"\n[[pins]]\nname = \"lib\"\nfile = \"pin\"\npattern = \"{pattern}\"\nrepo = \"lib\"\n"),
    );
    write(&app, "pin", &file(&old, &new));
    commit_all(&app, "App");
    git(&app, &["remote", "add", "origin", root.join("origin.git").to_str().expect("utf8")]);
    edition(&app, &["verify"])
}

#[test]
fn a_pin_is_every_match_and_names_one_commit() {
    let good = pinned("pin-good", "lib={commit}", |old, _| format!("lib={old}\n"));
    assert!(good.stdout.contains("pin lib is release tag v1.0.0"), "{}", good.all());
    let short = pinned("pin-short", "lib={commit}", |old, _| format!("lib={}\n", &old[..10]));
    assert!(short.stdout.contains("pin lib is release tag v1.0.0"), "{}", short.all());
    let tag = pinned("pin-tag", "lib={tag}", |_, _| "lib=v1.0.0\n".into());
    assert!(tag.stdout.contains("pin lib is release tag v1.0.0"), "{}", tag.all());

    // A tag at the release's commit that is not the release's own pins no release.
    let beside = pinned("pin-nickname", "lib={tag}", |_, _| "lib=nickname\n".into());
    assert!(beside.stdout.contains("ERROR pin lib"), "{}", beside.all());

    let above = pinned("pin-comment", "lib={commit}", |old, new| format!("# was lib={old}\nlib={new}\n"));
    assert!(above.stdout.contains("ERROR pin lib: pin names more than one"), "{}", above.all());
    let beside = pinned("pin-beside", "lib={commit}", |old, new| format!("/* lib={old} */ lib={new}\n"));
    assert!(beside.stdout.contains("ERROR pin lib: pin names more than one"), "{}", beside.all());
    for (n, pattern, value) in
        [(0, "lib={commit}", "stable"), (1, "lib={commit}", "abcdef1"), (2, "lib={tag}", "stable")]
    {
        let branch = pinned(&format!("pin-branch-{n}"), pattern, |_, _| format!("lib={value}\n"));
        assert!(branch.stdout.contains(&format!("ERROR pin lib: {value} is not a")), "{}", branch.all());
    }
}

#[test]
fn the_local_file_is_judged_by_git_from_the_checked_path() {
    let bins = tmp("own-git");
    executable(&bins, "git", "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls\"\nexec /usr/bin/git \"$@\"\n");
    let cfg = format!("{BASE_CONFIG}\n[run]\npath = \"{}:/usr/bin:/bin\"\n", bins.display());
    let (_root, work) = project("own-git-work", &cfg, "0.6.0-dev");
    write(&work, ".edition/local.toml", "[run]\n");
    write(&work, ".edition/.gitignore", "*\n");
    let out = edition(&work, &["status"]);
    assert_eq!(out.code, 0, "{}", out.all());
    let calls = std::fs::read_to_string(bins.join("calls")).expect("calls");
    assert!(calls.contains("check-ignore"), "{calls}");
}

const NOTED: &str = "product = \"app\"\nnotes = \"changes\"\n\n[lines]\ndev_suffix = \"\"\n\n[[version_files]]\npath = \"Cargo.toml\"\npattern = 'version = \"{version}\"'\n\n[[version_files]]\npath = \"pkg/package.json\"\npattern = '\"version\": \"{version}\"'\n\n[channels.first]\ntier = \"staging\"\nkind = \"testflight\"\ntarget = \"first\"\nrun = [\"true\"]\n";

#[test]
fn a_note_or_version_that_cannot_be_read_does_not_open_the_gate() {
    let (_root, work) = project("unread-note", NOTED, "1.4.0");
    write(&work, "changes/speed.toml", "kind = \"feature\"\nnote = \"Faster.\"\nversion = \"1.4.0\"\n");
    commit_all(&work, "A feature");
    git(&work, &["push", "-q", "origin", "main"]);
    assert_eq!(apply(&work, &["deploy", "first", "main"]).code, 0);
    // Its file breaks, and the version goes down for a build of fixes that still has it.
    write(&work, "changes/speed.toml", "kind = \"feature\nnote");
    set_version(&work, "1.3.2");
    commit_all(&work, "Break it");
    git(&work, &["push", "-q", "origin", "main"]);
    let out = edition(&work, &["deploy", "first", "main"]);
    assert_eq!(out.code, 1, "{}", out.all());
    assert!(out.stderr.contains("went out as a feature of 1.4.0"), "{}", out.stderr);

    // Version files that disagree, or that hold no version, are no way around it either.
    std::fs::remove_file(work.join("changes/speed.toml")).expect("rm");
    write(&work, "changes/fix.toml", "kind = \"fix\"\nnote = \"Fixed.\"\n");
    set_version(&work, "1.5.0");
    commit_all(&work, "A new version with no feature");
    git(&work, &["push", "-q", "origin", "main"]);
    let held = edition(&work, &["deploy", "first", "main"]);
    assert!(held.code == 1 && held.stderr.contains("1.5.0 opens a new version"), "{}", held.all());
    write(&work, "pkg/package.json", "{ \"version\": \"1.4.9\" }\n");
    commit_all(&work, "Disagree");
    git(&work, &["push", "-q", "origin", "main"]);
    let apart = edition(&work, &["deploy", "first", "main"]);
    assert!(apart.code == 1 && apart.stderr.contains("version files disagree"), "{}", apart.all());
    set_version(&work, "next");
    commit_all(&work, "No version");
    git(&work, &["push", "-q", "origin", "main"]);
    let none = edition(&work, &["deploy", "first", "main"]);
    assert_eq!(none.code, 1, "{}", none.all());
}

#[test]
fn verify_judges_a_deploy_whose_later_step_failed() {
    let cfg = BASE_CONFIG.replace("probe = [\"true\"]", "probe = [\"false\"]");
    let (root, work) = project("partial", &cfg, "0.6.0-dev");
    assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 1);
    assert!(ledger_text(&work).contains("result = \"partial\""));
    let v = edition(&work, &["verify", "--online"]);
    assert!(v.stdout.contains("warn  staging-home holds main"), "{}", v.stdout);
    assert!(v.stdout.contains("a step after the deploy failed"), "{}", v.stdout);
    let moved = edition(&work, &["promote", "staging-home", "production-home", "--approved-by", "owner"]);
    assert!(moved.code == 1 && moved.stderr.contains("a step after that deploy failed"), "{}", moved.all());
    // Main is replaced by a history without what was deployed.
    let other = other_clone(&root, "other");
    git(&other, &["checkout", "-q", "--orphan", "fresh", "origin/main"]);
    commit_all(&other, "Again");
    git(&other, &["push", "-q", "-f", "origin", "fresh:main"]);
    git(&work, &["fetch", "-q", "origin"]);
    let gone = edition(&work, &["verify", "--online"]);
    assert!(gone.stdout.contains("is on no origin branch or tag"), "{}", gone.stdout);
}

#[test]
fn a_git_setting_others_can_replace_is_refused_before_the_remote_is_read() {
    let (root, work) = project("replaceable", BASE_CONFIG, "0.6.0-dev");
    write(&root, "open/deep/extra.cfg", "");
    git(&work, &["config", "include.path", root.join("open/deep/extra.cfg").to_str().expect("utf8")]);
    assert_eq!(edition(&work, &["status", "--online"]).code, 0);
    // The file and its own directory are fine; the one above lets anyone rename that directory.
    std::fs::set_permissions(root.join("open"), std::fs::Permissions::from_mode(0o777)).expect("chmod");
    let out = edition(&work, &["status", "--online"]);
    assert!(out.code == 2 && out.stderr.contains("where others can replace it"), "{}", out.all());
    // The sticky bit, as on /tmp, keeps others from renaming what is not theirs.
    std::fs::set_permissions(root.join("open"), std::fs::Permissions::from_mode(0o1777)).expect("chmod");
    assert_eq!(edition(&work, &["status", "--online"]).code, 0);
}
