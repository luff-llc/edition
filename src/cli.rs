//! Argument parsing (no dependency) and dispatch.

use crate::commands::{self, Ctx};
use crate::config::{self, Loaded};
use crate::git::Git;
use crate::steps::Mode;

pub const USAGE: &str = "edition: release lines, tags, channels and a deploy ledger

USAGE
  edition status                         lines, tags, what each channel holds
  edition plan <X.Y.Z>                   what a release needs and what is still in flight for it
  edition parity inspect <version>       validate source roots and show carried-item readiness
  edition bump <version>                 set every version file (local)
  edition cut <X.Y>                      create release/X.Y from main
  edition rc <X.Y.Z>                     next pre-release tag on the line
  edition tag <X.Y.Z>                    final release tag on the line
  edition hotfix start <X.Y>             start a hotfix branch off release/X.Y
  edition hotfix finish <X.Y.Z>          tag the hotfix, then merge the line forward
  edition forward                        pull requests merging release lines into main
  edition deploy <channel> <ref>         put a ref on a channel (tier policy enforced)
  edition promote <from> <to>            deploy what one channel holds to another
  edition check-push <remote> [<url>]    content, version and pin checks for a push
  edition hooks install                  install the pre-push hook that runs check-push
  edition verify [--online]              check every invariant (exit 1 on error); warns about
                                         a release superseded within days of its tag
  edition run [--line BRANCH] [--every SECS] -- COMMAND [ARGS...]
                                         run while the checkout is the remote line's tip
  edition check                          run [release] check on the current line
  edition reuse -- COMMAND [ARGS...]     run COMMAND on this checkout (drafts included) unless
                                         an equivalent passing result answers it
  edition reuse key -- COMMAND [ARGS...] print the result key and what it is made of
  edition reuse show <key>               print a result and every request it answered
  edition notes [<channel>]              what the next build of HEAD brings to a channel, or to
                                         each: run that on a pull request (exit 1
                                         when its notes or a feature's plan would refuse it)
  edition noted <base>                   whether the change since <base> brings a note, or its
                                         last commit says `Note: none, WHY` (exit 1 if not)
  edition changelog <channel>            every build a channel got and its notes, as Markdown
  edition record                         write uploads into the Concordance catalog (local; bump
                                         does it too)
  edition ledger [--channel C]           print the ledger (from the ledger branch)
  edition ledger migrate                 move an in-tree ledger file to the ledger branch
  edition ledger reconcile [--abandon]   publish outcomes a crash or outage left unpublished
  edition --version | --help

OPTIONS
  -C, --config <path>   edition.toml (default: found in this directory or a parent)
  --root <dir>          the repository the config describes (default: the config's directory)
  --apply               run local steps (default: dry run that prints every command)
  --confirm <receipt>   run outward steps: the receipt the dry run of this exact plan printed
  --online              read the remote live for status, plan and verify (outward plans always do)
  --by <who>            recorded actor (default $EDITION_ACTOR, then git user.name)
  --build <label>       build label for app channels (not where the ledger counts builds)
  --approved-by <who>   approval for prod channels that need one
  --at <ref>            commit to cut or tag (default: the branch tip)
  --note <text>         note recorded in the ledger
  --channel <name>      ledger filter
  --allow-finding <id>  let one named content-check finding through (recorded)
  --allow-in-flight <ref>  release although this in-flight item (a pull request #N, or
                        an id `plan` prints) stays out; repeatable, recorded
  --fresh               check, run, reuse: run even when a passing result would answer
  --independent-of <who>  check, run, reuse: never reuse a result <who> produced; refused
                        when you are <who>
  --request <id>        check, run, reuse: the request this answers (default $GALLEY_REQUEST)

ENVIRONMENT
  EDITION_ACTOR         recorded actor
  EDITION_EVENTS        append JSON-lines events here (`-` for standard error)
  EDITION_VAR_<NAME>    machine-specific values for {var.name}; printed by name, never recorded
  EDITION_RESULTS       where this machine keeps results (default ~/.local/state/edition/results)
  GALLEY_REQUEST        the Galley ask a check answers, recorded with its result

Tiers: dev (any ref, local, unrecorded), staging (tip of main only), prod (final release
tag on a release line, on the remote, every pin on a release tag).";

#[derive(Default)]
struct Opts {
    config: Option<String>,
    root: Option<String>,
    apply: bool,
    confirm: Option<String>,
    online: bool,
    by: Option<String>,
    build: Option<String>,
    approved_by: Option<String>,
    at: Option<String>,
    note: Option<String>,
    channel: Option<String>,
    allow_findings: Vec<String>,
    allow_in_flight: Vec<String>,
    abandon: bool,
    pos: Vec<String>,
    run_line: Option<String>,
    run_every: Option<u64>,
    run_command: Vec<String>,
    fresh: bool,
    independent_of: Option<String>,
    request: Option<String>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().cloned().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "-C" | "--config" => o.config = Some(val(a)?),
            "--root" => o.root = Some(val(a)?),
            "--apply" => o.apply = true,
            "--confirm" => {
                let r = val(a)?;
                if !crate::util::valid_receipt(&r) {
                    return Err("--confirm takes the receipt a dry run printed: 32 lowercase hex characters".into());
                }
                o.confirm = Some(r);
            }
            "--online" => o.online = true,
            "--by" => o.by = Some(val(a)?),
            "--build" => o.build = Some(val(a)?),
            "--approved-by" => o.approved_by = Some(val(a)?),
            "--at" => o.at = Some(val(a)?),
            "--note" => o.note = Some(val(a)?),
            "--channel" => o.channel = Some(val(a)?),
            "--allow-finding" => o.allow_findings.push(val(a)?),
            "--allow-in-flight" => o.allow_in_flight.push(val(a)?),
            "--abandon" => o.abandon = true,
            "--fresh" => o.fresh = true,
            "--independent-of" => o.independent_of = Some(val(a)?),
            "--request" => o.request = Some(val(a)?),
            "--line" if o.pos == ["run"] => o.run_line = Some(val(a)?),
            "--every" if o.pos == ["run"] => {
                o.run_every = Some(
                    val(a)?
                        .parse::<u64>()
                        .ok()
                        .filter(|&s| s > 0)
                        .ok_or("--every needs a positive whole number of seconds")?,
                );
            }
            "--" if o.pos == ["run"] || o.pos == ["reuse"] || o.pos == ["reuse", "key"] => {
                o.run_command.extend(it.cloned());
                break;
            }
            s if s.starts_with('-') && s != "-" => return Err(format!("unknown option {s}")),
            s => o.pos.push(s.to_string()),
        }
    }
    Ok(o)
}

