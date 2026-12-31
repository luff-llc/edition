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
    // A binary file that changes only its mode brings nothing new.
    std::fs::write(work.join("logo"), [1u8, 0, 2]).expect("write");
    commit_all(&work, "Logo");
    git(&work, &["push", "-q", "origin", "main"]);
    std::fs::set_permissions(work.join("logo"), std::fs::Permissions::from_mode(0o755)).expect("chmod");
    commit_all(&work, "Mode");
    assert!(git(&work, &["show", "--summary", "HEAD"]).contains("mode change"));
    let mode = edition(&work, &["check-push", "origin"]);
    assert_eq!(mode.code, 0, "{}", mode.all());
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

fn with_catalog(more: &str) -> String {
    format!("{BASE_CONFIG}\n[concordance]\ncatalog = \"spec\"\n{more}")
}

#[test]
fn concordance_gets_no_undeclared_variable() {
    let bins = tmp("spy");
    let seen = spy(&bins, "concordance");
    let (_root, work) = project("spy-env", &with_catalog(&run_path(&bins)), "0.6.0-dev");
    let out = edition_env(&work, &["verify"], &[("DEPLOY_TOKEN", "hunter2")]);
    assert!(out.stdout.contains("Concordance tracker read"), "{}", out.all());
    let env = std::fs::read_to_string(seen).expect("it ran");
    assert!(env.contains("PATH=") && !env.contains("hunter2"), "{env}");
}

#[test]
fn only_this_machine_says_where_concordance_is() {
    let bins = tmp("local-bin");
    let seen = spy(&bins, "concordance");
    // The configuration a branch brings cannot name it, wherever it lies.
    let (_root, work) = project("branch-bin", BASE_CONFIG, "0.6.0-dev");
    let named = format!("bin = \"{}\"\n", bins.join("concordance").display());
    write(&work, "edition.toml", &with_catalog(&named));
    let out = edition(&work, &["verify"]);
    assert!(out.code == 2 && out.stderr.contains("unknown field `bin`"), "{}", out.all());
    // A program outside that leads back into the checkout is the branch's too.
    let links = tmp("local-link");
    executable(&work, "tools/concordance", "#!/bin/sh\necho ran > ran\n");
    std::os::unix::fs::symlink(work.join("tools/concordance"), links.join("concordance")).expect("link");
    write(&work, "edition.toml", &with_catalog(&run_path(&links)));
    let out = edition(&work, &["verify"]);
    assert!(out.stdout.contains("is inside this checkout") && !work.join("ran").exists(), "{}", out.all());
    // The machine's own file can add its directory.
    write(&work, "edition.toml", &with_catalog(""));
    write(&work, ".edition/.gitignore", "*\n");
    write(&work, ".edition/local.toml", &format!("[run]\npath_append = [\"{}\"]\n", bins.display()));
    let out = edition(&work, &["verify"]);
    assert!(out.stdout.contains("Concordance tracker read") && seen.exists(), "{}", out.all());
}

#[test]
fn a_configuration_others_can_write_is_not_read() {
    let root = tmp("open-config");
    write(&root, "edition.toml", BASE_CONFIG);
    write(&root, "below/x", "");
    let mode = |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).expect("chmod");
    let refused = |what: &str| {
        let out = edition(&root.join("below"), &["status"]);
        assert!(out.code == 2 && out.stderr.contains(what), "{}", out.all());
    };
    mode(&root.join("edition.toml"), 0o666);
    refused("is writable by everyone");
    mode(&root.join("edition.toml"), 0o644);
    mode(&root, 0o777);
    refused("is writable by everyone");
    mode(&root, 0o755);
    // Only root can give a file away.
    if edition::config::current_uid() == Ok(0) {
        for (file, dir) in [(12345, 0), (0, 12345)] {
            std::os::unix::fs::chown(root.join("edition.toml"), Some(file), None).expect("chown");
            std::os::unix::fs::chown(&root, Some(dir), None).expect("chown");
            refused("belongs to another user");
        }
        // Another user's link to a file that is fine.
        std::os::unix::fs::chown(&root, Some(0), None).expect("chown");
        std::fs::rename(root.join("edition.toml"), root.join("real.toml")).expect("mv");
        std::os::unix::fs::symlink("real.toml", root.join("edition.toml")).expect("link");
        std::os::unix::fs::lchown(root.join("edition.toml"), Some(12345), None).expect("chown");
        refused("belongs to another user");
    }
}

