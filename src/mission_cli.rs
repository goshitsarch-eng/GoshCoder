//! `goshcoder mission ...` and `/mission ...`: starting, inspecting and
//! operating the three-model engineering mission.

use std::{error::Error, fs, path::Path};

use crate::{
    mission::{GitMode, HumanDecision, ScopePolicy},
    mission_runtime::{Applied, Ctx, StartOptions},
    orchestrator::OperatorCommand,
    runtime::{self, PreparedSession},
    team,
};

pub const HELP: &str = "Usage: goshcoder mission <subcommand> [options]

  status                         Team, mission phase, assignment, progress, findings, accounting
  run [--max-turns <n>]          Drive the mission headlessly until it ends, pauses or needs the human
  start (--objective <text> | --objective-file <path>) [--roadmap <path>]... [--policy <policy>]
        [--exclude <text>]... [--git manual|local-checkpoints|verified-publish] [--budget <usd>]
        [--title <text>] [--notes <file>]
                                 Start a mission; the next `goshcoder` session in this workspace runs it
  pause [note]                   Hold the mission; in-flight work stops, nothing is lost
  resume                         Continue a paused mission
  abandon [note]                 End the mission without completing it
  decide <request-id> <approve|deny|direct|abandon> [--note <text>]
                                 Answer an outstanding human request
  archive                        Move a finished mission to the archive
  log [count]                    Show the most recent journal events
  team                           Show the configured Coder, Advisor and Engineering Lead
  migrate [--apply] [--force] [--legacy-state <file>]
                                 Preview (or apply) the migration from 2.3.x/2.4.x configuration and state

Policies: strict-task-scope, approved-roadmap-progression,
approved-roadmap-with-bounded-improvements, ask-before-material-expansion.
";

/// `goshcoder mission ...`
pub fn command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let Some(sub) = arguments.first().map(String::as_str) else {
        print!("{HELP}");
        return Ok(());
    };
    if matches!(sub, "help" | "-h" | "--help") {
        print!("{HELP}");
        return Ok(());
    }
    let read_only = matches!(sub, "status" | "log" | "team");
    if sub == "run" {
        return run_command(&arguments[1..]);
    }
    if sub == "migrate" {
        return migrate_command(&arguments[1..]);
    }
    let catalog = std::sync::Arc::new(crate::catalog::Catalog::with_default_credentials()?);
    let responder = crate::providers::assistant_responder_from_catalog(
        std::sync::Arc::clone(&catalog),
        crate::providers::ProviderConfig::default(),
    )?;
    let config = runtime::SessionConfig {
        allow_unselected_model: true,
        no_session: true,
        enable_tools: false,
        quiet: true,
        auto_read_only: read_only,
        ..runtime::SessionConfig::default()
    };
    let prepared = runtime::prepare_session(catalog.as_ref(), config, Some(responder), Vec::new())?;
    prepared.mission.set_record_only();
    let output = run(&prepared, arguments)?;
    println!("{output}");
    Ok(())
}

/// `/mission ...` inside a session.
pub fn slash(prepared: &PreparedSession, rest: &str) -> Result<String, String> {
    let arguments = split_args(rest);
    if arguments.is_empty() {
        return Ok(prepared.mission.status_text());
    }
    if arguments[0] == "run" {
        return Err(
            "This session already runs the mission. `goshcoder mission run` is for a terminal without one."
                .to_owned(),
        );
    }
    run(prepared, &arguments)
}

/// What to say about an operator command that was accepted.
fn applied(prepared: &PreparedSession, applied: Applied, done: &str) -> String {
    match applied {
        Applied::Forwarded => format!(
            "Sent to the GoshCoder session that is running this mission; it acts on it within a second or two. ({done})"
        ),
        Applied::Here if prepared.config.no_session && prepared.mission.is_running() => format!(
            "{done} Open `goshcoder` in this workspace, or use `goshcoder mission run`, to go on with it."
        ),
        Applied::Here => done.to_owned(),
    }
}

