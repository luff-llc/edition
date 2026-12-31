# Edition

Release lines, tags, channels and a deploy ledger for a small shop that ships a library,
servers and apps from several repositories, much of it written by agents.

Edition answers three questions from files in the repository, not from memory:

- **May this ref go there?** Every channel (a staging server, a TestFlight group, a Play
  track, a production server) has a tier, and the tier decides which refs it accepts.
  The decision is made against the remote's live heads and tags.
- **What exactly will happen?** Every mutating command prints the plan first. A plan
  that leaves the machine runs only with the **receipt** its dry run issued: a random
  nonce bound to a SHA-256 of the plan, valid once, for 30 minutes, and only while the
  refs, the configuration, the environment and the remote are exactly as they were
  checked. Pushes are compare-and-swap, and deploy commands get the verified SHA.
- **What is deployed where?** Each deploy, pushed branch or tag, and forward-merge pull
  request is appended to a hash-chained ledger on its own branch (`edition/ledger`, so
  recording never moves `main`), with the commit, the
  tree, who ran it, the receipt and the steps that ran. `edition verify` checks the
  ledger, tags, version files and pinned dependencies against each other and the remote.

Edition orchestrates the tools a repository already has. It does not build, sign, upload
or hold credentials; it runs the command that does, as an argument list, at the commit
it has checked.

**Status: 0.1, in development.** What is described here is implemented and tested;
[docs/design.md](docs/design.md) covers the model, what is deliberately left out and what
comes next.

## The model in brief

- `main` carries the next version and builds as `X.Y.0-dev`, or as plain `X.Y.Z` when it ships
  where a suffix is refused (`[lines] dev_suffix = ""`, for the App Store).
- `release/X.Y` carries a shipped line and takes fixes; lines merge forward into `main`,
  never the reverse.
- Tags are made on release lines: `vX.Y.Z` for releases, `vX.Y.Z-rc.N` for candidates.
- Three tiers, built in and not configurable per channel:

| Tier | Accepts | Approval | Ledger |
| --- | --- | --- | --- |
| `dev` | any ref, on this machine | no | not recorded |
| `staging` | exactly the live tip of `main`, nothing else | no | recorded |
| `prod` | a release tag named explicitly, on the remote and on its release line, with every pinned dependency on a release tag | when the channel asks | recorded |

Release candidates are accepted only by prod channels of a review or testing kind that
set `allow_prerelease` (TestFlight external testing, Play closed testing); a production
server cannot set it.

## Install

```sh
cargo install --path .
```

Edition needs `git` on `PATH`. It uses Concordance's CLI when a repository configures a
catalog, and `gh` for forward-merge pull requests and to read the pull requests in flight
for a release line.

## Use

```sh
edition status                         # lines, tags, what each channel and platform holds
edition plan 0.6.0                     # what the release needs; what is still in flight for 0.6
edition verify --online                # every invariant; exit 1 on an error
edition run --line release/0.6 -- cargo test --locked
edition check                         # run the repository's configured release check
edition reuse -- cargo test --locked   # run unless an equivalent passing result answers it

edition deploy staging-home main       # dry run: prints the plan and a receipt
edition deploy staging-home main --apply --confirm <receipt>

edition cut 0.6                        # release/0.6 from main (then apply with its receipt)
edition bump 0.6.0 --apply             # every version file (local only)
edition rc 0.6.0                       # v0.6.0-rc.1, rc.2, ... rc.10 (numbered numerically)
edition tag 0.6.0                      # v0.6.0; refused while work for 0.6 is in flight
edition tag 0.6.0 --allow-in-flight 12 --note "ships in 0.6.1"   # leave one item out (recorded)
edition deploy production-home v0.6.0 --approved-by <name>
edition promote staging-home production-home   # what staging holds, if it is tagged

edition hotfix start 0.5 --apply       # hotfix/0.5.3 from release/0.5 (local only)
edition hotfix finish 0.5.3            # one plan: tag, publish, open the forward merge
edition forward                        # pull requests: release/* -> main

edition hooks install --apply          # pre-push: content check, versions, pins
edition notes                          # what the next build brings each channel; run it on a pull request
edition changelog testflight-internal  # every build and its notes, as Markdown
edition record --apply                 # uploads into the Concordance catalog (bump does it too)
edition ledger --channel staging-home
edition ledger migrate                 # move an in-tree ledger file to the ledger branch
edition ledger reconcile               # publish an outcome a crash or outage left pending
edition --version
```

A release is held while more work for its line is in flight, so it is not replaced
the moment it is tagged: `rc`, `tag` and `hotfix finish` refuse while a pull request into
`release/X.Y` or from one of the line's hotfix branches is open, or while the line's
changelog has "Unreleased" entries or names a later patch. `plan` lists each item. The
pull requests are read with gh, and a release is refused when they cannot be read.
`verify` warns about a release superseded within a week of its tag.