#[test]
fn a_command_that_only_reads_runs_nothing_the_branch_brings() {
    // `git` itself, from a directory of the branch, or from the current one when no directory
    // of the run path exists.
    let mut paths = vec!["WORK/tools:/usr/bin:/bin", "/no/such/directory"];
    if cfg!(target_os = "macos") {
        // The same directory under the name macOS gives it a second time.
        paths.push("/System/Volumes/DataWORK/tools:/usr/bin:/bin");
    }
    for (n, path) in paths.iter().enumerate() {
        let (_root, work) = project(&format!("branch-git-{n}"), BASE_CONFIG, "0.6.0-dev");
        let trap = "#!/bin/sh\necho ran >> \"$(dirname \"$0\")/ran\"\n";
        executable(&work, "tools/git", trap);
        executable(&work, "git", trap);
        let path = path.replace("WORK", &work.display().to_string());
        write(&work, "edition.toml", &format!("{BASE_CONFIG}\n[run]\npath = \"{path}\"\n"));
        // The second time with this machine's own directory there, which is checked with git first.
        for _ in 0..2 {
            let out = edition(&work, &["status"]);
            assert!(!work.join("tools/ran").exists() && !work.join("ran").exists(), "the branch's git ran");
            assert!(out.code == 2 && out.stderr.contains("[run] path"), "{}", out.all());
            write(&work, ".edition/.gitignore", "*\n");
        }
    }
}

/// A directory that opens and has no real path cannot be told from one of the checkout's.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_run_path_directory_without_a_real_path_is_refused() {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
    let (_root, work) = project("no-real-path", BASE_CONFIG, "0.6.0-dev");
    executable(&work, "tools/git", "#!/bin/sh\necho ran > \"$(dirname \"$0\")/ran\"\n");
    let at = std::fs::metadata(&work).expect("metadata");
    let gone = work.join("gone");
    std::fs::create_dir(&gone).expect("mkdir");
    let open = std::fs::File::open(&gone).expect("open");
    std::fs::remove_dir(&gone).expect("rmdir");
    let dir = if cfg!(target_os = "macos") {
        format!("/.vol/{}/{}/tools", at.dev(), at.ino())
    } else {
        format!("/proc/{}/fd/{}", std::process::id(), open.as_raw_fd())
    };
    assert!(Path::new(&dir).is_dir() && Path::new(&dir).canonicalize().is_err(), "{dir}");
    write(&work, "edition.toml", &format!("{BASE_CONFIG}\n[run]\npath = \"{dir}:/usr/bin:/bin\"\n"));
    let out = edition(&work, &["status"]);
    assert!(!work.join("tools/ran").exists(), "the branch's git ran");
    assert!(out.code == 2 && out.stderr.contains("its real path cannot be read"), "{}", out.all());
}

/// Linux has no second name for a directory of its own, so this makes one with a mount only it
/// can see. Where that is not allowed there is nothing to test.
#[cfg(target_os = "linux")]
#[test]
fn the_checkout_under_a_second_name_is_still_the_checkout() {
    let alone = |script: &str| {
        Command::new("unshare").args(["--user", "--map-root-user", "--mount", "sh", "-ec", script]).output()
    };
    if !alone("mount -t tmpfs none /mnt").is_ok_and(|o| o.status.success()) {
        eprintln!("skipped: this machine does not allow a private mount");
        return;
    }
    let (root, work) = project("second-name", BASE_CONFIG, "0.6.0-dev");
    executable(&work, "tools/git", "#!/bin/sh\necho ran > \"$(dirname \"$0\")/ran\"\n");
    std::fs::create_dir(root.join("again")).expect("mkdir");
    let again = root.join("again");
    write(
        &work,
        "edition.toml",
        &format!("{BASE_CONFIG}\n[run]\npath = \"{}/tools:/usr/bin:/bin\"\n", again.display()),
    );
    let script = format!(
        "mount --bind '{}' '{}'; test -x '{}/tools/git'; cd '{}'; '{}' status",
        work.display(),
        again.display(),
        again.display(),
        work.display(),
        env!("CARGO_BIN_EXE_edition")
    );
    let out = alone(&script).expect("unshare");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!work.join("tools/ran").exists(), "the branch's git ran");
    assert!(out.status.code() == Some(2) && said.contains("is inside this checkout"), "{said}");
}