fn run(prepared: &PreparedSession, arguments: &[String]) -> Result<String, String> {
    let ctx = Ctx {
        session: Some(&prepared.runtime),
        advisor: Some(&prepared.advisor),
    };
    let mission = &prepared.mission;
    let sub = arguments.first().map(String::as_str).unwrap_or("status");
    let rest = &arguments[1.min(arguments.len())..];
    match sub {
        "status" => Ok(mission.status_text()),
        "run" => run_headless(prepared, rest),
        "team" => {
            let team = mission.team();
            let mut out = String::new();
            for role in crate::mission::Role::ALL {
                let config = team.role(role);
                out.push_str(&format!(
                    "{:<17} {}\n",
                    format!("{}:", role.title()),
                    if config.primary.is_configured() {
                        config.primary.reference()
                    } else {
                        "not configured".to_owned()
                    }
                ));
                for (i, fallback) in config.fallbacks.iter().enumerate() {
                    out.push_str(&format!("  fallback {}: {}\n", i + 1, fallback.reference()));
                }
            }
            out.push_str(&format!(
                "Review each assignment: {}; revision rounds before a dispute: {}; audit every {} assignments\n",
                team.review.review_each_assignment,
                team.review.max_revision_rounds,
                team.review.audit_every_assignments
            ));
            out.push_str(&format!(
                "Verification: {}\n",
                if team.verification.commands.is_empty() {
                    "the Coder's own foreground runs".to_owned()
                } else {
                    team.verification.commands.join(" && ")
                }
            ));
            out.push_str(&format!(
                "Git: {}; budget: {}\n",
                team.git.mode.as_str(),
                team.budget
                    .max_spend_usd
                    .map(|v| if v > 0.0 {
                        format!("${v:.2}")
                    } else {
                        "$0.00 (no metered spending)".to_owned()
                    })
                    .unwrap_or_else(|| "no metered limit".to_owned())
            ));
            for source in mission.team_sources() {
                out.push_str(&format!("Source: {}\n", source.display()));
            }
            for issue in team::validate(&team, Some(&prepared.catalog)) {
                out.push_str(&format!(
                    "{}: {}: {}\n",
                    match issue.severity {
                        team::Severity::Error => "ERROR",
                        team::Severity::Warning => "warning",
                    },
                    issue.path,
                    issue.message
                ));
            }
            Ok(out)
        }
        "start" => {
            let options = parse_start(rest, mission.workspace_root())?;
            let id = mission.start(options, ctx)?;
            let mut out = format!("Mission {id} started.\n");
            if prepared.config.no_session {
                out.push_str("Open `goshcoder` in this workspace to run it; the team picks up where the record says.\n");
            }
            out.push_str(&mission.status_text());
            Ok(out)
        }
        "pause" => {
            let to = mission.operator(
                OperatorCommand::Pause {
                    note: rest.join(" "),
                },
                ctx,
            )?;
            Ok(applied(prepared, to, "Mission paused."))
        }
        "resume" => {
            let to = mission.operator(OperatorCommand::Resume, ctx)?;
            Ok(applied(prepared, to, "Mission resumed."))
        }
        "abandon" => {
            let to = mission.operator(
                OperatorCommand::Abandon {
                    note: rest.join(" "),
                },
                ctx,
            )?;
            Ok(applied(
                prepared,
                to,
                "Mission abandoned. The next `mission start` archives it.",
            ))
        }
        "decide" => {
            let request_id: u64 = rest
                .first()
                .and_then(|s| s.parse().ok())
                .ok_or("decide needs the request id shown in status")?;
            let choice = rest.get(1).map(String::as_str).unwrap_or("");
            let note = flag_value(rest, "--note").unwrap_or_default();
            let decision = match choice {
                "approve" | "yes" => HumanDecision::Approve { note },
                "deny" | "no" => HumanDecision::Deny { note },
                "direct" => HumanDecision::Direct {
                    instructions: if note.is_empty() {
                        return Err("direct needs --note <instructions>".into());
                    } else {
                        note
                    },
                },
                "abandon" => HumanDecision::Abandon { note },
                other => {
                    return Err(format!(
                        "unknown decision `{other}`: approve, deny, direct or abandon"
                    ));
                }
            };
            let to = mission.operator(
                OperatorCommand::Decide {
                    request_id,
                    decision,
                },
                ctx,
            )?;
            Ok(applied(
                prepared,
                to,
                &format!("Decision recorded for request #{request_id}."),
            ))
        }
        "archive" => match mission.archive_finished()? {
            Some(path) => Ok(format!("Archived to {}.", path.display())),
            None => Ok("No mission to archive.".to_owned()),
        },
        "log" => {
            let count: u64 = rest.first().and_then(|s| s.parse().ok()).unwrap_or(20);
            let Some(snapshot) = mission.snapshot() else {
                return Ok("No mission in this workspace.".to_owned());
            };
            let events = mission
                .store()
                .read_events(snapshot.journal_seq.saturating_sub(count))
                .map_err(|e| e.to_string())?;
            let mut out = String::new();
            for event in events {
                let when = time::OffsetDateTime::from_unix_timestamp(event.at_ms / 1000)
                    .ok()
                    .and_then(|t| {
                        t.format(&time::format_description::well_known::Rfc3339)
                            .ok()
                    })
                    .unwrap_or_default();
                let payload = match event
                    .payload
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                {
                    Some(text) => crate::mission::clip(text.trim(), 300),
                    None => crate::mission::clip(&event.payload.to_string(), 300),
                };
                out.push_str(&format!(
                    "#{} {when} {}: {payload}\n",
                    event.seq, event.kind
                ));
            }
            if out.is_empty() {
                out.push_str("No journal events yet.\n");
            }
            Ok(out)
        }
        other => Err(format!("unknown mission subcommand `{other}`\n{HELP}")),
    }
}