pub fn run(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("-V" | "--version")) {
        crate::say!("edition {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if args.iter().take_while(|a| *a != "--").any(|a| a == "-h" || a == "--help") {
        crate::say!("{USAGE}");
        return 0;
    }
    if args.is_empty() || matches!(args[0].as_str(), "help") {
        crate::say!("{USAGE}");
        return if args.is_empty() { 2 } else { 0 };
    }
    let o = match parse(args) {
        Ok(o) => o,
        Err(e) => {
            crate::warn!("edition: {e}\n\n{USAGE}");
            return 2;
        }
    };
    match dispatch(o) {
        Ok(code) => code,
        Err(e) => {
            crate::warn!("edition: {}", crate::util::redact(&e));
            2
        }
    }
}

fn need<'a>(pos: &'a [String], i: usize, what: &str) -> Result<&'a str, String> {
    pos.get(i).map(String::as_str).ok_or_else(|| format!("missing {what}"))
}

fn dispatch(o: Opts) -> Result<i32, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let path = config::find(o.config.as_deref(), &cwd)?;
    let mut l = Loaded::load(&path)?;
    if let Some(r) = &o.root {
        let dir = crate::util::resolve_path(&cwd, r);
        l.root = dir.canonicalize().map_err(|e| format!("--root {}: {e}", dir.display()))?;
        l.check_run_path()?;
    }
    if o.pos.first().is_some_and(|cmd| cmd == "parity") {
        return match o.pos.as_slice() {
            [_, step, version] if step == "inspect" => crate::concordance::inspect(&l, version),
            _ => Err("usage: edition parity inspect <version>".into()),
        };
    }
    let git = Git::with_env(&l.root, &l.run_path(), &l.cfg.run.tool_env);
    git.check_version()?;
    let by =
        o.by.clone()
            .or_else(|| std::env::var("EDITION_ACTOR").ok().filter(|s| !s.is_empty()))
            .or_else(|| git.user_name())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate::results::UNNAMED.into());
    let ask = crate::results::Ask {
        fresh: o.fresh,
        independent_of: o.independent_of.as_ref().map(|s| s.trim().to_string()),
        request: crate::results::request_id(o.request.clone()),
        by: by.clone(),
    };
    let report = |result: Result<i32, String>| {
        Ok(result.unwrap_or_else(|reason| {
            crate::warn!("edition: {}", crate::util::redact(&reason));
            1
        }))
    };
    if let Some("run" | "check") = o.pos.first().map(String::as_str) {
        let command = if o.pos == ["check"] {
            match l.cfg.release.as_ref().and_then(|release| release.check.as_deref()) {
                Some(check) => check,
                None => {
                    crate::warn!("edition: configure [release] check in edition.toml first");
                    return Ok(1);
                }
            }
        } else if o.pos == ["run"] && !o.run_command.is_empty() {
            &o.run_command
        } else {
            return Err(
                "usage: edition check or edition run [--line BRANCH] [--every SECS] -- COMMAND [ARGS...]".into()
            );
        };
        let release = o.pos == ["check"];
        return report(crate::run::on_line(&l, git, o.run_line, o.run_every.unwrap_or(60), command, ask, release));
    }
    if o.pos.first().is_some_and(|c| c == "reuse") {
        return match (o.pos.get(1).map(String::as_str), o.run_command.is_empty()) {
            (None, false) => report(crate::run::anywhere(&l, git, &o.run_command, ask)),
            (Some("key"), false) => report(commands::reuse_key(&l, &git, &o.run_command)),
            (Some("show"), true) => report(commands::reuse_show(&l, need(&o.pos, 2, "result key")?)),
            _ => Err("usage: edition reuse [--fresh] [--independent-of WHO] -- COMMAND, edition reuse key -- COMMAND, or edition reuse show KEY".into()),
        };
    }
    let ctx = Ctx {
        l,
        git,
        mode: Mode { apply: o.apply, confirm: o.confirm.clone() },
        by,
        online: o.online,
        build: o.build.clone(),
        approved_by: o.approved_by.clone(),
        at: o.at.clone(),
        note: o.note.clone(),
        allow_findings: o.allow_findings.clone(),
        allow_in_flight: o.allow_in_flight.clone(),
    };
    let p = &o.pos;
    let cmd = need(p, 0, "command")?;
    match cmd {
        "status" => commands::status(&ctx),
        "plan" => commands::plan(&ctx, need(p, 1, "version")?),
        "bump" => commands::bump(&ctx, need(p, 1, "version")?),
        "noted" => commands::noted(&ctx, need(p, 1, "base (the branch the pull request goes to)")?),
        "record" => commands::record_uploads(&ctx),
        "notes" => commands::notes(&ctx, p.get(1).map(String::as_str)),
        "changelog" => commands::changelog(&ctx, need(p, 1, "channel")?),
        "cut" => commands::cut(&ctx, need(p, 1, "line (X.Y)")?),
        "rc" => commands::rc(&ctx, need(p, 1, "version")?),
        "tag" => commands::tag(&ctx, need(p, 1, "version")?),
        "hotfix" => match need(p, 1, "start or finish")? {
            "start" => commands::hotfix_start(&ctx, need(p, 2, "line (X.Y)")?),
            "finish" => commands::hotfix_finish(&ctx, need(p, 2, "version")?),
            other => Err(format!("unknown hotfix step {other}")),
        },
        "forward" => commands::forward(&ctx),
        "deploy" => commands::deploy(&ctx, need(p, 1, "channel")?, need(p, 2, "ref")?),
        "promote" => commands::promote(&ctx, need(p, 1, "from channel")?, need(p, 2, "to channel")?),
        "hooks" => match need(p, 1, "install")? {
            "install" => commands::hooks_install(&ctx),
            other => Err(format!("unknown hooks step {other}")),
        },
        "check-push" => crate::content::check_push(&ctx.l, &ctx.git, need(p, 1, "remote")?),
        "verify" | "doctor" => {
            let r = crate::verify::run(&ctx.l, ctx.online);
            r.print();
            Ok(if r.errors.is_empty() { 0 } else { 1 })
        }
        "ledger" => match p.get(1).map(String::as_str) {
            Some("migrate") => commands::ledger_migrate(&ctx),
            Some("reconcile") => commands::ledger_reconcile(&ctx, o.abandon),
            Some(other) => Err(format!("unknown ledger step {other}")),
            None => commands::ledger_cmd(&ctx, o.channel.as_deref()),
        },
        other => Err(format!("unknown command {other}\n\n{USAGE}")),
    }
}