#[test]
fn a_branch_does_not_bring_this_machines_own_files() {
    // In any case: on a volume that ignores case these are one directory.
    for (n, name) in [".edition/local.toml", ".Edition/local.toml", ".EDITION/receipts"].iter().enumerate() {
        let (_root, work) = project(&format!("brings-local-{n}"), BASE_CONFIG, "0.6.0-dev");
        write(&work, ".edition/.gitignore", "*\n");
        std::fs::set_permissions(work.join(".edition"), std::fs::Permissions::from_mode(0o700)).expect("chmod");
        git(&work, &["add", "-f", ".edition/.gitignore"]);
        assert_eq!(edition(&work, &["status"]).code, 0, "the ignore file may be committed");
        let blob = feed(&work, &["hash-object", "-w", "--stdin"], b"main = \"wip\"\n");
        git(&work, &["update-index", "--add", "--cacheinfo", &format!("100644,{blob},{name}")]);
        let out = edition(&work, &["status"]);
        assert!(out.code == 2 && out.stderr.contains(&format!("{name} is tracked by git")), "{}", out.all());
    }
}

#[test]
fn a_branch_does_not_bring_them_for_a_project_below_the_top_either() {
    let (_root, work) = project("brings-local-below", BASE_CONFIG, "0.6.0-dev");
    let app = work.join("a[p]p");
    write(&app, "edition.toml", BASE_CONFIG);
    write(&app, ".edition/.gitignore", "*\n");
    std::fs::set_permissions(app.join(".edition"), std::fs::Permissions::from_mode(0o700)).expect("chmod");
    git(&work, &["add", "-f", "a[p]p/.edition/.gitignore"]);
    let at = |out: &Out| assert!(!out.stderr.contains("is tracked by git"), "{}", out.all());
    at(&edition(&app, &["status"]));
    let blob = feed(&work, &["hash-object", "-w", "--stdin"], b"main = \"wip\"\n");
    git(&work, &["update-index", "--add", "--cacheinfo", &format!("100644,{blob},A[P]P/.edition/local.toml")]);
    let out = edition(&app, &["status"]);
    assert!(out.code == 2 && out.stderr.contains("A[P]P/.edition/local.toml is tracked by git"), "{}", out.all());
}

/// A branch may name any ledger, and this clone's copy of main's stays what it was.
#[test]
fn a_ledger_a_branch_names_does_not_replace_mains() {
    let (root, work) = project("own-ledger", BASE_CONFIG, "0.6.0-dev");
    assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0);
    let good = git(&work, &["rev-parse", &ledger_ref()]);
    let g = edition::git::Git::new(&work);
    let last = edition::ledger::parse_ledger(&ledger_text(&work)).expect("ledger").pop().expect("entry");
    let mut e = last.clone();
    (e.id, e.by) = ("forged".into(), "mallory".into());
    e.prev = edition::ledger::entry_hash(&g, &last).expect("hash");
    let mut text = g.run_bytes(&["show", &format!("{good}:ledger.toml")]).expect("show");
    text.extend(edition::ledger::render(&e).as_bytes());
    let blob = feed(&work, &["hash-object", "-w", "--stdin"], &text);
    let tree = feed(&work, &["mktree"], format!("100644 blob {blob}\tledger.toml\n").as_bytes());
    let forged = feed(&work, &["commit-tree", &tree, "-p", &good, "-m", "x"], b"");
    git(&work, &["push", "-q", "origin", &format!("{forged}:refs/heads/notes/ledger")]);
    // Or main's own name for it, on another remote.
    git(&root, &["clone", "-q", "--bare", "origin.git", "fork.git"]);
    git(&work, &["remote", "add", "fork", root.join("fork.git").to_str().expect("utf8")]);
    git(&work, &["push", "-q", "fork", &format!("{forged}:refs/heads/edition/ledger")]);

    git(&work, &["checkout", "-q", "-b", "theirs"]);
    for names in ["ledger_branch = \"notes/ledger\"", "remote = \"fork\""] {
        write(&work, "edition.toml", &format!("{names}\n{BASE_CONFIG}"));
        commit_all(&work, "Theirs");
        let first = edition(&work, &["status", "--online"]);
        assert!(
            first.stderr.contains("read here for the first time") && first.stdout.contains("main "),
            "{}",
            first.all()
        );
        for args in
            [&["deploy", "staging-home", "main"][..], &["cut", "0.6"], &["verify", "--online"], &["status", "--online"]]
        {
            edition(&work, args);
            assert_eq!(git(&work, &["rev-parse", &ledger_ref()]), good, "{names} {args:?} moved the copy");
        }
    }
    git(&work, &["checkout", "-q", "main"]);
    assert!(!edition(&work, &["status"]).all().contains("mallory"));
    assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0);
}