Every plan with outward steps refuses to run from a dirty tree or a detached HEAD, and
while the remote cannot be read. A staging or prod deploy, `cut`, `rc`, `tag`, `hotfix finish`,
`forward`, `ledger migrate` and `ledger reconcile` also need a checkout that is on the remote's `main` or a release line, since
their scripts and rules come from it. Read-only commands work offline and say the remote
state is unverified.

`edition run [--line BRANCH] [--every SECS] -- COMMAND [ARGS...]` requires a clean
tracked checkout at the live remote tip, or at commits made on top of it that are not
pushed yet, so a version commit can be checked before it is public. It uses the current branch by default. On
a detached HEAD, supply `--line`. Edition checks the tip every 60 seconds by default
and stops the command's process group if the line moves. It passes `EDITION_RUN_LINE`
and `EDITION_RUN_COMMIT` to the command, which otherwise inherits your environment.
If the remote becomes unreadable during a run, Edition warns once and keeps checking.
Commands run from the repository root.

Set `[release] check = ["cargo", "test"]` in `edition.toml` to make `edition check` run
that command on the current line. Release tag plans show the passing check and require
a passing result for the tag commit's own tree at the current release-line tip.

### Release notes and build numbers

With `notes = "changes"`, each change brings one file in its own pull request:

```toml
# changes/keep-search-place.toml
kind = "fix"
note = "Search keeps your place when you open a result."

# changes/speed.toml
kind = "feature"
note = "Listen at up to three times the speed."
item = "player.speed"        # its Concordance id; or, with no entry there, version = "1.4.0"
```

`kind` is `fix`, `better` (it was there and got better) or `feature`; they are listed under
Fixed, Better and New. `edition noted main` fails on a pull request that brings no note,
unless its last commit says `Note: none, WHY`.

A build collects the notes its channel has not had yet, per the ledger, and hands them to
the channel's command as `{notes}`, an `env` value, cut to what the store takes. No file is
moved or edited to make a build, and a file that is out is not reused. A feature is refused
in a build of any version but the one it is planned for, and a new `X.Y.0` waits for one. `platforms = ["ios"]` keeps a note to some platforms. The format is `Note` in
`src/notes.rs`, and the rules are the tests in `tests/notes.rs`.

`[platforms.ios] build_after = 78` has Edition number the builds: the next after every one
on the ledger, claimed there before the upload starts, so two builds never share one. The
command gets it as `{build}` and must stamp it.

### Reusing verified results

`edition check`, `edition run` and `edition reuse -- COMMAND` (any checkout, drafts
included) key every result by the bytes of every file the command can see (tracked files
as they are on disk, drafts, untracked files git does not ignore, link targets,
submodules and `[reuse] inputs`), the directory, the toolchain, the platform, the
declared environment, the command and the line and commit Edition gives it. An
equivalent request is answered by the passing result instead of a second run, and says
so; one already running on the machine is waited for (a kernel lock), not run beside. A
result is kept only if the source is unchanged when the run ends. Failures are never
reused, `--fresh` always runs, and `--independent-of WHO` never takes WHO's or an unnamed
producer's result (and refuses WHO). A tag needs a clean `edition check` pass of its
commit at the line tip and reads only records. Results are kept per machine and user,
shared by every checkout; `edition reuse key -- COMMAND` prints a key and its parts,
`edition reuse show KEY` a result and every request it answered. The rules are the
scenario tests in `tests/reuse.rs`.

```toml
[reuse]
toolchain = [["rustc", "-Vv"], ["cargo", "-V"]]   # default for cargo; replaces the defaults
platform = [["xcodebuild", "-version"]]            # beyond OS and architecture
env = ["RUSTFLAGS"]                                # digests of values, never the values
inputs = ["vendor/core.tgz"]                       # ignored files the check reads
```

Configured commands run with a cleared environment (`PATH`, `HOME`, `LANG`, `TMPDIR`
and the variables a channel declares), so a deploy script that needs a credential must
declare it, and must deploy the commit SHA it is given. Edition's own git and gh calls
also run with a cleared environment, with repository hooks off, and push to the remote
URL resolved when the plan was made; the plan shows every destination. The ledger's remote anchor is the
ledger branch: protect it against force pushes. Edition trusts every remote branch named like
a release line (`release/X.Y`) as it trusts `main`, whoever made it, so restrict on the remote
who may create or push `release/*` and release tags. Per-machine tool directories go in the
git-ignored `.edition/local.toml` (`[run] path_prepend`, `path_append`), under the same
directory rules, and are shown in every plan. If `concordance` is not on the run path, add
its directory there. The same file's `remote` and `main` say what a deploy takes as main when
that is not `origin/main`.

Exit codes: `0` success or a printed dry run, `1` refused or a failed step, `2` usage,
configuration or receipt error, `3` if `edition run` stopped because the line moved.
Otherwise `edition run` returns the command's exit code.

## Configuration

One `edition.toml` at the repository root. A short example:

```toml
product = "inkwell"

[[version_files]]
path = "Cargo.toml"
after = "[workspace.package]"
pattern = 'version = "{version}"'

[platforms.home]

[checks.test]
run = ["cargo", "test", "--workspace", "--locked"]

[channels.staging-home]
tier = "staging"
kind = "home"
target = "https://staging.example.com"
platform = "home"
checks = ["test"]
run = ["{var.deploy_script}", "release", "{commit}"]
probe = ["curl", "-fsS", "https://staging.example.com/healthz"]

[vars]
deploy_script = ""   # per machine: EDITION_VAR_DEPLOY_SCRIPT (printed by name only)

[remotes.origin]
public = true        # pushes are scanned for internal notes first
```

A running service on the staging or prod tier (any kind but a registry, a review kind or a
store) has one owner at a time, and its channel says how that is enforced:
`owner = { run = [...], pass = [...] }` puts the deploy inside an owner check. Edition runs
`run` followed by the channel's own `run`, so the check must run the rest of its arguments
and must refuse, running nothing, unless the caller owns the target. `{target_host}` is the
target's host. `pass` names variables copied from Edition's own environment into that step,
shown by name only, so the check can tell who is calling. A channel
that needs none says why: `owner = { none = "only one machine can reach it" }`.

Commands are argument lists, run directly. A placeholder (`{commit}`, `{version}`,
`{var.NAME}`, ...) must be a whole argument or environment value; `sh -c` is rejected.
Full examples for a fictional library with a home server and a fictional two-platform
app: [examples/library](examples/library/edition.toml) and
[examples/app](examples/app/edition.toml). Every key is described in
[docs/design.md](docs/design.md#configuration).

## Authentication

Edition pushes and reads with git and gh as you have set them up:

- HTTPS remotes use git's configured credential helper, from the system, global or
  repository configuration (for example `osxkeychain` from Homebrew's or Apple's git).
- SSH remotes use your ssh agent through `SSH_AUTH_SOCK`, which Edition passes through.
- gh uses its stored login, or a token variable you declare in `[run] tool_env` (such as
  `GH_TOKEN` or `GH_ENTERPRISE_TOKEN`).

Before git contacts a remote, Edition refuses if any git configuration file it would read
is writable by group or others or owned by another user, and every plan binds those files
so an edit between dry run and apply invalidates the receipt.

## Residual risks

- Same-UID access to receipt state: any process running as you can read and write
  `.edition/`, as it can the repository.
- Trust in your system and global git configuration, ssh configuration and credential
  helpers, which Edition uses as they are.
- Pull-request heads are mutable: Edition records the head SHA it checked, but the branch
  can move after the pull request is opened.
- A clone can tell that the ledger was rewritten only by the copy it kept, so the first time it
  reads a ledger branch there is nothing to compare, and Edition says so. A clone used with 0.2.0
  or older kept its copy in `refs/edition/ledger`, which is no longer read. Check it once by hand:
  `git fetch origin edition/ledger && git merge-base --is-ancestor refs/edition/ledger FETCH_HEAD && git update-ref -d refs/edition/ledger`.
  If the second command fails, the remote ledger was rewritten since that clone last read it.
- Ledger anchoring depends on a protected remote ledger branch. Entries are chained, not
  signed: whoever can push that branch can add one, and `requires`, build numbers and
  `status` believe it. A very high build number there raises every later one of that
  platform, and the highest there is stops them, until the branch is rewritten.
- A pin is read as text. Edition refuses a file that sets the same name in the other
  spellings it knows, but it does not know every file format: a comment that holds the
  released commit can satisfy the check while the build reads another line, written in a way
  Edition does not recognise or computed by a program. Review changes to pin files.
- A remote branch named like a release line counts as merged. Edition does not check who
  created it; the remote's branch rules must.
- The content check does not see a home path after a single `:` (`/bin:/home/...`), file and
  author names, or the content behind a Git LFS pointer.
- Locking is POSIX advisory locking, which some network filesystems do not honour.
- Signed-tag setups may need `GPG_TTY` or `GNUPGHOME` declared in `run.tool_env`.
- Output printed by configured channel commands is passed through to the terminal as-is;
  Edition does not redact it. What Edition prints itself, including the output of its own git
  and gh calls and of Concordance, has control characters such as colour codes written out.
- Edition does not read an `edition.toml` that another user owns, and has no setting to allow
  it: as root in a container, give the checkout to root or run as its owner.
- Trusting a group-writable directory (`[run] trust_group_writable`) lets any member of
  that group replace the tools Edition runs.
- The same goes for a group-writable directory that holds a git configuration file.
- Pending outcomes (`.edition/pending/`) are editable by processes running as the same
  user.
- A crash can leave a step recorded as `unknown`, which needs operator judgment at
  `edition ledger reconcile`.
- Concurrent writers to the working tree are outside the filesystem-safety boundary: the
  configured-path checks are not atomic.

## Development

```sh
cargo test        # unit tests, and scenario tests against temporary git repositories
cargo clippy --all-targets
```

The scenario tests create bare repositories as remotes and never touch the network.
Dependencies are kept to `serde`, `serde_json` and `toml`, at exact versions with default
features off. There is no `libc` dependency: the two `open(2)` flags Edition needs come
from a per-target table (macOS; Linux x86_64, aarch64 and arm), and other targets fail to
compile.

## License

Apache-2.0.