fn parse_start(args: &[String], workspace: &Path) -> Result<StartOptions, String> {
    let mut options = StartOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let value = |name: &str| -> Result<String, String> {
            args.get(i + 1)
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match arg {
            "--objective" => {
                options.objective = value(arg)?;
                i += 2;
            }
            "--objective-file" => {
                let path = value(arg)?;
                let full = if Path::new(&path).is_absolute() {
                    Path::new(&path).to_path_buf()
                } else {
                    workspace.join(&path)
                };
                options.objective = fs::read_to_string(&full)
                    .map_err(|e| format!("cannot read {}: {e}", full.display()))?;
                i += 2;
            }
            "--roadmap" => {
                options.roadmap_paths.push(value(arg)?);
                i += 2;
            }
            "--policy" => {
                let text = value(arg)?;
                options.scope_policy = Some(
                    ScopePolicy::parse(&text).ok_or_else(|| format!("unknown policy `{text}`"))?,
                );
                i += 2;
            }
            "--exclude" => {
                options.exclusions.push(value(arg)?);
                i += 2;
            }
            "--boundary" => {
                options.workspace_boundaries.push(value(arg)?);
                i += 2;
            }
            "--git" => {
                let text = value(arg)?;
                options.git_mode = Some(
                    GitMode::parse(&text).ok_or_else(|| format!("unknown git mode `{text}`"))?,
                );
                i += 2;
            }
            "--budget" => {
                let text = value(arg)?;
                options.max_spend_usd = Some(
                    text.trim_start_matches('$')
                        .parse::<f64>()
                        .map_err(|_| format!("budget `{text}` is not a number"))?,
                );
                i += 2;
            }
            "--title" => {
                options.title = Some(value(arg)?);
                i += 2;
            }
            "--notes" => {
                options.progress_file = Some(value(arg)?);
                i += 2;
            }
            other if other.starts_with("--") => return Err(format!("unknown option `{other}`")),
            _ => {
                // Bare words are the objective.
                if !options.objective.is_empty() {
                    options.objective.push(' ');
                }
                options.objective.push_str(arg);
                i += 1;
            }
        }
    }
    if options.objective.trim().is_empty() {
        return Err("start needs --objective <text> or --objective-file <path>".into());
    }
    Ok(options)
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

/// Splits a slash-command tail into arguments, honoring double quotes.
fn split_args(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// `goshcoder mission run`: a session without an interface that drives the
/// mission until it completes, pauses, awaits the human, or a turn bound is
/// reached. This is how unattended runs and tests execute.
fn run_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let catalog = std::sync::Arc::new(crate::catalog::Catalog::with_default_credentials()?);
    let responder = crate::providers::assistant_responder_from_catalog(
        std::sync::Arc::clone(&catalog),
        crate::providers::ProviderConfig::default(),
    )?;
    let agent_dir = crate::config::agent_dir();
    let cwd = std::env::current_dir()?;
    let trusted = crate::config::is_project_trusted(
        &crate::resources::ResourcePaths::new(&cwd, &agent_dir)
            .map_or_else(|_| cwd.clone(), |paths| paths.project_root()),
    );
    let (team, _) = team::load_effective(&agent_dir, Some(&cwd), trusted)?;
    let model_ref = team.coder.primary.reference();
    if model_ref.is_empty() {
        return Err("the team has no Coder configured; run `goshcoder setup` first".into());
    }
    let config = runtime::SessionConfig {
        model_ref,
        thinking: team.coder.primary.reasoning.clone(),
        enable_tools: true,
        quiet: true,
        agent_permissions: crate::agents::Permissions::Full,
        permissions_from_flag: true,
        tools_from_flag: true,
        advisor: crate::advisor_runtime::AdvisorUse::Settings,
        ..runtime::SessionConfig::default()
    };
    let prepared = runtime::prepare_session(catalog.as_ref(), config, Some(responder), Vec::new())?;
    let output = run_headless(&prepared, arguments)?;
    println!("{output}");
    Ok(())
}

fn run_headless(prepared: &PreparedSession, args: &[String]) -> Result<String, String> {
    let number = |name: &str, default: u64| -> Result<u64, String> {
        match flag_value(args, name) {
            None if args.iter().any(|a| a == name) => Err(format!("{name} needs a number")),
            None => Ok(default),
            Some(value) => value
                .parse()
                .map_err(|_| format!("{name} needs a whole number, not {value:?}")),
        }
    };
    let max_turns = number("--max-turns", 10_000)?;
    let max_minutes = number("--max-minutes", 0)?;
    let mission = &prepared.mission;
    if !mission.has_mission() {
        return Err(
            "no mission in this workspace; start one with `goshcoder mission start`".into(),
        );
    }
    let ctx = Ctx {
        session: Some(&prepared.runtime),
        advisor: Some(&prepared.advisor),
    };
    let started = std::time::Instant::now();
    let agent = prepared.runtime.agent().clone();
    let notices = prepared.runtime.notice_sender();
    let retry = crate::turns::RetryPolicy::default();
    let mut turns = 0u64;
    let mut idle_polls = 0u32;
    let mut log = String::new();
    let say = |line: &str, log: &mut String| {
        println!("{line}");
        log.push_str(line);
        log.push('\n');
    };
    mission.restart(ctx)?;
    loop {
        mission.pump(ctx);
        for notice in mission.drain_notices() {
            say(&format!("[mission] {notice}"), &mut log);
        }
        for notice in prepared.runtime.drain_notices() {
            if notice.kind != crate::mission_runtime::NOTICE_KIND {
                say(&format!("[session] {}", notice.text), &mut log);
            }
        }
        let snapshot = mission.snapshot().ok_or("mission vanished")?;
        if snapshot.phase.is_terminal() {
            say(
                &format!("[mission] ended: {}", snapshot.phase.title()),
                &mut log,
            );
            break;
        }
        if snapshot.phase == crate::mission::Phase::AwaitingHuman {
            say(
                "[mission] awaiting a human decision; see `goshcoder mission status`",
                &mut log,
            );
            break;
        }
        if snapshot.paused_by_operator {
            say("[mission] paused by the operator", &mut log);
            break;
        }
        if max_minutes > 0 && started.elapsed().as_secs() >= max_minutes.saturating_mul(60) {
            say(
                &format!(
                    "[mission] time bound {max_minutes} min reached; the work stays recorded for the next run"
                ),
                &mut log,
            );
            break;
        }
        if let Some(pending) = mission.take_coder_dispatch(ctx) {
            if turns >= max_turns {
                say(
                    &format!(
                        "[mission] turn bound {max_turns} reached; the dispatch stays recorded for the next run"
                    ),
                    &mut log,
                );
                break;
            }
            turns += 1;
            idle_polls = 0;
            say(
                &format!("[coder] turn {turns}: {}", pending.activity),
                &mut log,
            );
            // The turn runs beside this loop, so a pause or a decision from
            // another terminal reaches it, and jobs are followed, meanwhile.
            let result = std::thread::scope(|scope| {
                let turn = scope.spawn(|| {
                    crate::turns::run_message(&agent, pending.message, &retry, Some(&notices))
                });
                while !turn.is_finished() {
                    mission.pump(ctx);
                    if let Some(event) = prepared
                        .background
                        .wait_next_event(std::time::Duration::from_millis(100))
                    {
                        mission.background_event(&event, ctx);
                    }
                }
                turn.join()
                    .unwrap_or_else(|_| Err("the Coder's turn stopped unexpectedly".to_owned()))
            });
            let (failed, error) = match result {
                Ok(_) => (false, None),
                Err(e) => (true, Some(e)),
            };
            if let Some(e) = &error {
                say(&format!("[coder] turn failed: {e}"), &mut log);
            }
            mission.coder_turn_ended(ctx, failed, error.as_deref());
            continue;
        }
        // Wait for a worker, a job or a retry timer.
        let waited = prepared
            .background
            .wait_next_event(std::time::Duration::from_millis(250));
        if let Some(event) = waited {
            // The manager hands events out once; keep the record current and
            // tell the mission.
            mission.background_event(&event, ctx);
            for event in prepared.background.drain_events() {
                mission.background_event(&event, ctx);
            }
            idle_polls = 0;
            continue;
        }
        for event in prepared.background.drain_events() {
            mission.background_event(&event, ctx);
            idle_polls = 0;
        }
        idle_polls += 1;
        if idle_polls > 4 * 60 * 60
            && snapshot.inflight.is_none()
            && snapshot.waiting_for_jobs.is_empty()
        {
            say(
                "[mission] nothing in flight for an hour; stopping this run",
                &mut log,
            );
            break;
        }
    }
    log.push_str(&mission.status_text());
    Ok(log)
}

/// `goshcoder mission migrate`: preview, and with `--apply` write, the 3.0
/// team and mission derived from 2.x files. Never touches the legacy files.
fn migrate_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let agent_dir = crate::config::agent_dir();
    let workspace = std::env::current_dir()?;
    let legacy_state = flag_value(arguments, "--legacy-state").map(std::path::PathBuf::from);
    let sources = crate::migration::locate(&agent_dir, &workspace, legacy_state.as_deref());
    if !sources.any() {
        println!(
            "No 2.x configuration or state found under {} for {}.",
            agent_dir.display(),
            workspace.display()
        );
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    let preview = crate::migration::preview(&agent_dir, &workspace, &sources, now)?;
    print!("{}", crate::migration::format_preview(&preview));
    if arguments.iter().any(|a| a == "--apply") {
        let force = arguments.iter().any(|a| a == "--force");
        let done = crate::migration::apply(&agent_dir, &workspace, &preview, force, now)?;
        println!("\nApplied:");
        for line in done {
            println!("  {line}");
        }
    } else {
        println!("\nPreview only. Re-run with --apply to write team.json and the mission record.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_options_parse() {
        let args: Vec<String> = [
            "--objective",
            "Build it",
            "--roadmap",
            "ROADMAP.md",
            "--policy",
            "approved-roadmap-with-bounded-improvements",
            "--exclude",
            "no flashing",
            "--git",
            "local-checkpoints",
            "--budget",
            "$25",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let options = parse_start(&args, Path::new("/w")).unwrap();
        assert_eq!(options.objective, "Build it");
        assert_eq!(options.roadmap_paths, vec!["ROADMAP.md"]);
        assert_eq!(
            options.scope_policy,
            Some(ScopePolicy::ApprovedRoadmapWithBoundedImprovements)
        );
        assert_eq!(options.exclusions, vec!["no flashing"]);
        assert_eq!(options.git_mode, Some(GitMode::LocalCheckpoints));
        assert_eq!(options.max_spend_usd, Some(25.0));
        assert!(parse_start(&[], Path::new("/w")).is_err());
    }

    #[test]
    fn slash_args_honor_quotes() {
        assert_eq!(
            split_args(r#"start --objective "Build the thing" --git manual"#),
            vec!["start", "--objective", "Build the thing", "--git", "manual"]
        );
    }
}