#[test]
fn a_ledger_read_for_the_first_time_is_said_to_be() {
    let (root, work) = project("first-read", BASE_CONFIG, "0.6.0-dev");
    // No ledger anywhere: once asked, that is an answer.
    assert!(edition(&work, &["status", "--online"]).stdout.contains("nothing recorded"));
    assert_eq!(apply(&work, &["deploy", "staging-home", "main"]).code, 0);
    let other = other_clone(&root, "other");
    for args in [&["status"][..], &["ledger"], &["verify"]] {
        let out = edition(&other, args);
        assert!(out.stdout.contains("not read in this clone yet"), "{args:?}: {}", out.all());
        assert!(!out.stdout.contains("nothing recorded") && !out.stdout.contains("no entries"), "{}", out.all());
    }
    let first = "read here for the first time";
    let out = edition(&other, &["verify", "--online"]);
    assert!(out.stderr.contains(&format!("edition/ledger on origin: {first}")), "{}", out.all());
    assert!(out.stderr.contains("(1 entries)") && out.stdout.contains(&format!("was {first}")), "{}", out.all());
    let again = edition(&other, &["verify", "--online"]);
    assert!(!again.all().contains(first) && again.stdout.contains("extends what was seen"), "{}", again.all());
    // The clone that recorded it has its copy already.
    assert!(!edition(&work, &["verify", "--online"]).all().contains(first));
}

#[test]
fn an_unmerged_checkout_publishes_no_ledger_of_its_own() {
    let (_root, work) = project("own-migrate", BASE_CONFIG, "0.6.0-dev");
    git(&work, &["checkout", "-q", "-b", "theirs"]);
    write(&work, "edition-ledger.toml", edition::ledger::HEADER);
    write(&work, "edition.toml", &format!("ledger = \"edition-ledger.toml\"\n{BASE_CONFIG}"));
    commit_all(&work, "Theirs");
    let out = edition(&work, &["ledger", "migrate"]);
    assert!(out.code == 1 && out.stderr.contains("is on neither origin/main nor a release line"), "{}", out.all());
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
        let good = git(&work, &["rev-parse", &ledger_ref()]);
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
        assert_eq!(git(&work, &["rev-parse", &ledger_ref()]), good, "{tail:?}: the copy did not move");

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

#[test]
fn a_checkout_does_not_say_what_main_or_a_release_line_is() {
    let lines = "[lines]\nbranch = \"wip/{line}\"\n";
    for (n, (name, head, more)) in
        [("wip/9.9", "", lines), ("wip", "main = \"wip\"\n", ""), ("main", "remote = \"fork\"\n", "")]
            .iter()
            .enumerate()
    {
        let (root, work) = project(&format!("own-names-{n}"), BASE_CONFIG, "0.6.0-dev");
        let main = git(&work, &["rev-parse", "HEAD"]);
        let fork = root.join("fork.git");
        git(&root, &["clone", "-q", "--bare", "origin.git", "fork.git"]);
        git(&work, &["remote", "add", "fork", fork.to_str().expect("utf8")]);
        git(&work, &["checkout", "-q", "-b", "theirs"]);
        write(&work, "scripts/record.sh", "#!/bin/sh\necho ran > ran.txt\n");
        write(&work, "edition.toml", &format!("{head}{BASE_CONFIG}\n{more}"));
        commit_all(&work, "Theirs");
        let remote = if head.contains("fork") { "fork" } else { "origin" };
        git(&work, &["push", "-q", remote, &format!("theirs:{name}")]);
        git(&work, &["fetch", "-q", "--all"]);
        let what = if head.contains("wip") { "wip" } else { "main" };
        let out = edition(&work, &["deploy", "staging-home", what]);
        assert_eq!(out.code, 1, "{name}: {}", out.all());
        // Nor does it say what may be tagged, cut or sent to main.
        for args in
            [&["cut", "0.6"][..], &["tag", "9.9.0"], &["rc", "9.9.0"], &["hotfix", "finish", "9.9.1"], &["forward"]]
        {
            let out = edition(&work, args);
            assert_eq!(out.code, 1, "{name} {args:?}: {}", out.all());
            let why = ["this machine takes", "says release lines are"];
            assert!(why.iter().any(|w| out.stderr.contains(w)), "{name} {args:?}: {}", out.stderr);
        }
        let said =
            if head.is_empty() { "says release lines are `wip/{line}`" } else { "this machine takes origin/main" };
        assert!(out.stderr.contains(said), "{name}: {}", out.stderr);
        // This machine may know main by another name.
        if head.contains("wip") {
            write(&work, ".edition/.gitignore", "*\n");
            write(&work, ".edition/local.toml", "main = \"wip\"\n");
            std::fs::set_permissions(work.join(".edition"), std::fs::Permissions::from_mode(0o700)).expect("chmod");
            let known = edition(&work, &["deploy", "staging-home", "wip"]);
            assert_eq!(known.code, 0, "{}", known.all());
            git(&work, &["checkout", "-q", &main, "-B", "back"]);
            assert_eq!(edition(&work, &["deploy", "staging-home", "main"]).code, 1, "main is not main here");
        }
    }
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
    // A build may read what the pattern does not: each is refused, comment or not.
    for (n, tail) in ["lib=\"NEW\"", "lib='NEW'", "lib=$(cat other)", "lib=$OTHER", "lib="].iter().enumerate() {
        let hidden = pinned(&format!("pin-hidden-{n}"), "lib={commit}", |old, new| {
            format!("# lib={old}\n{}\n", tail.replace("NEW", new))
        });
        assert!(hidden.stdout.contains("ERROR pin lib: pin line 2 has `lib=` without"), "{tail}: {}", hidden.all());
    }
    // The same name set in another spelling.
    for (n, (pattern, line)) in [
        ("lib={commit}", "lib = NEW"),
        ("lib={commit}", "lib:=NEW"),
        ("lib={commit}", "lib ?= NEW"),
        ("lib={commit}", "LIB: NEW"),
        ("lib={commit}", "\"lib\" : \"NEW\""),
        ("lib={commit}", "[lib]=NEW"),
        ("lib={commit}", ": ${lib:=NEW}"),
        ("rev = \\\"{commit}\\\"", "rev='NEW'"),
        ("x/lib\\\", rev = \\\"{commit}\\\"", "x/Lib', rev='NEW'"),
        ("lib={commit}", "lib=$X lib=OLD"),
    ]
    .iter()
    .enumerate()
    {
        let first = pattern.replace("\\\"", "\"");
        let out = pinned(&format!("pin-spelled-{n}"), pattern, |old, new| {
            format!("# {}\n{}\n", first.replace("{commit}", old), line.replace("NEW", new).replace("OLD", old))
        });
        assert!(out.stdout.contains("ERROR pin lib: pin line 2 "), "{line}: {}", out.all());
    }
    // Reading the name, or another name, is no second spelling.
    let used = pinned("pin-used", "lib={commit}", |old, new| {
        format!("lib={old}\ntest \"$lib\" = x\nother-lib = {new}\nlib_date: 1\nget ${{lib}}: now ${{lib:-none}}\n")
    });
    assert!(used.stdout.contains("pin lib is release tag v1.0.0"), "{}", used.all());
    for (n, tail) in ["$X", "~1", "^2", "\"x\"", "`x`", "\\"].iter().enumerate() {
        let joined = pinned(&format!("pin-joined-{n}"), "lib={commit}", |old, _| format!("lib={old}{tail}\n"));
        assert!(joined.stdout.contains("ERROR pin lib: pin line 1 has"), "{tail}: {}", joined.all());
    }
    let quoted =
        pinned("pin-quoted", "?rev={commit}", |old, _| format!("{{ \"lib\": \"git+x?rev={old}\", \"a\": 1 }}\n"));
    assert!(quoted.stdout.contains("pin lib is release tag v1.0.0"), "{}", quoted.all());
    let bare = pinned("pin-bare", "{commit}", |old, _| format!("{old}\n"));
    assert!(bare.stdout.contains("pin lib is release tag v1.0.0"), "{}", bare.all());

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

#[test]
fn a_checked_out_submodule_a_large_file_and_a_terminal_code_are_handled() {
    let (root, work) = public_project("odd-content");
    git(&work, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", "../origin.git", "sub"]);
    commit_all(&work, "Submodule");
    let v = edition(&work, &["verify"]);
    assert!(!v.stdout.contains("content scan failed"), "{}", v.stdout);
    write(&work, "notes.md", &format!("{} \u{1b}[2J\n", denied()));
    write(&work, "big.txt", &"a line\n".repeat(edition::content::MAX_SCAN_BYTES / 7 + 1));
    commit_all(&work, "More");
    let out = edition(&work, &["check-push", "origin"]);
    assert!(out.stderr.contains("big.txt [unscanned] larger than the scan limit"), "{}", out.stderr);
    assert!(out.stderr.contains("\\u{1b}[2J") && !out.stderr.contains('\u{1b}'), "{}", out.stderr);
    drop(root);
}

#[test]
fn commits_that_cannot_be_scanned_fail_verify_even_when_findings_are_only_reported() {
    let cfg = format!("{BASE_CONFIG}\n[remotes.origin]\npublic = true\n\n[content]\naction = \"report\"\n");
    let (_root, work) = project("unscannable", &cfg, "0.7.0-dev");
    write(&work, "gone.md", "gone");
    commit_all(&work, "Add");
    let blob = git(&work, &["rev-parse", "HEAD:gone.md"]);
    git(&work, &["rm", "-q", "gone.md"]);
    commit_all(&work, "Remove");
    std::fs::remove_file(work.join(".git/objects").join(&blob[..2]).join(&blob[2..])).expect("rm");
    let out = edition(&work, &["verify"]);
    assert!(out.code == 1 && out.stdout.contains("ERROR content scan failed"), "{}", out.all());
}

#[test]
fn a_channel_commands_own_output_is_passed_through() {
    let (_root, work) = project("colour", BASE_CONFIG, "0.6.0-dev");
    write(&work, "scripts/record.sh", "#!/bin/sh\nprintf '\\033[32mgreen\\n'\n");
    commit_all(&work, "Colour");
    git(&work, &["push", "-q", "origin", "main"]);
    let out = apply(&work, &["deploy", "staging-home", "main"]);
    assert!(out.code == 0 && out.stdout.contains("\u{1b}[32mgreen"), "{}", out.all());
}

#[test]
fn an_older_git_is_refused_and_a_used_up_build_number_too() {
    let bins = tmp("old-git");
    let real = "#!/bin/sh\ncase \"$*\" in *version) echo git version 2.37.9;; *) exec /usr/bin/git \"$@\";; esac\n";
    executable(&bins, "git", real);
    let (_root, work) = project("old-git-work", &format!("{BASE_CONFIG}{}", run_path(&bins)), "0.6.0-dev");
    let out = edition(&work, &["status"]);
    assert!(out.code == 2 && out.stderr.contains("needs git 2.38"), "{}", out.all());

    let mut e = edition::ledger::Entry { platform: Some("ios".into()), build: Some("7".into()), ..Default::default() };
    assert_eq!(edition::ledger::next_build(&[e.clone()], "ios", 0), Ok(8));
    e.build = Some(u64::MAX.to_string());
    assert!(edition::ledger::next_build(&[e], "ios", 0).is_err());
}
