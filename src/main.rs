pub mod activity;
pub mod advisor;
pub mod advisor_policy;
pub mod advisor_runtime;
mod advisor_ui;
pub mod agent;
pub mod agents;
pub mod agents_acp;
pub mod agents_claude;
pub mod agents_codex;
pub mod agents_muse;
pub mod agents_relay;
pub mod agents_rpc;
pub mod aperture;
pub mod aperture_cli;
pub mod aperture_mcp;
pub mod aperture_tools;
pub mod attachments;
pub mod auto_config;
pub mod auto_lifecycle;
pub mod auto_runtime;
pub mod auto_ui;
pub mod background;
pub mod bedrock;
pub mod briefs;
pub mod btw;
pub mod btw_runtime;
pub mod catalog;
pub mod compaction;
pub mod computeruse;
pub mod config;
pub mod decision;
pub mod discovery;
pub mod export_html;
pub mod failover;
pub mod git_auto;
pub mod google_auth;
mod line_editor;
pub mod llm;
pub mod markdown;
pub mod mcp;
pub mod mcp_client;
pub mod mcp_config;
pub mod mcp_http;
pub mod mcp_manager;
pub mod migration;
pub mod mission;
pub mod mission_cli;
pub mod mission_runtime;
pub mod mission_scope;
pub mod mission_store;
pub mod mistral;
pub mod oauth;
pub mod omni_cli;
pub mod omni_prompt_tools;
pub mod omniroute;
pub mod orchestrator;
pub mod planner_runtime;
pub mod plannotator;
pub mod presets;
pub mod process;
pub mod prompts;
pub mod provider_cli;
pub mod provider_usage;
pub mod providers;
pub mod ralph;
pub mod ralph_cli;
pub mod ralph_runtime;
pub mod resources;
pub mod runtime;
pub mod session;
pub mod session_picker;
pub mod sessionlog;
pub mod sessions;
pub mod setup_wizard;
mod state;
pub mod stream;
pub mod summarizer;
pub mod team;
pub mod tools;
mod tui_login;
pub mod turns;
mod ui;
#[cfg(test)]
mod v240_tests;
#[cfg(test)]
mod v243_tests;
pub mod webaccess;

use std::{
    collections::BTreeSet,
    error::Error,
    io::{self, BufRead, IsTerminal, Write},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyEventKind, KeyboardEnhancementFlags, MouseEventKind, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode,
    },
};
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::state::{Action, App, Message, MessageRole};

const SESSION_FLAGS: &str = r#"Flags:
  -m, -model <ref>      Model as provider/model, or a bare id when unambiguous
  -s, -system <text>    System prompt
  -thinking <level>     off, minimal, low, medium (default), high, xhigh, max
  -tools[=false]        Built-in file, shell and web tools (on in chat)
  -ralph[=false]        Long-running Ralph loops (on in chat unless -tools=false)
  -advisor[=false]      Use the model advisor for this session, or not (default: as saved)
  -auto[=manual|assisted|full]
                        Intelligent Auto Mode powered by TypeSafe Jev (default: manual)
  -agent-permissions <ask|full>
                        Whether a coding agent GoshCoder runs asks before a step (ask,
                        the default) or runs in its own allow-everything mode: every
                        tool, nothing asked, no sandbox (full; -yolo is the same, and
                        with an agent it brings -tools). Planning and the advisor stay
                        read-only
  -planner              Start in Planner review mode (-plan is an alias)
  -C <dir>              Workspace directory for tools
  -continue             Reopen the most recent session for this workspace
  -resume               Choose a session to resume (chat only)
  -session <ref>        Session id, id prefix, or path
  -name <text>          Display name for the session
  -no-session           Do not record this session
  -read-only            Open a session without claiming it
  -sessions-dir <dir>   Session storage root
  -fullscreen[=false]   Full-screen interface (chat; default on a terminal)
  -quiet                Suppress session notices
"#;

/// `goshcoder <command> --help`. Commands with their own `help` keep it; the
/// rest get their usage here instead of an "unknown flag" error.
fn subcommand_help(args: &[String]) -> Option<String> {
    let command = args.first()?.as_str();
    let asks = |argument: &String| matches!(argument.as_str(), "-h" | "-help" | "--help");
    let asked = args.iter().skip(1).any(asks)
        || (args.get(1).is_some_and(|argument| argument == "help")
            && matches!(
                command,
                "sessions"
                    | "prompts"
                    | "ralph"
                    | "auth"
                    | "mission"
                    | "auto"
                    | "setup"
                    | "config"
                    | "git"
                    | "failover"
                    | "scope"
            ));
    // A bare `goshcoder -h` is the top-level usage, handled by `run`.
    if !asked {
        return None;
    }
    Some(match command {
        "run" => format!(
            "Usage: goshcoder run [flags] <prompt>\n\nRuns one prompt and exits; non-zero when the turn fails.\nRecords a session only with -continue, -session or -name.\n\n{SESSION_FLAGS}"
        ),
        "chat" => format!(
            "Usage: goshcoder [chat] [flags]\n\nInteractive session. Type / inside chat for commands.\n\n{SESSION_FLAGS}"
        ),
        "sessions" => "Usage: goshcoder sessions <subcommand>

  list [--all]                 Saved sessions for this workspace
  show <id>                    Print a session
  export <id> [--md] [path]    Save as HTML, Markdown (.md) or JSONL;
                               without a path, JSONL goes to stdout
  import <path>                Adopt a session file
  share <id> --yes             Upload as a secret GitHub gist (needs gh)
  rm <id>... [--yes]           Delete sessions of this workspace (asks first;
                               another workspace's needs its full id or path)
  gc --older-than 30d [--keep-named] [--all] [--yes]
                               Delete old sessions of this workspace, or of
                               every workspace with --all (a dry run without --yes)
"
        .to_owned(),
        "prompts" => "Usage: goshcoder prompts <subcommand>

  list                 Saved prompt templates
  backup [path]        Archive every template to a .tar.gz
  restore <archive>    Restore templates from a backup
"
        .to_owned(),
        "ralph" => "Usage: goshcoder ralph <subcommand>

  start <name> <task>  Start a loop; the next chat session here picks it up
  list [--archived]    Loops in this workspace
  status [name]        Progress of a loop (the active one without a name)
  resume <name>        Resume a paused loop at its next iteration
  stop [name]          Pause a loop (alias: pause)
  complete [name]      Mark a loop finished (alias: finish)
  archive <name>       Archive a loop that is not active
  delete <name>        Delete a loop
"
        .to_owned(),
        "mission" => mission_cli::HELP.to_owned(),
        "auto" => "Usage: goshcoder auto <subcommand>

  status                       Show Auto Mode state, active profile, and budgets
  on | assisted | full | off   Switch operating mode (Manual is default)
  profiles [list|add|rm|export|import ...]
                               Manage reusable engineering profiles (--thinking,
                               --advisor-thinking, --arbitrator-thinking,
                               --advisor-fallback, --allow-arbitrator-substitute)
  rubric [list|add|rm ...]     Inspect or edit classification rubrics
  audit [status|recover|submit <file.json>]
                               Inspect audit status, recover 2.3.1 audit state,
                               or submit a validated structured audit result
  jobs [status|reconcile [id|--all]|recover <id|--all> [--status unverifiable|cancelled|failed] [--reason <text>] [--force]]
                               Inspect, reconcile, or recover stuck external
                               background verification jobs (never assumes pass)
  test [prompt]                Test Jev & summarizer connectivity, or dry-run a prompt
  shadow [max-prompts]         Shadow-evaluate recent session prompts (no mutations)
  history [count]              Show recent Auto Mode decision history
  explain [id]                 Explain a recorded orchestration decision
  pause [reason] | resume      Pause or resume automatic transitions
  override <p|phase:X|clear>   Pin explicit profile/phase override over Jev
  set <key> <value>            Set a global Auto Mode setting
  unset <key>                  Remove a global Auto Mode setting
  reset [state|config]         Reset workspace lifecycle state or global config
"
        .to_owned(),
        "trust" => "Usage: goshcoder trust [off|status] [dir]\n\nA workspace's own .pi/ and .goshcoder/ SYSTEM.md, APPEND_SYSTEM.md, prompts and\nskills (and .agents/skills up to the repository root) load only once you trust\nit, as in pi. So do the MCP servers in its .mcp.json, which are programs the\nrepository chose. Trust is kept per repository root in the agent directory.\n".to_owned(),
        "setup" => "Usage: goshcoder setup [flags]

Interactive 10-stage configuration wizard for GoshCoder engineering teams,
providers, Auto Mode, Git automation, provider failover, and budgets.

Flags:
  --advanced        Show all advanced TAIE, audit, Git, failover, and budget settings
  --project         Edit project-scoped configuration (<repo>/.goshcoder/auto.json)
  --edit            Jump straight into editing existing engineering team profiles
  -C <dir>          Workspace directory to inspect for Git & project settings
"
        .to_owned(),
        "config" => "Usage: goshcoder config <subcommand> [options]

  validate [--json]              Validate merged global + project configuration
  export [--scope <scope>] [--profile <name>] [path]
                                 Export a secret-free portable configuration bundle
                                 (scopes: global, project, team, preset, profile)
  import <path> [--project] [--dry-run] [--yes]
                                 Validate, preview diff, and import a portable bundle
                                 (never silently authorizes billing or Git destinations)
  backups [--project]            List recoverable atomic configuration backups
  rollback <backup-path> [--project] [--yes]
                                 Roll back configuration from a saved backup
"
        .to_owned(),
        "git" => "Usage: goshcoder git <subcommand> [options]

  status                         Show Git automation mode, authorization, checkpoints, and publication
  checkpoint [message] [--allow-unverified]
                                 Create a deterministic local checkpoint for agent-owned changes
  publish [--dry-run]            Publish verified commits to the explicitly authorized remote
  authorize --remote <name> --branch <branch> [--project] [--allow-hardening-ff] [--local-only]
                                 Explicitly authorize this repository/remote/branch for automation
  revoke [--project]             Revoke automated remote publication for this repository
"
        .to_owned(),
        "failover" => "Usage: goshcoder failover <subcommand> [options]

  status                         Show failover strategy, temporary team, and provider availability
  test [role] [class]            Simulate provider failure (non-mutating) and preview failover plan
                                 (roles: executor, advisor, arbitrator, summarizer, jev)
                                 (classes: exhaustion, rate-limit, outage, auth-expired, budget)
  approve                        Approve a pending recommendation-with-approval replacement team
  restore                        Safely restore the original configured engineering team
"
        .to_owned(),
        "scope" => "Usage: goshcoder scope <subcommand> [options]

  status [--json]                Show authorized mission scope, roadmap integrity, and pending decisions
  authorize [--roadmap <path>]... [--policy <policy>] [--objective <text>]... [--phase <title>]... [--exclude <text>]...
                                 Explicitly authorize a mission roadmap and pin document digests
  decide <approve-action|approve-phase|approve-roadmap|reject|pause> [--note <text>]
                                 Persist an explicit user decision on a pending scope clarification
  policy <strict-task-scope|approved-roadmap-progression|approved-roadmap-with-bounded-improvements|ask-before-material-expansion>
                                 Update mission scope autonomy policy for this workspace
"
        .to_owned(),
        "models" => "Usage: goshcoder models [provider]\n\nLists models for configured providers, or every model of one provider.\n".to_owned(),
        "providers" => "Usage: goshcoder providers\n\nLists providers, whether each is configured, and how to set up the rest.\n".to_owned(),
        "auth" => return None,
        // These print their own.
        "omni" | "aperture" | "mcp" => return None,
        _ => return None,
    })
}

const USAGE: &str = r#"GoshCoder - a Rust coding agent

Usage:
  goshcoder                         Start fullscreen interactive chat
  goshcoder [chat flags]            Start chat without typing the subcommand
  goshcoder run [flags] <prompt>    Run a single prompt
  goshcoder chat [flags]            Interactive session (slash commands, /help)
  goshcoder providers                List providers and credential status
  goshcoder models [provider]        List available models
  goshcoder auth <subcommand>        Manage credentials
  goshcoder omni <subcommand>        Manage an OmniRoute gateway
  goshcoder aperture <subcommand>    Manage Tailscale Aperture
  goshcoder ralph <subcommand>       Manage Ralph loops
  goshcoder mission <subcommand>     Start, inspect and operate the three-model engineering mission
  goshcoder auto <subcommand>        Configure or inspect Intelligent Auto Mode (Jev)
  goshcoder setup [flags]            Interactive 10-stage configuration wizard
  goshcoder config <subcommand>      Validate, export, import, or roll back configurations
  goshcoder git <subcommand>         Deterministic Git checkpointing and verified publication
  goshcoder failover <subcommand>    Inspect, test, approve, or restore provider failover
  goshcoder scope <subcommand>       Authorize and manage persistent mission scope & roadmap progression
  goshcoder sessions [subcommand]    List, inspect, export, import, or remove sessions
  goshcoder prompts <subcommand>     Manage prompt templates
  goshcoder trust [off|status] [dir] Load a workspace's own SYSTEM.md, prompts, skills
  goshcoder mcp <subcommand>         List, add, or remove your MCP servers
  goshcoder version                  Print the version

`run` and `chat` speak `openai-completions`, `openai-responses`,
`azure-openai-responses`, `anthropic-messages`, `google-generative-ai`,
`google-vertex`, `mistral-conversations`, `bedrock-converse-stream`, and the
OmniRoute prompt-tools adapter, each with an API key. Gateways:
`omni setup` or OMNIROUTE_URL for OmniRoute, `aperture onboarding` for
Tailscale Aperture. They also run a coding agent you have installed and
signed in to (Claude Code, Codex, GitHub Copilot CLI, Grok Build, Kimi Code
CLI, Mistral Vibe, OpenCode, Devin, Antigravity, Kiro, Muse Code):
`goshcoder providers` shows which, and `-m claude-code/default` uses one.
Type /help inside chat for the slash commands.
"#;

/// Set by [`run_self_subprocess`]: where a child reports why it failed, since
/// the fullscreen interface redraws over whatever the child printed.
const CHILD_ERROR_FILE_ENV: &str = "GOSHCODER_CHILD_ERROR_FILE";

/// SIGTERM and SIGHUP while chat owns the terminal. Their default action
/// kills the process on the spot, which leaves the user's shell on the
/// alternate screen in raw mode with mouse reporting on, and leaves the
/// session file claimed. The handler only records the signal; the interface
/// loops notice it within one poll and leave the way `/exit` does.
pub mod termination {
    use std::sync::atomic::{AtomicI32, Ordering};

    static RECEIVED: AtomicI32 = AtomicI32::new(0);
    static INSTALLED: std::sync::Once = std::sync::Once::new();

    static HOOKS: std::sync::Mutex<Vec<Box<dyn Fn() + Send>>> = std::sync::Mutex::new(Vec::new());

    /// How long an orderly exit may take before the process ends anyway.
    /// After a hangup crossterm can spin forever reading the dead terminal
    /// inside its own poll, where the interface loop never gets to look at
    /// the request; this keeps that from outliving the terminal. The
    /// terminal is certainly gone after a hangup, so it waits less there.
    #[cfg(unix)]
    fn grace(signal: i32) -> std::time::Duration {
        std::time::Duration::from_millis(if signal == 1 { 500 } else { 5000 })
    }

    /// Routes SIGTERM and SIGHUP to [`requested`]. A no-op off Unix.
    pub fn install() {
        INSTALLED.call_once(install_handlers);
    }

    /// Runs `hook` off the interface thread as soon as a signal arrives, so
    /// work that must not depend on that thread (aborting a reply, which
    /// then records itself) happens even when it is stuck.
    pub fn on_request(hook: impl Fn() + Send + 'static) {
        HOOKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Box::new(hook));
    }

    fn install_handlers() {
        #[cfg(unix)]
        {
            use std::os::raw::c_int;
            const SIGHUP: c_int = 1;
            const SIGTERM: c_int = 15;
            unsafe extern "C" {
                // The handler as an address, as every other declaration of
                // this symbol in the crate has it.
                fn signal(signum: c_int, handler: usize) -> usize;
            }
            extern "C" fn record(signum: c_int) {
                // An atomic store is async-signal-safe.
                RECEIVED.store(signum, Ordering::SeqCst);
            }
            // SAFETY: installs a handler that only stores to an atomic.
            unsafe {
                signal(SIGTERM, record as extern "C" fn(c_int) as usize);
                signal(SIGHUP, record as extern "C" fn(c_int) as usize);
            }
            std::thread::spawn(|| {
                let signal = loop {
                    if let Some(signal) = requested() {
                        break signal;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                };
                for hook in HOOKS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                {
                    hook();
                }
                std::thread::sleep(grace(signal));
                exit_if_requested();
            });
        }
    }

    /// The signal that asked chat to end, if one has.
    pub fn requested() -> Option<i32> {
        match RECEIVED.load(Ordering::SeqCst) {
            0 => None,
            signal => Some(signal),
        }
    }

    /// Ends the process the way the signal would have, once cleanup is done:
    /// the shell sees the usual 128 + signal status.
    pub fn exit_if_requested() {
        if let Some(signal) = requested() {
            std::process::exit(128 + signal);
        }
    }
}

/// Ctrl-C while a child owns the terminal. With raw mode off the terminal
/// turns it into SIGINT for the whole foreground process group, which would
/// take the interface down with a login the user only meant to back out of.
mod interrupt {
    #[cfg(unix)]
    mod sys {
        use std::os::raw::c_int;

        const SIGINT: c_int = 2;
        const SIG_DFL: usize = 0;
        const SIG_IGN: usize = 1;

        unsafe extern "C" {
            fn signal(signum: c_int, handler: usize) -> usize;
        }

        pub fn ignore() -> usize {
            // SAFETY: installs a disposition constant, not a handler.
            unsafe { signal(SIGINT, SIG_IGN) }
        }

        pub fn restore(previous: usize) {
            // SAFETY: reinstates the disposition `ignore` returned.
            unsafe {
                signal(SIGINT, previous);
            }
        }

        pub fn reset_default() {
            // SAFETY: installs a disposition constant, not a handler.
            unsafe {
                signal(SIGINT, SIG_DFL);
            }
        }
    }

    #[cfg(windows)]
    mod sys {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(handler: usize, add: i32) -> i32;
        }

        pub fn ignore() -> usize {
            // SAFETY: a null handler toggles the process's Ctrl-C flag.
            unsafe {
                SetConsoleCtrlHandler(0, 1);
            }
            0
        }

        pub fn restore(_: usize) {
            reset_default();
        }

        pub fn reset_default() {
            // SAFETY: a null handler toggles the process's Ctrl-C flag.
            unsafe {
                SetConsoleCtrlHandler(0, 0);
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    mod sys {
        pub fn ignore() -> usize {
            0
        }
        pub fn restore(_: usize) {}
        pub fn reset_default() {}
    }

    /// Ignores Ctrl-C in this process until the guard drops.
    pub struct Ignored(usize);

    pub fn ignore() -> Ignored {
        Ignored(sys::ignore())
    }

    impl Drop for Ignored {
        fn drop(&mut self) {
            sys::restore(self.0);
        }
    }

    /// An ignored disposition is inherited, so a child started by
    /// [`super::run_self_subprocess`] takes Ctrl-C back for itself.
    pub fn reset_default() {
        sys::reset_default();
    }
}

/// Whether a child ended because the user pressed Ctrl-C.
fn interrupted(status: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(2)
    }
    #[cfg(windows)]
    {
        // STATUS_CONTROL_C_EXIT
        status.code() == Some(0xC000_013A_u32 as i32)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = status;
        false
    }
}

/// A failure whose message the command already printed; the process only
/// needs to exit non-zero.
#[derive(Debug)]
struct AlreadyReported;

impl std::fmt::Display for AlreadyReported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the run failed")
    }
}

impl Error for AlreadyReported {}

fn main() {
    // The helper a driven agent starts to ask its permission questions in
    // this GoshCoder; never typed by a person.
    if std::env::args().nth(1).as_deref() == Some(agents_relay::SUBCOMMAND) {
        std::process::exit(agents_relay::serve_stdio());
    }
    if std::env::var_os(CHILD_ERROR_FILE_ENV).is_some() {
        interrupt::reset_default();
    }
    let outcome = run();
    // Agents GoshCoder started are told to stop before it leaves.
    if let Some(bridge) = agents::bridge() {
        bridge.close_all();
    }
    if let Err(error) = outcome {
        // `goshcoder sessions show … | head`: the reader went away, which is
        // not a failure worth reporting.
        if is_broken_pipe(error.as_ref()) {
            std::process::exit(0);
        }
        if !error.is::<AlreadyReported>() {
            eprintln!("error: {error}");
        }
        if let Some(path) = std::env::var_os(CHILD_ERROR_FILE_ENV) {
            let _ = std::fs::write(path, error.to_string());
        }
        std::process::exit(1);
    }
}

/// `goshcoder trust [off|status] [dir]`: the CLI form of `/trust`, for
/// workspaces that `run` should treat as trusted.
fn trust_command(args: &[String]) -> Result<(), Box<dyn Error>> {
    let mut trusted = Some(true);
    let mut directory = None;
    for argument in args {
        match argument.as_str() {
            "on" | "--on" => trusted = Some(true),
            "off" | "--off" | "revoke" | "--revoke" => trusted = Some(false),
            "status" | "--status" => trusted = None,
            other if directory.is_none() && !other.starts_with('-') => directory = Some(other),
            other => {
                return Err(format!(
                    "unknown argument {other:?}; usage: goshcoder trust [off|status] [dir]"
                )
                .into());
            }
        }
    }
    let workspace = match directory {
        Some(directory) => std::path::PathBuf::from(directory),
        None => std::env::current_dir()?,
    };
    let root = resources::ResourcePaths::new(&workspace, config::agent_dir())?.project_root();
    match trusted {
        None => {
            let state = if config::is_project_trusted(&root) {
                "trusted"
            } else {
                "not trusted"
            };
            println!("{} is {state}", root.display());
        }
        Some(trusted) => {
            config::ensure_agent_dir()?;
            let trust_list = config::trusted_projects_path();
            let prev_trusted = config::is_project_trusted_in(&trust_list, &root);
            match config::apply_project_trust_in_checked(&trust_list, &root, trusted, prev_trusted)?
                .outcome
            {
                config::TrustPublishOutcome::Clean => {}
                config::TrustPublishOutcome::RevocationDirSyncWarning(warn) => {
                    eprintln!("Warning: {warn}");
                }
                config::TrustPublishOutcome::GrantPublishedRevertFailed {
                    dir_err,
                    revert_err,
                } => {
                    eprintln!(
                        "Warning: project trust grant IS active on disk because parent directory durability sync failed ({dir_err}) AND compensating revert failed ({revert_err}); run `goshcoder trust off` once filesystem recovers if undesired."
                    );
                }
            }
            let verb = if trusted {
                "Trusted"
            } else {
                "No longer trusting"
            };
            println!(
                "{verb} {}: its own SYSTEM.md, prompts, skills and MCP servers {} load.",
                root.display(),
                if trusted { "now" } else { "no longer" }
            );
        }
    }
    Ok(())
}

/// Whether `error`, or anything in its source chain, is a write to a closed
/// pipe.
fn is_broken_pipe(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
        {
            return true;
        }
        current = error.source();
    }
    false
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(help) = subcommand_help(&args) {
        print!("{help}");
        return Ok(());
    }
    let informational = matches!(
        args.first().map(String::as_str),
        Some("--version" | "-v" | "version" | "--help" | "-h" | "help")
    );
    if !informational {
        config::require_agent_dir()?;
    }
    match args.first().map(String::as_str) {
        Some("--version" | "-v" | "version") => {
            print_version();
            Ok(())
        }
        Some("--help" | "-h" | "help") => {
            print!("{USAGE}");
            Ok(())
        }
        Some("run") => run_command(&args[1..]),
        Some("providers") => provider_cli::providers_command(),
        Some("models") => provider_cli::models_command(&args[1..]),
        Some("auth") => provider_cli::auth_command(&args[1..]),
        // OmniRoute names its help `help`; accept the usual flags too.
        Some("omni")
            if args
                .get(1)
                .is_some_and(|flag| matches!(flag.as_str(), "-h" | "-help" | "--help")) =>
        {
            omni_cli::command(&["help".to_owned()])
        }
        Some("omni") => omni_cli::command(&args[1..]),
        Some("aperture") => aperture_cli::command(&args[1..]),
        Some("sessions") => sessions::command(&args[1..]),
        Some("prompts") => prompts::command(&args[1..]),
        Some("trust") => trust_command(&args[1..]),
        Some("mcp") => mcp_config::command(&args[1..]),
        Some("ralph") => ralph_cli::command(&args[1..]),
        Some("mission") => mission_cli::command(&args[1..]),
        Some("auto") => auto_command(&args[1..]),
        Some("setup") => setup_command(&args[1..]),
        Some("config") => config_command(&args[1..]),
        Some("git") => git_command(&args[1..]),
        Some("failover") => failover_command(&args[1..]),
        Some("scope") => scope_command(&args[1..]),
        Some("chat") => run_interactive(&args[1..]),
        None => run_interactive(&[]),
        Some(argument) if argument.starts_with('-') => run_interactive(&args),
        Some(command) => Err(unknown_command_message(command).into()),
    }
}

/// Names the subcommand that was probably meant (`provider` for `providers`)
/// before pointing at the usage text.
fn unknown_command_message(command: &str) -> String {
    const COMMANDS: &[&str] = &[
        "run",
        "chat",
        "providers",
        "models",
        "auth",
        "omni",
        "aperture",
        "ralph",
        "mission",
        "auto",
        "setup",
        "config",
        "git",
        "failover",
        "scope",
        "sessions",
        "prompts",
        "trust",
        "mcp",
        "version",
        "help",
    ];
    let lowered = command.to_ascii_lowercase();
    // The start of a command, a command with more after it, or a command
    // with a slip of the fingers in it.
    let suggestion = COMMANDS
        .iter()
        .find(|candidate| {
            !lowered.is_empty()
                && (candidate.starts_with(&lowered) || lowered.starts_with(*candidate))
        })
        .or_else(|| {
            COMMANDS
                .iter()
                .filter(|candidate| candidate.len() > 3)
                .map(|candidate| (edit_distance(&lowered, candidate), candidate))
                .filter(|(distance, _)| *distance <= 2)
                .min_by_key(|(distance, _)| *distance)
                .map(|(_, candidate)| candidate)
        });
    match suggestion {
        Some(suggestion) => {
            format!(
                "unknown command {command:?}; did you mean `goshcoder {suggestion}`? Run `goshcoder help` for usage"
            )
        }
        None => format!("unknown command {command:?}; run `goshcoder help` for usage"),
    }
}

/// How many single-character slips separate two words.
fn edit_distance(left: &str, right: &str) -> usize {
    let right = right.chars().collect::<Vec<_>>();
    let mut row = (0..=right.len()).collect::<Vec<_>>();
    for (index, from) in left.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = index + 1;
        for (column, to) in right.iter().enumerate() {
            let substituted = diagonal + usize::from(from != *to);
            diagonal = row[column + 1];
            row[column + 1] = substituted.min(row[column] + 1).min(diagonal + 1);
        }
    }
    row[right.len()]
}

fn print_version() {
    println!("goshcoder {}", build_version());
}

/// Release automation supplies a VCS-derived version through `GOSHCODER_VERSION`;
/// ordinary Cargo builds retain the manifest version without requiring a build
/// script or a Git checkout.
fn build_version() -> &'static str {
    option_env!("GOSHCODER_VERSION")
        .filter(|version| !version.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn ui_version() -> &'static str {
    build_version()
        .strip_prefix('v')
        .unwrap_or_else(build_version)
}

/// Executes the pipeable one-shot command on the same durable session stack
/// used by future Ratatui chat sessions.
///
/// Assistant text remains on stdout while reasoning and tool activity use
/// stderr. This preserves the original command's scripting contract even
/// while the interactive frontend is still being connected to this runtime.
fn run_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let invocation = runtime::parse_run(arguments)?;
    let prompt = invocation
        .prompt
        .ok_or_else(|| io::Error::other("run invocation did not include a prompt"))?;
    let quiet = invocation.config.quiet;
    let catalog = Arc::new(catalog::Catalog::with_default_credentials()?);
    let responder = providers::assistant_responder_from_catalog(
        Arc::clone(&catalog),
        providers::ProviderConfig::default(),
    )?;
    let mut config = invocation.config;
    config.live_notices = !quiet;
    let prepared = runtime::prepare_session(catalog.as_ref(), config, Some(responder), Vec::new())?;

    // Notices were printed as they arrived (`live_notices`); only clear them.
    let _ = runtime::drain_session_notices(&prepared.runtime);
    if !quiet && let Some(banner) = runtime::session_banner(&prepared.runtime) {
        eprintln!("{}", dim(&banner, color_enabled()));
    }

    let render_lock = Arc::new(Mutex::new(()));
    let color = color_enabled();
    // A pipe gets the model's text byte for byte; a terminal never gets its
    // escape sequences.
    let sanitize_stdout = io::stdout().is_terminal();
    let agent = prepared.runtime.agent().clone();
    let _render_subscription = agent.subscribe({
        let render_lock = Arc::clone(&render_lock);
        move |event| {
            let _guard = render_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut stdout = io::stdout().lock();
            let mut stderr = io::stderr().lock();
            let _ = render_run_event(event, &mut stdout, &mut stderr, color, sanitize_stdout);
        }
    });

    let auto_enabled_for_run = prepared.auto.is_active()
        && (prepared.config.auto_mode.is_some() || prepared.auto.settings().non_interactive);
    if auto_enabled_for_run {
        let auto_yield = prepared.auto.clone();
        agent.set_yield_before_follow_up(Some(Arc::new(move |_| auto_yield.is_active())));
        prepared.auto.sync_live_snapshot(
            &prepared.runtime,
            &prepared.advisor,
            prepared.ralph.as_ref(),
        );
        let sync = || {
            prepared.sync_auto_runtime();
        };
        match prepared.auto.before_user_prompt(
            &prompt,
            &prepared.runtime,
            &prepared.advisor,
            prepared.ralph.as_ref(),
            &sync,
        ) {
            auto_runtime::PromptHookResult::Proceed { notices, .. } => {
                if !quiet {
                    for notice in notices {
                        eprintln!("{}", dim(&format!("auto: {notice}"), color));
                    }
                }
            }
            auto_runtime::PromptHookResult::AwaitingApproval { summary, .. } => {
                eprintln!(
                    "{summary}\nAuto Mode is in Assisted mode and requires interactive approval; rerun interactively or with -auto=full / -auto=manual."
                );
                return Err(Box::new(AlreadyReported));
            }
            auto_runtime::PromptHookResult::Paused { reason, .. } => {
                eprintln!("auto: paused — {reason}");
                return Err(Box::new(AlreadyReported));
            }
        }
    }

    prepared.sync_extensions()?;
    let run_cancel = agent::CancellationToken::new();
    let (effective_prompt, mut pending_dispatch_id, mut pending_extra_guidance) =
        if auto_enabled_for_run {
            let (merged, did, extra_guidance) =
                merge_pending_dispatch_into_prompt(&prepared, prompt);
            // R9-01: Any additional user guidance appended to a pending stage dispatch MUST
            // be authorized INDEPENDENTLY as non-internal user work (NEVER inheriting
            // protected-phase internal-dispatch exemption!).
            if let Some(ref guidance) = extra_guidance
                && let Err(reason) =
                    prepared
                        .auto
                        .authorize_final_executor_dispatch(guidance, false, &run_cancel)
            {
                eprintln!("auto: paused — {reason}");
                return Err(Box::new(AlreadyReported));
            }
            // R7-01 + R9-01: Authorize the exact final merged payload when a pending dispatch was merged!
            if did.is_some()
                && let Err(reason) = prepared.auto.authorize_final_executor_dispatch(
                    &merged,
                    extra_guidance.is_none(),
                    &run_cancel,
                )
            {
                eprintln!("auto: paused — {reason}");
                return Err(Box::new(AlreadyReported));
            }
            (merged, did, extra_guidance)
        } else {
            (prompt, None, None)
        };
    // Pictures named with `@` in the prompt go with it, as in the chat.
    let images = pictures_for(&effective_prompt, &prepared)?;
    let mut next_message = Some(attachments::user_message(
        effective_prompt,
        images,
        now_millis(),
    ));
    let mut post_turn_paused = false;
    while let Some(message) = next_message.take() {
        let current_dispatch_id = pending_dispatch_id.take();
        let current_extra_guidance = pending_extra_guidance.take();
        let message = stamp_message_dispatch_meta(
            message,
            current_dispatch_id.as_deref(),
            current_extra_guidance,
        );
        if let Some(ref did) = current_dispatch_id {
            let sid = agent.session_id();
            let msg_idx = agent.state().messages.len();
            if let Err(err) = prepared
                .auto
                .record_stage_dispatch_delivery(did, &sid, msg_idx)
            {
                let reason = format!(
                    "failed persisting stage dispatch delivery identity ({err}); pausing before dispatch"
                );
                prepared.auto.pause(Some(reason.clone()));
                eprintln!("auto: paused — {reason}");
                return Err(Box::new(AlreadyReported));
            }
        }
        let retry_policy = turns::RetryPolicy::from_rate_limit_policy(
            &prepared.auto.settings().rate_limit_recovery,
        );
        let turn_result = turns::run_message(
            &agent,
            message,
            &retry_policy,
            Some(&prepared.runtime.notice_sender()),
        );
        let turn_failed = turn_result.is_err()
            || !match current_dispatch_id.as_deref() {
                Some(did) => prepared
                    .auto
                    .verify_dispatched_turn_in_memory_succeeded(&agent, did),
                None => last_turn_assistant_succeeded(&agent),
            };
        if !turn_failed && let Some(did) = current_dispatch_id {
            // R10-08 + P0-03: Require durable synced session transcript confirmation bound to
            // canonical pending stage payload and delivery identity BEFORE acknowledgement!
            match prepared.auto.verify_dispatched_turn_durably_succeeded(
                &prepared.runtime,
                &agent,
                &did,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    let reason = format!(
                        "dispatch `{did}` did not produce a terminal assistant completion; pausing without acknowledgement"
                    );
                    prepared.auto.pause(Some(reason.clone()));
                    eprintln!("auto: paused — {reason}");
                    return Err(Box::new(AlreadyReported));
                }
                Err(sync_err) => {
                    let reason = format!(
                        "failed confirming durable transcript for `{did}` before acknowledgement ({sync_err}); pausing to prevent premature acknowledgement"
                    );
                    prepared.auto.pause(Some(reason.clone()));
                    eprintln!("auto: paused — {reason}");
                    return Err(Box::new(AlreadyReported));
                }
            }
            match prepared.auto.mark_stage_dispatched_checked(&did) {
                Ok(true) => {}
                Ok(false) => {
                    let reason = format!(
                        "stale stage dispatch acknowledgement conflict for `{did}`; pausing for resolution"
                    );
                    prepared.auto.pause(Some(reason.clone()));
                    eprintln!("auto: paused — {reason}");
                    return Err(Box::new(AlreadyReported));
                }
                Err(err) => {
                    let reason = format!(
                        "failed persisting stage dispatch acknowledgement ({err}); pausing to prevent duplicate dispatch"
                    );
                    prepared.auto.pause(Some(reason.clone()));
                    eprintln!("auto: paused — {reason}");
                    return Err(Box::new(AlreadyReported));
                }
            }
        }
        let mut post_outcome = AutoPostTurnOutcome::default();
        if auto_enabled_for_run {
            if termination::requested().is_some() {
                run_cancel.cancel();
            }
            post_outcome =
                run_auto_post_turn(&prepared, catalog.as_ref(), turn_failed, &run_cancel);
            if !quiet {
                for notice in post_outcome.notices {
                    eprintln!("{}", dim(&format!("auto: {notice}"), color));
                }
            }
            let _ = prepared.runtime.sync();
        }
        // S08: Only propagate the turn error when Auto Mode did NOT recover via
        // validated provider failover with a replacement continuation prompt!
        if !post_outcome.recovered_by_failover {
            turn_result?;
        }
        prepared.runtime.sync()?;
        if post_outcome.paused {
            post_turn_paused = true;
            break;
        }
        if !auto_enabled_for_run
            || termination::requested().is_some()
            || prepared.advisor.paused().is_some()
        {
            break;
        }
        let st_after = prepared.auto.state_snapshot();
        if st_after.paused || st_after.phase.is_terminal_or_halted() {
            break;
        }
        if let Some(prompt_text) = post_outcome.follow_up_prompt {
            // R8-01: Mandatory final scope authorization immediately before executor submission!
            if let Err(reason) =
                prepared
                    .auto
                    .authorize_final_executor_dispatch(&prompt_text, true, &run_cancel)
            {
                post_turn_paused = true;
                eprintln!("auto: paused — {reason}");
                break;
            }
            prepared.sync_extensions()?;
            pending_dispatch_id = post_outcome.dispatch_id;
            let mut msg =
                llm::UserMessage::text(prompt_text, now_millis()).with_internal_auto_continuation();
            if post_outcome.follow_up_is_ralph {
                msg = msg.with_internal_ralph_dispatch();
            }
            next_message = Some(llm::Message::User(msg));
        } else if post_outcome.waiting_for_background {
            if !quiet {
                eprintln!(
                    "{}",
                    dim(
                        "auto: waiting for active monitored background verification job(s) to finish…",
                        color
                    )
                );
            }
            while !prepared.background.waitable_running_jobs().is_empty() {
                if termination::requested().is_some() {
                    break;
                }
                if let Some(ev) = prepared
                    .background
                    .wait_next_event(Duration::from_millis(500))
                {
                    prepared.auto.persist_background_jobs();
                    if !quiet {
                        eprintln!(
                            "{}",
                            dim(
                                &format!("background: {}", format_background_event(&prepared, &ev)),
                                color,
                            )
                        );
                    }
                }
            }
            if termination::requested().is_some() {
                break;
            }
            let sync = || {
                prepared.sync_auto_runtime();
            };
            let bg_rec = prepared.auto.reconcile_lifecycle(
                auto_runtime::ReconcileSource::BackgroundJobCompleted,
                "",
                true,
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
                &sync,
                &run_cancel,
            );
            for notice in &bg_rec.notices {
                if !quiet {
                    eprintln!("{}", dim(&format!("auto: {notice}"), color));
                }
            }
            if bg_rec.paused {
                post_turn_paused = true;
                break;
            }
            if let Some(prompt) = bg_rec.follow_up_prompt {
                if let Err(scope_err) =
                    prepared
                        .auto
                        .authorize_final_executor_dispatch(&prompt, true, &run_cancel)
                {
                    post_turn_paused = true;
                    eprintln!("auto: paused — {scope_err}");
                    break;
                }
                prepared.sync_extensions()?;
                pending_dispatch_id = bg_rec.dispatch_id;
                let mut msg =
                    llm::UserMessage::text(prompt, now_millis()).with_internal_auto_continuation();
                if bg_rec.follow_up_is_ralph {
                    msg = msg.with_internal_ralph_dispatch();
                }
                next_message = Some(llm::Message::User(msg));
            }
        } else if !st_after.phase.is_audit()
            && let Some(first) = agent.pop_next_follow_up()
        {
            // R7-01 + R8-01 + R10-01: Authorize every queued follow-up payload through the shared
            // final dispatch checkpoint BEFORE sending to the executor (preserving typed
            // `internal_ralph_dispatch` for Rust-built Ralph iterations only)!
            let payload_text = user_message_plain_text(&first);
            let is_ralph_follow_up =
                matches!(first, llm::Message::User(ref u) if u.internal_ralph_dispatch);
            let follow_up_auth = if is_ralph_follow_up {
                prepared
                    .auto
                    .authorize_final_ralph_dispatch(&payload_text, &run_cancel)
            } else {
                prepared
                    .auto
                    .authorize_final_executor_dispatch(&payload_text, false, &run_cancel)
            };
            if let Err(reason) = follow_up_auth {
                post_turn_paused = true;
                eprintln!("auto: paused — {reason}");
                break;
            }
            prepared.sync_extensions()?;
            next_message = Some(first);
        }
    }
    // Notices were printed as they arrived (`live_notices`); only clear them.
    let _ = runtime::drain_session_notices(&prepared.runtime);
    // Nobody is here to decide about paused work, so the run did not finish
    // what it was asked: say so and fail, instead of looking complete.
    if let Some(reason) = prepared.advisor.paused() {
        if prepared.advisor.overview().standoff.is_some() {
            // Both positions were printed as a notice when the limit was
            // reached. Nobody is here to choose between them.
            eprintln!(
                "advisor: the run stopped because the advisor and the primary model did not agree within the revision limit, and that decision is yours. Nothing was chosen for you.\nRun it interactively to decide, or with -advisor=false to go without the advisor."
            );
        } else {
            eprintln!(
                "advisor: the run stopped because a required consultation could not happen. {reason}\nRun it again when the advisor is reachable, or with -advisor=false to go without it."
            );
        }
        return Err(Box::new(AlreadyReported));
    }
    if auto_enabled_for_run {
        let st_final = prepared.auto.state_snapshot();
        if post_turn_paused
            || st_final.paused
            || matches!(
                st_final.phase,
                auto_lifecycle::LifecyclePhase::Paused | auto_lifecycle::LifecyclePhase::Blocked
            )
        {
            let reason = st_final
                .pause_reason
                .as_deref()
                .unwrap_or("Auto Mode paused awaiting operator action");
            eprintln!("auto: stopped in {} — {reason}", st_final.phase.title());
            return Err(Box::new(AlreadyReported));
        }
    }
    // pi's print mode exits 1 when the final turn failed, was aborted, or
    // stopped at the output token limit (pi #10799), so scripts can tell a
    // provider error or a cut-off answer from a complete one.
    let last_stop = agent
        .state()
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            llm::Message::Assistant(message) => Some(message.stop_reason.clone()),
            _ => None,
        });
    if last_stop.as_deref() == Some(stream::STOP_LENGTH) {
        eprintln!("Response was truncated: the model reached its output token limit.");
        return Err(Box::new(AlreadyReported));
    }
    if last_stop
        .as_deref()
        .is_some_and(|stop| stop == stream::STOP_ERROR || stop == stream::STOP_ABORTED)
    {
        return Err(Box::new(AlreadyReported));
    }
    Ok(())
}

/// Renders an agent lifecycle event using the original command's stdout/stderr
/// separation. It is intentionally independent of terminal state so tests and
/// future line-mode chat can reuse it.
/// Prints one agent event for `run` and line-mode chat.
///
/// Model text, thinking, errors and tool output are untrusted: a
/// prompt-injected model or a file a tool printed could carry escape
/// sequences (OSC 52 clipboard writes, title changes, cursor movement).
/// stderr is always a human's terminal and is always sanitised; stdout is
/// sanitised when `sanitize_stdout` says it is a terminal too. The fullscreen
/// interface sanitises everything it draws in the same way.
fn render_run_event<Out: Write, Err: Write>(
    event: &agent::Event,
    stdout: &mut Out,
    stderr: &mut Err,
    color: bool,
    sanitize_stdout: bool,
) -> io::Result<()> {
    let clean = markdown::sanitize_terminal_text;
    let out = |text: &str| -> String {
        if sanitize_stdout {
            clean(text)
        } else {
            text.to_owned()
        }
    };
    match event.kind {
        agent::EventKind::MessageUpdate => {
            if let Some(update) = event.assistant_event.as_ref() {
                match update.event_type.as_str() {
                    stream::EVENT_TEXT_DELTA => write!(stdout, "{}", out(&update.delta))?,
                    stream::EVENT_THINKING_DELTA => {
                        write!(stderr, "{}", dim(&clean(&update.delta), color))?;
                    }
                    stream::EVENT_THINKING_END => writeln!(stderr)?,
                    _ => {}
                }
            }
        }
        agent::EventKind::MessageEnd => {
            if let Some(llm::Message::Assistant(message)) = event.message.as_ref() {
                if !event.assistant_was_streamed {
                    for content in &message.content {
                        match content {
                            llm::ContentBlock::Text(text) => {
                                write!(stdout, "{}", out(&text.text))?;
                            }
                            llm::ContentBlock::Thinking(thinking) => {
                                write!(stderr, "{}", dim(&clean(&thinking.thinking), color))?;
                            }
                            llm::ContentBlock::Image(_) | llm::ContentBlock::ToolCall(_) => {}
                        }
                    }
                }
                if message.stop_reason == stream::STOP_ABORTED {
                    // Asked for, so not an error; the fullscreen interface
                    // says the same with its "Interrupted" line.
                    writeln!(stderr, "\n{}", dim("(interrupted)", color))?;
                } else if !message.error_message.is_empty() {
                    writeln!(
                        stderr,
                        "{} {}",
                        dim("error:", color),
                        clean(&message.error_message)
                    )?;
                }
            }
        }
        agent::EventKind::ToolExecutionStart => {
            // A driven agent's call prints as GoshCoder's own tool would.
            let (tool_name, arguments) = agents::localized(&event.tool_name, &event.arguments)
                .unwrap_or_else(|| (event.tool_name.clone(), event.arguments.clone()));
            let arguments = summarize_tool_arguments(&arguments);
            let activity = if arguments.is_empty() {
                tool_name
            } else {
                format!("{tool_name} {arguments}")
            };
            writeln!(
                stderr,
                "\n{} {}",
                dim("→", color),
                bold(&clean(&activity), color)
            )?;
        }
        agent::EventKind::ToolExecutionEnd => {
            let status = if event.is_error { "✗" } else { "✓" };
            // Named, because several calls in a row would otherwise print
            // results nobody can match to their call.
            let tool_name = agents::localized(&event.tool_name, &event.arguments)
                .map_or_else(|| event.tool_name.clone(), |(name, _)| name);
            writeln!(
                stderr,
                "{} {}",
                dim(&format!("{status} {}:", clean(&tool_name)), color),
                dim(
                    &first_line(&clean(&tool_result_text(event.result.as_ref()))),
                    color
                )
            )?;
        }
        agent::EventKind::TurnEnd => writeln!(stdout)?,
        agent::EventKind::AgentEnd => {
            if let Some(message) = last_assistant(&event.messages)
                && message.usage.total_tokens > 0
            {
                writeln!(
                    stderr,
                    "{}",
                    dim(
                        &format!(
                            "tokens: {} in / {} out  cost: ${:.4}",
                            message.usage.input, message.usage.output, message.usage.cost.total
                        ),
                        color
                    )
                )?;
            }
        }
        agent::EventKind::ContextCompacted => {
            if let Some(info) = event.compaction.as_ref() {
                writeln!(
                    stderr,
                    "{}",
                    dim(
                        &format!(
                            "context compacted: {} tokens → summary + {} recent messages",
                            info.tokens_before, info.retained_messages
                        ),
                        color,
                    )
                )?;
            }
        }
        agent::EventKind::AgentStart
        | agent::EventKind::TurnStart
        | agent::EventKind::MessageStart
        | agent::EventKind::ToolExecutionUpdate
        | agent::EventKind::ModelChange
        | agent::EventKind::ThinkingLevelChange
        | agent::EventKind::TranscriptReset
        | agent::EventKind::ContextOmitted => {}
    }
    stdout.flush()?;
    stderr.flush()
}

fn last_assistant(messages: &[llm::Message]) -> Option<&llm::AssistantMessage> {
    messages.iter().rev().find_map(|message| match message {
        llm::Message::Assistant(message) => Some(message.as_ref()),
        llm::Message::User(_) | llm::Message::ToolResult(_) => None,
    })
}

fn tool_result_text(result: Option<&agent::ToolResult>) -> String {
    result
        .map(|result| {
            result
                .content
                .iter()
                .filter_map(llm::ContentBlock::plain_text)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn first_line(text: &str) -> String {
    let text = text.trim();
    let (first, elided) = text
        .split_once('\n')
        .map_or((text, false), |(first, _)| (first, true));
    let clipped: String = first.chars().take(120).collect();
    if clipped.len() < first.len() || elided {
        format!("{clipped} ...")
    } else {
        clipped
    }
}

fn summarize_tool_arguments(
    arguments: &std::collections::BTreeMap<String, serde_json::Value>,
) -> String {
    arguments
        .iter()
        .map(|(key, value)| {
            let value = value.to_string().replace('\n', " ");
            format!("{key}={}", clip_characters(&value, 60))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn clip_characters(text: &str, limit: usize) -> String {
    let mut characters = text.chars();
    let clipped: String = characters.by_ref().take(limit).collect::<String>();
    if characters.next().is_some() {
        format!("{clipped}...")
    } else {
        clipped
    }
}

fn color_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none() && io::stderr().is_terminal()
}

fn dim(text: &str, color: bool) -> String {
    if text.is_empty() || !color {
        text.to_owned()
    } else {
        format!("\x1b[2m{text}\x1b[0m")
    }
}

fn bold(text: &str, color: bool) -> String {
    if text.is_empty() || !color {
        text.to_owned()
    } else {
        format!("\x1b[1m{text}\x1b[0m")
    }
}

fn run_interactive(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let mut invocation = runtime::parse_chat(arguments)?;
    choose_resume_session(&mut invocation.config)?;
    // Chat opens even before any provider is authenticated: the interface
    // walks the user through /login and /model instead of refusing to start.
    invocation.config.allow_unselected_model = true;
    if !invocation.config.fullscreen || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return run_line_interactive(invocation);
    }

    let quiet = invocation.config.quiet;
    let catalog = Arc::new(catalog::Catalog::with_default_credentials()?);
    let responder = providers::assistant_responder_from_catalog(
        Arc::clone(&catalog),
        providers::ProviderConfig::default(),
    )?;
    let prepared = Arc::new(runtime::prepare_session(
        catalog.as_ref(),
        invocation.config,
        Some(responder),
        Vec::new(),
    )?);
    let agent = prepared.runtime.agent().clone();
    {
        let auto_yield = prepared.auto.clone();
        agent.set_yield_before_follow_up(Some(Arc::new(move |_| auto_yield.is_active())));
    }
    prepared.auto.sync_live_snapshot(
        &prepared.runtime,
        &prepared.advisor,
        prepared.ralph.as_ref(),
    );
    // Unbounded on purpose: `emit` never runs under the agent's state lock,
    // and dropping the last events of a burst (a tool's end, the turn's end)
    // would leave the status line stuck on stale activity.
    let (agent_event_sender, agent_event_receiver) = mpsc::channel();
    let (turn_sender, turn_receiver) = mpsc::channel();
    let _agent_event_subscription = agent.subscribe(move |event| {
        let _ = agent_event_sender.send(event.clone());
    });

    // A panic on the UI thread must not leave the shell in raw mode on the
    // alternate screen; the hook restores the terminal before the default
    // hook prints the message. Only that thread: workers' panics are caught
    // and reported where they happen (a tool's error, a failed turn) while
    // the interface keeps running, and leaving raw mode under it would
    // garble every frame drawn afterwards.
    let ui_thread = thread::current().id();
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if thread::current().id() == ui_thread {
            restore_terminal_modes();
        }
        previous_hook(info);
    }));

    termination::install();
    termination::on_request({
        let prepared = Arc::clone(&prepared);
        move || {
            prepared.advisor.cancel();
            prepared.auto.cancel();
            prepared.runtime.agent().abort();
        }
    });
    if let Err(error) = enter_terminal_modes() {
        restore_terminal_modes();
        return Err(error.into());
    }
    // One write per frame. Unbuffered, every cell is its own write to the
    // terminal, which on a Windows console is slow enough to watch: a scroll
    // repainted the screen a piece at a time.
    let backend = CrosstermBackend::new(io::BufWriter::with_capacity(1 << 16, io::stderr()));
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(error) => {
            restore_terminal_modes();
            return Err(error.into());
        }
    };
    let result = event_loop(
        &mut terminal,
        &prepared,
        catalog.as_ref(),
        agent_event_receiver,
        turn_sender,
        turn_receiver,
        quiet,
    );

    restore_terminal_modes();
    let terminal_cleanup = terminal.show_cursor();
    // A session without a reply is discarded on close, so only one with an
    // answer in it is worth pointing back to.
    let resumable = prepared.runtime.recording()
        && prepared
            .runtime
            .agent()
            .state()
            .messages
            .iter()
            .any(|message| matches!(message, llm::Message::Assistant(_)));
    prepared.auto.clear_live_snapshot();
    let session_cleanup = match Arc::try_unwrap(prepared) {
        Ok(mut prepared) => prepared.runtime.close(),
        Err(prepared) => prepared.runtime.sync(),
    };
    // After a hangup the terminal is gone: writing to it would fail, so
    // nothing more is said once the session is safely closed.
    termination::exit_if_requested();
    terminal_cleanup?;
    session_cleanup?;
    if result.is_ok() && resumable {
        eprintln!("Resume with: goshcoder chat -continue");
    }
    result
}

/// Raw mode, the alternate screen, mouse capture, and bracketed paste. The
/// last one is what makes a multi-line paste arrive as one `Event::Paste`
/// instead of a burst of Enter keys that submit line by line.
fn enter_terminal_modes() -> io::Result<()> {
    enable_raw_mode()?;
    execute!(
        io::stderr(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // The kitty keyboard protocol's first level reports Shift-Enter as
    // itself instead of a bare Enter, which is what makes "Shift-Enter
    // inserts a newline" true. Terminals without it are left alone, and
    // Ctrl-J keeps working everywhere.
    if crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
        && execute!(
            io::stderr(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok()
    {
        KEYBOARD_ENHANCED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

/// Undoes [`enter_terminal_modes`]. Safe to call more than once and from a
/// panic hook: every step is best effort.
fn restore_terminal_modes() {
    if KEYBOARD_ENHANCED.swap(false, std::sync::atomic::Ordering::Relaxed) {
        let _ = execute!(io::stderr(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stderr(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    );
}

/// The fullscreen interface's terminal: stderr, written a frame at a time.
type Screen = Terminal<CrosstermBackend<io::BufWriter<io::Stderr>>>;

/// Draws one frame so that the terminal shows it whole: terminals that know
/// synchronized output hold the screen until the frame is complete, and the
/// rest ignore the request.
fn draw_frame(terminal: &mut Screen, app: &App) -> io::Result<()> {
    // A child process can leave the console unable to read colour codes
    // (see `process`); what it printed meanwhile is wiped by a full repaint.
    if process::restore_console_output() {
        let _ = enable_raw_mode();
        let _ = execute!(io::stderr(), EnableMouseCapture, EnableBracketedPaste);
        terminal.clear()?;
    }
    crossterm::queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let drawn = terminal.draw(|frame| ui::draw(frame, app)).map(|_| ());
    // Always closed, or a failed frame would leave the screen frozen.
    execute!(terminal.backend_mut(), EndSynchronizedUpdate)?;
    drawn
}

/// Steps the fullscreen interface aside for a command that needs the real
/// terminal (an OAuth login, onboarding prompts, `$EDITOR`), then takes the
/// screen back and redraws from scratch.
fn with_suspended_terminal<T>(terminal: &mut Screen, run: impl FnOnce() -> T) -> io::Result<T> {
    restore_terminal_modes();
    let _ = terminal.show_cursor();
    let outcome = run();
    enter_terminal_modes()?;
    terminal.clear()?;
    Ok(outcome)
}

/// Runs this executable again with `arguments`, sharing the terminal, and
/// reports a non-zero exit as an error. Subcommands that prompt (`auth login`,
/// `aperture onboarding`, `omni setup`) are reused this way rather than
/// re-implemented against the alternate screen.
fn run_self_subprocess(arguments: &[&str]) -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("locate goshcoder: {error}"))?;
    let error_file = std::env::temp_dir().join(format!(
        "goshcoder-child-error-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let status = {
        let _interrupt = interrupt::ignore();
        std::process::Command::new(&executable)
            .args(arguments)
            .env(CHILD_ERROR_FILE_ENV, &error_file)
            .status()
            .map_err(|error| format!("run goshcoder {}: {error}", arguments.join(" ")))?
    };
    let reported = std::fs::read_to_string(&error_file).ok();
    let _ = std::fs::remove_file(&error_file);
    if status.success() {
        return Ok(());
    }
    // Ctrl-C at a prompt is the user backing out, not a failure to dwell on.
    if interrupted(&status) {
        return Err(format!("goshcoder {} was cancelled", arguments.join(" ")));
    }
    let cancelled = reported
        .as_deref()
        .is_some_and(|message| message.contains("cancelled"));
    if !cancelled {
        eprint!("\nPress Enter to return to GoshCoder. ");
        let _ = io::stderr().flush();
        let mut line = String::new();
        let _ = io::stdin().read_line(&mut line);
    }
    Err(match reported {
        Some(message) if !message.trim().is_empty() => message.trim().to_owned(),
        _ => format!("goshcoder {} exited with {status}", arguments.join(" ")),
    })
}

/// Runs a network-bound command off the terminal thread. Its output arrives
/// through [`drain_interactive_events`], so the interface keeps drawing while
/// a gateway answers slowly.
fn start_background_command(
    view: &mut InteractiveView,
    label: &str,
    job: impl FnOnce() -> Result<String, String> + Send + 'static,
) {
    if let Some(running) = view.background.as_ref() {
        append_view_message(
            view,
            MessageRole::Error,
            format!(
                "wait for {} to finish before running {label}",
                running.label
            ),
        );
        return;
    }
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(job());
    });
    view.background = Some(BackgroundCommand {
        label: label.to_owned(),
        receiver,
    });
    view.activity = format!("Running {label}");
    view.activity_since = Some(Instant::now());
}

/// Resolves `chat -resume` before the frontend creates a session runtime.
///
/// Session selection must happen before opening the log so a picked existing
/// session follows the ordinary durable-session lifecycle, including its
/// existing-model and read-only/busy handling.
fn choose_resume_session(config: &mut runtime::SessionConfig) -> Result<(), Box<dyn Error>> {
    if !config.resume {
        return Ok(());
    }
    let cwd = runtime::absolute_workdir(&config.workdir)?;
    let store = sessionlog::Store::new(
        config
            .sessions_dir
            .clone()
            .unwrap_or_else(config::sessions_dir),
    );
    let stdin = io::stdin();
    let stderr = io::stderr();
    let mut input = stdin.lock();
    let mut output = stderr.lock();
    let selected = session_picker::choose_session(&store, &cwd, &mut input, &mut output)?;
    config.resume = false;
    if let Some(selected) = selected {
        config.session_ref = Some(selected.id);
    }
    Ok(())
}

/// Runs the pipe-friendly chat fallback used when the alternate-screen
/// Ratatui frontend was explicitly disabled or cannot safely own the terminal.
///
/// It deliberately shares the live session, responder, slash-command
/// dispatcher, compaction, and event renderer with fullscreen chat. The only
/// difference is presentation: prompts and command notices are line-oriented.
fn run_line_interactive(invocation: runtime::Invocation) -> Result<(), Box<dyn Error>> {
    let quiet = invocation.config.quiet;
    let catalog = Arc::new(catalog::Catalog::with_default_credentials()?);
    let responder = providers::assistant_responder_from_catalog(
        Arc::clone(&catalog),
        providers::ProviderConfig::default(),
    )?;
    let prepared = Arc::new(runtime::prepare_session(
        catalog.as_ref(),
        invocation.config,
        Some(responder),
        Vec::new(),
    )?);
    let agent = prepared.runtime.agent().clone();
    {
        let auto_yield = prepared.auto.clone();
        agent.set_yield_before_follow_up(Some(Arc::new(move |_| auto_yield.is_active())));
    }
    prepared.auto.sync_live_snapshot(
        &prepared.runtime,
        &prepared.advisor,
        prepared.ralph.as_ref(),
    );
    let render_lock = Arc::new(Mutex::new(()));
    let color = color_enabled();
    let sanitize_stdout = io::stdout().is_terminal();
    let _render_subscription = agent.subscribe({
        let render_lock = Arc::clone(&render_lock);
        move |event| {
            let _guard = render_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut stdout = io::stdout().lock();
            let mut stderr = io::stderr().lock();
            let _ = render_run_event(event, &mut stdout, &mut stderr, color, sanitize_stdout);
        }
    });

    let result = line_interactive_loop(&prepared, catalog.as_ref(), quiet);
    prepared.auto.clear_live_snapshot();
    let close_result = match Arc::try_unwrap(prepared) {
        Ok(mut prepared) => prepared.runtime.close(),
        Err(prepared) => prepared.runtime.sync(),
    };
    termination::exit_if_requested();
    result?;
    close_result?;
    Ok(())
}

fn line_interactive_loop(
    prepared: &Arc<runtime::PreparedSession>,
    catalog: &catalog::Catalog,
    quiet: bool,
) -> Result<(), Box<dyn Error>> {
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    // With someone at the terminal, what a driven agent asks is asked there.
    // Piped input has nobody to ask: such requests are declined.
    if interactive && let Some(bridge) = agents::bridge() {
        bridge.set_asker(Some(line_asker()));
    }
    if !quiet {
        for notice in runtime::drain_session_notices(&prepared.runtime) {
            eprintln!("{}", dim(&format!("session: {notice}"), color_enabled()));
        }
        if let Some(notice) = prepared.auto.paused_verified_hardening_recovery_notice() {
            eprintln!("{}", dim(&format!("auto: {notice}"), color_enabled()));
        }
        if let Some(notice) = prepared.auto.completed_stage1_recovery_notice() {
            eprintln!("{}", dim(&format!("auto: {notice}"), color_enabled()));
        }
        if let Some(notice) = prepared.auto.completed_stage2_recovery_notice() {
            eprintln!("{}", dim(&format!("auto: {notice}"), color_enabled()));
        }
        if let Some(banner) = runtime::session_banner(&prepared.runtime) {
            eprintln!("{}", dim(&banner, color_enabled()));
        }
        if interactive {
            let state = prepared.runtime.agent().state();
            eprintln!(
                "{}",
                dim(
                    &format!(
                        "goshcoder {} · {} · /help for commands",
                        build_version(),
                        model_label(&state.model)
                    ),
                    color_enabled()
                )
            );
            if !runtime::model_is_selected(&state.model) {
                eprintln!(
                    "{}",
                    dim(
                        "No provider is authenticated yet: run /login <provider> (see /login for the list); the first login also selects a model.",
                        color_enabled()
                    )
                );
            }
        }
    }

    if prepared.runtime.resumed()
        && prepared.auto.should_auto_reconcile_on_startup()
        && runtime::model_is_selected(&prepared.runtime.agent().state().model)
    {
        let startup_cancel = agent::CancellationToken::new();
        let sync = || {
            prepared.sync_auto_runtime();
        };
        let rec = prepared.auto.reconcile_lifecycle(
            auto_runtime::ReconcileSource::StartupRecovery,
            "",
            false,
            &prepared.runtime,
            &prepared.advisor,
            prepared.ralph.as_ref(),
            &sync,
            &startup_cancel,
        );
        if !quiet {
            for n in &rec.notices {
                eprintln!("{}", dim(&format!("auto: {n}"), color_enabled()));
            }
        }
        if let Some(prompt_text) = rec.follow_up_prompt {
            let mut pending_dispatch_id = rec.dispatch_id;
            if let Err(err) = prepared.sync_extensions() {
                eprintln!("error: failed to sync extensions before startup continuation: {err}");
            } else {
                let mut first_user = llm::UserMessage::text(prompt_text, now_millis())
                    .with_internal_auto_continuation();
                if rec.follow_up_is_ralph {
                    first_user = first_user.with_internal_ralph_dispatch();
                }
                let mut next_msg = Some(llm::Message::User(first_user));
                while let Some(msg) = next_msg.take() {
                    let current_dispatch_id = pending_dispatch_id.take();
                    let msg =
                        stamp_message_dispatch_meta(msg, current_dispatch_id.as_deref(), None);
                    if let Some(ref did) = current_dispatch_id {
                        let sid = prepared.runtime.agent().session_id();
                        let msg_idx = prepared.runtime.agent().state().messages.len();
                        if let Err(err) = prepared
                            .auto
                            .record_stage_dispatch_delivery(did, &sid, msg_idx)
                        {
                            let reason = format!(
                                "failed persisting stage dispatch delivery identity ({err}); pausing before dispatch"
                            );
                            prepared.auto.pause(Some(reason.clone()));
                            eprintln!("auto: paused — {reason}");
                            break;
                        }
                    }
                    let retry_policy = turns::RetryPolicy::from_rate_limit_policy(
                        &prepared.auto.settings().rate_limit_recovery,
                    );
                    let turn_failed = match turns::run_message(
                        prepared.runtime.agent(),
                        msg,
                        &retry_policy,
                        Some(&prepared.runtime.notice_sender()),
                    ) {
                        Ok(_) => !match current_dispatch_id.as_deref() {
                            Some(did) => prepared.auto.verify_dispatched_turn_in_memory_succeeded(
                                prepared.runtime.agent(),
                                did,
                            ),
                            None => last_turn_assistant_succeeded(prepared.runtime.agent()),
                        },
                        Err(error) => {
                            eprintln!("error: {error}");
                            true
                        }
                    };
                    if !turn_failed && let Some(did) = current_dispatch_id {
                        match prepared.auto.verify_dispatched_turn_durably_succeeded(
                            &prepared.runtime,
                            prepared.runtime.agent(),
                            &did,
                        ) {
                            Ok(true) => {}
                            Ok(false) => {
                                let reason = format!(
                                    "dispatch `{did}` did not produce a terminal assistant completion; pausing without acknowledgement"
                                );
                                prepared.auto.pause(Some(reason.clone()));
                                eprintln!("auto: paused — {reason}");
                                break;
                            }
                            Err(sync_err) => {
                                let reason = format!(
                                    "failed confirming durable transcript for `{did}` before acknowledgement ({sync_err}); pausing to prevent premature acknowledgement"
                                );
                                prepared.auto.pause(Some(reason.clone()));
                                eprintln!("auto: paused — {reason}");
                                break;
                            }
                        }
                        match prepared.auto.mark_stage_dispatched_checked(&did) {
                            Ok(true) => {}
                            Ok(false) => {
                                let reason = format!(
                                    "stale stage dispatch acknowledgement conflict for `{did}`; pausing for resolution"
                                );
                                prepared.auto.pause(Some(reason.clone()));
                                eprintln!("auto: paused — {reason}");
                                break;
                            }
                            Err(err) => {
                                let reason = format!(
                                    "failed persisting stage dispatch acknowledgement ({err}); pausing to prevent duplicate dispatch"
                                );
                                prepared.auto.pause(Some(reason.clone()));
                                eprintln!("auto: paused — {reason}");
                                break;
                            }
                        }
                    }
                    if termination::requested().is_some() {
                        startup_cancel.cancel();
                    }
                    let post_outcome =
                        run_auto_post_turn(prepared, catalog, turn_failed, &startup_cancel);
                    if !quiet {
                        for n in post_outcome.notices {
                            eprintln!("{}", dim(&format!("auto: {n}"), color_enabled()));
                        }
                    }
                    if post_outcome.paused
                        || (turn_failed && !post_outcome.recovered_by_failover)
                        || termination::requested().is_some()
                        || prepared.advisor.paused().is_some()
                    {
                        break;
                    }
                    let st_after = prepared.auto.state_snapshot();
                    if st_after.paused || st_after.phase.is_terminal_or_halted() {
                        break;
                    }
                    if let Some(next_prompt) = post_outcome.follow_up_prompt {
                        if let Err(reason) = prepared.auto.authorize_final_executor_dispatch(
                            &next_prompt,
                            true,
                            &startup_cancel,
                        ) {
                            eprintln!("auto: paused — {reason}");
                            break;
                        }
                        if let Err(err) = prepared.sync_extensions() {
                            eprintln!(
                                "error: failed to sync extensions before continuation: {err}"
                            );
                            break;
                        }
                        pending_dispatch_id = post_outcome.dispatch_id;
                        next_msg = Some(llm::Message::User(
                            llm::UserMessage::text(next_prompt, now_millis())
                                .with_internal_auto_continuation(),
                        ));
                    } else if !st_after.phase.is_audit()
                        && let Some(first) = prepared.runtime.agent().pop_next_follow_up()
                    {
                        let payload_text = user_message_plain_text(&first);
                        let is_ralph_follow_up =
                            matches!(first, llm::Message::User(ref u) if u.internal_ralph_dispatch);
                        let follow_up_auth = if is_ralph_follow_up {
                            prepared
                                .auto
                                .authorize_final_ralph_dispatch(&payload_text, &startup_cancel)
                        } else {
                            prepared.auto.authorize_final_executor_dispatch(
                                &payload_text,
                                false,
                                &startup_cancel,
                            )
                        };
                        if let Err(reason) = follow_up_auth {
                            eprintln!("auto: paused — {reason}");
                            break;
                        }
                        let _ = prepared.sync_extensions();
                        next_msg = Some(first);
                    }
                }
            }
        }
    }

    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut raw = String::new();
    let mut history: Vec<String> = Vec::new();
    let mut advisor_pause_said = false;
    if interactive {
        // Ctrl-C during a reply aborts the turn instead of killing chat; at
        // the prompt it is a key the editor handles (twice to exit).
        line_editor::install_interrupt_handler();
        termination::install();
        let agent = prepared.runtime.agent().clone();
        // A `/btw` question waits here as a main reply does, but on its own
        // cancellation: pi-btw's Ctrl+C cancels the side response too.
        let side_threads = prepared.btw.clone();
        let advisor = prepared.advisor.worker();
        let auto = prepared.auto.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(50));
                // Not only while streaming: a retry's backoff is part of the
                // turn too, and the prompt reads keys in raw mode, so a
                // SIGINT here always means "stop the response".
                if termination::requested().is_some() {
                    let _ = agent.take_queued_messages();
                    agent.abort();
                    side_threads.cancel_all();
                    advisor.cancel();
                    auto.cancel();
                }
                if line_editor::take_interrupts() > 0 {
                    eprintln!("\n^C aborting the response");
                    let _ = agent.take_queued_messages();
                    agent.abort();
                    side_threads.cancel_all();
                    advisor.cancel();
                    auto.cancel();
                }
            }
        });
    }
    loop {
        raw.clear();
        if interactive {
            eprintln!();
            match line_editor::read_line("> ", &history)? {
                line_editor::LineInput::Line(line) => {
                    if !line.trim().is_empty() && history.last() != Some(&line) {
                        history.push(line.clone());
                    }
                    raw = line;
                }
                line_editor::LineInput::Exit | line_editor::LineInput::Eof => break,
            }
        } else if reader.read_line(&mut raw)? == 0 {
            break;
        }

        let input = raw.trim();
        if input.is_empty() {
            continue;
        }
        // Built-ins before templates and skills, and expanded text is a
        // prompt, never a command (see `is_builtin_command`).
        let typed = input;
        let (input, expanded) = if is_builtin_command(input) {
            (input.to_owned(), false)
        } else {
            match prepared.expand_resource_input(input) {
                Ok(Some(expanded)) => (expanded, true),
                Ok(None) => (input.to_owned(), false),
                Err(error) => {
                    eprintln!("error: {error}");
                    continue;
                }
            }
        };

        if !expanded && input.starts_with('/') {
            let mut app = App::new();
            app.streaming = prepared.runtime.agent().state().is_streaming;
            let mut view = InteractiveView::default();
            let (turn_sender, turn_receiver) = mpsc::channel();
            let outcome = dispatch_runtime_slash_command(
                &mut app,
                &mut view,
                prepared,
                catalog,
                turn_sender.clone(),
                &input,
                false,
            );
            let outcome = match outcome {
                CommandDispatch::Suspended(run) => {
                    match run() {
                        Ok(output) if !output.is_empty() => {
                            append_view_message(&mut view, MessageRole::Command, output);
                        }
                        Ok(_) => {}
                        Err(error) => append_view_message(&mut view, MessageRole::Error, error),
                    }
                    CommandDispatch::Handled
                }
                other => other,
            };
            if let Some(job) = view.advisor_job.take() {
                match job.receiver.recv() {
                    Ok(result) => finish_advisor_job(&mut app, &mut view, prepared, result, false),
                    Err(_) => append_view_message(
                        &mut view,
                        MessageRole::Error,
                        "The advisor request stopped without reporting a result.",
                    ),
                }
            }
            if let Some(job) = view.auto_job.take() {
                match job.receiver.recv() {
                    Ok(result) => {
                        let cancelled = job.cancellation.is_cancelled();
                        finish_auto_job(
                            &mut app,
                            &mut view,
                            prepared,
                            &turn_sender,
                            result,
                            cancelled,
                        );
                    }
                    Err(_) => append_view_message(
                        &mut view,
                        MessageRole::Error,
                        "The Auto Mode request stopped without reporting a result.",
                    ),
                }
            }
            if let Some(background) = view.background.take() {
                match background.receiver.recv() {
                    Ok(Ok(output)) if !output.is_empty() => {
                        append_view_message(&mut view, MessageRole::Command, output);
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => append_view_message(&mut view, MessageRole::Error, error),
                    Err(_) => append_view_message(
                        &mut view,
                        MessageRole::Error,
                        format!("{} stopped without reporting a result", background.label),
                    ),
                }
            }
            if view.turn_pending {
                let mut turn_failed = false;
                let mut was_btw = false;
                match turn_receiver.recv() {
                    Ok(result) if view.pending_btw_thread.is_some() => {
                        was_btw = true;
                        let _ = finish_pending_btw(&mut view, prepared, result);
                    }
                    Ok(Ok(())) => {
                        view.turn_pending = false;
                        view.activity = "Ready".to_owned();
                    }
                    Ok(Err(error)) => {
                        turn_failed = true;
                        view.turn_pending = false;
                        append_view_message(&mut view, MessageRole::Error, error);
                    }
                    Err(_) => {
                        turn_failed = true;
                        view.turn_pending = false;
                        append_view_message(
                            &mut view,
                            MessageRole::Error,
                            "interactive command worker stopped unexpectedly",
                        );
                    }
                }
                render_line_view(&mut view);
                // If an Auto Mode slash command (such as `/auto resume`, `/auto approve`,
                // `/auto audit submit`, or `/auto profile reapply --resume`) started a
                // turn in line mode, drive the full deterministic post-turn continuation
                // loop just like fullscreen chat and `goshcoder run`.
                if !was_btw && prepared.auto.is_active() {
                    let line_cancel = agent::CancellationToken::new();
                    let mut last_failed = turn_failed;
                    loop {
                        if termination::requested().is_some() {
                            line_cancel.cancel();
                        }
                        let post_outcome =
                            run_auto_post_turn(prepared, catalog, last_failed, &line_cancel);
                        for n in post_outcome.notices {
                            eprintln!("{}", dim(&format!("auto: {n}"), color_enabled()));
                        }
                        if post_outcome.paused
                            || (last_failed && !post_outcome.recovered_by_failover)
                            || termination::requested().is_some()
                            || prepared.advisor.paused().is_some()
                        {
                            break;
                        }
                        let st_after = prepared.auto.state_snapshot();
                        if st_after.paused || st_after.phase.is_terminal_or_halted() {
                            break;
                        }
                        let mut current_dispatch_id: Option<String> = None;
                        let next_msg = if let Some(prompt_text) = post_outcome.follow_up_prompt {
                            if let Err(reason) = prepared.auto.authorize_final_executor_dispatch(
                                &prompt_text,
                                true,
                                &line_cancel,
                            ) {
                                eprintln!("auto: paused — {reason}");
                                break;
                            }
                            if let Err(err) = prepared.sync_extensions() {
                                eprintln!(
                                    "error: failed to sync extensions before continuation: {err}"
                                );
                                break;
                            }
                            current_dispatch_id = post_outcome.dispatch_id;
                            Some(llm::Message::User(
                                llm::UserMessage::text(prompt_text, now_millis())
                                    .with_internal_auto_continuation(),
                            ))
                        } else if !st_after.phase.is_audit()
                            && let Some(first) = prepared.runtime.agent().pop_next_follow_up()
                        {
                            let payload_text = user_message_plain_text(&first);
                            let is_ralph_follow_up = matches!(first, llm::Message::User(ref u) if u.internal_ralph_dispatch);
                            let follow_up_auth = if is_ralph_follow_up {
                                prepared
                                    .auto
                                    .authorize_final_ralph_dispatch(&payload_text, &line_cancel)
                            } else {
                                prepared.auto.authorize_final_executor_dispatch(
                                    &payload_text,
                                    false,
                                    &line_cancel,
                                )
                            };
                            if let Err(reason) = follow_up_auth {
                                eprintln!("auto: paused — {reason}");
                                break;
                            }
                            let _ = prepared.sync_extensions();
                            Some(first)
                        } else {
                            None
                        };
                        let Some(msg) = next_msg else {
                            break;
                        };
                        let msg =
                            stamp_message_dispatch_meta(msg, current_dispatch_id.as_deref(), None);
                        if let Some(ref did) = current_dispatch_id {
                            let sid = prepared.runtime.agent().session_id();
                            let msg_idx = prepared.runtime.agent().state().messages.len();
                            if let Err(err) = prepared
                                .auto
                                .record_stage_dispatch_delivery(did, &sid, msg_idx)
                            {
                                let reason = format!(
                                    "failed persisting stage dispatch delivery identity ({err}); pausing before dispatch"
                                );
                                prepared.auto.pause(Some(reason.clone()));
                                eprintln!("auto: paused — {reason}");
                                break;
                            }
                        }
                        let retry_policy = turns::RetryPolicy::from_rate_limit_policy(
                            &prepared.auto.settings().rate_limit_recovery,
                        );
                        last_failed = match turns::run_message(
                            prepared.runtime.agent(),
                            msg,
                            &retry_policy,
                            Some(&prepared.runtime.notice_sender()),
                        ) {
                            Ok(_) => !match current_dispatch_id.as_deref() {
                                Some(did) => {
                                    prepared.auto.verify_dispatched_turn_in_memory_succeeded(
                                        prepared.runtime.agent(),
                                        did,
                                    )
                                }
                                None => last_turn_assistant_succeeded(prepared.runtime.agent()),
                            },
                            Err(error) => {
                                eprintln!("error: {error}");
                                true
                            }
                        };
                        if !last_failed && let Some(did) = current_dispatch_id {
                            match prepared.auto.verify_dispatched_turn_durably_succeeded(
                                &prepared.runtime,
                                prepared.runtime.agent(),
                                &did,
                            ) {
                                Ok(true) => {}
                                Ok(false) => {
                                    let reason = format!(
                                        "dispatch `{did}` did not produce a terminal assistant completion; pausing without acknowledgement"
                                    );
                                    prepared.auto.pause(Some(reason.clone()));
                                    eprintln!("auto: paused — {reason}");
                                    break;
                                }
                                Err(sync_err) => {
                                    let reason = format!(
                                        "failed confirming durable transcript for `{did}` before acknowledgement ({sync_err}); pausing to prevent premature acknowledgement"
                                    );
                                    prepared.auto.pause(Some(reason.clone()));
                                    eprintln!("auto: paused — {reason}");
                                    break;
                                }
                            }
                            match prepared.auto.mark_stage_dispatched_checked(&did) {
                                Ok(true) => {}
                                Ok(false) => {
                                    let reason = format!(
                                        "stale stage dispatch acknowledgement conflict for `{did}`; pausing for resolution"
                                    );
                                    prepared.auto.pause(Some(reason.clone()));
                                    eprintln!("auto: paused — {reason}");
                                    break;
                                }
                                Err(err) => {
                                    let reason = format!(
                                        "failed persisting dispatch acknowledgement ({err}); pausing to prevent duplicate dispatch"
                                    );
                                    prepared.auto.pause(Some(reason.clone()));
                                    eprintln!("auto: paused — {reason}");
                                    break;
                                }
                            }
                        }
                    }
                }
            } else {
                render_line_view(&mut view);
            }
            if matches!(outcome, CommandDispatch::Quit) {
                break;
            }
        } else {
            if !runtime::model_is_selected(&prepared.runtime.agent().state().model) {
                eprintln!("error: {NO_MODEL_PROMPT_REFUSED}");
                continue;
            }
            if prepared.auto.is_active() {
                let sync = || {
                    prepared.sync_auto_runtime();
                };
                match prepared.auto.before_user_prompt(
                    &input,
                    &prepared.runtime,
                    &prepared.advisor,
                    prepared.ralph.as_ref(),
                    &sync,
                ) {
                    auto_runtime::PromptHookResult::Proceed { notices, .. } => {
                        for n in notices {
                            eprintln!("{}", dim(&format!("auto: {n}"), color_enabled()));
                        }
                    }
                    auto_runtime::PromptHookResult::AwaitingApproval { summary, .. } => {
                        eprintln!("{summary}");
                        continue;
                    }
                    auto_runtime::PromptHookResult::Paused { reason, .. } => {
                        eprintln!("auto: paused — {reason}");
                        continue;
                    }
                }
            }
            if let Err(error) = prepared.sync_extensions() {
                eprintln!("error: {error}");
                continue;
            }
            // What was typed is read for pictures, never what a template
            // or skill expanded into.
            let images = match pictures_for(typed, prepared) {
                Ok(images) => images,
                Err(problem) => {
                    eprintln!("error: {problem}");
                    continue;
                }
            };
            let line_cancel = agent::CancellationToken::new();
            let (effective_input, mut pending_dispatch_id, mut pending_extra_guidance) =
                if prepared.auto.is_active() {
                    let (merged, did, extra_guidance) =
                        merge_pending_dispatch_into_prompt(prepared, input);
                    if let Some(ref guidance) = extra_guidance
                        && let Err(reason) = prepared.auto.authorize_final_executor_dispatch(
                            guidance,
                            false,
                            &line_cancel,
                        )
                    {
                        eprintln!("auto: paused — {reason}");
                        continue;
                    }
                    if did.is_some()
                        && let Err(reason) = prepared.auto.authorize_final_executor_dispatch(
                            &merged,
                            extra_guidance.is_none(),
                            &line_cancel,
                        )
                    {
                        eprintln!("auto: paused — {reason}");
                        continue;
                    }
                    (merged, did, extra_guidance)
                } else {
                    (input, None, None)
                };
            let mut next_message = Some(attachments::user_message(
                effective_input,
                images,
                now_millis(),
            ));
            while let Some(message) = next_message.take() {
                let current_dispatch_id = pending_dispatch_id.take();
                let current_extra_guidance = pending_extra_guidance.take();
                let message = stamp_message_dispatch_meta(
                    message,
                    current_dispatch_id.as_deref(),
                    current_extra_guidance,
                );
                if let Some(ref did) = current_dispatch_id {
                    let sid = prepared.runtime.agent().session_id();
                    let msg_idx = prepared.runtime.agent().state().messages.len();
                    if let Err(err) = prepared
                        .auto
                        .record_stage_dispatch_delivery(did, &sid, msg_idx)
                    {
                        let reason = format!(
                            "failed persisting stage dispatch delivery identity ({err}); pausing before dispatch"
                        );
                        prepared.auto.pause(Some(reason.clone()));
                        eprintln!("auto: paused — {reason}");
                        break;
                    }
                }
                let retry_policy = turns::RetryPolicy::from_rate_limit_policy(
                    &prepared.auto.settings().rate_limit_recovery,
                );
                let turn_failed = match turns::run_message(
                    prepared.runtime.agent(),
                    message,
                    &retry_policy,
                    Some(&prepared.runtime.notice_sender()),
                ) {
                    Ok(_) => !match current_dispatch_id.as_deref() {
                        Some(did) => prepared.auto.verify_dispatched_turn_in_memory_succeeded(
                            prepared.runtime.agent(),
                            did,
                        ),
                        None => last_turn_assistant_succeeded(prepared.runtime.agent()),
                    },
                    Err(error) => {
                        eprintln!("error: {error}");
                        true
                    }
                };
                if !turn_failed && let Some(did) = current_dispatch_id {
                    match prepared.auto.verify_dispatched_turn_durably_succeeded(
                        &prepared.runtime,
                        prepared.runtime.agent(),
                        &did,
                    ) {
                        Ok(true) => {}
                        Ok(false) => {
                            let reason = format!(
                                "dispatch `{did}` did not produce a terminal assistant completion; pausing without acknowledgement"
                            );
                            prepared.auto.pause(Some(reason.clone()));
                            eprintln!("auto: paused — {reason}");
                            break;
                        }
                        Err(sync_err) => {
                            let reason = format!(
                                "failed confirming durable transcript for `{did}` before acknowledgement ({sync_err}); pausing to prevent premature acknowledgement"
                            );
                            prepared.auto.pause(Some(reason.clone()));
                            eprintln!("auto: paused — {reason}");
                            break;
                        }
                    }
                    match prepared.auto.mark_stage_dispatched_checked(&did) {
                        Ok(true) => {}
                        Ok(false) => {
                            let reason = format!(
                                "stale stage dispatch acknowledgement conflict for `{did}`; pausing for resolution"
                            );
                            prepared.auto.pause(Some(reason.clone()));
                            eprintln!("auto: paused — {reason}");
                            break;
                        }
                        Err(err) => {
                            let reason = format!(
                                "failed persisting stage dispatch acknowledgement ({err}); pausing to prevent duplicate dispatch"
                            );
                            prepared.auto.pause(Some(reason.clone()));
                            eprintln!("auto: paused — {reason}");
                            break;
                        }
                    }
                }
                if !prepared.auto.is_active() {
                    break;
                }
                if termination::requested().is_some() {
                    line_cancel.cancel();
                }
                let post_outcome = run_auto_post_turn(prepared, catalog, turn_failed, &line_cancel);
                for n in post_outcome.notices {
                    eprintln!("{}", dim(&format!("auto: {n}"), color_enabled()));
                }
                if post_outcome.paused
                    || (turn_failed && !post_outcome.recovered_by_failover)
                    || termination::requested().is_some()
                    || prepared.advisor.paused().is_some()
                {
                    break;
                }
                let st_after = prepared.auto.state_snapshot();
                if st_after.paused || st_after.phase.is_terminal_or_halted() {
                    break;
                }
                if let Some(prompt_text) = post_outcome.follow_up_prompt {
                    if let Err(reason) = prepared.auto.authorize_final_executor_dispatch(
                        &prompt_text,
                        true,
                        &line_cancel,
                    ) {
                        eprintln!("auto: paused — {reason}");
                        break;
                    }
                    if let Err(err) = prepared.sync_extensions() {
                        eprintln!("error: failed to sync extensions before continuation: {err}");
                        break;
                    }
                    pending_dispatch_id = post_outcome.dispatch_id;
                    let mut msg = llm::UserMessage::text(prompt_text, now_millis())
                        .with_internal_auto_continuation();
                    if post_outcome.follow_up_is_ralph {
                        msg = msg.with_internal_ralph_dispatch();
                    }
                    next_message = Some(llm::Message::User(msg));
                } else if post_outcome.waiting_for_background {
                    eprintln!(
                        "{}",
                        dim(
                            "auto: waiting for active monitored background verification job(s) to finish…",
                            color_enabled()
                        )
                    );
                    while !prepared.background.waitable_running_jobs().is_empty() {
                        if termination::requested().is_some() {
                            break;
                        }
                        if let Some(ev) = prepared
                            .background
                            .wait_next_event(Duration::from_millis(500))
                        {
                            prepared.auto.persist_background_jobs();
                            eprintln!(
                                "{}",
                                dim(
                                    &format!(
                                        "background: {}",
                                        format_background_event(prepared, &ev)
                                    ),
                                    color_enabled()
                                )
                            );
                        }
                    }
                    if termination::requested().is_some() {
                        break;
                    }
                    let sync = || {
                        prepared.sync_auto_runtime();
                    };
                    let bg_rec = prepared.auto.reconcile_lifecycle(
                        auto_runtime::ReconcileSource::BackgroundJobCompleted,
                        "",
                        true,
                        &prepared.runtime,
                        &prepared.advisor,
                        prepared.ralph.as_ref(),
                        &sync,
                        &line_cancel,
                    );
                    for notice in &bg_rec.notices {
                        eprintln!("{}", dim(&format!("auto: {notice}"), color_enabled()));
                    }
                    if bg_rec.paused {
                        break;
                    }
                    if let Some(prompt) = bg_rec.follow_up_prompt {
                        if let Err(scope_err) = prepared.auto.authorize_final_executor_dispatch(
                            &prompt,
                            true,
                            &line_cancel,
                        ) {
                            eprintln!("auto: paused — {scope_err}");
                            break;
                        }
                        let _ = prepared.sync_extensions();
                        pending_dispatch_id = bg_rec.dispatch_id;
                        let mut msg = llm::UserMessage::text(prompt, now_millis())
                            .with_internal_auto_continuation();
                        if bg_rec.follow_up_is_ralph {
                            msg = msg.with_internal_ralph_dispatch();
                        }
                        next_message = Some(llm::Message::User(msg));
                    }
                } else if !st_after.phase.is_audit()
                    && let Some(first) = prepared.runtime.agent().pop_next_follow_up()
                {
                    let payload_text = user_message_plain_text(&first);
                    let is_ralph_follow_up =
                        matches!(first, llm::Message::User(ref u) if u.internal_ralph_dispatch);
                    let follow_up_auth = if is_ralph_follow_up {
                        prepared
                            .auto
                            .authorize_final_ralph_dispatch(&payload_text, &line_cancel)
                    } else {
                        prepared.auto.authorize_final_executor_dispatch(
                            &payload_text,
                            false,
                            &line_cancel,
                        )
                    };
                    if let Err(reason) = follow_up_auth {
                        eprintln!("auto: paused — {reason}");
                        break;
                    }
                    let _ = prepared.sync_extensions();
                    next_message = Some(first);
                }
            }
        }

        prepared.runtime.sync()?;
        for notice in runtime::drain_session_notices(&prepared.runtime) {
            eprintln!("{}", dim(&format!("session: {notice}"), color_enabled()));
        }
        // What the fullscreen interface asks as a question, line mode says
        // once per pause.
        match prepared.advisor.paused() {
            Some(reason) if !advisor_pause_said => {
                advisor_pause_said = true;
                let overview = prepared.advisor.overview();
                // Both positions were printed when the limit was reached.
                if overview.standoff.is_none() {
                    eprintln!("advisor: the task is paused. {reason}");
                }
                eprintln!("{}", advisor_ui::paused_hint(&overview));
            }
            Some(_) => {}
            None => advisor_pause_said = false,
        }
    }
    Ok(())
}

fn render_line_view(view: &mut InteractiveView) {
    let notices = std::mem::take(&mut view.notices);
    let had_notices = !notices.is_empty();
    for AnchoredNotice { message, .. } in notices {
        match message.role {
            MessageRole::Error => eprintln!("error: {}", message.text),
            // Line mode already shows what was typed at its own prompt.
            MessageRole::Command => {}
            MessageRole::Notice => eprintln!("{}", message.text),
            MessageRole::User
            | MessageRole::Assistant
            | MessageRole::Thinking
            | MessageRole::Tool
            | MessageRole::Summary => {
                eprintln!("{}", message.text)
            }
        }
    }
    if !had_notices && view.activity != "Ready" {
        eprintln!("{}", view.activity);
    }
}

struct InteractiveView {
    /// Command output and notices, each anchored to the number of agent
    /// messages that existed when it was added. The transcript splices them
    /// in at that point, so a reply that arrives later renders below an
    /// older `/help` instead of above it.
    notices: Vec<AnchoredNotice>,
    /// Agent messages at the last refresh: the anchor for a new notice.
    message_count: usize,
    /// Counts every change to `notices`, so the transcript built from them
    /// is known to be current without comparing them.
    notice_edits: u64,
    /// What the transcript was last built from; see [`TranscriptMemo`].
    transcript: TranscriptMemo,
    /// A provider retry being waited out: when it fires, and which attempt.
    retry: Option<RetryWait>,
    /// Steering and follow-up messages waiting, at the last refresh.
    queued_count: usize,
    activity: String,
    recent_tool: String,
    activity_since: Option<Instant>,
    turn_pending: bool,
    pending_btw_thread: Option<String>,
    pending_btw_turn_start: Option<usize>,
    /// A gateway command running off the terminal thread.
    background: Option<BackgroundCommand>,
    /// Palette entries cached while `/model ` or `/login ` is being typed.
    model_choices: Option<Vec<state::Suggestion>>,
    login_choices: Option<Vec<state::Suggestion>>,
    /// Saved sessions, cached while `/resume ` is being typed.
    resume_choices: Option<Vec<state::Suggestion>>,
    /// Models the advisor could be, cached while `/advisor model ` is typed.
    advisor_model_choices: Option<Vec<state::Suggestion>>,
    /// Models the arbitrator could be, cached while `/advisor arbitrator model ` is typed.
    arbitrator_model_choices: Option<Vec<state::Suggestion>>,
    /// A `/login` running inside the interface.
    login: Option<tui_login::LoginFlow>,
    /// A consultation or connection test the user started.
    advisor_job: Option<AdvisorJob>,
    /// An Auto Mode worker (pre-turn, post-turn, audit, resume, test, dry-run, shadow).
    auto_job: Option<AutoJob>,
    /// True while Auto Mode is explicitly waiting for monitored background verification jobs.
    waiting_for_background: bool,
    /// Last observed `ActivityTracker::revision()` so state changes mark the frame dirty immediately.
    last_activity_rev: u64,
    /// The composer is asking what to do about paused work.
    advisor_question: bool,
    /// Where driven agents put what they ask, and the prompt now on screen.
    agent_desk: Option<Arc<agents::Desk>>,
    agent_prompt: Option<agents::Prompt>,
    /// The current pause has been put to the user (or they left it).
    advisor_pause_seen: bool,
    /// Active configurable provider rate-limit recovery policy synced from `auto.json`.
    rate_limit_recovery: auto_config::RateLimitRecoveryPolicy,
}

/// The user's own request to the advisor or arbitrator, running on a worker thread.
struct AdvisorJob {
    receiver: Receiver<AdvisorJobResult>,
    cancellation: agent::CancellationToken,
}

enum AdvisorJobKind {
    Consult(String),
    TestAdvisor,
    TestArbitrator,
}

enum AdvisorJobResult {
    Consulted(Box<Result<advisor_runtime::Consulted, advisor_runtime::Refused>>),
    Tested(Box<Result<advisor::TestReport, advisor::Failure>>),
    TestedArbitrator(Box<Result<advisor::TestReport, advisor::Failure>>),
}

/// Reports a worker's outcome exactly once, including when the worker
/// panics: without this a panic leaves the turn marked pending forever and
/// every later Enter becomes a steering message for an idle agent.
struct TurnCompletion {
    sender: Option<Sender<Result<(), String>>>,
}

impl TurnCompletion {
    fn new(sender: Sender<Result<(), String>>) -> Self {
        Self {
            sender: Some(sender),
        }
    }

    fn finish(mut self, result: Result<(), String>) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(result);
        }
    }
}

impl Drop for TurnCompletion {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Err("the worker stopped unexpectedly".to_owned()));
        }
    }
}

/// A transcript notice and the agent message count it follows.
struct AnchoredNotice {
    anchor: usize,
    message: Message,
}

/// The retry `turns::run_prompt` announced and is sleeping before.
/// A retry the agent is waiting to send: the `retry`th of `retries`.
struct RetryWait {
    retry: u32,
    retries: u32,
    fires_at: Instant,
}

/// A command whose result is still on its way from a worker thread.
struct BackgroundCommand {
    label: String,
    receiver: Receiver<Result<String, String>>,
}

impl Default for InteractiveView {
    fn default() -> Self {
        Self {
            notices: Vec::new(),
            message_count: 0,
            notice_edits: 0,
            transcript: TranscriptMemo::default(),
            retry: None,
            queued_count: 0,
            activity: "Ready".to_owned(),
            recent_tool: String::new(),
            activity_since: None,
            turn_pending: false,
            pending_btw_thread: None,
            pending_btw_turn_start: None,
            background: None,
            model_choices: None,
            login_choices: None,
            resume_choices: None,
            advisor_model_choices: None,
            arbitrator_model_choices: None,
            login: None,
            advisor_job: None,
            auto_job: None,
            waiting_for_background: false,
            last_activity_rev: 0,
            advisor_question: false,
            agent_desk: None,
            agent_prompt: None,
            advisor_pause_seen: false,
            rate_limit_recovery: auto_config::RateLimitRecoveryPolicy::default(),
        }
    }
}

fn event_loop(
    terminal: &mut Screen,
    prepared: &Arc<runtime::PreparedSession>,
    catalog: &catalog::Catalog,
    agent_events: Receiver<agent::Event>,
    turn_sender: Sender<Result<(), String>>,
    turn_results: Receiver<Result<(), String>>,
    quiet: bool,
) -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.replace_messages(Vec::new());
    // A resumed transcript is already there; startup notices follow it.
    let mut view = InteractiveView {
        message_count: prepared.runtime.agent().state().messages.len(),
        last_activity_rev: prepared.activity.revision(),
        rate_limit_recovery: prepared.auto.settings().rate_limit_recovery,
        ..InteractiveView::default()
    };
    // What a driven agent asks (permission for a step, a question) is put to
    // the user here, in the composer.
    if let Some(bridge) = agents::bridge() {
        let desk = agents::Desk::new();
        bridge.set_asker(Some(desk.asker()));
        view.agent_desk = Some(desk);
    }
    if !quiet {
        for notice in runtime::drain_session_notices(&prepared.runtime) {
            append_view_message(&mut view, MessageRole::Notice, notice);
        }
        if let Some(notice) = prepared.auto.paused_verified_hardening_recovery_notice() {
            append_view_message(&mut view, MessageRole::Notice, notice);
        }
        if let Some(notice) = prepared.auto.completed_stage1_recovery_notice() {
            append_view_message(&mut view, MessageRole::Notice, notice);
        }
        if let Some(notice) = prepared.auto.completed_stage2_recovery_notice() {
            append_view_message(&mut view, MessageRole::Notice, notice);
        }
        // The sidebar already says a new session is recording; only a
        // resumed one is worth a line in the transcript.
        if prepared.runtime.resumed()
            && let Some(banner) = runtime::session_banner(&prepared.runtime)
        {
            append_view_message(&mut view, MessageRole::Notice, banner);
        }
    }
    if !quiet && prepared.config.no_session {
        append_view_message(
            &mut view,
            MessageRole::Notice,
            format!(
                "-no-session: this conversation is kept in memory only and will not be written to {}.",
                home_relative(
                    &prepared
                        .config
                        .sessions_dir
                        .clone()
                        .unwrap_or_else(config::sessions_dir)
                        .display()
                        .to_string()
                )
            ),
        );
    }
    if !runtime::model_is_selected(&prepared.runtime.agent().state().model) {
        append_view_message(&mut view, MessageRole::Notice, NO_MODEL_WELCOME);
        app.set_input("/login ");
    } else if prepared.runtime.resumed() && prepared.auto.should_auto_reconcile_on_startup() {
        start_auto_job(&mut view, prepared, AutoJobKind::StartupReconcile);
    }
    if prepared.mission.is_active() {
        prepared.mission.restart(mission_ctx(prepared));
        for notice in prepared.mission.drain_notices() {
            append_view_message(&mut view, MessageRole::Notice, notice);
        }
    }

    // Rebuilding the view only happens when state/activity changed or a timer
    // tick is due. Passive waits (slow providers, advisor, Jev, background
    // tests) tick smoothly at 500ms without busy-polling or redraw storms.
    let mut dirty = true;
    let mut last_draw = Instant::now();
    let mut last_rest = Instant::now();
    let mut last_snapshot_sync = Instant::now();
    let mut last_usage_rev = agents::allowance_revision()
        .wrapping_add(providers::usage_revision())
        .wrapping_add(agents::model_identity_revision());
    let mut last_countdown_tick = Instant::now();
    let mut replay = std::collections::VecDeque::<Event>::new();
    let mut last_paste: Option<Instant> = None;
    loop {
        if termination::requested().is_some() {
            leave_chat(prepared, &mut view, &turn_results);
            return Ok(());
        }
        if app.expire_quit_arm() {
            if view.activity == state::QUIT_PROMPT {
                view.activity = "Ready".to_owned();
            }
            dirty = true;
        }
        let current_activity_rev = prepared.activity.revision();
        if current_activity_rev != view.last_activity_rev {
            view.last_activity_rev = current_activity_rev;
            dirty = true;
        }
        let current_usage_rev = agents::allowance_revision()
            .wrapping_add(providers::usage_revision())
            .wrapping_add(agents::model_identity_revision());
        if current_usage_rev != last_usage_rev {
            last_usage_rev = current_usage_rev;
            dirty = true;
        }
        if drain_interactive_events(
            &mut view,
            prepared,
            &agent_events,
            &turn_sender,
            &turn_results,
        ) | drain_login_events(&mut app, &mut view, prepared, catalog)
            | drain_advisor_events(&mut app, &mut view, prepared, true)
            | drain_auto_events(&mut app, &mut view, prepared, &turn_sender)
            | drain_background_job_events(&mut view, prepared)
            | drain_agent_prompts(&mut app, &mut view)
        {
            dirty = true;
        }
        if app
            .setup_wizard
            .as_mut()
            .is_some_and(setup_wizard::SetupWizard::poll_background)
        {
            dirty = true;
        }
        if prepared.mission.has_mission() {
            if prepared.mission.pump(mission_ctx(prepared)) {
                dirty = true;
            }
            for notice in prepared.mission.drain_notices() {
                append_view_message(&mut view, MessageRole::Notice, notice);
                dirty = true;
            }
            if !view.turn_pending
                && !app.streaming
                && view.auto_job.is_none()
                && view.advisor_job.is_none()
                && view.pending_btw_thread.is_none()
                && let Some(pending) = prepared.mission.take_coder_dispatch()
            {
                begin_interactive_message(
                    &mut view,
                    prepared.runtime.agent().clone(),
                    prepared.runtime.notice_sender(),
                    turn_sender.clone(),
                    pending.message,
                    &pending.activity,
                );
                dirty = true;
            }
        }
        let has_running_bg = prepared.background.has_running();
        let wizard_busy = app
            .setup_wizard
            .as_ref()
            .is_some_and(setup_wizard::SetupWizard::is_busy);
        let active_work = app.streaming
            || view.turn_pending
            || view.background.is_some()
            || view.advisor_job.is_some()
            || view.auto_job.is_some()
            || wizard_busy;
        let passive_wait = view.waiting_for_background || has_running_bg;
        // Periodically publish live session heartbeat for external `goshcoder auto status`.
        if last_snapshot_sync.elapsed() >= Duration::from_secs(5) {
            last_snapshot_sync = Instant::now();
            prepared.auto.sync_live_snapshot(
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
            );
        }
        // Refresh cached allowance snapshots off-thread (rate-limited to 60s)
        // even during long active turns so rate-limit reports stay fresh, and
        // never rest-close a coding agent while background verification runs.
        if last_rest.elapsed() >= AGENT_REST_CHECK {
            last_rest = Instant::now();
            let auto_settings = prepared.auto.settings();
            let adv_overview = prepared.advisor.overview();
            let (exec_model, _, _, _) = prepared.runtime.agent().model_and_streaming_meta();
            let mut agent_providers: Vec<String> = Vec::new();
            let mut push_agent = |p: &str| {
                let p = p.trim().to_ascii_lowercase();
                if agents::is_agent_provider(&p) && !agent_providers.iter().any(|x| x == &p) {
                    agent_providers.push(p);
                }
            };
            if agents::is_agent_api(&exec_model.api)
                || agents::is_agent_provider(&exec_model.provider)
            {
                push_agent(&exec_model.provider);
            }
            if adv_overview.settings.enabled {
                push_agent(&adv_overview.settings.target().provider);
                if adv_overview.settings.arbitrator.enabled {
                    push_agent(&adv_overview.settings.arbitrator.provider);
                }
            }
            if prepared.auto.is_active() {
                for prof in auto_settings.profiles.values() {
                    push_agent(&prof.executor.provider);
                    if let Some(adv) = prof.advisor.as_ref() {
                        push_agent(&adv.provider);
                    }
                    if let Some(arb) = prof.arbitrator.as_ref() {
                        push_agent(&arb.provider);
                    }
                }
            }
            if let Some(bridge) = agents::bridge().filter(|bridge| bridge.has_sessions()) {
                let keep_alive = active_work || has_running_bg;
                thread::spawn(move || {
                    for p in agent_providers {
                        bridge.maybe_refresh_allowance(&p);
                    }
                    if !keep_alive {
                        bridge.rest_idle(agents::IDLE_LIMIT);
                    }
                });
            }
            // Bounded, non-blocking off-thread OpenRouter key metadata refresh
            // (5-min TTL, 10-min error backoff) ONLY when OpenRouter is configured.
            let uses_openrouter = exec_model.provider.eq_ignore_ascii_case("openrouter")
                || (adv_overview.settings.enabled
                    && (adv_overview
                        .settings
                        .provider
                        .eq_ignore_ascii_case("openrouter")
                        || (adv_overview.settings.arbitrator.enabled
                            && adv_overview
                                .settings
                                .arbitrator
                                .provider
                                .eq_ignore_ascii_case("openrouter"))))
                || (prepared.auto.is_active()
                    && (auto_settings.decision.provider == decision::DecisionProvider::OpenRouter
                        || (auto_settings.summarizer.enabled
                            && auto_settings
                                .summarizer
                                .provider
                                .eq_ignore_ascii_case("openrouter"))
                        || auto_settings.profiles.values().any(|prof| {
                            prof.executor.provider.eq_ignore_ascii_case("openrouter")
                                || prof
                                    .advisor
                                    .as_ref()
                                    .is_some_and(|t| t.provider.eq_ignore_ascii_case("openrouter"))
                                || prof
                                    .arbitrator
                                    .as_ref()
                                    .is_some_and(|t| t.provider.eq_ignore_ascii_case("openrouter"))
                        })));
            if uses_openrouter {
                providers::maybe_refresh_openrouter_balance(catalog);
            }
        }
        // Gently refresh locally calculated reset countdowns every 30s when idle
        // so countdowns tick cleanly without redraw storms or polling overhead.
        if !dirty
            && !active_work
            && !passive_wait
            && last_countdown_tick.elapsed() >= Duration::from_secs(30)
        {
            last_countdown_tick = Instant::now();
            if app
                .team_sidebar
                .provider_usage
                .subscriptions
                .iter()
                .any(|s| !s.windows.is_empty())
            {
                dirty = true;
            }
        }
        let tick_interval = if active_work && !app.status_waiting {
            SPINNER_FRAME
        } else if active_work || passive_wait {
            // Smooth 500ms elapsed-timer tick during silent waiting (no redraw storms).
            Duration::from_millis(500)
        } else {
            Duration::from_secs(3600)
        };
        if dirty || ((active_work || passive_wait) && last_draw.elapsed() >= tick_interval) {
            refresh_runtime_app(&mut app, prepared, catalog, &mut view);
            draw_frame(terminal, &app)?;
            dirty = false;
            last_draw = Instant::now();
            last_countdown_tick = last_draw;
        }

        let wait = if active_work && !app.status_waiting {
            STREAM_FRAME
        } else {
            IDLE_POLL
        };
        if !event::poll(wait)? {
            continue;
        }
        // Every event already queued (a key-repeat burst, a large paste) is
        // applied before the next draw instead of costing one frame each.
        loop {
            let status_before = app.status.clone();
            let next = match replay.pop_front() {
                Some(event) => event,
                None => match event::read()? {
                    // Keys arriving faster than anyone types are a paste
                    // from a terminal that does not mark one (see
                    // `collect_paste`).
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        let recent = last_paste.is_some_and(|at| at.elapsed() < PASTE_FOLLOW_ON);
                        match collect_paste(key, recent, &mut replay)? {
                            Some(text) => {
                                last_paste = Some(Instant::now());
                                Event::Paste(text)
                            }
                            None => replay.pop_front().expect("the key that was read"),
                        }
                    }
                    other => other,
                },
            };
            let action = match next {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    dirty = true;
                    app.handle_key(key)
                }
                Event::Paste(text) => {
                    dirty = true;
                    // Pictures dragged onto the terminal arrive as their
                    // paths: they become mentions, which attach them.
                    let dropped =
                        attachments::dropped(&text, prepared.cwd(), home_directory().as_deref());
                    app.paste(dropped.as_deref().unwrap_or(&text));
                    Action::None
                }
                // Mouse wheel scrolls the sidebar independently when hovered over
                // the sidebar (or when the Team overlay is open), and scrolls the
                // transcript otherwise.
                Event::Mouse(mouse) => {
                    let in_sidebar = app.point_in_sidebar(mouse.column, mouse.row);
                    match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            dirty = true;
                            if in_sidebar {
                                app.sidebar_scroll_up(3);
                            } else {
                                app.scroll_up(3);
                            }
                        }
                        MouseEventKind::ScrollDown => {
                            dirty = true;
                            if in_sidebar {
                                app.sidebar_scroll_down(3);
                            } else {
                                app.scroll_down(3);
                            }
                        }
                        _ => {}
                    }
                    Action::None
                }
                Event::Resize(..) | Event::FocusGained | Event::FocusLost => {
                    dirty = true;
                    Action::None
                }
                _ => Action::None,
            };
            // Feedback the editor set for this key (Ctrl-C confirmation, a
            // toggle) survives the next refresh, which would otherwise
            // overwrite it with the idle activity text.
            if app.status != status_before {
                view.activity = app.status.clone();
            }
            let submission = match &action {
                Action::FollowUp(_) => Submission::FollowUp,
                _ => Submission::Prompt,
            };
            match action {
                Action::None => {}
                Action::Answer(answer) if view.agent_prompt.is_some() => {
                    answer_agent_prompt(&mut app, &mut view, Some(answer));
                }
                Action::CancelPrompt if view.agent_prompt.is_some() => {
                    answer_agent_prompt(&mut app, &mut view, None);
                }
                Action::Answer(answer) if view.advisor_question => {
                    view.advisor_question = false;
                    app.prompt = None;
                    let outcome = advisor_ui::pause_answer(prepared, &answer);
                    let _ = finish_advisor_outcome(
                        &mut app,
                        &mut view,
                        prepared,
                        turn_sender.clone(),
                        outcome,
                    );
                }
                Action::CancelPrompt if view.advisor_question => {
                    view.advisor_question = false;
                    app.prompt = None;
                    append_view_message(
                        &mut view,
                        MessageRole::Notice,
                        advisor_ui::paused_hint(&prepared.advisor.overview()),
                    );
                }
                Action::Advisor(command) => {
                    run_advisor_panel_command(&mut app, &mut view, prepared, command);
                }
                Action::Auto(command) => {
                    run_auto_panel_command(&mut app, &mut view, prepared, command);
                }
                Action::Wizard(wizard_action) => {
                    run_setup_wizard_action(&mut app, &mut view, prepared, wizard_action);
                }
                Action::Answer(answer) => {
                    answer_composer_prompt(&mut app, &mut view, prepared, catalog, answer)
                }
                Action::CancelPrompt => cancel_composer_prompt(&mut app, &mut view),
                Action::Quit => {
                    leave_chat(prepared, &mut view, &turn_results);
                    return Ok(());
                }
                Action::Abort if view.login.is_some() && !view.turn_pending => {
                    cancel_composer_prompt(&mut app, &mut view);
                }
                Action::Abort => {
                    if let Some(thread) = view.pending_btw_thread.as_deref() {
                        let _ = prepared.btw.cancel(thread);
                    }
                    // Cancel active advisor, Auto Mode, and executor operations cleanly
                    // while preserving transcripts and persisted state.
                    if let Some(job) = view.advisor_job.as_ref() {
                        job.cancellation.cancel();
                    }
                    if let Some(job) = view.auto_job.as_ref() {
                        job.cancellation.cancel();
                    }
                    prepared.advisor.cancel();
                    prepared.auto.cancel();
                    view.waiting_for_background = false;
                    prepared.activity.set_role(
                        activity::RoleId::Executor,
                        activity::ActivityState::Cancelling,
                        "",
                        "Cancelling active operation",
                        Some("User requested cancellation".to_owned()),
                        None,
                    );
                    // pi restores queued messages to the editor before the
                    // abort, so nothing queued runs after the interrupted
                    // turn and no text is lost.
                    let restored =
                        restore_queued_messages_to_editor(&mut app, prepared.runtime.agent());
                    prepared.runtime.agent().abort();
                    if let Some(planner) = prepared.planner.as_ref() {
                        planner.abort_review();
                    }
                    view.activity = if restored > 0 {
                        format!("Cancelling; {restored} queued message(s) restored to the editor")
                    } else {
                        "Cancelling".to_owned()
                    };
                }
                Action::CycleModel { direction } => {
                    match cycle_interactive_model(&prepared.runtime, catalog, direction) {
                        Ok(model) => view.activity = format!("Model set to {model}"),
                        Err(error) => append_view_message(&mut view, MessageRole::Error, error),
                    }
                }
                Action::CycleThinking => match cycle_interactive_thinking(&prepared.runtime) {
                    Some(level) => view.activity = format!("Thinking set to {level}"),
                    None => append_view_message(
                        &mut view,
                        MessageRole::Notice,
                        "This model only supports thinking off.",
                    ),
                },
                Action::Submit(input) | Action::FollowUp(input) => {
                    let follow_up = matches!(submission, Submission::FollowUp);
                    match submit_interactive_input(
                        &mut app,
                        &mut view,
                        prepared,
                        catalog,
                        turn_sender.clone(),
                        input,
                        follow_up,
                    ) {
                        CommandDispatch::Quit => {
                            leave_chat(prepared, &mut view, &turn_results);
                            return Ok(());
                        }
                        CommandDispatch::Suspended(run) => {
                            match with_suspended_terminal(terminal, run)? {
                                Ok(output) if !output.is_empty() => {
                                    append_view_message(&mut view, MessageRole::Command, output);
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    append_view_message(&mut view, MessageRole::Error, error);
                                }
                            }
                            // A login that could not choose a model on its
                            // own hands over to the picker, now that there
                            // is something to pick from.
                            if !runtime::model_is_selected(&prepared.runtime.agent().state().model)
                                && interactive_models(catalog)
                                    .is_ok_and(|models| !models.is_empty())
                            {
                                app.set_input("/model ");
                            }
                            // Whatever was typed at the child process is
                            // not input for this screen.
                            break;
                        }
                        CommandDispatch::Handled | CommandDispatch::NotCommand => {}
                    }
                }
            }
            if replay.is_empty() && !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

/// How close together the keys of a paste arrive. Nobody types this fast;
/// a terminal feeding a paste in as keystrokes is far faster.
const PASTE_KEY_GAP: Duration = Duration::from_millis(8);
/// A paste comes in several pieces when it is long. Keys that start within
/// this long of one are more of the same.
const PASTE_FOLLOW_ON: Duration = Duration::from_millis(150);
/// The character a key types, when typing is all it does.
fn typed_character(key: &event::KeyEvent) -> Option<char> {
    use crossterm::event::{KeyCode, KeyModifiers};
    if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Char(character) => Some(character),
        KeyCode::Enter if key.modifiers.is_empty() => Some('\n'),
        KeyCode::Tab if key.modifiers.is_empty() => Some('\t'),
        _ => None,
    }
}

/// Whether a run of keys that arrived without a pause was pasted rather
/// than typed. A line typed ahead while the interface was busy, or sent by
/// a script, also arrives at once, and its Enter must still send it: that
/// is one line, however long, with its Enter last. A paste has a line break
/// with more after it, or continues one that has just been taken.
fn is_paste(text: &str, follows_paste: bool) -> bool {
    follows_paste || text.trim_end_matches('\n').contains('\n')
}

/// A Windows console has no bracketed paste: pasted text arrives as the
/// keys that would type it, and every line break as Enter, which sent each
/// line of a pasted prompt as its own message. Given a key just read, this
/// reads on for as long as more keys follow without a pause. If the run is
/// a paste it is returned as text, line breaks included. Otherwise the keys
/// go to `replay` to be handled one at a time as usual, as does whatever
/// event ended the run.
fn collect_paste(
    first: event::KeyEvent,
    follows_paste: bool,
    replay: &mut std::collections::VecDeque<Event>,
) -> io::Result<Option<String>> {
    let Some(character) = typed_character(&first) else {
        replay.push_back(Event::Key(first));
        return Ok(None);
    };
    // Ordinary typing: nothing else is waiting.
    if !follows_paste && !event::poll(Duration::ZERO)? {
        replay.push_back(Event::Key(first));
        return Ok(None);
    }
    let mut keys = vec![first];
    let mut text = String::from(character);
    let mut ended_by = None;
    while event::poll(PASTE_KEY_GAP)? {
        match event::read()? {
            // A console reports each key going up as well as down.
            Event::Key(key) if key.kind == KeyEventKind::Release => {}
            Event::Key(key) => match typed_character(&key) {
                Some(character) => {
                    keys.push(key);
                    text.push(character);
                }
                None => {
                    ended_by = Some(Event::Key(key));
                    break;
                }
            },
            other => {
                ended_by = Some(other);
                break;
            }
        }
    }
    let pasted = is_paste(&text, follows_paste);
    if !pasted {
        replay.extend(keys.into_iter().map(Event::Key));
    }
    replay.extend(ended_by);
    Ok(pasted.then_some(text))
}

/// `/queue`: what will run after the active response, in order.
fn queue_report(queued: &[String]) -> String {
    if queued.is_empty() {
        return "Nothing is queued. While a response runs, Enter steers it and Alt-Enter queues a follow-up.".to_owned();
    }
    let mut report = format!("{} queued:", plural(queued.len(), "message", "messages"));
    for (index, text) in queued.iter().enumerate() {
        report.push_str(&format!("\n{:>3}. {}", index + 1, first_line(text)));
    }
    report
}

/// Puts `text` on the clipboard through the terminal (OSC 52), which works
/// over SSH and needs no clipboard tool; a terminal that does not support
/// it ignores the sequence. Written between frames, so the screen is left
/// as it was.
fn copy_to_terminal_clipboard(text: &str) {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut stderr = io::stderr();
    let _ = write!(stderr, "\x1b]52;c;{encoded}\x07");
    let _ = stderr.flush();
}

/// Stops everything still running before the interface closes the session.
/// An interrupted turn gets a moment to record its partial reply: closing
/// first would find no assistant message and discard the session, taking
/// the user's prompt with it.
fn leave_chat(
    prepared: &runtime::PreparedSession,
    view: &mut InteractiveView,
    turn_results: &Receiver<Result<(), String>>,
) {
    if let Some(thread) = view.pending_btw_thread.as_deref() {
        let _ = prepared.btw.cancel(thread);
    }
    if let Some(job) = view.advisor_job.as_ref() {
        job.cancellation.cancel();
    }
    if let Some(job) = view.auto_job.take() {
        job.cancellation.cancel();
        let cancel_reason = "Auto Mode operation cancelled during session exit";
        let cancel_res = match job.receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => {
                if let Some(did) = auto_job_result_dispatch_id(&res) {
                    prepared
                        .auto
                        .cancel_undelivered_stage_dispatch(did, cancel_reason)
                } else {
                    prepared
                        .auto
                        .cancel_any_undelivered_stage_dispatch_for_shutdown(cancel_reason)
                }
            }
            Err(_) => prepared
                .auto
                .cancel_any_undelivered_stage_dispatch_for_shutdown(cancel_reason),
        };
        if let Err(persist_err) = cancel_res {
            let msg = format!(
                "{cancel_reason} — WARNING: durable cancellation persistence failed ({persist_err}); inspect workspace state before restarting."
            );
            append_view_message(view, MessageRole::Error, msg.clone());
            eprintln!("Warning: {msg}");
        }
    }
    prepared.advisor.cancel();
    prepared.auto.cancel();
    prepared.runtime.agent().abort();
    if let Some(planner) = prepared.planner.as_ref() {
        planner.abort_review();
    }
    if view.turn_pending {
        let _ = turn_results.recv_timeout(Duration::from_secs(3));
    }
}

/// Formats a structured [`background::BackgroundJobEvent`] for user-facing notices.
fn format_background_event(
    prepared: &runtime::PreparedSession,
    ev: &background::BackgroundJobEvent,
) -> String {
    let rec = prepared.background.get(&ev.job_id);
    let label = rec
        .as_ref()
        .map(background::BackgroundJobRecord::display_label)
        .unwrap_or_else(|| ev.job_id.clone());
    match ev.status {
        background::BackgroundJobStatus::Running
        | background::BackgroundJobStatus::UnmonitoredExternal => {
            let pid = rec
                .as_ref()
                .and_then(|r| r.pid)
                .map(|p| format!(" (pid {p})"))
                .unwrap_or_default();
            format!("Started background job `{label}`{pid}")
        }
        background::BackgroundJobStatus::Completed | background::BackgroundJobStatus::Failed => {
            let exit = ev
                .exit_code
                .map_or_else(|| "unknown".to_owned(), |c| c.to_string());
            let dur = rec
                .as_ref()
                .map(|r| {
                    format!(
                        ", {}",
                        activity::format_elapsed_ms(r.elapsed_ms(activity::now_ms()))
                    )
                })
                .unwrap_or_default();
            let log = rec
                .as_ref()
                .and_then(|r| r.log_path.as_deref())
                .map(|l| format!(" · log: {l}"))
                .unwrap_or_default();
            format!(
                "Background job `{label}` finished ({}, exit_code={exit}{dur}){log}",
                ev.status.as_str()
            )
        }
        background::BackgroundJobStatus::TimedOut => {
            let timeout = rec.as_ref().map(|r| r.timeout_seconds).unwrap_or(0);
            format!(
                "Background job `{label}` exceeded its {timeout}s monitoring timeout (status={})",
                ev.status.as_str()
            )
        }
        background::BackgroundJobStatus::Cancelled => {
            format!("Background job `{label}` cancelled.")
        }
        background::BackgroundJobStatus::Unverifiable => {
            format!(
                "Background job `{label}` marked unverifiable (no running process detected; fresh verification required)."
            )
        }
    }
}

/// Drains background verification job lifecycle events and automatically
/// triggers phase continuation when a monitored job completes while Auto Mode
/// is waiting on verification.
fn drain_background_job_events(
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
) -> bool {
    let events = prepared.background.drain_events();
    if events.is_empty() {
        return false;
    }
    let mut completed_any = false;
    for ev in &events {
        prepared.mission.background_event(ev, mission_ctx(prepared));
    }
    for ev in &events {
        append_view_message(
            view,
            MessageRole::Notice,
            format_background_event(prepared, ev),
        );
        if let Some(rec) = prepared.background.get(&ev.job_id) {
            let is_monitored = rec.provider == "goshcoder-monitored";
            let is_external_watched = rec
                .evidence_source
                .as_deref()
                .is_some_and(|s| s.starts_with("external-watcher:"));
            if (is_monitored || is_external_watched)
                && rec.status.is_terminal()
                && prepared.background.mark_advisor_synced(&rec.id)
            {
                let launch_epoch = prepared.background.launch_epoch(&rec.id);
                match (rec.status, rec.verification_status, rec.exit_code) {
                    (
                        background::BackgroundJobStatus::Completed,
                        background::BackgroundVerificationStatus::Passed,
                        Some(0),
                    ) => {
                        if is_external_watched {
                            prepared.advisor.reconcile_background_job_at_epoch(
                                rec.tool_call_id.as_deref(),
                                &rec.command,
                                advisor_policy::BackgroundReconcileOutcome::Passed {
                                    reliable: true,
                                },
                                launch_epoch,
                            );
                        } else {
                            prepared
                                .advisor
                                .record_monitored_verification_result_at_epoch(
                                    &rec.command,
                                    true,
                                    true,
                                    launch_epoch,
                                );
                        }
                    }
                    (background::BackgroundJobStatus::Failed, _, _) => {
                        if is_external_watched {
                            prepared.advisor.reconcile_background_job_at_epoch(
                                rec.tool_call_id.as_deref(),
                                &rec.command,
                                advisor_policy::BackgroundReconcileOutcome::Failed,
                                launch_epoch,
                            );
                        } else {
                            prepared
                                .advisor
                                .record_monitored_verification_result_at_epoch(
                                    &rec.command,
                                    false,
                                    true,
                                    launch_epoch,
                                );
                        }
                    }
                    (background::BackgroundJobStatus::Cancelled, _, _) => {
                        prepared.advisor.reconcile_background_job_at_epoch(
                            rec.tool_call_id.as_deref(),
                            &rec.command,
                            advisor_policy::BackgroundReconcileOutcome::Cancelled,
                            launch_epoch,
                        );
                    }
                    (background::BackgroundJobStatus::Unverifiable, _, _) => {
                        prepared.advisor.reconcile_background_job_at_epoch(
                            rec.tool_call_id.as_deref(),
                            &rec.command,
                            advisor_policy::BackgroundReconcileOutcome::Unverifiable,
                            launch_epoch,
                        );
                    }
                    (
                        background::BackgroundJobStatus::Completed,
                        background::BackgroundVerificationStatus::Unconfirmed,
                        _,
                    ) => {
                        prepared.advisor.reconcile_background_job_at_epoch(
                            rec.tool_call_id.as_deref(),
                            &rec.command,
                            advisor_policy::BackgroundReconcileOutcome::Passed { reliable: false },
                            launch_epoch,
                        );
                    }
                    _ => {}
                }
            }
        }
        if matches!(
            ev.status,
            background::BackgroundJobStatus::Completed
                | background::BackgroundJobStatus::Failed
                | background::BackgroundJobStatus::Cancelled
                | background::BackgroundJobStatus::TimedOut
                | background::BackgroundJobStatus::Unverifiable
        ) {
            completed_any = true;
        }
    }
    prepared.auto.persist_background_jobs();
    if !completed_any {
        return true;
    }
    let has_running = prepared.background.has_running();
    if !has_running {
        prepared.activity.clear_role(
            activity::RoleId::BackgroundJobs,
            activity::ActivityState::Completed,
            "Verification complete",
        );
    }
    // If Auto Mode was waiting on background verification (or is in Hardening
    // with no active turn/auto job), wake and schedule continuation now!
    let st_now = prepared.auto.state_snapshot();
    let should_wake = prepared.auto.is_active()
        && !st_now.paused
        && !st_now.phase.is_terminal_or_halted()
        && !view.turn_pending
        && view.auto_job.is_none()
        && prepared.advisor.paused().is_none()
        && (view.waiting_for_background
            || st_now.phase == auto_lifecycle::LifecyclePhase::Hardening);
    if should_wake {
        view.waiting_for_background = false;
        start_auto_job(view, prepared, AutoJobKind::BackgroundJobCompleted);
        prepared.auto.sync_live_snapshot(
            &prepared.runtime,
            &prepared.advisor,
            prepared.ralph.as_ref(),
        );
    }
    true
}

/// Whether a submitted line starts a turn or queues a follow-up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Submission {
    Prompt,
    FollowUp,
}

fn drain_interactive_events(
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    agent_events: &Receiver<agent::Event>,
    turn_sender: &Sender<Result<(), String>>,
    turn_results: &Receiver<Result<(), String>>,
) -> bool {
    let mut changed = false;
    while let Ok(event) = agent_events.try_recv() {
        changed = true;
        match event.kind {
            agent::EventKind::AgentStart => {
                view.retry = None;
                view.waiting_for_background = false;
                // A run that ends paused again is put to the user again.
                view.advisor_pause_seen = false;
                view.turn_pending = true;
                view.activity = "Waiting for model".to_owned();
                view.activity_since = Some(Instant::now());
            }
            agent::EventKind::MessageUpdate => {
                view.retry = None;
                if let Some(update) = event.assistant_event.as_ref() {
                    match update.event_type.as_str() {
                        stream::EVENT_TEXT_DELTA if !update.delta.is_empty() => {
                            view.activity = "Receiving model output".to_owned();
                            prepared.activity.set_role(
                                activity::RoleId::Executor,
                                activity::ActivityState::ReceivingModelOutput,
                                "",
                                "Receiving model output",
                                None,
                                None,
                            );
                        }
                        stream::EVENT_THINKING_DELTA if !update.delta.is_empty() => {
                            view.activity = "Model reasoning".to_owned();
                            prepared.activity.set_role(
                                activity::RoleId::Executor,
                                activity::ActivityState::WaitingForModel,
                                "",
                                "Reasoning",
                                None,
                                None,
                            );
                        }
                        _ => {}
                    }
                }
                view.activity_since.get_or_insert_with(Instant::now);
            }
            agent::EventKind::ToolExecutionStart => {
                // "Running bash · cargo test": the tool and what it was
                // asked to do, as its card title says it.
                // A call a driven agent made is named as GoshCoder's own
                // tool of that kind.
                let (tool_name, arguments) = agents::localized(&event.tool_name, &event.arguments)
                    .unwrap_or_else(|| (event.tool_name.clone(), event.arguments.clone()));
                let call = llm::ToolCall {
                    name: tool_name.clone(),
                    arguments,
                    ..llm::ToolCall::default()
                };
                let title = tool_title(&call);
                let detail = title
                    .strip_prefix(tool_name.as_str())
                    .map(str::trim)
                    .unwrap_or_default();
                view.activity = if event.tool_name == advisor::TOOL_NAME {
                    // The implementation waits on this, so say so.
                    let category = call
                        .arguments
                        .get("category")
                        .and_then(|value| value.as_str())
                        .and_then(advisor::Category::parse)
                        .map_or("consultation", advisor::Category::title);
                    format!("Waiting on the advisor · {category}")
                } else if event.tool_name == advisor::RESPONSE_TOOL_NAME {
                    "Recording the answer to the advisor".to_owned()
                } else if detail.is_empty() {
                    format!("Running {tool_name}")
                } else {
                    format!(
                        "Running {tool_name} · {}",
                        clip_characters(&first_line(detail), 48)
                    )
                };
                view.recent_tool = format!("● {tool_name} running");
                view.activity_since.get_or_insert_with(Instant::now);
            }
            agent::EventKind::ToolExecutionUpdate => {
                let progress = tool_result_text(event.result.as_ref());
                let line = first_line(&progress);
                if !line.trim().is_empty() {
                    view.activity = clip_characters(line.trim(), 64);
                    prepared
                        .activity
                        .touch_event(activity::RoleId::Executor, Some(line.trim()));
                }
            }
            agent::EventKind::ToolExecutionEnd
                if event.tool_name == advisor::RESPONSE_TOOL_NAME =>
            {
                if event.is_error {
                    view.activity = "Answer to the advisor not recorded".to_owned();
                    view.recent_tool = "× advisor: answer refused".to_owned();
                } else {
                    view.activity = "Answer to the advisor recorded".to_owned();
                    view.recent_tool = "✓ answer to the advisor recorded".to_owned();
                }
            }
            agent::EventKind::ToolExecutionEnd if event.tool_name == advisor::TOOL_NAME => {
                if event.is_error {
                    view.activity = "No advice from the advisor".to_owned();
                    view.recent_tool = "× advisor: no advice".to_owned();
                } else {
                    view.activity = "Advisor answered".to_owned();
                    view.recent_tool = "✓ advisor answered".to_owned();
                }
            }
            agent::EventKind::ToolExecutionEnd => {
                let tool_name = shown_tool_name(&event);
                if event.is_error {
                    view.activity = format!("{tool_name} failed");
                    view.recent_tool = format!("× {tool_name} failed");
                } else {
                    view.activity = format!("{tool_name} complete");
                    view.recent_tool = format!("✓ {tool_name} complete");
                }
            }
            agent::EventKind::AgentEnd => {
                // Do NOT prematurely mark `turn_pending = false` or `"Ready"` here:
                // `turns::finish_run` may still be retrying or running overflow/threshold
                // compaction before sending the final result on `turn_results`!
                view.retry = None;
                view.recent_tool.clear();
                if view.turn_pending {
                    view.activity = "Finalizing turn".to_owned();
                }
            }
            agent::EventKind::ContextCompacted => {
                if let Some(info) = event.compaction {
                    view.activity = "Context compacted".to_owned();
                    view.activity_since = None;
                    append_view_message(
                        view,
                        MessageRole::Notice,
                        format!(
                            "Context compacted: {} tokens → summary + {} recent messages.",
                            info.tokens_before, info.retained_messages
                        ),
                    );
                }
            }
            agent::EventKind::TurnStart
            | agent::EventKind::TurnEnd
            | agent::EventKind::MessageStart
            | agent::EventKind::MessageEnd
            | agent::EventKind::ModelChange
            | agent::EventKind::ThinkingLevelChange
            | agent::EventKind::TranscriptReset
            | agent::EventKind::ContextOmitted => {}
        }
    }
    while let Ok(result) = turn_results.try_recv() {
        view.retry = None;
        changed = true;
        if view.pending_btw_thread.is_some() {
            let _ = finish_pending_btw(view, prepared, result);
            continue;
        }
        view.turn_pending = false;
        view.recent_tool.clear();
        let turn_failed = result.is_err();
        let turn_error = result.as_ref().err().cloned();
        if let Err(error) = result {
            append_view_message(view, MessageRole::Error, error);
        }
        prepared.activity.clear_role(
            activity::RoleId::Executor,
            if turn_failed {
                activity::ActivityState::Failed
            } else {
                activity::ActivityState::Ready
            },
            "",
        );
        if prepared.mission.is_active() {
            prepared.mission.coder_turn_ended(
                mission_ctx(prepared),
                turn_failed,
                turn_error.as_deref(),
            );
            view.activity = "Ready".to_owned();
            view.activity_since = None;
        } else if prepared.auto.is_active() {
            // Run post-turn audit ingestion, mandatory advisor review, Jev checkpoint,
            // and phase continuation OFF the UI thread so the TUI stays 100% responsive!
            start_auto_job(view, prepared, AutoJobKind::PostTurn { turn_failed });
        } else {
            view.activity = "Ready".to_owned();
            view.activity_since = None;
        }
        let _ = turn_sender;
    }
    if let Some(background) = view.background.as_ref() {
        match background.receiver.try_recv() {
            Ok(result) => {
                changed = true;
                let label = background.label.clone();
                view.background = None;
                if !view.turn_pending {
                    view.activity = "Ready".to_owned();
                    view.activity_since = None;
                }
                match result {
                    Ok(output) if !output.is_empty() => {
                        append_view_message(view, MessageRole::Command, output);
                    }
                    Ok(_) => {
                        append_view_message(view, MessageRole::Notice, format!("{label} finished"))
                    }
                    Err(error) => append_view_message(view, MessageRole::Error, error),
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                changed = true;
                let label = background.label.clone();
                view.background = None;
                append_view_message(
                    view,
                    MessageRole::Error,
                    format!("{label} stopped without reporting a result"),
                );
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    let notices = prepared.runtime.drain_notices();
    if !notices.is_empty() {
        changed = true;
        // Anchor them after whatever the agent added since the last frame
        // (the prompt a retry notice is about, for one).
        view.message_count = prepared.runtime.agent().state().messages.len();
    }
    for notice in notices {
        if notice.kind == "retry"
            && let Some((retry, summary)) = parse_retry_notice(&notice.text)
        {
            // Anchored where the failed reply is: the retry takes that reply
            // out of the transcript and its answer takes the same place, so
            // anchoring after it would leave the notice below the answer.
            let anchor = view.message_count;
            let failed_last = matches!(
                prepared.runtime.agent().state().messages.last(),
                Some(llm::Message::Assistant(message)) if !message.error_message.is_empty()
            );
            if failed_last {
                view.message_count = anchor.saturating_sub(1);
            }
            append_view_message(
                view,
                MessageRole::Notice,
                format!(
                    "{summary}. Retrying in {}s (retry {} of {}).",
                    retry
                        .fires_at
                        .saturating_duration_since(Instant::now())
                        .as_secs_f64()
                        .round(),
                    retry.retry,
                    retry.retries
                ),
            );
            view.message_count = anchor;
            view.retry = Some(retry);
            // The failed attempt ended the agent run, but the turn is still
            // going until the retry succeeds or gives up.
            view.turn_pending = true;
            view.activity_since.get_or_insert_with(Instant::now);
            continue;
        }
        append_view_message(
            view,
            MessageRole::Notice,
            format!("{}: {}", notice.kind, notice.text),
        );
    }
    changed
}

/// Reads `turns`' retry notice ("retry 1 of 3 in 2s: <error>") into the
/// countdown the status bar shows. Every surface counts retries the same way
/// (`run` prints the notice itself), so the first resend is "retry 1 of 3".
fn parse_retry_notice(text: &str) -> Option<(RetryWait, String)> {
    let rest = text.strip_prefix("retry ")?;
    let (retry, rest) = rest.split_once(" of ")?;
    let (retries, rest) = rest.split_once(" in ")?;
    let (seconds, summary) = rest.split_once("s: ")?;
    let retry = retry.trim().parse::<u32>().ok()?;
    let retries = retries.trim().parse::<u32>().ok()?;
    let seconds = seconds.trim().parse::<f64>().ok()?;
    Some((
        RetryWait {
            retry,
            retries,
            fires_at: Instant::now() + Duration::from_secs_f64(seconds.max(0.0)),
        },
        summary.trim().trim_end_matches('.').to_owned(),
    ))
}

/// Turns a completed asynchronous side-thread request into a visible
/// transcript card. It returns false for ordinary agent/planner work so the
/// caller can retain its existing completion behavior.
fn finish_pending_btw(
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    result: Result<(), String>,
) -> bool {
    let Some(thread_id) = view.pending_btw_thread.take() else {
        return false;
    };
    let turn_index = view.pending_btw_turn_start.take();
    view.turn_pending = false;
    view.activity_since = None;
    match result {
        Err(error) => {
            view.activity = "BTW side thread failed".to_owned();
            append_view_message(view, MessageRole::Error, error);
        }
        Ok(()) => match prepared.btw.thread(&thread_id) {
            // A first question cancelled before any answer takes its empty
            // thread with it, as in pi-btw.
            Err(_) => {
                view.activity = "BTW side thread cancelled".to_owned();
                append_view_message(
                    view,
                    MessageRole::Notice,
                    format!("BTW · {thread_id} was cancelled."),
                );
            }
            Ok(thread) => match turn_index.and_then(|index| thread.turns.get(index)) {
                Some(turn) if turn.kind == btw::TurnKind::Answered => {
                    view.activity = format!("BTW {} answered", thread.id);
                    append_view_message(
                        view,
                        MessageRole::Assistant,
                        format!("BTW · {}\n{}", thread.id, turn.answer),
                    );
                }
                Some(turn) if turn.kind == btw::TurnKind::Error => {
                    view.activity = "BTW side thread failed".to_owned();
                    append_view_message(
                        view,
                        MessageRole::Error,
                        format!("BTW · {}\n{}", thread.id, turn.answer),
                    );
                }
                Some(_) => {
                    view.activity = "BTW side thread completed".to_owned();
                    append_view_message(
                        view,
                        MessageRole::Notice,
                        format!(
                            "BTW · {} completed without a displayable answer.",
                            thread.id
                        ),
                    );
                }
                None => {
                    view.activity = "BTW side thread cancelled".to_owned();
                    append_view_message(
                        view,
                        MessageRole::Notice,
                        format!("BTW · {} was cancelled.", thread.id),
                    );
                }
            },
        },
    }
    true
}

/// Applies whatever an in-interface login reported since the last frame.
fn drain_login_events(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
) -> bool {
    let mut changed = false;
    while let Some(flow) = view.login.as_mut() {
        let Some(event) = flow.poll() else {
            break;
        };
        changed = true;
        let provider = flow.provider().to_owned();
        match event {
            tui_login::LoginEvent::Notify(event) => {
                match event.kind {
                    oauth::OAuthEventKind::AuthorizationUrl => {
                        view.activity = format!("Waiting for {provider} sign-in");
                    }
                    oauth::OAuthEventKind::Progress if !event.message.is_empty() => {
                        view.activity = first_line(&event.message);
                    }
                    _ => {}
                }
                if let Some(mut notice) = tui_login::event_notice(&provider, &event) {
                    if let Some(text) = tui_login::clipboard_text(&event) {
                        copy_to_terminal_clipboard(text);
                        notice.push_str(
                            "\nThe address is also on your clipboard, where the terminal allows it.",
                        );
                    }
                    append_view_message(view, MessageRole::Notice, notice);
                }
            }
            tui_login::LoginEvent::Prompt { prompt, .. } => {
                // The paste goes into the composer.
                append_view_message(view, MessageRole::Notice, prompt.message.clone());
                app.prompt = Some(state::ComposerPrompt {
                    label: format!("{provider} login"),
                    secret: false,
                    placeholder: prompt.placeholder.clone(),
                    options: Vec::new(),
                });
                view.activity = "Waiting for your answer".to_owned();
            }
            tui_login::LoginEvent::Finished(result) => {
                finish_login(app, view, prepared, catalog, &provider, result, true);
            }
        }
    }
    changed
}

/// Reports a finished login and puts the new provider to use.
fn finish_login(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    provider: &str,
    result: Result<(), String>,
    oauth: bool,
) {
    view.login = None;
    app.prompt = None;
    view.activity = "Ready".to_owned();
    view.activity_since = None;
    match result {
        Ok(()) => {
            providers::clear_rate_limits(provider);
            if let Some(bridge) = agents::bridge() {
                bridge.on_auth_changed(provider);
            }
            prepared.sync_advisor();
            let saved = home_relative(&config::auth_path().display().to_string());
            let first = if oauth {
                format!("Logged in to {provider}. Credentials saved to {saved} (mode 0600).")
            } else {
                let note = catalog
                    .credentials()
                    .and_then(|store| store.read_raw(provider).ok().flatten())
                    .and_then(|credential| catalog::interpreted_key_note(credential.key()))
                    .map(|note| format!("\nNote: {note}."))
                    .unwrap_or_default();
                format!("Stored an API key for {provider} in {saved} (mode 0600).{note}")
            };
            append_view_message(
                view,
                MessageRole::Notice,
                format!(
                    "{first}\n{}",
                    after_login_message(prepared, catalog, provider)
                ),
            );
            if !runtime::model_is_selected(&prepared.runtime.agent().state().model)
                && interactive_models(catalog).is_ok_and(|models| !models.is_empty())
            {
                app.set_input("/model ");
            }
        }
        Err(error) if error.contains("cancelled") => {
            append_view_message(
                view,
                MessageRole::Notice,
                format!("{provider} login cancelled."),
            );
        }
        Err(error) => append_view_message(view, MessageRole::Error, error),
    }
}

/// The tool an event is about, under the name it is shown by: a call a
/// driven agent made reads as GoshCoder's own tool of that kind.
fn shown_tool_name(event: &agent::Event) -> String {
    agents::localized(&event.tool_name, &event.arguments)
        .map_or_else(|| event.tool_name.clone(), |(name, _)| name)
}

/// Opens the next thing a driven agent asks, or closes one that was
/// withdrawn (its turn was cancelled). One at a time, and never over another
/// question.
fn drain_agent_prompts(app: &mut App, view: &mut InteractiveView) -> bool {
    let Some(desk) = view.agent_desk.clone() else {
        return false;
    };
    let waiting = desk.current();
    if let Some(open) = view.agent_prompt.as_ref() {
        if waiting.as_ref().map(|prompt| prompt.id) == Some(open.id) {
            return false;
        }
        view.agent_prompt = None;
        app.prompt = None;
        return true;
    }
    let Some(prompt) = waiting else {
        return false;
    };
    if app.prompt.is_some() || view.login.is_some() || view.advisor_question {
        return false;
    }
    let mut text = prompt.title.clone();
    if !prompt.detail.is_empty() {
        text.push('\n');
        text.push_str(&prompt.detail);
    }
    append_view_message(view, MessageRole::Notice, text);
    app.prompt = Some(state::ComposerPrompt {
        label: prompt.title.clone(),
        secret: false,
        placeholder: prompt.placeholder.clone(),
        options: prompt
            .options
            .iter()
            .map(|(label, description, value)| state::Suggestion {
                label: label.clone(),
                description: description.clone(),
                value: value.clone(),
                execute: true,
            })
            .collect(),
    });
    view.agent_prompt = Some(prompt);
    view.activity = "Waiting for your answer".to_owned();
    true
}

/// The user's answer to what a driven agent asked: a choice, their own
/// words, or (`None`) a dismissal, which declines.
fn answer_agent_prompt(app: &mut App, view: &mut InteractiveView, answer: Option<String>) {
    app.prompt = None;
    let Some(prompt) = view.agent_prompt.take() else {
        return;
    };
    let said = match &answer {
        Some(answer) => prompt
            .options
            .iter()
            .find(|(_, _, value)| value == answer)
            .map_or_else(|| answer.clone(), |(label, _, _)| label.clone()),
        None => "Declined.".to_owned(),
    };
    append_view_message(view, MessageRole::Notice, format!("↳ {said}"));
    if let Some(desk) = view.agent_desk.as_ref() {
        desk.submit(prompt.id, answer);
    }
}

/// Line mode's way of putting what a driven agent asks: printed, with the
/// choices numbered, and answered on the next line. An empty line declines.
fn line_asker() -> agents::Asker {
    Arc::new(|ask, _| {
        agents::answer_with(ask, |prompt| {
            eprintln!("\n{}", prompt.title);
            if !prompt.detail.is_empty() {
                eprintln!("{}", prompt.detail);
            }
            for (index, (label, description, _)) in prompt.options.iter().enumerate() {
                if description.is_empty() {
                    eprintln!("  {}. {label}", index + 1);
                } else {
                    eprintln!("  {}. {label} ({description})", index + 1);
                }
            }
            eprint!(
                "answer (a number{}; empty declines)> ",
                if prompt.free_text {
                    ", or your own words"
                } else {
                    ""
                }
            );
            let _ = io::stderr().flush();
            let mut line = String::new();
            if io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 {
                return None;
            }
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            match line.parse::<usize>() {
                Ok(number) if (1..=prompt.options.len()).contains(&number) => {
                    Some(prompt.options[number - 1].2.clone())
                }
                _ => Some(line.to_owned()),
            }
        })
    })
}

/// Enter while the composer is asking a login question.
fn answer_composer_prompt(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    answer: String,
) {
    let Some(flow) = view.login.as_mut() else {
        app.prompt = None;
        return;
    };
    let provider = flow.provider().to_owned();
    let oauth = flow.started().is_some();
    match flow.answer(answer) {
        Some(result) => finish_login(app, view, prepared, catalog, &provider, result, oauth),
        None => {
            app.prompt = flow
                .api_key_question()
                .map(|(label, secret)| state::ComposerPrompt::text(label, secret));
            if oauth {
                view.activity = format!("Signing in to {provider}");
            }
        }
    }
}

/// Esc while a login is running or asking.
fn cancel_composer_prompt(app: &mut App, view: &mut InteractiveView) {
    app.prompt = None;
    if let Some(mut flow) = view.login.take() {
        let provider = flow.provider().to_owned();
        flow.cancel();
        append_view_message(
            view,
            MessageRole::Notice,
            format!("{provider} login cancelled."),
        );
    }
    view.activity = "Ready".to_owned();
    view.activity_since = None;
}

fn submit_interactive_input<'a>(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &'a Arc<runtime::PreparedSession>,
    catalog: &'a catalog::Catalog,
    turn_sender: Sender<Result<(), String>>,
    input: String,
    follow_up: bool,
) -> CommandDispatch<'a> {
    app.record_submission(&input);
    // The last command's "Model set to …" or "Transcript cleared" is not
    // what is happening any more once something new starts.
    if !app.streaming
        && !view.turn_pending
        && view.background.is_none()
        && view.login.is_none()
        && view.auto_job.is_none()
    {
        view.activity = "Ready".to_owned();
    }
    let typed = input.clone();
    // Built-in commands first; a template or skill expands into a prompt for
    // the model and is never dispatched again as a command, even when its
    // text starts with `/`.
    let (input, expanded) = if is_builtin_command(&input) {
        (input, false)
    } else {
        match prepared.expand_resource_input(&input) {
            Ok(Some(expanded)) => (expanded, true),
            Ok(None) => (input, false),
            Err(error) => {
                append_view_message(view, MessageRole::Error, error.to_string());
                return CommandDispatch::Handled;
            }
        }
    };
    if !expanded && input.starts_with('/') {
        if echoes_command(&input) {
            echo_command(view, &typed);
        }
        return dispatch_runtime_slash_command(
            app,
            view,
            prepared,
            catalog,
            turn_sender,
            &input,
            true,
        );
    }

    if !ready_for_prompt(app, view, prepared) {
        return CommandDispatch::Handled;
    }
    let agent = prepared.runtime.agent().clone();
    // A side answer in flight makes the view busy while the main agent is
    // idle, so steering or a follow-up would wait in a queue nothing runs.
    // pi-btw fixed the same trap for main submissions with BTW open.
    if view.pending_btw_thread.is_some() && !agent.state().is_streaming {
        app.set_input(&typed);
        append_view_message(
            view,
            MessageRole::Error,
            "Wait for the BTW side answer before sending to the main conversation; your message is back in the editor.",
        );
        return CommandDispatch::Handled;
    }
    // Pictures the user named with `@` go with the message. Only what they
    // typed is read for them, arguments to a template included: the text a
    // template or skill expands into names none.
    let images = match pictures_for(&typed, prepared) {
        Ok(images) => images,
        Err(problem) => {
            app.set_input(&typed);
            append_view_message(view, MessageRole::Error, problem);
            return CommandDispatch::Handled;
        }
    };
    if follow_up {
        agent.follow_up(attachments::user_message(input, images, now_millis()));
        view.activity = "Follow-up queued".to_owned();
        return CommandDispatch::Handled;
    }
    if view.auto_job.is_some() {
        app.set_input(&typed);
        append_view_message(
            view,
            MessageRole::Notice,
            "Auto Mode is finishing an orchestration step; wait a moment or press Esc to cancel. Your message is back in the editor.",
        );
        return CommandDispatch::Handled;
    }
    if app.streaming || view.turn_pending || agent.state().is_streaming {
        // R9-01: Enforce mission-scope & pending-block authorization BEFORE queueing
        // streaming steering so unauthorized user steering never reaches the executor!
        let steer_cancel = agent::CancellationToken::default();
        if let Err(reason) =
            prepared
                .auto
                .authorize_final_executor_dispatch(&input, false, &steer_cancel)
        {
            append_view_message(
                view,
                MessageRole::Notice,
                format!("Auto Mode paused (steering blocked): {reason}"),
            );
            view.activity = "Paused".to_owned();
            return CommandDispatch::Handled;
        }
        agent.steer(attachments::user_message(input, images, now_millis()));
        view.activity = "Steering response".to_owned();
        return CommandDispatch::Handled;
    }

    start_interactive_prompt(view, prepared, turn_sender, input, images)
}

/// The user's home directory, for `~` in a path they wrote.
fn home_directory() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(std::path::PathBuf::from)
}

/// The pictures a prompt names with `@`, ready to go with it. `Err` says
/// why the message was not sent: a picture that cannot go, or a model that
/// takes none, so that nothing is quietly left out.
fn pictures_for(
    prompt: &str,
    prepared: &runtime::PreparedSession,
) -> Result<Vec<llm::ImageContent>, String> {
    let found = attachments::mentioned(prompt, prepared.cwd(), home_directory().as_deref());
    if !found.problems.is_empty() {
        return Err(found.problems.join(" "));
    }
    if found.images.is_empty() {
        return Ok(Vec::new());
    }
    let model = prepared.runtime.agent().state().model;
    // A coding agent says for itself whether it takes pictures, when the
    // message reaches it; any other model is known by its catalog entry.
    if !agents::is_agent_api(&model.api) && !model.supports_images() {
        return Err(format!(
            "{}/{} does not take pictures, so {} would not reach it. Choose a model that does (/model), or take the @ off the path.",
            model.provider,
            model.id,
            found
                .images
                .iter()
                .map(attachments::Attached::describe)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(found.images.into_iter().map(|found| found.image).collect())
}

/// Whether a prompt may start: no login is waiting for an answer and a
/// model is selected. Says why not in the transcript.
fn ready_for_prompt(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
) -> bool {
    if let Some(flow) = view.login.as_ref() {
        append_view_message(
            view,
            MessageRole::Error,
            format!(
                "Finish the {} login first, or press Esc to cancel it.",
                flow.provider()
            ),
        );
        return false;
    }
    if !runtime::model_is_selected(&prepared.runtime.agent().state().model) {
        append_view_message(view, MessageRole::Error, NO_MODEL_PROMPT_REFUSED);
        app.set_input("/login ");
        return false;
    }
    true
}

/// Starts a turn for `input` on an idle agent. When Auto Mode is active,
/// classification and profile/context transitions run OFF the UI thread so the
/// terminal stays 100% responsive during Jev and Summarizer waits.
fn start_interactive_prompt<'a>(
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    turn_sender: Sender<Result<(), String>>,
    input: String,
    images: Vec<llm::ImageContent>,
) -> CommandDispatch<'a> {
    view.waiting_for_background = false;
    if prepared.auto.is_active() {
        start_auto_job(view, prepared, AutoJobKind::PreTurn { input, images });
        return CommandDispatch::NotCommand;
    }
    if let Err(error) = prepared.sync_extensions() {
        append_view_message(view, MessageRole::Error, error.to_string());
        return CommandDispatch::Handled;
    }
    begin_interactive_message(
        view,
        prepared.runtime.agent().clone(),
        prepared.runtime.notice_sender(),
        turn_sender,
        attachments::user_message(input, images, now_millis()),
        "Waiting for model",
    );
    CommandDispatch::NotCommand
}

/// Set once the terminal accepted the kitty keyboard protocol flags, which
/// is what lets Shift-Enter arrive as something other than Enter.
static KEYBOARD_ENHANCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `/hotkeys` for the interface in use: line mode has none of the editor.
fn hotkeys_text(fullscreen: bool) -> String {
    if !fullscreen {
        return "Enter       send the line\n←/→         move in the line; Home/End or Ctrl-A/Ctrl-E jump to its ends\nUp/Down     recall earlier lines\nCtrl-U/K/W  delete to the start, to the end, or the previous word\nCtrl-C      abort the active response; at the prompt clear it, twice to exit\nCtrl-D      exit at an empty prompt"
            .to_owned();
    }
    let newline = if KEYBOARD_ENHANCED.load(std::sync::atomic::Ordering::Relaxed) {
        "Ctrl-J      insert a newline (Shift-Enter also works in this terminal)"
    } else {
        "Ctrl-J      insert a newline (Shift-Enter needs a terminal with the kitty keyboard protocol)"
    };
    format!(
        "Enter       send or accept selection; steer while a response is active\nAlt-Enter   queue a follow-up\n{newline}\nUp/Down     navigate palette, editor lines, or history\nAlt-←/→     move by word; Home/End or Ctrl-A/Ctrl-E move within a line\nCtrl-U/K/W  delete to the line's start, to its end, or the previous word\nTab         complete the selected command; Shift-Tab cycle thinking\nCtrl-L      open model selector; Ctrl-P cycle models; Ctrl-O expand tools\nCtrl-T      toggle displayed thinking\nF2 / Alt-E  toggle Engineering Team sidebar Compact / Expanded details\nF3 / Alt-S  focus sidebar (↑↓ scroll, Enter fold) or open Team view on narrow screens\nF4 / Alt-T  open or close full-width Engineering Team view\nPgUp/PgDn   scroll the transcript (or sidebar when focused/hovered); Ctrl-Home/Ctrl-End top/bottom\nEsc         close panel/sidebar/palette, clear input, or cancel active response/auto job\nCtrl-C      abort, or quit (asks twice when the session is not saved)\nCtrl-D      quit when the editor is empty (also asks twice when not saved)\n@path       send the picture at that path with your message; a picture dragged onto the terminal is written this way for you"
    )
}

/// Whether a typed command is echoed as a "◇ Command" card. Pickers and
/// their selections (`/model x`, `/thinking high`) announce their result in
/// a notice instead, and `/clear` and `/new` empty the screen anyway.
fn echoes_command(input: &str) -> bool {
    let (command, rest) = input.split_once(' ').unwrap_or((input, ""));
    match command {
        "/model" | "/thinking" | "/clear" | "/new" | "/exit" | "/quit" => false,
        "/login" => !rest.trim().is_empty(),
        // The panel and the two pickers show themselves.
        "/advisor" => !matches!(rest.trim(), "" | "settings" | "config" | "model" | "policy"),
        "/auto" => !matches!(
            rest.trim(),
            "" | "settings" | "config" | "profiles" | "rubric" | "history"
        ),
        "/setup" | "/settings" => false,
        _ => true,
    }
}

/// A command the fullscreen interface must step aside for: it talks to the
/// user through the raw terminal (an OAuth login, onboarding prompts,
/// `$EDITOR`). The closure runs once the screen has been handed back.
type SuspendedCommand<'a> = Box<dyn FnOnce() -> Result<String, String> + 'a>;

enum CommandDispatch<'a> {
    NotCommand,
    Handled,
    Quit,
    Suspended(SuspendedCommand<'a>),
}

fn begin_interactive_turn(
    view: &mut InteractiveView,
    agent: agent::Agent,
    prepared_notices: session::SessionNoticeSender,
    turn_sender: Sender<Result<(), String>>,
    prompt: String,
    activity: &str,
) {
    begin_interactive_message(
        view,
        agent,
        prepared_notices,
        turn_sender,
        llm::Message::User(llm::UserMessage::text(prompt, now_millis())),
        activity,
    );
}

/// [`begin_interactive_turn`] for a message that may carry pictures.
fn begin_interactive_message(
    view: &mut InteractiveView,
    agent: agent::Agent,
    prepared_notices: session::SessionNoticeSender,
    turn_sender: Sender<Result<(), String>>,
    message: llm::Message,
    activity: &str,
) {
    begin_interactive_message_with_dispatch(
        view,
        agent,
        prepared_notices,
        turn_sender,
        message,
        activity,
        None,
    );
}

/// R10-08: Shared terminal-completion predicate for a single user-turn message slice.
/// Returns true ONLY when the final message in the turn slice is a positive terminal
/// assistant reply (`stop`, `end_turn`, `length`, or `max_tokens`, empty `error_message`)
/// containing ZERO tool calls (never mistaking an interrupted/truncated tool turn or a
/// trailing `ToolResult` for terminal completion!).
fn turn_slice_has_terminal_assistant_completion(turn_slice: &[llm::Message]) -> bool {
    let Some(llm::Message::Assistant(a)) = turn_slice.last() else {
        return false;
    };
    let has_tool_calls = a
        .content
        .iter()
        .any(|block| matches!(block, llm::ContentBlock::ToolCall(_)));
    !has_tool_calls
        && a.error_message.is_empty()
        && matches!(
            a.stop_reason.trim().to_ascii_lowercase().as_str(),
            "stop" | "end_turn" | "length" | "max_tokens"
        )
}

/// Starts an interactive turn and acknowledges `dispatch_ack` ONLY after the
/// executor turn actually completes without failure so interrupted/failed
/// Returns true ONLY when the latest turn produced a positive terminal assistant reply
/// (`stop`, `end_turn`, `length`, or `max_tokens`, with empty `error_message`, zero tool calls)
/// after the last user prompt — matching the exact reconciliation predicate (S08, R6-16, R10-08).
fn last_turn_assistant_succeeded(agent: &agent::Agent) -> bool {
    let state = agent.state();
    if !state.error_message.is_empty() {
        return false;
    }
    let start = state
        .messages
        .iter()
        .rposition(|m| matches!(m, llm::Message::User(_)))
        .map_or(0, |idx| idx + 1);
    turn_slice_has_terminal_assistant_completion(&state.messages[start..])
}

/// R10-08: Test-only wrapper over [`auto_runtime::dispatched_turn_messages_succeeded`].
#[cfg(test)]
fn dispatched_turn_messages_succeeded(messages: &[llm::Message], dispatch_id: &str) -> bool {
    auto_runtime::dispatched_turn_messages_succeeded(messages, dispatch_id)
}

/// R10-08: Test-only wrapper verifying that the turn stamped with `dispatch_id`
/// completed with a positive terminal assistant reply within its own turn slice.
#[cfg(test)]
fn dispatched_turn_succeeded(agent: &agent::Agent, dispatch_id: &str) -> bool {
    let state = agent.state();
    state.error_message.is_empty()
        && dispatched_turn_messages_succeeded(&state.messages, dispatch_id)
}

/// R10-08: Test-only wrapper over [`auto_runtime::dispatched_turn_durably_succeeded`].
#[cfg(test)]
fn dispatched_turn_durably_succeeded(
    runtime: &session::SessionRuntime,
    agent: &agent::Agent,
    dispatch_id: &str,
) -> Result<bool, String> {
    auto_runtime::dispatched_turn_durably_succeeded(runtime, agent, dispatch_id)
}

/// Extracts plain user prompt text from an [`llm::Message`] for final mission-scope
/// dispatch authorization (R7-01).
fn user_message_plain_text(msg: &llm::Message) -> String {
    match msg {
        llm::Message::User(u) => match &u.content {
            llm::UserContent::Text(s) => s.clone(),
            llm::UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(llm::ContentBlock::plain_text)
                .collect::<Vec<_>>()
                .join("\n"),
        },
        _ => String::new(),
    }
}

/// Stamps typed stage-dispatch identity and optional merged user guidance onto a
/// `UserMessage` so engine-level authorization (`R9-01`) and crash-safe startup
/// recovery (`R9-08`) rely strictly on persisted structured metadata.
fn stamp_message_dispatch_meta(
    mut message: llm::Message,
    dispatch_id: Option<&str>,
    extra_user_guidance: Option<String>,
) -> llm::Message {
    if let llm::Message::User(ref mut user) = message {
        if let Some(did) = dispatch_id {
            user.dispatch_id = Some(did.to_owned());
        }
        if extra_user_guidance.is_some() {
            user.extra_user_guidance = extra_user_guidance;
        }
    }
    message
}

/// Executes one interactive message turn with optional durable stage-dispatch delivery
/// recording, durable transcript verification, and pause-on-indeterminate-delivery safety
/// (S08, R6-16, R7-20, R9-01, R9-08, R10-08).
fn execute_interactive_message_with_dispatch(
    agent: &agent::Agent,
    notices: &session::SessionNoticeSender,
    message: llm::Message,
    retry_policy: &turns::RetryPolicy,
    dispatch_ack: Option<(Arc<runtime::PreparedSession>, String)>,
    expected_identity: Option<(String, u64)>,
) -> Result<(), String> {
    let message = stamp_message_dispatch_meta(
        message,
        dispatch_ack.as_ref().map(|(_, did)| did.as_str()),
        None,
    );
    if let Some((ref prep, ref did)) = dispatch_ack {
        // R9-01: Independent worker-side authorization backstop before recording
        // delivery or invoking `turns::run_message`!
        let worker_cancel = agent::CancellationToken::default();
        let worker_batch =
            agent::PendingSendBatch::new_only(agent.session_id(), vec![message.clone()]);
        if let Err(reason) = prep
            .auto
            .authorize_pending_executor_messages(&worker_batch, &worker_cancel)
        {
            notices.push("Auto", format!("Paused: {reason}"));
            return Err(format!("Auto Mode paused: {reason}"));
        }
        let sid = agent.session_id();
        let msg_idx = agent.state().messages.len();
        if let Err(err) = prep.auto.record_stage_dispatch_delivery(did, &sid, msg_idx) {
            notices.push(
                "Auto",
                format!("Warning: failed persisting dispatch delivery identity ({err})."),
            );
            prep.auto.pause(Some(format!(
                "Failed persisting dispatch delivery identity ({err}); paused safely."
            )));
            return Err(format!(
                "failed persisting dispatch delivery identity: {err}"
            ));
        }
    }
    let result = match expected_identity {
        Some((exp_sid, exp_gen)) => turns::run_message_for_session(
            agent,
            &exp_sid,
            exp_gen,
            message,
            retry_policy,
            Some(notices),
        )
        .map(|_| ()),
        None => turns::run_message(agent, message, retry_policy, Some(notices)).map(|_| ()),
    };
    if result.is_ok()
        && let Some((prep, did)) = dispatch_ack
    {
        match prep
            .auto
            .verify_dispatched_turn_durably_succeeded(&prep.runtime, agent, &did)
        {
            Ok(true) => match prep.auto.mark_stage_dispatched_checked(&did) {
                Ok(true) => result,
                Ok(false) => {
                    let msg = format!(
                        "stale stage dispatch acknowledgement conflict for `{did}`; paused for resolution."
                    );
                    notices.push("Auto", format!("Warning: {msg}"));
                    prep.auto.pause(Some(msg.clone()));
                    Err(msg)
                }
                Err(err) => {
                    notices.push(
                        "Auto",
                        format!(
                            "Warning: failed persisting stage dispatch acknowledgement ({err})."
                        ),
                    );
                    let msg = format!(
                        "Failed persisting dispatch acknowledgement ({err}); paused to prevent duplicate dispatch."
                    );
                    prep.auto.pause_indeterminate_stage_dispatch(&did, msg);
                    Err(format!(
                        "turn completed but failed persisting dispatch acknowledgement: {err}"
                    ))
                }
            },
            Ok(false) => {
                // R10-08: Never return `Ok(())` silently when a delivered dispatch turn
                // completed without a terminal assistant reply in its own slice (e.g.,
                // steering intervened after a side-effecting tool call)! Pause safely so
                // post-turn reconciliation cannot blindly re-dispatch duplicate work.
                let err_msg = agent.state().error_message;
                let msg = if err_msg.is_empty() {
                    format!(
                        "Indeterminate delivery for stage dispatch `{did}`: delivered turn lacked a positive terminal assistant completion; paused safely to prevent duplicate execution."
                    )
                } else {
                    format!(
                        "Stage dispatch `{did}` ended without a positive terminal assistant completion ({err_msg}); paused safely to prevent duplicate execution."
                    )
                };
                notices.push("Auto", format!("Warning: {msg}"));
                prep.auto
                    .pause_indeterminate_stage_dispatch(&did, msg.clone());
                Err(msg)
            }
            Err(sync_err) => {
                let msg = format!(
                    "failed confirming durable transcript for `{did}` before acknowledgement ({sync_err}); paused safely."
                );
                notices.push("Auto", format!("Warning: {msg}"));
                prep.auto
                    .pause_indeterminate_stage_dispatch(&did, msg.clone());
                Err(msg)
            }
        }
    } else {
        result
    }
}

/// dispatches remain durably recoverable on restart or failover (S08, R6-16, R7-20, R9-01, R9-08).
fn begin_interactive_message_with_dispatch(
    view: &mut InteractiveView,
    agent: agent::Agent,
    prepared_notices: session::SessionNoticeSender,
    turn_sender: Sender<Result<(), String>>,
    message: llm::Message,
    activity: &str,
    dispatch_ack: Option<(Arc<runtime::PreparedSession>, String)>,
) {
    view.turn_pending = true;
    view.activity = activity.to_owned();
    view.activity_since = Some(Instant::now());
    let notices = prepared_notices;
    let retry_policy = turns::RetryPolicy::from_rate_limit_policy(&view.rate_limit_recovery);
    // R49A2-F08: Capture originating `(session_id, generation)` BEFORE spawning the turn worker so
    // an intervening `/resume B` can never receive session A's prompt!
    let (_, origin_sid, origin_gen) = agent.state_with_identity();
    thread::spawn(move || {
        let completion = TurnCompletion::new(turn_sender);
        let final_result = execute_interactive_message_with_dispatch(
            &agent,
            &notices,
            message,
            &retry_policy,
            dispatch_ack,
            Some((origin_sid, origin_gen)),
        );
        completion.finish(final_result);
    });
}

fn dispatch_ralph_slash_command<'a>(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &'a runtime::PreparedSession,
    turn_sender: Sender<Result<(), String>>,
    rest: &str,
) -> CommandDispatch<'a> {
    let Some(ralph_runtime) = prepared.ralph.as_ref() else {
        append_view_message(
            view,
            MessageRole::Error,
            "ralph loops are disabled; restart with -ralph to enable them",
        );
        return CommandDispatch::Handled;
    };

    let mut command = match if rest.is_empty() {
        Ok(ralph::RalphCommand::Status { name: None })
    } else {
        ralph::parse_command(rest)
    } {
        Ok(command) => command,
        Err(error) => {
            append_view_message(view, MessageRole::Error, error.to_string());
            return CommandDispatch::Handled;
        }
    };
    if let ralph::RalphCommand::Start { task_content, .. } = &mut command
        && !task_content.starts_with('#')
    {
        *task_content = format!("# Task\n\n{task_content}");
    }
    let mutates = !matches!(
        &command,
        ralph::RalphCommand::List { .. } | ralph::RalphCommand::Status { .. }
    );
    if mutates
        && (app.streaming || view.turn_pending || prepared.runtime.agent().state().is_streaming)
    {
        append_view_message(
            view,
            MessageRole::Error,
            "Wait for the current response before changing a Ralph loop.",
        );
        return CommandDispatch::Handled;
    }

    match ralph_runtime.execute(command) {
        Ok(ralph::CommandResult::Started(state)) => {
            let task = match ralph_runtime.store().read_task(&state) {
                Ok(task) => task,
                Err(error) => {
                    append_view_message(view, MessageRole::Error, error.to_string());
                    return CommandDispatch::Handled;
                }
            };
            append_view_message(
                view,
                MessageRole::Notice,
                format!(
                    "started Ralph loop {} (max {} iterations)",
                    state.name, state.max_iterations
                ),
            );
            let ralph_start_prompt = ralph::build_prompt_for(
                &state,
                &task,
                false,
                agents::is_agent_api(&prepared.runtime.agent().state().model.api),
            );
            begin_interactive_message_with_dispatch(
                view,
                prepared.runtime.agent().clone(),
                prepared.runtime.notice_sender(),
                turn_sender,
                llm::Message::User(
                    llm::UserMessage::text(ralph_start_prompt, now_millis())
                        .with_internal_ralph_dispatch(),
                ),
                "Starting Ralph iteration",
                None,
            );
        }
        Ok(ralph::CommandResult::Listed(states)) => {
            let text = if states.is_empty() {
                "No loops.".to_owned()
            } else {
                states
                    .into_iter()
                    .map(|state| state.summary())
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            append_view_message(view, MessageRole::Command, text);
        }
        Ok(ralph::CommandResult::Status(Some(state))) => {
            append_view_message(view, MessageRole::Command, state.summary());
        }
        Ok(ralph::CommandResult::Status(None)) => {
            append_view_message(view, MessageRole::Command, "No active loop.");
        }
        // Upstream's resume queues the iteration prompt; starting the turn
        // here does the same without waiting for the user to type.
        Ok(ralph::CommandResult::Resumed(state)) => {
            let task = match ralph_runtime.store().read_task(&state) {
                Ok(task) => task,
                Err(error) => {
                    append_view_message(view, MessageRole::Error, error.to_string());
                    return CommandDispatch::Handled;
                }
            };
            append_view_message(
                view,
                MessageRole::Notice,
                format!("resumed {} at iteration {}", state.name, state.iteration),
            );
            let ralph_resume_prompt = ralph::build_prompt_for(
                &state,
                &task,
                ralph::is_reflection_iteration(&state),
                agents::is_agent_api(&prepared.runtime.agent().state().model.api),
            );
            begin_interactive_message_with_dispatch(
                view,
                prepared.runtime.agent().clone(),
                prepared.runtime.notice_sender(),
                turn_sender,
                llm::Message::User(
                    llm::UserMessage::text(ralph_resume_prompt, now_millis())
                        .with_internal_ralph_dispatch(),
                ),
                "Resuming Ralph iteration",
                None,
            );
        }
        Ok(ralph::CommandResult::Paused(state)) => {
            append_view_message(
                view,
                MessageRole::Notice,
                format!(
                    "paused {} at iteration {}; /ralph resume {} continues it",
                    state.name, state.iteration, state.name
                ),
            );
        }
        Ok(ralph::CommandResult::Completed(state)) => {
            append_view_message(
                view,
                MessageRole::Notice,
                format!("completed {} at iteration {}", state.name, state.iteration),
            );
        }
        Ok(ralph::CommandResult::Archived(name)) => {
            append_view_message(view, MessageRole::Notice, format!("archived {name}."));
        }
        Ok(ralph::CommandResult::Deleted(name)) => {
            append_view_message(view, MessageRole::Notice, format!("deleted {name}."));
        }
        Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
    }
    CommandDispatch::Handled
}

/// Session changes wait for a side answer in flight: it belongs to the
/// session it was asked in, which pi-btw enforces by ending the side flow
/// with its session.
/// Carries out what an `/advisor` command, or the answer to the pause
/// question, decided.
fn finish_advisor_outcome<'a>(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    turn_sender: Sender<Result<(), String>>,
    outcome: advisor_ui::Outcome,
) -> CommandDispatch<'a> {
    match outcome {
        advisor_ui::Outcome::Report(text) => {
            append_view_message(view, MessageRole::Command, text);
        }
        advisor_ui::Outcome::Error(text) => append_view_message(view, MessageRole::Error, text),
        advisor_ui::Outcome::OpenPanel => {
            app.advisor_panel = Some(advisor_ui::Panel::open(&prepared.advisor));
        }
        advisor_ui::Outcome::Palette(input) => app.set_input(input),
        advisor_ui::Outcome::Consult(question) => {
            start_advisor_job(view, prepared, AdvisorJobKind::Consult(question));
        }
        advisor_ui::Outcome::Test => {
            start_advisor_job(view, prepared, AdvisorJobKind::TestAdvisor);
        }
        advisor_ui::Outcome::TestArbitrator => {
            start_advisor_job(view, prepared, AdvisorJobKind::TestArbitrator);
        }
        advisor_ui::Outcome::Resume { notice, prompt } => {
            append_view_message(view, MessageRole::Notice, notice);
            view.advisor_pause_seen = false;
            let agent = prepared.runtime.agent().clone();
            let state = agent.state();
            // A response still running picks the decision up at its next
            // gated call; only an idle agent needs to be told to go on.
            if !state.is_streaming
                && !view.turn_pending
                && view.pending_btw_thread.is_none()
                && runtime::model_is_selected(&state.model)
            {
                if let Err(error) = prepared.sync_extensions() {
                    append_view_message(view, MessageRole::Error, error.to_string());
                    return CommandDispatch::Handled;
                }
                begin_interactive_turn(
                    view,
                    agent,
                    prepared.runtime.notice_sender(),
                    turn_sender,
                    prompt.to_owned(),
                    "Starting response",
                );
                return CommandDispatch::NotCommand;
            }
        }
    }
    CommandDispatch::Handled
}

/// Puts the user's question or connection test to the advisor or arbitrator
/// on a worker thread, so the interface keeps drawing and Esc can stop it.
fn start_advisor_job(
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    kind: AdvisorJobKind,
) {
    if view.advisor_job.is_some() || prepared.advisor.is_consulting() {
        append_view_message(
            view,
            MessageRole::Error,
            "The advisor is already answering; wait for it, or /advisor cancel.",
        );
        return;
    }
    let worker = prepared.advisor.worker();
    let cancellation = agent::CancellationToken::default();
    let (sender, receiver) = mpsc::channel();
    let activity = match &kind {
        AdvisorJobKind::Consult(_) => "Consulting the advisor",
        AdvisorJobKind::TestAdvisor => "Testing the advisor connection",
        AdvisorJobKind::TestArbitrator => "Testing the arbitrator connection",
    };
    thread::spawn({
        let cancellation = cancellation.clone();
        move || {
            let result = match kind {
                AdvisorJobKind::Consult(question) => {
                    AdvisorJobResult::Consulted(Box::new(worker.consult(&question, &cancellation)))
                }
                AdvisorJobKind::TestAdvisor => {
                    AdvisorJobResult::Tested(Box::new(worker.test(None, &cancellation)))
                }
                AdvisorJobKind::TestArbitrator => AdvisorJobResult::TestedArbitrator(Box::new(
                    worker.test_arbitrator(None, &cancellation),
                )),
            };
            let _ = sender.send(result);
        }
    });
    view.advisor_job = Some(AdvisorJob {
        receiver,
        cancellation,
    });
    view.activity = activity.to_owned();
    view.activity_since = Some(Instant::now());
}

/// The settings panel asked for something.
fn run_advisor_panel_command(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    command: advisor_ui::Command,
) {
    match command {
        advisor_ui::Command::Close => app.advisor_panel = None,
        advisor_ui::Command::Apply { scope, edits } => {
            let result = advisor_ui::apply(prepared, scope, &edits);
            if let Ok(applied) = &result
                && let Some(privacy) = applied.privacy.as_ref()
            {
                // Said in the transcript too, where it stays on the record.
                append_view_message(view, MessageRole::Notice, privacy.clone());
            }
            if let Some(panel) = app.advisor_panel.as_mut() {
                panel.applied(&prepared.advisor, result.map(|_| ()));
            }
        }
        advisor_ui::Command::Test => {
            if view.advisor_job.is_some() || prepared.advisor.is_consulting() {
                return;
            }
            start_advisor_job(view, prepared, AdvisorJobKind::TestAdvisor);
            if let Some(panel) = app.advisor_panel.as_mut() {
                panel.testing();
            }
        }
        advisor_ui::Command::TestArbitrator => {
            if view.advisor_job.is_some() || prepared.advisor.is_consulting() {
                return;
            }
            start_advisor_job(view, prepared, AdvisorJobKind::TestArbitrator);
            if let Some(panel) = app.advisor_panel.as_mut() {
                panel.testing_arbitrator();
            }
        }
    }
}

/// Collects a finished consultation or test, and asks the user what to do
/// when required advice could not be had. In line mode (`fullscreen` false)
/// the question is a printed hint.
fn drain_advisor_events(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    fullscreen: bool,
) -> bool {
    let mut changed = false;
    let finished = match view.advisor_job.as_ref() {
        Some(job) => match job.receiver.try_recv() {
            Ok(result) => Some(Ok(result)),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(())),
            Err(mpsc::TryRecvError::Empty) => None,
        },
        None => None,
    };
    if let Some(result) = finished {
        changed = true;
        view.advisor_job = None;
        if !view.turn_pending {
            view.activity = "Ready".to_owned();
            view.activity_since = None;
        }
        match result {
            Ok(result) => finish_advisor_job(app, view, prepared, result, fullscreen),
            Err(()) => append_view_message(
                view,
                MessageRole::Error,
                "The advisor request stopped without reporting a result.",
            ),
        }
    }

    let paused = prepared.advisor.paused();
    if paused.is_none() {
        view.advisor_pause_seen = false;
        if view.advisor_question {
            // Settled another way (/advisor override) while the question
            // was open.
            view.advisor_question = false;
            app.prompt = None;
            changed = true;
        }
    } else if let Some(reason) = paused
        && !view.advisor_pause_seen
        && !view.turn_pending
        && !prepared.runtime.agent().state().is_streaming
        && app.prompt.is_none()
        && view.login.is_none()
        && app.advisor_panel.is_none()
    {
        view.advisor_pause_seen = true;
        changed = true;
        // A failed consultation was already announced, and so were both
        // positions of a disagreement; a pause from the limits or from
        // repeated blocked attempts was not.
        let overview = prepared.advisor.overview();
        if overview.last_failure.is_none() && overview.standoff.is_none() {
            append_view_message(
                view,
                MessageRole::Notice,
                format!("Advisor: the task is paused. {reason}"),
            );
        }
        if fullscreen {
            app.prompt = Some(advisor_ui::pause_prompt(&overview));
            view.advisor_question = true;
        } else {
            append_view_message(
                view,
                MessageRole::Notice,
                advisor_ui::paused_hint(&overview),
            );
        }
    }
    changed
}

fn finish_advisor_job(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    result: AdvisorJobResult,
    fullscreen: bool,
) {
    match result {
        AdvisorJobResult::Tested(result) => {
            let shown_in_panel = match app.advisor_panel.as_mut() {
                Some(panel) => {
                    panel.tested(&result);
                    true
                }
                None => false,
            };
            if !shown_in_panel {
                match advisor_ui::test_report(&result) {
                    Ok(report) => append_view_message(view, MessageRole::Command, report),
                    Err(report) => append_view_message(view, MessageRole::Error, report),
                }
            }
        }
        AdvisorJobResult::TestedArbitrator(result) => {
            let shown_in_panel = match app.advisor_panel.as_mut() {
                Some(panel) => {
                    panel.tested_arbitrator(&result);
                    true
                }
                None => false,
            };
            if !shown_in_panel {
                match advisor_ui::test_arbitrator_report(&result) {
                    Ok(report) => append_view_message(view, MessageRole::Command, report),
                    Err(report) => append_view_message(view, MessageRole::Error, report),
                }
            }
        }
        AdvisorJobResult::Consulted(result) => match *result {
            Ok(consulted) => {
                if fullscreen {
                    let display = prepared.advisor.overview().settings.display;
                    push_notice(view, advisor_ui::consulted_card(&consulted, display));
                } else {
                    append_view_message(
                        view,
                        MessageRole::Command,
                        advisor_ui::consulted_report(&consulted),
                    );
                }
            }
            Err(refused) if refused.failure.kind == advisor::FailureKind::Cancelled => {
                append_view_message(view, MessageRole::Notice, "Consultation cancelled.");
            }
            Err(refused) => {
                append_view_message(
                    view,
                    MessageRole::Error,
                    advisor_ui::refused_report(&refused),
                );
            }
        },
    }
}

/// An off-thread Auto Mode worker (pre-turn, post-turn, audit, approve, resume,
/// connection test, dry-run, or shadow eval) with wired cancellation so the TUI
/// event loop NEVER blocks on Jev, Summarizer, or Advisor operations.
struct AutoJob {
    receiver: Receiver<AutoJobResult>,
    cancellation: agent::CancellationToken,
}

enum AutoJobKind {
    PreTurn {
        input: String,
        images: Vec<llm::ImageContent>,
    },
    PostTurn {
        turn_failed: bool,
    },
    BackgroundJobCompleted,
    StartupReconcile,
    RunExplicitAudit,
    ApprovePending,
    ResumeAuto {
        reapply_profile: bool,
    },
    ReapplyProfile {
        profile: Option<String>,
        restart_audit: bool,
        resume: bool,
    },
    ResolveDispatch {
        dispatch_id: Option<String>,
        replay: bool,
    },
    RecoverAudit,
    SubmitAuditResult(String),
    TestConnections,
    DryRun {
        prompt: String,
        input: Box<auto_lifecycle::ClassificationInput>,
    },
    Shadow {
        items: Vec<(usize, String, auto_lifecycle::ClassificationInput)>,
    },
    /// Runs `/git <subcommand>` off the TUI thread so network pushes never stall rendering (Wizard #7).
    GitSlash {
        sub: String,
        args: Vec<String>,
    },
}

enum AutoJobResult {
    PreTurn {
        input: String,
        images: Vec<llm::ImageContent>,
        rotated: bool,
        outcome: Box<auto_runtime::PromptHookResult>,
    },
    PostTurn {
        turn_failed: bool,
        outcome: AutoPostTurnOutcome,
    },
    ExplicitAudit {
        rotated: bool,
        follow_up_prompt: Option<String>,
        dispatch_id: Option<String>,
        result: Result<Option<Box<auto_lifecycle::OrchestrationPlan>>, String>,
    },
    ApprovedPending {
        rotated: bool,
        follow_up_prompt: Option<String>,
        dispatch_id: Option<String>,
        result: Result<Vec<String>, String>,
    },
    ResumedAuto {
        rotated: bool,
        result: Result<auto_runtime::ResumeOutcome, String>,
    },
    ReappliedProfile {
        rotated: bool,
        extra_notices: Vec<String>,
        dispatch_id: Option<String>,
        result: Result<auto_runtime::ProfileReapplyOutcome, String>,
    },
    RecoveredAudit(Result<String, String>),
    SubmittedAudit {
        rotated: bool,
        follow_up_prompt: Option<String>,
        dispatch_id: Option<String>,
        extra_notices: Vec<String>,
        result: Result<String, String>,
    },
    Tested(auto_runtime::ConnectionTestReport),
    DryRun {
        prompt: String,
        result: Result<Box<auto_lifecycle::OrchestrationPlan>, String>,
    },
    Shadow(Result<Vec<auto_runtime::ShadowEvalItem>, String>),
    GitSlash(Result<String, String>),
}

fn merge_pending_dispatch_into_prompt(
    prepared: &runtime::PreparedSession,
    user_input: String,
) -> (String, Option<String>, Option<String>) {
    // R3-05 + R9-01: Peek without acknowledging yet, AND return any non-empty user
    // guidance separately so callers MUST authorize user guidance independently as
    // non-internal work rather than letting it inherit protected-phase exemption!
    if let Some((did, stage_prompt)) = prepared.auto.peek_pending_dispatch_if_phase_matches() {
        let trimmed = user_input.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("continue")
            || trimmed.eq_ignore_ascii_case("resume")
            || trimmed.eq_ignore_ascii_case("proceed")
        {
            (stage_prompt, Some(did), None)
        } else {
            let merged = format!("{stage_prompt}\n\nAdditional user guidance:\n{user_input}");
            (merged, Some(did), Some(user_input))
        }
    } else {
        (user_input, None, None)
    }
}

fn ralph_active_continuation_prompt(prepared: &runtime::PreparedSession) -> Option<String> {
    let ralph_rt = prepared.ralph.as_ref()?;
    let loop_state = ralph_rt.current().ok()??;
    if loop_state.status != ralph::LoopStatus::Active {
        return None;
    }
    let task_content = ralph_rt.store().read_task(&loop_state).unwrap_or_default();
    let (model, _, _, _) = prepared.runtime.agent().model_and_streaming_meta();
    let by_agent = agents::is_agent_provider(&model.provider);
    Some(format!(
        "{}\n{}",
        auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX,
        ralph::build_prompt_for(&loop_state, &task_content, false, by_agent)
    ))
}

fn start_auto_job(
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    kind: AutoJobKind,
) {
    if view.auto_job.is_some() {
        append_view_message(
            view,
            MessageRole::Error,
            "An Auto Mode operation is already running; press Esc to cancel it.",
        );
        return;
    }
    let prepared_worker = Arc::clone(prepared);
    let cancellation = agent::CancellationToken::new();
    let cancel_worker = cancellation.clone();
    let (sender, receiver) = mpsc::channel();
    let activity = match &kind {
        AutoJobKind::PreTurn { .. } => "Waiting for Jev classification",
        AutoJobKind::PostTurn { .. } => "Evaluating Auto Mode checkpoint & advisor review",
        AutoJobKind::BackgroundJobCompleted => {
            "Reconciling Auto Mode after background verification"
        }
        AutoJobKind::StartupReconcile => "Reconciling persisted Auto Mode lifecycle",
        AutoJobKind::RunExplicitAudit => "Evaluating Independent Audit transition",
        AutoJobKind::ApprovePending => "Applying approved Auto Mode transition",
        AutoJobKind::ResumeAuto { .. } => "Resuming Auto Mode lifecycle",
        AutoJobKind::ReapplyProfile { .. } => "Validating & reapplying engineering profile",
        AutoJobKind::ResolveDispatch { replay: true, .. } => {
            "Authorizing linked replay of pending stage dispatch"
        }
        AutoJobKind::ResolveDispatch { replay: false, .. } => {
            "Acknowledging indeterminate stage dispatch"
        }
        AutoJobKind::RecoverAudit => "Recovering audit state",
        AutoJobKind::SubmitAuditResult(_) => "Registering structured audit result",
        AutoJobKind::TestConnections => "Testing Auto Mode decision engine & summarizer",
        AutoJobKind::DryRun { .. } => "Running Auto Mode dry-run evaluation",
        AutoJobKind::Shadow { .. } => "Running Auto Mode shadow evaluation",
        AutoJobKind::GitSlash { sub, .. } => match sub.as_str() {
            "publish" => "Publishing verified Git commits",
            "checkpoint" => "Creating deterministic Git checkpoint",
            _ => "Running Git automation command",
        },
    };
    thread::spawn(move || {
        let sync = || {
            prepared_worker.sync_auto_runtime();
        };
        let result = match kind {
            AutoJobKind::PreTurn { input, images } => {
                let prev_sid = prepared_worker.runtime.agent().session_id();
                let outcome = prepared_worker.auto.before_user_prompt(
                    &input,
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                    &sync,
                );
                let rotated = prepared_worker.runtime.agent().session_id() != prev_sid;
                prepared_worker.auto.sync_live_snapshot(
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                );
                AutoJobResult::PreTurn {
                    input,
                    images,
                    rotated,
                    outcome: Box::new(outcome),
                }
            }
            AutoJobKind::PostTurn { turn_failed } => {
                let outcome = run_auto_post_turn(
                    &prepared_worker,
                    &prepared_worker.catalog,
                    turn_failed,
                    &cancel_worker,
                );
                AutoJobResult::PostTurn {
                    turn_failed,
                    outcome,
                }
            }
            AutoJobKind::BackgroundJobCompleted => {
                let rec = prepared_worker.auto.reconcile_lifecycle(
                    auto_runtime::ReconcileSource::BackgroundJobCompleted,
                    "",
                    true,
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                    &sync,
                    &cancel_worker,
                );
                AutoJobResult::PostTurn {
                    turn_failed: false,
                    outcome: AutoPostTurnOutcome {
                        paused: rec.paused,
                        rotated: rec.rotated,
                        recovered_by_failover: rec.recovered_by_failover,
                        notices: rec.notices,
                        follow_up_prompt: rec.follow_up_prompt,
                        follow_up_is_ralph: rec.follow_up_is_ralph,
                        dispatch_id: rec.dispatch_id,
                        waiting_for_background: rec.waiting_for_background,
                    },
                }
            }
            AutoJobKind::StartupReconcile => {
                let rec = prepared_worker.auto.reconcile_lifecycle(
                    auto_runtime::ReconcileSource::StartupRecovery,
                    "",
                    false,
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                    &sync,
                    &cancel_worker,
                );
                AutoJobResult::PostTurn {
                    turn_failed: false,
                    outcome: AutoPostTurnOutcome {
                        paused: rec.paused,
                        rotated: rec.rotated,
                        recovered_by_failover: rec.recovered_by_failover,
                        notices: rec.notices,
                        follow_up_prompt: rec.follow_up_prompt,
                        follow_up_is_ralph: rec.follow_up_is_ralph,
                        dispatch_id: rec.dispatch_id,
                        waiting_for_background: rec.waiting_for_background,
                    },
                }
            }
            AutoJobKind::RunExplicitAudit => {
                let prev_sid = prepared_worker.runtime.agent().session_id();
                let prev_phase = prepared_worker.auto.state_snapshot().phase;
                let (res, committed_baseline) = match prepared_worker.auto.on_checkpoint_detailed(
                    auto_lifecycle::DecisionTrigger::ExplicitUserRequest,
                    None,
                    0,
                    false,
                    true,
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                    &sync,
                ) {
                    Ok((opt, cb)) => (Ok(opt.map(Box::new)), cb),
                    Err(e) => (Err(e), None),
                };
                let rotated = prepared_worker.runtime.agent().session_id() != prev_sid;
                let st_after = prepared_worker.auto.state_snapshot();
                let new_phase = st_after.phase;
                let (follow_up_prompt, dispatch_id, res) = if new_phase
                    == auto_lifecycle::LifecyclePhase::IndependentAuditStage1
                    && prev_phase != auto_lifecycle::LifecyclePhase::IndependentAuditStage1
                {
                    if let Some(cb) = committed_baseline {
                        let prompt = format!(
                            "{} Begin Independent Audit Stage 1 now. Follow the isolated Stage 1 audit brief above and report your independent engineering assessment grounded in direct inspection of the repository.",
                            auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX
                        );
                        let tx_id = cb
                            .history_id
                            .map(|hid| format!("explicit-audit-{hid}"))
                            .unwrap_or_else(|| format!("explicit-audit-{}", now_millis()));
                        // R43A-2-03: Enforce exact Stage 7 committed baseline (`task_id`, `phase`,
                        // `active_profile`, `history_id`, `pause_generation`) AND caller
                        // cancellation token so a pause/resume or cancellation during sync can
                        // NEVER stage a stale Stage 1 audit kickoff!
                        match prepared_worker
                            .auto
                            .stage_pending_dispatch_if_unchanged_with_ralph_flag(
                                tx_id,
                                cb.task_id,
                                cb.phase,
                                cb.active_profile,
                                cb.history_id,
                                Some(cb.pause_generation),
                                &cancel_worker,
                                prompt.clone(),
                                "explicitly triggered Independent Audit Stage 1".to_owned(),
                                false,
                            ) {
                            Ok(Some(did)) => (Some(prompt), Some(did), res),
                            Ok(None) => (None, None, res),
                            Err(err) => (
                                None,
                                None,
                                Err(format!(
                                    "Audit Stage 1 prepared, but failed durably staging Stage 1 dispatch: {err}"
                                )),
                            ),
                        }
                    } else {
                        (None, None, res)
                    }
                } else {
                    (None, None, res)
                };
                prepared_worker.auto.sync_live_snapshot(
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                );
                AutoJobResult::ExplicitAudit {
                    rotated,
                    follow_up_prompt,
                    dispatch_id,
                    result: res,
                }
            }
            AutoJobKind::ApprovePending => {
                let prev_sid = prepared_worker.runtime.agent().session_id();
                let (res, follow_up_prompt, dispatch_id) =
                    match prepared_worker.auto.approve_pending_with_dispatch(
                        &prepared_worker.runtime,
                        &prepared_worker.advisor,
                        prepared_worker.ralph.as_ref(),
                        &sync,
                    ) {
                        Ok((notices, prompt, did)) => (Ok(notices), prompt, did),
                        Err(err) => (Err(err), None, None),
                    };
                let rotated = prepared_worker.runtime.agent().session_id() != prev_sid;
                prepared_worker.auto.sync_live_snapshot(
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                );
                AutoJobResult::ApprovedPending {
                    rotated,
                    follow_up_prompt,
                    dispatch_id,
                    result: res,
                }
            }
            AutoJobKind::ResumeAuto { reapply_profile } => {
                let prev_sid = prepared_worker.runtime.agent().session_id();
                let res = prepared_worker.auto.resume_with_options(
                    reapply_profile,
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                    &sync,
                );
                let rotated = prepared_worker.runtime.agent().session_id() != prev_sid;
                AutoJobResult::ResumedAuto {
                    rotated,
                    result: res,
                }
            }
            AutoJobKind::ResolveDispatch {
                dispatch_id,
                replay,
            } => {
                let prev_sid = prepared_worker.runtime.agent().session_id();
                let res = match prepared_worker
                    .auto
                    .resolve_indeterminate_stage_dispatch_detailed(dispatch_id.as_deref(), replay)
                {
                    // R10-08 (Round 16): Only invoke `resume_with_options()` to clear pause &
                    // dispatch when the replay resolution confirmed NO independent pause or
                    // recovery blocker remains active (`ready_to_dispatch == true`)!
                    Ok(resolved) if replay && resolved.ready_to_dispatch => prepared_worker
                        .auto
                        .resume_with_options(
                            false,
                            &prepared_worker.runtime,
                            &prepared_worker.advisor,
                            prepared_worker.ralph.as_ref(),
                            &sync,
                        )
                        .map(|mut out| {
                            out.notices.insert(0, resolved.message);
                            out
                        }),
                    Ok(resolved) => {
                        prepared_worker
                            .auto
                            .sync_session_label(&prepared_worker.runtime);
                        prepared_worker.auto.sync_live_snapshot(
                            &prepared_worker.runtime,
                            &prepared_worker.advisor,
                            prepared_worker.ralph.as_ref(),
                        );
                        Ok(crate::auto_runtime::ResumeOutcome {
                            message: resolved.message,
                            continuation: auto_lifecycle::ContinuationAction::Idle,
                            transitioned_to_implementation: false,
                            dispatch_id: None,
                            follow_up_is_ralph: false,
                            notices: Vec::new(),
                        })
                    }
                    Err(err) => Err(err),
                };
                let rotated = prepared_worker.runtime.agent().session_id() != prev_sid;
                AutoJobResult::ResumedAuto {
                    rotated,
                    result: res,
                }
            }
            AutoJobKind::ReapplyProfile {
                profile,
                restart_audit,
                resume,
            } => {
                let prev_sid = prepared_worker.runtime.agent().session_id();
                let mut extra_notices = Vec::new();
                let mut dispatch_id = None;
                let res = prepared_worker
                    .auto
                    .reapply_active_profile(
                        profile.as_deref(),
                        restart_audit,
                        resume,
                        &prepared_worker.runtime,
                        &prepared_worker.advisor,
                        prepared_worker.ralph.as_ref(),
                        &sync,
                    )
                    .map(|mut outcome| {
                        // R36-P1-01: Route ALL automatic interactive reapply continuations
                        // (including fresh Stage 1 audit restart prompts returned directly by
                        // `reapply_active_profile`) through `stage_pending_dispatch_if_unchanged`
                        // bound to the exact committed reapply coordinates so cancellation or
                        // concurrent pause/cancel NEVER delivers an unguarded `ack = None` turn!
                        if let Some(prompt_text) = outcome.follow_up_prompt.clone() {
                            let reason = format!(
                                "profile `{}` reapplied ({})",
                                outcome.profile_name, outcome.new_executor
                            );
                            match prepared_worker.auto.stage_pending_dispatch_if_unchanged(
                                format!("reapply-{}", now_millis()),
                                outcome.committed_task_id,
                                outcome.committed_phase,
                                outcome.profile_name.clone(),
                                outcome.committed_history_id,
                                Some(outcome.committed_pause_generation),
                                &cancel_worker,
                                prompt_text,
                                reason,
                            ) {
                                Ok(Some(did)) => {
                                    dispatch_id = Some(did);
                                }
                                Ok(None) => {
                                    outcome.follow_up_prompt = None;
                                }
                                Err(stage_err) => {
                                    outcome.follow_up_prompt = None;
                                    extra_notices.push(format!(
                                        "Auto Mode skipped automatic continuation after profile reapply: failed staging durable dispatch ({stage_err})."
                                    ));
                                }
                            }
                        } else if resume
                            && prepared_worker.auto.is_active()
                            && !cancel_worker.is_cancelled()
                        {
                            let rec = prepared_worker.auto.reconcile_lifecycle(
                                auto_runtime::ReconcileSource::ProfileReapplied,
                                "",
                                true,
                                &prepared_worker.runtime,
                                &prepared_worker.advisor,
                                prepared_worker.ralph.as_ref(),
                                &sync,
                                &cancel_worker,
                            );
                            if rec.dispatch_id.is_some() {
                                outcome.follow_up_prompt = rec.follow_up_prompt;
                                dispatch_id = rec.dispatch_id;
                            }
                            extra_notices = rec.notices;
                        }
                        outcome
                    });
                let rotated = prepared_worker.runtime.agent().session_id() != prev_sid;
                AutoJobResult::ReappliedProfile {
                    rotated,
                    extra_notices,
                    dispatch_id,
                    result: res,
                }
            }
            AutoJobKind::RecoverAudit => {
                let res = prepared_worker.auto.recover_231_audit_state(
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    &sync,
                );
                prepared_worker.auto.sync_live_snapshot(
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                );
                AutoJobResult::RecoveredAudit(res)
            }
            AutoJobKind::SubmitAuditResult(payload) => {
                let prev_sid = prepared_worker.runtime.agent().session_id();
                let mut follow_up_prompt = None;
                let mut dispatch_id = None;
                let mut extra_notices = Vec::new();
                let res = prepared_worker
                    .auto
                    .submit_audit_result_json(&payload, "slash-recovery")
                    .map(|record| {
                        let apply_warn = prepared_worker
                            .auto
                            .apply_active_profile(
                                &prepared_worker.runtime,
                                &prepared_worker.advisor,
                                &sync,
                            )
                            .err()
                            .map(|e| format!(" Warning: profile validation failed ({e})."))
                            .unwrap_or_default();
                        if prepared_worker.auto.is_active() {
                            let rec = prepared_worker.auto.reconcile_lifecycle(
                                auto_runtime::ReconcileSource::ManualAuditSubmission,
                                "",
                                true,
                                &prepared_worker.runtime,
                                &prepared_worker.advisor,
                                prepared_worker.ralph.as_ref(),
                                &sync,
                                &cancel_worker,
                            );
                            follow_up_prompt = rec.follow_up_prompt;
                            dispatch_id = rec.dispatch_id;
                            extra_notices = rec.notices;
                        }
                        let st = prepared_worker.auto.state_snapshot();
                        format!(
                            "Validated audit result `{}` registered (status: {}, confirmed: {}, suspected: {}). Active phase: {}, profile: {}.{apply_warn}",
                            record.audit_id,
                            record.status.as_str(),
                            record.confirmed_findings.len(),
                            record.suspected_findings.len(),
                            st.phase.title(),
                            if st.active_profile.is_empty() {
                                "active"
                            } else {
                                &st.active_profile
                            }
                        )
                    });
                let rotated = prepared_worker.runtime.agent().session_id() != prev_sid;
                prepared_worker.auto.sync_live_snapshot(
                    &prepared_worker.runtime,
                    &prepared_worker.advisor,
                    prepared_worker.ralph.as_ref(),
                );
                AutoJobResult::SubmittedAudit {
                    rotated,
                    follow_up_prompt,
                    dispatch_id,
                    extra_notices,
                    result: res,
                }
            }
            AutoJobKind::TestConnections => {
                AutoJobResult::Tested(prepared_worker.auto.test_connections())
            }
            AutoJobKind::DryRun { prompt, input } => AutoJobResult::DryRun {
                prompt,
                result: prepared_worker
                    .auto
                    .evaluate_dry_run_input(&input)
                    .map(Box::new),
            },
            AutoJobKind::Shadow { items } => {
                AutoJobResult::Shadow(prepared_worker.auto.evaluate_shadow_inputs(&items))
            }
            AutoJobKind::GitSlash { sub, args } => AutoJobResult::GitSlash(execute_git_subcommand(
                &prepared_worker,
                &sub,
                &args,
                Some(&cancel_worker),
            )),
        };
        if let Err(mpsc::SendError(unsent)) = sender.send(result) {
            // R39-P1-04: If the interactive receiver was dropped/abandoned after this worker
            // staged a continuation dispatch, cancel the exact staged dispatch durably right
            // from the worker thread before exiting!
            let abandon_reason = "Auto Mode worker abandoned after receiver closed";
            let cancel_res = if let Some(did) = auto_job_result_dispatch_id(&unsent) {
                prepared_worker
                    .auto
                    .cancel_undelivered_stage_dispatch(did, abandon_reason)
            } else if cancel_worker.is_cancelled() {
                prepared_worker
                    .auto
                    .cancel_any_undelivered_stage_dispatch_for_shutdown(abandon_reason)
            } else {
                Ok(false)
            };
            if let Err(persist_err) = cancel_res {
                eprintln!(
                    "Warning: {abandon_reason}, and durable cancellation persistence failed: {persist_err}"
                );
            }
        }
    });
    view.auto_job = Some(AutoJob {
        receiver,
        cancellation,
    });
    view.activity = activity.to_owned();
    view.activity_since = Some(Instant::now());
}

fn run_auto_panel_command(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    command: auto_ui::Command,
) {
    match command {
        auto_ui::Command::Close => app.auto_panel = None,
        auto_ui::Command::Apply { scope, edits } => {
            let notice = match auto_ui::apply_edits(prepared, scope, &edits) {
                Ok(()) => Some((
                    advisor_ui::Tone::Good,
                    "Saved Auto Mode settings.".to_owned(),
                )),
                Err(err) => Some((advisor_ui::Tone::Bad, err)),
            };
            if let Some(panel) = app.auto_panel.as_mut() {
                panel.refresh(prepared, notice);
            }
        }
        auto_ui::Command::UpsertProfile { scope, profile } => {
            let name = profile.name.clone();
            let notice = match prepared.auto.edit_store_detailed(scope, |store| {
                store.upsert_profile_detailed(scope, *profile)
            }) {
                Ok(_) => Some((
                    advisor_ui::Tone::Good,
                    format!("Saved engineering profile {name:?}."),
                )),
                Err(err) => Some((advisor_ui::Tone::Bad, err)),
            };
            if let Some(panel) = app.auto_panel.as_mut() {
                panel.refresh(prepared, notice);
            }
        }
        auto_ui::Command::DeleteProfile { scope, name } => {
            let notice = match prepared
                .auto
                .edit_store_detailed(scope, |store| store.remove_profile_detailed(scope, &name))
            {
                Ok(true) => Some((advisor_ui::Tone::Good, format!("Removed profile {name:?}."))),
                Ok(false) => Some((
                    advisor_ui::Tone::Warn,
                    format!("No profile named {name:?} in that scope."),
                )),
                Err(err) => Some((advisor_ui::Tone::Bad, err)),
            };
            if let Some(panel) = app.auto_panel.as_mut() {
                panel.refresh(prepared, notice);
            }
        }
        auto_ui::Command::TestConnections => {
            if let Some(panel) = app.auto_panel.as_mut() {
                panel.set_test_running();
            }
            start_auto_job(view, prepared, AutoJobKind::TestConnections);
        }
        auto_ui::Command::ResetState => {
            let notice = match prepared.auto.try_reset_state() {
                Ok(()) => (
                    advisor_ui::Tone::Good,
                    "Reset workspace Auto Mode lifecycle state.".to_owned(),
                ),
                Err(err) => (
                    advisor_ui::Tone::Bad,
                    format!("Cannot reset Auto Mode state: {err}"),
                ),
            };
            if let Some(panel) = app.auto_panel.as_mut() {
                panel.refresh(prepared, Some(notice));
            }
        }
    }
}

fn finish_auto_outcome(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    outcome: auto_ui::CommandOutcome,
) {
    match outcome {
        auto_ui::CommandOutcome::OpenPanel(tab) => {
            app.advisor_panel = None;
            app.auto_panel = Some(auto_ui::Panel::new(prepared, tab));
        }
        auto_ui::CommandOutcome::Message(text) => {
            append_view_message(view, MessageRole::Command, text);
        }
        auto_ui::CommandOutcome::Error(err) => {
            append_view_message(view, MessageRole::Error, err);
        }
        auto_ui::CommandOutcome::RunConnectionTest => {
            start_auto_job(view, prepared, AutoJobKind::TestConnections);
        }
        auto_ui::CommandOutcome::RunDryRun(prompt) => {
            let input = Box::new(prepared.auto.build_input_snapshot(
                &prompt,
                auto_lifecycle::DecisionTrigger::DryRunEvaluation,
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
            ));
            start_auto_job(view, prepared, AutoJobKind::DryRun { prompt, input });
        }
        auto_ui::CommandOutcome::RunShadowEval(limit) => {
            let messages = prepared.runtime.agent().state().messages;
            let items = prepared.auto.collect_shadow_inputs(
                &messages,
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
                limit,
            );
            if items.is_empty() {
                append_view_message(
                    view,
                    MessageRole::Notice,
                    "No eligible user prompts in this session to shadow-evaluate.",
                );
                return;
            }
            start_auto_job(view, prepared, AutoJobKind::Shadow { items });
        }
        auto_ui::CommandOutcome::RunExplicitAudit => {
            start_auto_job(view, prepared, AutoJobKind::RunExplicitAudit);
        }
        auto_ui::CommandOutcome::RecoverAudit => {
            start_auto_job(view, prepared, AutoJobKind::RecoverAudit);
        }
        auto_ui::CommandOutcome::SubmitAuditResult(payload) => {
            start_auto_job(view, prepared, AutoJobKind::SubmitAuditResult(payload));
        }
        auto_ui::CommandOutcome::ApprovePending => {
            start_auto_job(view, prepared, AutoJobKind::ApprovePending);
        }
        auto_ui::CommandOutcome::ResumeAuto { reapply_profile } => {
            start_auto_job(view, prepared, AutoJobKind::ResumeAuto { reapply_profile });
        }
        auto_ui::CommandOutcome::ReapplyProfile {
            profile,
            restart_audit,
            resume,
        } => {
            start_auto_job(
                view,
                prepared,
                AutoJobKind::ReapplyProfile {
                    profile,
                    restart_audit,
                    resume,
                },
            );
        }
        auto_ui::CommandOutcome::ResolveDispatch {
            dispatch_id,
            replay,
        } => {
            start_auto_job(
                view,
                prepared,
                AutoJobKind::ResolveDispatch {
                    dispatch_id,
                    replay,
                },
            );
        }
    }
    view.rate_limit_recovery = prepared.auto.settings().rate_limit_recovery;
    prepared.sync_auto_runtime();
    if let Some(panel) = app.auto_panel.as_mut()
        && panel.is_browsing()
    {
        panel.refresh(prepared, None);
    }
}

fn drain_auto_events(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    turn_sender: &Sender<Result<(), String>>,
) -> bool {
    let finished = match view.auto_job.as_ref() {
        Some(job) => match job.receiver.try_recv() {
            Ok(result) => Some(Ok(result)),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(())),
            Err(mpsc::TryRecvError::Empty) => None,
        },
        None => None,
    };
    let Some(result) = finished else {
        return false;
    };
    let was_cancelled = view
        .auto_job
        .as_ref()
        .is_some_and(|job| job.cancellation.is_cancelled());
    view.auto_job = None;
    if !view.turn_pending {
        let st_now = prepared.auto.state_snapshot();
        let next_exec = if st_now.paused {
            activity::ActivityState::Paused
        } else {
            activity::ActivityState::Ready
        };
        prepared.activity.clear_role(
            activity::RoleId::Executor,
            next_exec,
            if st_now.paused { "Paused" } else { "Ready" },
        );
    }
    if !view.turn_pending && !view.waiting_for_background {
        view.activity = "Ready".to_owned();
        view.activity_since = None;
    }
    match result {
        Ok(res) => finish_auto_job(app, view, prepared, turn_sender, res, was_cancelled),
        Err(()) => {
            if was_cancelled
                && let Err(persist_err) = prepared
                    .auto
                    .cancel_any_undelivered_stage_dispatch_for_shutdown(
                        "Auto Mode worker stopped after user cancellation",
                    )
            {
                append_view_message(
                    view,
                    MessageRole::Error,
                    format!(
                        "Auto Mode worker stopped after cancellation, and durable cancellation persistence failed: {persist_err}"
                    ),
                );
            }
            append_view_message(
                view,
                MessageRole::Error,
                "Auto Mode background request stopped without reporting a result.",
            );
        }
    }
    true
}

/// R38-P1-04: Extracts any staged continuation `dispatch_id` from a completed [`AutoJobResult`]
/// so both normal cancellation and abrupt session exit (`leave_chat`) durably cancel exact staged
/// dispatches before returning!
fn auto_job_result_dispatch_id(result: &AutoJobResult) -> Option<&str> {
    match result {
        AutoJobResult::PostTurn { outcome, .. } => outcome.dispatch_id.as_deref(),
        AutoJobResult::ExplicitAudit { dispatch_id, .. }
        | AutoJobResult::ApprovedPending { dispatch_id, .. }
        | AutoJobResult::ReappliedProfile { dispatch_id, .. }
        | AutoJobResult::SubmittedAudit { dispatch_id, .. } => dispatch_id.as_deref(),
        AutoJobResult::ResumedAuto {
            result: Ok(outcome),
            ..
        } => outcome.dispatch_id.as_deref(),
        _ => None,
    }
}

/// R37-P1-03 + R38-P1-04: Durably cancels an undelivered staged continuation dispatch (or preserves
/// delivery ambiguity + installs a persistent user pause if delivery may already have begun)
/// whenever the user cancels an interactive Auto Mode worker before UI dispatch submission,
/// surfacing any unresolved persistence error visibly instead of falsely claiming clean `Paused`!
fn handle_cancelled_auto_dispatch(
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    dispatch_id: Option<&str>,
    notice: &str,
) {
    let cancel_res = if let Some(did) = dispatch_id {
        prepared.auto.cancel_undelivered_stage_dispatch(did, notice)
    } else {
        prepared
            .auto
            .cancel_any_undelivered_stage_dispatch_for_shutdown(notice)
    };
    match cancel_res {
        Ok(_) => {
            append_view_message(view, MessageRole::Notice, notice.to_owned());
            view.activity = "Paused".to_owned();
        }
        Err(err) => {
            append_view_message(
                view,
                MessageRole::Error,
                format!(
                    "{notice} — WARNING: durable cancellation persistence failed ({err}); inspect workspace state before restarting."
                ),
            );
            view.activity = "Recovery required (cancel save failed)".to_owned();
        }
    }
    view.activity_since = None;
}

fn finish_auto_job(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    turn_sender: &Sender<Result<(), String>>,
    result: AutoJobResult,
    was_cancelled: bool,
) {
    match result {
        AutoJobResult::PreTurn {
            input,
            images,
            rotated,
            outcome,
        } => {
            if rotated {
                reset_view_transcript(view, prepared);
            }
            if was_cancelled {
                handle_cancelled_auto_dispatch(
                    view,
                    prepared,
                    None,
                    "Auto Mode request cancelled by user.",
                );
                return;
            }
            match *outcome {
                auto_runtime::PromptHookResult::Proceed { notices, .. } => {
                    for notice in notices {
                        append_view_message(view, MessageRole::Notice, notice);
                    }
                    // R39-P0-05 + R40-P0-08: Never submit an executor turn when authoritative
                    // workspace state is paused, halted, startup-deferred under peer ownership,
                    // or guarded by an active durability recovery fence!
                    let st_live = prepared.auto.state_snapshot();
                    if st_live.paused
                        || st_live.phase.is_terminal_or_halted()
                        || prepared.auto.startup_writes_deferred()
                        || prepared.auto.has_active_durability_fence()
                    {
                        let pause_msg = if prepared.auto.startup_writes_deferred() {
                            "Auto Mode startup reconciliation is deferred while another live GoshCoder runtime owns this workspace; refusing executor dispatch."
                                .to_owned()
                        } else {
                            st_live.pause_reason.unwrap_or_else(|| {
                                "Auto Mode is paused or halted; refusing executor dispatch until explicitly resumed."
                                    .to_owned()
                            })
                        };
                        append_view_message(
                            view,
                            MessageRole::Notice,
                            format!("Auto Mode paused: {pause_msg}"),
                        );
                        view.activity = "Paused".to_owned();
                    } else if let Err(error) = prepared.sync_extensions() {
                        append_view_message(view, MessageRole::Error, error.to_string());
                    } else {
                        let (effective_input, pending_did, extra_guidance) =
                            merge_pending_dispatch_into_prompt(prepared, input);
                        // R8-01 + R9-01: Authorize any appended user guidance INDEPENDENTLY as
                        // non-internal work, then authorize the exact merged prompt BEFORE dispatch!
                        let scope_cancel = agent::CancellationToken::default();
                        let guidance_block = extra_guidance.as_deref().and_then(|g| {
                            prepared
                                .auto
                                .authorize_final_executor_dispatch(g, false, &scope_cancel)
                                .err()
                        });
                        if let Some(reason) = guidance_block {
                            append_view_message(
                                view,
                                MessageRole::Notice,
                                format!("Auto Mode paused: {reason}"),
                            );
                            view.activity = "Paused".to_owned();
                        } else if pending_did.is_some()
                            && let Err(reason) = prepared.auto.authorize_final_executor_dispatch(
                                &effective_input,
                                extra_guidance.is_none(),
                                &scope_cancel,
                            )
                        {
                            append_view_message(
                                view,
                                MessageRole::Notice,
                                format!("Auto Mode paused: {reason}"),
                            );
                            view.activity = "Paused".to_owned();
                        } else {
                            let msg = stamp_message_dispatch_meta(
                                attachments::user_message(effective_input, images, now_millis()),
                                pending_did.as_deref(),
                                extra_guidance,
                            );
                            begin_interactive_message_with_dispatch(
                                view,
                                prepared.runtime.agent().clone(),
                                prepared.runtime.notice_sender(),
                                turn_sender.clone(),
                                msg,
                                "Waiting for model",
                                pending_did.map(|did| (Arc::clone(prepared), did)),
                            );
                        }
                    }
                }
                auto_runtime::PromptHookResult::AwaitingApproval { summary, .. } => {
                    append_view_message(view, MessageRole::Notice, summary);
                    view.activity = "Waiting for user approval".to_owned();
                }
                auto_runtime::PromptHookResult::Paused { reason, .. } => {
                    append_view_message(
                        view,
                        MessageRole::Notice,
                        format!("Auto Mode paused: {reason}"),
                    );
                    view.activity = "Paused".to_owned();
                }
            }
        }
        AutoJobResult::PostTurn {
            turn_failed,
            outcome,
        } => {
            if outcome.rotated {
                reset_view_transcript(view, prepared);
            }
            for notice in outcome.notices {
                append_view_message(view, MessageRole::Notice, notice);
            }
            if outcome.paused {
                view.activity = "Paused".to_owned();
            } else if was_cancelled {
                if outcome.follow_up_prompt.is_some()
                    || outcome.dispatch_id.is_some()
                    || outcome.waiting_for_background
                {
                    handle_cancelled_auto_dispatch(
                        view,
                        prepared,
                        outcome.dispatch_id.as_deref(),
                        "Auto Mode continuation cancelled by user.",
                    );
                }
            } else if (!turn_failed || outcome.recovered_by_failover)
                && prepared.advisor.paused().is_none()
            {
                let st_after = prepared.auto.state_snapshot();
                if !st_after.paused && !st_after.phase.is_terminal_or_halted() {
                    if let Some(prompt_text) = outcome.follow_up_prompt {
                        let scope_cancel = agent::CancellationToken::default();
                        if let Err(reason) = prepared.auto.authorize_final_executor_dispatch(
                            &prompt_text,
                            true,
                            &scope_cancel,
                        ) {
                            append_view_message(
                                view,
                                MessageRole::Notice,
                                format!("Auto Mode paused: {reason}"),
                            );
                            view.activity = "Paused".to_owned();
                        } else if let Err(err) = prepared.sync_extensions() {
                            append_view_message(
                                view,
                                MessageRole::Error,
                                format!(
                                    "Auto Mode failed to sync extensions before dispatch: {err}"
                                ),
                            );
                        } else {
                            let ack = outcome.dispatch_id.map(|did| (Arc::clone(prepared), did));
                            let mut msg = llm::UserMessage::text(prompt_text, now_millis())
                                .with_internal_auto_continuation();
                            if outcome.follow_up_is_ralph {
                                msg = msg.with_internal_ralph_dispatch();
                            }
                            begin_interactive_message_with_dispatch(
                                view,
                                prepared.runtime.agent().clone(),
                                prepared.runtime.notice_sender(),
                                turn_sender.clone(),
                                llm::Message::User(msg),
                                "Auto Mode continuing lifecycle step",
                                ack,
                            );
                        }
                    } else if outcome.waiting_for_background {
                        view.waiting_for_background = true;
                        view.activity = "Waiting for background verification".to_owned();
                        view.activity_since = Some(Instant::now());
                    } else if !st_after.phase.is_audit()
                        && let Some(first) = prepared.runtime.agent().pop_next_follow_up()
                    {
                        let payload_text = user_message_plain_text(&first);
                        let scope_cancel = agent::CancellationToken::default();
                        let is_ralph_follow_up =
                            matches!(first, llm::Message::User(ref u) if u.internal_ralph_dispatch);
                        let follow_up_auth = if is_ralph_follow_up {
                            prepared
                                .auto
                                .authorize_final_ralph_dispatch(&payload_text, &scope_cancel)
                        } else {
                            prepared.auto.authorize_final_executor_dispatch(
                                &payload_text,
                                false,
                                &scope_cancel,
                            )
                        };
                        if let Err(reason) = follow_up_auth {
                            append_view_message(
                                view,
                                MessageRole::Notice,
                                format!("Auto Mode paused: {reason}"),
                            );
                            view.activity = "Paused".to_owned();
                        } else {
                            let _ = prepared.sync_extensions();
                            begin_interactive_message(
                                view,
                                prepared.runtime.agent().clone(),
                                prepared.runtime.notice_sender(),
                                turn_sender.clone(),
                                first,
                                "Continuing Ralph iteration",
                            );
                        }
                    }
                }
            }
        }
        AutoJobResult::ExplicitAudit {
            rotated,
            follow_up_prompt,
            dispatch_id,
            result,
        } => match result {
            Ok(Some(plan)) => {
                if rotated {
                    reset_view_transcript(view, prepared);
                }
                append_view_message(
                    view,
                    MessageRole::Notice,
                    format!(
                        "Auto Mode audit evaluation: phase={} profile={} context={}",
                        plan.target_phase.title(),
                        plan.effective_profile.as_deref().unwrap_or("active"),
                        plan.context_strategy.title()
                    ),
                );
                if was_cancelled {
                    if follow_up_prompt.is_some() || dispatch_id.is_some() {
                        handle_cancelled_auto_dispatch(
                            view,
                            prepared,
                            dispatch_id.as_deref(),
                            "Auto Mode explicit audit continuation cancelled by user.",
                        );
                    }
                } else if let Some(prompt_text) = follow_up_prompt {
                    if let Err(err) = prepared.sync_extensions() {
                        append_view_message(
                            view,
                            MessageRole::Error,
                            format!(
                                "Auto Mode failed to sync extensions before audit dispatch: {err}"
                            ),
                        );
                    } else {
                        let ack = dispatch_id.map(|did| (Arc::clone(prepared), did));
                        begin_interactive_message_with_dispatch(
                            view,
                            prepared.runtime.agent().clone(),
                            prepared.runtime.notice_sender(),
                            turn_sender.clone(),
                            llm::Message::User(
                                llm::UserMessage::text(prompt_text, now_millis())
                                    .with_internal_auto_continuation(),
                            ),
                            "Starting Independent Audit Stage 1",
                            ack,
                        );
                    }
                }
            }
            Ok(None) => append_view_message(
                view,
                MessageRole::Notice,
                "Auto Mode is inactive or paused; enable Assisted/Full Auto before triggering an audit.",
            ),
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
        AutoJobResult::ApprovedPending {
            rotated,
            follow_up_prompt,
            dispatch_id,
            result,
        } => match result {
            Ok(notices) => {
                if rotated {
                    reset_view_transcript(view, prepared);
                }
                for notice in notices {
                    append_view_message(view, MessageRole::Notice, notice);
                }
                if was_cancelled {
                    if follow_up_prompt.is_some() || dispatch_id.is_some() {
                        handle_cancelled_auto_dispatch(
                            view,
                            prepared,
                            dispatch_id.as_deref(),
                            "Auto Mode approved continuation cancelled by user.",
                        );
                    }
                } else if let Some(prompt_text) = follow_up_prompt {
                    if let Err(err) = prepared.sync_extensions() {
                        append_view_message(
                            view,
                            MessageRole::Error,
                            format!(
                                "Auto Mode failed to sync extensions before approved dispatch: {err}"
                            ),
                        );
                    } else {
                        let ack = dispatch_id.map(|did| (Arc::clone(prepared), did));
                        begin_interactive_message_with_dispatch(
                            view,
                            prepared.runtime.agent().clone(),
                            prepared.runtime.notice_sender(),
                            turn_sender.clone(),
                            llm::Message::User(
                                llm::UserMessage::text(prompt_text, now_millis())
                                    .with_internal_auto_continuation(),
                            ),
                            "Executing approved Auto Mode lifecycle stage",
                            ack,
                        );
                    }
                }
            }
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
        AutoJobResult::ResumedAuto { rotated, result } => match result {
            Ok(outcome) => {
                if rotated {
                    reset_view_transcript(view, prepared);
                }
                for notice in outcome.notices {
                    append_view_message(view, MessageRole::Notice, notice);
                }
                append_view_message(view, MessageRole::Notice, outcome.message);
                if was_cancelled {
                    if outcome.transitioned_to_implementation
                        || outcome.dispatch_id.is_some()
                        || matches!(
                            outcome.continuation,
                            auto_lifecycle::ContinuationAction::ContinuePhase { .. }
                                | auto_lifecycle::ContinuationAction::WaitForBackground { .. }
                        )
                    {
                        handle_cancelled_auto_dispatch(
                            view,
                            prepared,
                            outcome.dispatch_id.as_deref(),
                            "Auto Mode resumed continuation cancelled by user.",
                        );
                    }
                } else if outcome.transitioned_to_implementation {
                    let next_prompt = match outcome.continuation {
                        auto_lifecycle::ContinuationAction::ContinuePhase { prompt, .. } => {
                            Some(prompt)
                        }
                        _ => ralph_active_continuation_prompt(prepared),
                    };
                    if let Some(ralph_prompt) = next_prompt {
                        if let Err(err) = prepared.sync_extensions() {
                            append_view_message(
                                view,
                                MessageRole::Error,
                                format!(
                                    "Auto Mode failed to sync extensions before Ralph resume: {err}"
                                ),
                            );
                        } else {
                            let is_ralph_cont = outcome.follow_up_is_ralph;
                            let ack = outcome.dispatch_id.map(|did| (Arc::clone(prepared), did));
                            let mut msg = llm::UserMessage::text(ralph_prompt, now_millis())
                                .with_internal_auto_continuation();
                            if is_ralph_cont {
                                msg = msg.with_internal_ralph_dispatch();
                            }
                            begin_interactive_message_with_dispatch(
                                view,
                                prepared.runtime.agent().clone(),
                                prepared.runtime.notice_sender(),
                                turn_sender.clone(),
                                llm::Message::User(msg),
                                "Resuming Ralph mission after verified hardening",
                                ack,
                            );
                        }
                    }
                } else {
                    match outcome.continuation {
                        auto_lifecycle::ContinuationAction::ContinuePhase { prompt, .. } => {
                            if let Err(err) = prepared.sync_extensions() {
                                append_view_message(
                                    view,
                                    MessageRole::Error,
                                    format!(
                                        "Auto Mode failed to sync extensions before resume dispatch: {err}"
                                    ),
                                );
                            } else {
                                let ack =
                                    outcome.dispatch_id.map(|did| (Arc::clone(prepared), did));
                                begin_interactive_message_with_dispatch(
                                    view,
                                    prepared.runtime.agent().clone(),
                                    prepared.runtime.notice_sender(),
                                    turn_sender.clone(),
                                    llm::Message::User(
                                        llm::UserMessage::text(prompt, now_millis())
                                            .with_internal_auto_continuation(),
                                    ),
                                    "Continuing resumed Auto Mode phase",
                                    ack,
                                );
                            }
                        }
                        auto_lifecycle::ContinuationAction::WaitForBackground {
                            reason, ..
                        } => {
                            view.waiting_for_background = true;
                            view.activity = reason;
                            view.activity_since = Some(Instant::now());
                        }
                        _ => {}
                    }
                }
            }
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
        AutoJobResult::ReappliedProfile {
            rotated,
            extra_notices,
            dispatch_id,
            result,
        } => match result {
            Ok(outcome) => {
                if rotated {
                    reset_view_transcript(view, prepared);
                }
                view.rate_limit_recovery = prepared.auto.settings().rate_limit_recovery;
                for notice in extra_notices {
                    append_view_message(view, MessageRole::Notice, notice);
                }
                append_view_message(view, MessageRole::Notice, outcome.message);
                // R36-P1-01 + R37-P1-03: Honor interactive job cancellation durably (cancelling
                // any undelivered staged `dispatch_id` and installing a persistent user pause so
                // restart NEVER auto-delivers cancelled work!) AND require a durably staged
                // guarded `dispatch_id` before launching any automatic continuation turn!
                if was_cancelled {
                    handle_cancelled_auto_dispatch(
                        view,
                        prepared,
                        dispatch_id.as_deref(),
                        "Auto Mode continuation after profile reapply cancelled by user.",
                    );
                } else if let (Some(prompt_text), Some(did)) =
                    (outcome.follow_up_prompt, dispatch_id)
                {
                    if let Err(err) = prepared.sync_extensions() {
                        append_view_message(
                            view,
                            MessageRole::Error,
                            format!(
                                "Auto Mode failed to sync extensions after profile reapply: {err}"
                            ),
                        );
                    } else {
                        let ack = Some((Arc::clone(prepared), did));
                        begin_interactive_message_with_dispatch(
                            view,
                            prepared.runtime.agent().clone(),
                            prepared.runtime.notice_sender(),
                            turn_sender.clone(),
                            llm::Message::User(
                                llm::UserMessage::text(prompt_text, now_millis())
                                    .with_internal_auto_continuation(),
                            ),
                            "Continuing Auto Mode after profile reapply",
                            ack,
                        );
                    }
                }
            }
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
        AutoJobResult::RecoveredAudit(result) => match result {
            Ok(msg) => append_view_message(view, MessageRole::Notice, msg),
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
        AutoJobResult::SubmittedAudit {
            rotated,
            follow_up_prompt,
            dispatch_id,
            extra_notices,
            result,
        } => match result {
            Ok(msg) => {
                if rotated {
                    reset_view_transcript(view, prepared);
                }
                for notice in extra_notices {
                    append_view_message(view, MessageRole::Notice, notice);
                }
                append_view_message(view, MessageRole::Notice, msg);
                if was_cancelled {
                    if follow_up_prompt.is_some() || dispatch_id.is_some() {
                        handle_cancelled_auto_dispatch(
                            view,
                            prepared,
                            dispatch_id.as_deref(),
                            "Auto Mode audit continuation cancelled by user.",
                        );
                    }
                } else if let Some(prompt_text) = follow_up_prompt {
                    if let Err(err) = prepared.sync_extensions() {
                        append_view_message(
                            view,
                            MessageRole::Error,
                            format!(
                                "Auto Mode failed to sync extensions after audit submission: {err}"
                            ),
                        );
                    } else {
                        let ack = dispatch_id.map(|did| (Arc::clone(prepared), did));
                        begin_interactive_message_with_dispatch(
                            view,
                            prepared.runtime.agent().clone(),
                            prepared.runtime.notice_sender(),
                            turn_sender.clone(),
                            llm::Message::User(
                                llm::UserMessage::text(prompt_text, now_millis())
                                    .with_internal_auto_continuation(),
                            ),
                            "Advancing Auto Mode after structured audit submission",
                            ack,
                        );
                    }
                }
            }
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
        AutoJobResult::Tested(report) => {
            if let Some(panel) = app.auto_panel.as_mut() {
                panel.set_test_result(&report);
            } else {
                append_view_message(
                    view,
                    MessageRole::Command,
                    auto_ui::format_connection_report(&report),
                );
            }
        }
        AutoJobResult::DryRun { prompt, result } => match result {
            Ok(plan) => append_view_message(
                view,
                MessageRole::Command,
                auto_ui::format_dry_run_report(&prompt, &plan),
            ),
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
        AutoJobResult::Shadow(result) => match result {
            Ok(items) => {
                let mut lines = vec![format!(
                    "Auto Mode shadow evaluation ({} prompt(s); no actions taken):",
                    items.len()
                )];
                for item in items {
                    let conf = match item.plan.effective_jev_confidence() {
                        Some(c) => format!("{:.0}%", c * 100.0),
                        None => "n/a".to_owned(),
                    };
                    lines.push(format!(
                        "  #{} {:?} -> {} L{} | profile={} | ralph={} | ctx={} (conf {conf})",
                        item.index,
                        item.prompt_preview,
                        item.plan.category.as_str(),
                        item.plan.complexity,
                        item.plan.effective_profile.as_deref().unwrap_or("current"),
                        if item.plan.activate_ralph {
                            "on"
                        } else {
                            "off"
                        },
                        item.plan.context_strategy.as_str(),
                    ));
                }
                append_view_message(view, MessageRole::Command, lines.join("\n"));
            }
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
        AutoJobResult::GitSlash(result) => match result {
            Ok(msg) => append_view_message(view, MessageRole::Command, msg),
            Err(err) => append_view_message(view, MessageRole::Error, err),
        },
    }
    if let Some(panel) = app.auto_panel.as_mut() {
        panel.refresh(prepared, None);
    }
}

/// Outcome of [`run_auto_post_turn`], including an optional follow-up prompt
/// that the outer loop should execute immediately (such as Independent Audit
/// Stage 1 kickoff, Stage 2 comparison, or Hardening continuation) or an
/// explicit `waiting_for_background` signal when monitored verification jobs
/// are still executing.
#[derive(Default)]
struct AutoPostTurnOutcome {
    paused: bool,
    rotated: bool,
    recovered_by_failover: bool,
    notices: Vec<String>,
    follow_up_prompt: Option<String>,
    follow_up_is_ralph: bool,
    dispatch_id: Option<String>,
    waiting_for_background: bool,
}

/// Records completed-turn telemetry in Auto Mode and delegates deterministically
/// to the unified [`auto_runtime::AutoRuntime::reconcile_lifecycle`] path.
fn mission_ctx(prepared: &runtime::PreparedSession) -> mission_runtime::Ctx<'_> {
    mission_runtime::Ctx {
        session: Some(&prepared.runtime),
        advisor: Some(&prepared.advisor),
    }
}

fn run_auto_post_turn(
    prepared: &runtime::PreparedSession,
    _catalog: &catalog::Catalog,
    turn_failed: bool,
    cancel: &agent::CancellationToken,
) -> AutoPostTurnOutcome {
    if !prepared.auto.is_active() {
        return AutoPostTurnOutcome::default();
    }
    let adv_ov = prepared.advisor.overview();
    let latest_turn_executed_productive_tools = {
        let msgs = prepared.runtime.agent().state().messages;
        let mut saw_productive_tool = false;
        let mut saw_non_advisor_tool_call = false;
        for msg in msgs.iter().rev() {
            match msg {
                llm::Message::User(_) => break,
                llm::Message::ToolResult(tr) => {
                    let lower_name = tr.tool_name.to_ascii_lowercase();
                    let is_refused_advisor_gate = tr.is_error
                        && (lower_name.ends_with("consult_advisor")
                            || lower_name.ends_with("respond_to_advisor"));
                    if !is_refused_advisor_gate {
                        saw_productive_tool = true;
                        break;
                    }
                }
                llm::Message::Assistant(a) => {
                    for b in &a.content {
                        if let llm::ContentBlock::ToolCall(tc) = b {
                            let lower_name = tc.name.to_ascii_lowercase();
                            if !lower_name.ends_with("consult_advisor")
                                && !lower_name.ends_with("respond_to_advisor")
                            {
                                saw_non_advisor_tool_call = true;
                            }
                        }
                    }
                }
            }
        }
        saw_productive_tool || saw_non_advisor_tool_call
    };
    let made_file_or_test_progress =
        !turn_failed && (adv_ov.snapshot.changes > 0 || latest_turn_executed_productive_tools);
    let (assistant_failed, last_assistant_text) = prepared
        .auto
        .observe_turn_usage_from_agent(&prepared.runtime, made_file_or_test_progress);
    let failed = turn_failed || assistant_failed;
    // Only genuinely monitored or live-watched running jobs (NOT unwatchable
    // unmonitored external jobs) and productive non-refused tool invocations count as turn progress.
    let made_progress = !failed
        && (latest_turn_executed_productive_tools
            || !prepared.background.waitable_running_jobs().is_empty());

    let sync = || {
        prepared.sync_auto_runtime();
    };
    let rec = prepared.auto.reconcile_lifecycle(
        auto_runtime::ReconcileSource::PostTurn {
            turn_failed: failed,
        },
        &last_assistant_text,
        made_progress,
        &prepared.runtime,
        &prepared.advisor,
        prepared.ralph.as_ref(),
        &sync,
        cancel,
    );
    AutoPostTurnOutcome {
        paused: rec.paused,
        rotated: rec.rotated,
        recovered_by_failover: rec.recovered_by_failover,
        notices: rec.notices,
        follow_up_prompt: rec.follow_up_prompt,
        follow_up_is_ralph: rec.follow_up_is_ralph,
        dispatch_id: rec.dispatch_id,
        waiting_for_background: rec.waiting_for_background,
    }
}

/// Inspects workspace `.ralph/` read-only for external CLI `goshcoder auto status`.
fn read_only_ralph_summary(workspace_root: &std::path::Path) -> Option<String> {
    let store = ralph::Store::new(workspace_root, "");
    let loops = match store.list(false) {
        Ok(list) => list,
        Err(err) => return Some(format!("damaged/unreadable ({err})")),
    };
    let active = loops
        .iter()
        .find(|l| l.status == ralph::LoopStatus::Active)
        .or_else(|| loops.iter().find(|l| l.status == ralph::LoopStatus::Paused))
        .or_else(|| loops.first())?;
    Some(active.summary())
}

/// Top-level `goshcoder auto <subcommand>` CLI entry point.
fn auto_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let sub = arguments.join(" ");
    let trimmed = sub.trim();
    if trimmed.is_empty() || matches!(trimmed, "help" | "-h" | "--help") {
        print!(
            "{}",
            subcommand_help(&["auto".to_owned(), "--help".to_owned()]).unwrap_or_default()
        );
        return Ok(());
    }
    let catalog = Arc::new(catalog::Catalog::with_default_credentials()?);
    let responder = providers::assistant_responder_from_catalog(
        Arc::clone(&catalog),
        providers::ProviderConfig::default(),
    )?;
    let lower_trimmed = trimmed.to_ascii_lowercase();
    let is_shadow = lower_trimmed.starts_with("shadow");
    let is_reapply = lower_trimmed.starts_with("profile reapply")
        || lower_trimmed.starts_with("profiles reapply")
        || lower_trimmed.starts_with("profile reload")
        || lower_trimmed.starts_with("profiles reload")
        || lower_trimmed.starts_with("reload-profile")
        || lower_trimmed.starts_with("reapply-profile")
        || lower_trimmed.starts_with("reapply");
    let is_resume_or_approve =
        lower_trimmed.starts_with("resume") || lower_trimmed.eq_ignore_ascii_case("approve");
    let is_jobs_read_only = matches!(
        lower_trimmed.as_str(),
        "jobs"
            | "jobs status"
            | "jobs list"
            | "job"
            | "job status"
            | "job list"
            | "bg"
            | "bg status"
            | "bg list"
    );
    let needs_persisted_session = is_shadow || is_reapply || is_resume_or_approve;
    let is_status = trimmed.eq_ignore_ascii_case("status");
    let config = runtime::SessionConfig {
        allow_unselected_model: true,
        no_session: !needs_persisted_session,
        continue_session: needs_persisted_session,
        enable_tools: false,
        enable_ralph: is_resume_or_approve || is_reapply,
        quiet: true,
        auto_cli_management: true,
        auto_read_only: is_status || is_jobs_read_only || trimmed.is_empty(),
        ..runtime::SessionConfig::default()
    };
    let prepared = runtime::prepare_session(catalog.as_ref(), config, Some(responder), Vec::new())?;
    if is_status {
        let agent_dir = prepared
            .config
            .agent_dir
            .clone()
            .unwrap_or_else(config::agent_dir);
        let live =
            auto_lifecycle::load_live_session_snapshot(&agent_dir, prepared.auto.workspace_root());
        let ralph_ro = read_only_ralph_summary(prepared.auto.workspace_root());
        println!(
            "{}",
            auto_ui::format_external_status(&prepared, live.as_ref(), ralph_ro.as_deref())
        );
        return Ok(());
    }
    match auto_ui::dispatch_command(&prepared, trimmed, false) {
        auto_ui::CommandOutcome::Message(text) => {
            println!("{text}");
            Ok(())
        }
        auto_ui::CommandOutcome::Error(err) => Err(io::Error::other(err).into()),
        auto_ui::CommandOutcome::OpenPanel(_) => {
            let agent_dir = prepared
                .config
                .agent_dir
                .clone()
                .unwrap_or_else(config::agent_dir);
            let live = auto_lifecycle::load_live_session_snapshot(
                &agent_dir,
                prepared.auto.workspace_root(),
            );
            let ralph_ro = read_only_ralph_summary(prepared.auto.workspace_root());
            println!(
                "{}",
                auto_ui::format_external_status(&prepared, live.as_ref(), ralph_ro.as_deref())
            );
            Ok(())
        }
        auto_ui::CommandOutcome::RunConnectionTest => {
            let report = prepared.auto.test_connections();
            println!("{}", auto_ui::format_connection_report(&report));
            if report.decision_ok {
                Ok(())
            } else {
                Err(Box::new(AlreadyReported))
            }
        }
        auto_ui::CommandOutcome::RunDryRun(prompt) => {
            let plan = prepared
                .auto
                .evaluate_dry_run(
                    &prompt,
                    &prepared.runtime,
                    &prepared.advisor,
                    prepared.ralph.as_ref(),
                )
                .map_err(io::Error::other)?;
            println!("{}", auto_ui::format_dry_run_report(&prompt, &plan));
            Ok(())
        }
        auto_ui::CommandOutcome::RunShadowEval(limit) => {
            let messages = prepared.runtime.agent().state().messages;
            let items = prepared
                .auto
                .evaluate_shadow(
                    &messages,
                    &prepared.runtime,
                    &prepared.advisor,
                    prepared.ralph.as_ref(),
                    limit,
                )
                .map_err(io::Error::other)?;
            println!("Auto Mode shadow evaluation ({} prompt(s)):", items.len());
            for item in items {
                let conf = match item.plan.effective_jev_confidence() {
                    Some(c) => format!("{:.0}%", c * 100.0),
                    None => "n/a".to_owned(),
                };
                println!(
                    "  #{} {:?} -> {} L{} | profile={} | ralph={} | ctx={} (conf {conf})",
                    item.index,
                    item.prompt_preview,
                    item.plan.category.as_str(),
                    item.plan.complexity,
                    item.plan.effective_profile.as_deref().unwrap_or("current"),
                    if item.plan.activate_ralph {
                        "on"
                    } else {
                        "off"
                    },
                    item.plan.context_strategy.as_str(),
                );
            }
            Ok(())
        }
        auto_ui::CommandOutcome::RecoverAudit => {
            let sync = || {
                prepared.sync_auto_runtime();
            };
            let msg = prepared
                .auto
                .recover_231_audit_state(&prepared.runtime, &prepared.advisor, &sync)
                .map_err(io::Error::other)?;
            println!("{msg}");
            Ok(())
        }
        auto_ui::CommandOutcome::SubmitAuditResult(payload) => {
            let record = prepared
                .auto
                .submit_audit_result_json(&payload, "cli-recovery")
                .map_err(io::Error::other)?;
            let sync = || {
                prepared.sync_auto_runtime();
            };
            let mut extra_notices = Vec::new();
            if prepared.auto.is_active() {
                let cancel = agent::CancellationToken::new();
                let rec = prepared.auto.reconcile_lifecycle(
                    auto_runtime::ReconcileSource::ManualAuditSubmission,
                    "",
                    true,
                    &prepared.runtime,
                    &prepared.advisor,
                    prepared.ralph.as_ref(),
                    &sync,
                    &cancel,
                );
                extra_notices = rec.notices;
            }
            for notice in extra_notices {
                println!("{notice}");
            }
            let st = prepared.auto.state_snapshot();
            println!(
                "Validated audit result `{}` registered (status: {}, confirmed: {}, suspected: {}). Active phase: {}, profile: {}.",
                record.audit_id,
                record.status.as_str(),
                record.confirmed_findings.len(),
                record.suspected_findings.len(),
                st.phase.title(),
                if st.active_profile.is_empty() {
                    "none"
                } else {
                    &st.active_profile
                }
            );
            Ok(())
        }
        auto_ui::CommandOutcome::ResumeAuto { reapply_profile } => {
            let sync = || {
                prepared.sync_auto_runtime();
            };
            let outcome = prepared
                .auto
                .resume_with_options(
                    reapply_profile,
                    &prepared.runtime,
                    &prepared.advisor,
                    prepared.ralph.as_ref(),
                    &sync,
                )
                .map_err(io::Error::other)?;
            let _ = prepared.runtime.sync();
            for notice in &outcome.notices {
                println!("{notice}");
            }
            println!("{}", outcome.message);
            if outcome.dispatch_id.is_some() {
                println!(
                    "Next stage dispatch is staged durably on disk. Start `goshcoder -continue -auto=full` and run `/auto resume` (or continue) to execute it without repeating completed work."
                );
            }
            Ok(())
        }
        auto_ui::CommandOutcome::ReapplyProfile {
            profile,
            restart_audit,
            resume,
        } => {
            let sync = || {
                prepared.sync_auto_runtime();
            };
            let outcome = prepared
                .auto
                .reapply_active_profile(
                    profile.as_deref(),
                    restart_audit,
                    resume,
                    &prepared.runtime,
                    &prepared.advisor,
                    prepared.ralph.as_ref(),
                    &sync,
                )
                .map_err(io::Error::other)?;
            let _ = prepared.runtime.sync();
            println!("{}", outcome.message);
            Ok(())
        }
        auto_ui::CommandOutcome::ResolveDispatch {
            dispatch_id,
            replay,
        } => {
            let msg = prepared
                .auto
                .resolve_indeterminate_stage_dispatch_opt(dispatch_id.as_deref(), replay)
                .map_err(io::Error::other)?;
            prepared.auto.sync_session_label(&prepared.runtime);
            prepared.auto.sync_live_snapshot(
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
            );
            let _ = prepared.runtime.sync();
            println!("{msg}");
            if replay {
                println!(
                    "Linked replay dispatch is staged durably on disk. Start `goshcoder -continue -auto=full` and run `/auto resume` to execute it."
                );
            }
            Ok(())
        }
        auto_ui::CommandOutcome::ApprovePending => {
            let sync = || {
                prepared.sync_auto_runtime();
            };
            match prepared.auto.approve_pending_with_dispatch(
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
                &sync,
            ) {
                Ok((notices, _prompt, _dispatch_id)) => {
                    let _ = prepared.runtime.sync();
                    prepared.auto.sync_live_snapshot(
                        &prepared.runtime,
                        &prepared.advisor,
                        prepared.ralph.as_ref(),
                    );
                    if notices.is_empty() {
                        println!("Approved pending Auto Mode transition.");
                    } else {
                        for n in notices {
                            println!("{n}");
                        }
                    }
                    Ok(())
                }
                Err(err) => Err(io::Error::other(err).into()),
            }
        }
        auto_ui::CommandOutcome::RunExplicitAudit => {
            println!("Start an interactive chat session to execute live Auto Mode transitions.");
            Ok(())
        }
    }
}

/// Top-level `goshcoder setup [--advanced] [--project] [--edit] [-C <dir>]`.
fn setup_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let mut options = setup_wizard::WizardOptions::default();
    let mut workdir_override: Option<std::path::PathBuf> = None;
    let mut idx = 0;
    while idx < arguments.len() {
        match arguments[idx].as_str() {
            "--advanced" | "-advanced" => options.advanced = true,
            "--project" | "-project" => options.project_scope = true,
            "--edit" | "-edit" => options.edit_existing = true,
            "-C" | "--cwd" => {
                idx += 1;
                let dir = arguments
                    .get(idx)
                    .ok_or_else(|| io::Error::other("-C requires a workspace directory"))?;
                workdir_override = Some(std::path::PathBuf::from(dir));
            }
            other => {
                return Err(format!(
                    "unknown setup argument {other:?}; run `goshcoder setup --help` for usage"
                )
                .into());
            }
        }
        idx += 1;
    }
    let agent_dir = config::agent_dir();
    let cwd_raw = workdir_override.or_else(|| std::env::current_dir().ok());
    // Wizard #6: Resolve ONE canonical project_root via ResourcePaths and pass it
    // consistently to trust checking, AutoStore, backups, and Git inspection!
    let workspace = cwd_raw
        .as_deref()
        .and_then(|w| resources::ResourcePaths::new(w, agent_dir.clone()).ok())
        .map(|rp| rp.project_root())
        .or(cwd_raw);
    let project_trusted = workspace.as_deref().is_some_and(config::is_project_trusted);
    let catalog = Arc::new(catalog::Catalog::with_default_credentials()?);
    setup_wizard::run_standalone_wizard(catalog, agent_dir, workspace, project_trusted, options)
}

/// Top-level `goshcoder config <validate|export|import|backups|rollback>`.
fn config_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let sub = arguments.first().map(String::as_str).unwrap_or("");
    if sub.is_empty() || matches!(sub, "help" | "-h" | "--help") {
        print!(
            "{}",
            subcommand_help(&["config".to_owned(), "--help".to_owned()]).unwrap_or_default()
        );
        return Ok(());
    }
    let agent_dir = config::agent_dir();
    let cwd = std::env::current_dir().ok();
    let project_root = cwd
        .as_deref()
        .and_then(|w| resources::ResourcePaths::new(w, agent_dir.clone()).ok())
        .map(|rp| rp.project_root());
    let project_trusted = project_root
        .as_deref()
        .is_some_and(config::is_project_trusted);
    let catalog = catalog::Catalog::with_default_credentials()?;
    let mut store =
        auto_config::AutoStore::load(&agent_dir, project_root.as_deref(), project_trusted);
    let rest = &arguments[1..];

    match sub {
        "validate" => {
            let as_json = rest.iter().any(|a| a == "--json");
            let settings = store.settings();
            let mut issues = Vec::new();
            // S04: Surface malformed/oversized/unsupported JSON layer load errors
            // as fatal ValidationSeverity::Error so corrupt configs NEVER pass!
            for load_err in store.load_errors() {
                issues.push(auto_config::ValidationIssue {
                    severity: auto_config::ValidationSeverity::Error,
                    path: "config".to_owned(),
                    message: load_err.clone(),
                });
            }
            issues.extend(auto_config::validate_settings(&settings, &catalog));
            let errors = issues
                .iter()
                .filter(|i| i.severity == auto_config::ValidationSeverity::Error)
                .count();
            if as_json {
                let payload = serde_json::json!({
                    "valid": errors == 0,
                    "schemaVersion": settings.version,
                    "errorCount": errors,
                    "warningCount": issues.len().saturating_sub(errors),
                    "issues": issues.iter().map(|i| serde_json::json!({
                        "severity": format!("{:?}", i.severity).to_ascii_lowercase(),
                        "path": i.path,
                        "message": i.message,
                    })).collect::<Vec<_>>(),
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "GoshCoder configuration (schema v{}, preset={}): {} error(s), {} warning(s)",
                    settings.version,
                    settings.preset.as_deref().unwrap_or("custom"),
                    errors,
                    issues.len().saturating_sub(errors),
                );
                for issue in &issues {
                    println!("  {issue}");
                }
                if issues.is_empty() {
                    println!("Configuration is valid.");
                }
            }
            if errors > 0 {
                return Err(io::Error::other(format!("{errors} validation error(s) found")).into());
            }
            Ok(())
        }
        "export" => {
            let mut scope = presets::PortableScope::Global;
            let mut profile_only: Option<String> = None;
            let mut out_path: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--scope" => {
                        i += 1;
                        let s = rest
                            .get(i)
                            .ok_or_else(|| io::Error::other("--scope requires a value"))?;
                        scope = match s.to_ascii_lowercase().as_str() {
                            "global" => presets::PortableScope::Global,
                            "project" => presets::PortableScope::Project,
                            "team" => presets::PortableScope::Team,
                            "preset" => presets::PortableScope::Preset,
                            "profile" => presets::PortableScope::Profile,
                            other => {
                                return Err(format!(
                                    "unknown export scope {other:?} (use global|project|team|preset|profile)"
                                )
                                .into());
                            }
                        };
                    }
                    "--profile" => {
                        i += 1;
                        let p = rest
                            .get(i)
                            .ok_or_else(|| io::Error::other("--profile requires a profile name"))?;
                        profile_only = Some(p.clone());
                        scope = presets::PortableScope::Profile;
                    }
                    other if !other.starts_with('-') && out_path.is_none() => {
                        out_path = Some(other.to_owned());
                    }
                    other => {
                        return Err(format!("unknown export argument {other:?}").into());
                    }
                }
                i += 1;
            }
            // R48A-12 + R49A1-F08: Export strictly the global layer for `--scope global`, hash the
            // exact already-loaded `store.loaded_layer_raw(Scope::Project)` buffer (zero TOCTOU
            // double-read!), and exclude project overrides whenever workspace state failed to load,
            // recovery is pending, or the loaded project bytes are quarantined!
            let settings = match scope {
                presets::PortableScope::Global => store.layer_settings(advisor::Scope::Global),
                _ => {
                    let project_unverified_or_quarantined =
                        project_root.as_deref().is_some_and(|root| {
                            let (ws_st, state_warn) =
                                auto_lifecycle::load_workspace_state(&agent_dir, root);
                            if state_warn.is_some()
                                || ws_st.recovered_from_corrupt_state
                                || ws_st.state_load_recovery_pending
                                || ws_st.missing_origin_global_marker_sha256.is_some()
                            {
                                return true;
                            }
                            if let Some(loaded_proj) =
                                store.loaded_layer_raw(advisor::Scope::Project)
                            {
                                let sha = presets::sha256_bytes_hex(loaded_proj.as_bytes());
                                ws_st.is_project_sha_quarantined(&sha)
                            } else {
                                ws_st.quarantined_unbound_project_candidate_pending
                            }
                        });
                    if project_unverified_or_quarantined {
                        store.layer_settings(advisor::Scope::Global)
                    } else {
                        store.settings()
                    }
                }
            };
            let bundle = presets::PortableConfigBundle::export_from(
                &settings,
                scope,
                profile_only.as_deref(),
            )
            .map_err(io::Error::other)?;
            // R11-01: Always route through the checked secret-excluding serializer!
            let json = bundle.to_json_pretty().map_err(io::Error::other)?;
            if let Some(path) = out_path {
                let target = config::expand_tilde(&path);
                if let Some(parent) = target.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, json)?;
                println!(
                    "Exported secret-free portable configuration bundle ({}) to {}",
                    bundle.scope.as_str(),
                    target.display()
                );
            } else {
                println!("{json}");
            }
            Ok(())
        }
        "import" => {
            let mut src_path: Option<String> = None;
            let mut project_scope = false;
            let mut dry_run = false;
            let mut confirm = false;
            for arg in rest {
                match arg.as_str() {
                    "--project" => project_scope = true,
                    "--dry-run" => dry_run = true,
                    "--yes" | "-y" => confirm = true,
                    other if !other.starts_with('-') && src_path.is_none() => {
                        src_path = Some(other.to_owned());
                    }
                    other => {
                        return Err(format!("unknown import argument {other:?}").into());
                    }
                }
            }
            let src = src_path.ok_or_else(|| {
                io::Error::other(
                    "usage: goshcoder config import <path> [--project] [--dry-run] [--yes]",
                )
            })?;
            let target_scope = if project_scope {
                if !project_trusted {
                    return Err(io::Error::other(
                        "project is not trusted; run `goshcoder trust` before importing project config",
                    )
                    .into());
                }
                advisor::Scope::Project
            } else {
                advisor::Scope::Global
            };
            let raw = std::fs::read_to_string(config::expand_tilde(&src))?;
            // S02 + R49A1-F07: Preview & merge against the selected scope layer without cross-scope
            // leakage — and NEVER inherit quarantined project fields into a partial project import!
            let project_quarantined = target_scope == advisor::Scope::Project
                && project_root.as_deref().is_some_and(|root| {
                    let (ws_st, state_warn) =
                        auto_lifecycle::load_workspace_state(&agent_dir, root);
                    if state_warn.is_some()
                        || ws_st.recovered_from_corrupt_state
                        || ws_st.state_load_recovery_pending
                        || ws_st.missing_origin_global_marker_sha256.is_some()
                    {
                        return true;
                    }
                    if let Some(loaded_proj) = store.loaded_layer_raw(advisor::Scope::Project) {
                        let sha = presets::sha256_bytes_hex(loaded_proj.as_bytes());
                        ws_st.is_project_sha_quarantined(&sha)
                    } else {
                        ws_st.quarantined_unbound_project_candidate_pending
                    }
                });
            let base_settings = if project_quarantined {
                store.layer_settings(advisor::Scope::Global)
            } else {
                store.layer_settings(target_scope)
            };
            let preview = presets::preview_import(&raw, &base_settings, &catalog)
                .map_err(io::Error::other)?;
            println!(
                "Import preview ({} scope, schema v{}, {} diff entries):",
                preview.bundle.scope.as_str(),
                preview.bundle.schema_version,
                preview.diff.entries.len()
            );
            for line in preview.diff.format_lines(40) {
                println!("  {line}");
            }
            if !preview.stripped_authorizations.is_empty() {
                println!("Stripped unsafe/silent authorizations:");
                for s in &preview.stripped_authorizations {
                    println!("  - {s}");
                }
            }
            if !preview.preserved_unknown_fields.is_empty() {
                println!(
                    "Preserved forward-compatible unknown fields: {}",
                    preview.preserved_unknown_fields.join(", ")
                );
            }
            for issue in &preview.validation_issues {
                println!("  validation: {issue}");
            }
            if preview.has_errors() {
                return Err(io::Error::other("import blocked by validation errors").into());
            }
            if dry_run || !confirm {
                println!(
                    "{}",
                    if dry_run {
                        "Dry run complete; no configuration written."
                    } else {
                        "Preview only; re-run with `--yes` to create a backup and apply."
                    }
                );
                return Ok(());
            }
            let backup = presets::apply_import(&mut store, &agent_dir, target_scope, &preview)
                .map_err(io::Error::other)?;
            let bak_note = backup
                .as_deref()
                .map(|p| format!(" (backup: {})", p.display()))
                .unwrap_or_default();
            println!(
                "Applied {} configuration change(s){bak_note}.",
                preview.diff.entries.len()
            );
            Ok(())
        }
        "backups" => {
            let list = presets::list_config_backups(&agent_dir);
            if list.is_empty() {
                println!("No configuration backups found.");
            } else {
                println!("Recoverable configuration backups:");
                for b in list {
                    println!("  {} ({} bytes)", b.path.display(), b.size_bytes);
                }
            }
            Ok(())
        }
        "rollback" => {
            let mut backup_path: Option<String> = None;
            let mut project_scope = false;
            let mut confirm = false;
            for arg in rest {
                match arg.as_str() {
                    "--project" => project_scope = true,
                    "--yes" | "-y" => confirm = true,
                    other if !other.starts_with('-') && backup_path.is_none() => {
                        backup_path = Some(other.to_owned());
                    }
                    other => {
                        return Err(format!("unknown rollback argument {other:?}").into());
                    }
                }
            }
            let path = backup_path.ok_or_else(|| {
                io::Error::other(
                    "usage: goshcoder config rollback <backup-path> [--project] [--yes]",
                )
            })?;
            let scope = if project_scope {
                advisor::Scope::Project
            } else {
                advisor::Scope::Global
            };
            if !confirm {
                println!("Re-run with `--yes` to roll back {scope:?} configuration from {path}.");
                return Ok(());
            }
            let restored_from = presets::rollback_config_backup(
                &mut store,
                &agent_dir,
                project_root.as_deref(),
                scope,
                Some(&config::expand_tilde(&path)),
                &catalog,
            )
            .map_err(io::Error::other)?;
            println!(
                "Rolled back {scope:?} configuration from {}.",
                restored_from.display()
            );
            Ok(())
        }
        other => Err(format!(
            "unknown config subcommand {other:?}; run `goshcoder config --help` for usage"
        )
        .into()),
    }
}

/// Top-level `goshcoder git <status|checkpoint|publish|authorize|revoke>`.
fn git_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let sub = arguments.first().map(String::as_str).unwrap_or("");
    if sub.is_empty() || matches!(sub, "help" | "-h" | "--help") {
        print!(
            "{}",
            subcommand_help(&["git".to_owned(), "--help".to_owned()]).unwrap_or_default()
        );
        return Ok(());
    }
    let catalog = Arc::new(catalog::Catalog::with_default_credentials()?);
    let responder = providers::assistant_responder_from_catalog(
        Arc::clone(&catalog),
        providers::ProviderConfig::default(),
    )?;
    let config = runtime::SessionConfig {
        allow_unselected_model: true,
        no_session: true,
        enable_tools: false,
        enable_ralph: false,
        quiet: true,
        auto_cli_management: true,
        auto_read_only: sub.eq_ignore_ascii_case("status"),
        ..runtime::SessionConfig::default()
    };
    let prepared = runtime::prepare_session(catalog.as_ref(), config, Some(responder), Vec::new())?;
    let rest = &arguments[1..];
    match execute_git_subcommand(&prepared, sub, rest, None) {
        Ok(msg) => {
            println!("{msg}");
            Ok(())
        }
        Err(err) => Err(io::Error::other(err).into()),
    }
}

/// Top-level `goshcoder failover <status|test|approve|restore>`.
fn failover_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let sub = arguments.first().map(String::as_str).unwrap_or("");
    if sub.is_empty() || matches!(sub, "help" | "-h" | "--help") {
        print!(
            "{}",
            subcommand_help(&["failover".to_owned(), "--help".to_owned()]).unwrap_or_default()
        );
        return Ok(());
    }
    let catalog = Arc::new(catalog::Catalog::with_default_credentials()?);
    let responder = providers::assistant_responder_from_catalog(
        Arc::clone(&catalog),
        providers::ProviderConfig::default(),
    )?;
    let config = runtime::SessionConfig {
        allow_unselected_model: true,
        no_session: true,
        enable_tools: false,
        enable_ralph: false,
        quiet: true,
        auto_cli_management: true,
        auto_read_only: sub.eq_ignore_ascii_case("status"),
        ..runtime::SessionConfig::default()
    };
    let prepared = runtime::prepare_session(catalog.as_ref(), config, Some(responder), Vec::new())?;
    let rest = &arguments[1..];
    match execute_failover_subcommand(&prepared, sub, rest) {
        Ok(msg) => {
            println!("{msg}");
            Ok(())
        }
        Err(err) => Err(io::Error::other(err).into()),
    }
}

/// Top-level `goshcoder scope <status|authorize|decide|policy>`.
fn scope_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let sub = arguments.first().map(String::as_str).unwrap_or("status");
    if matches!(sub, "help" | "-h" | "--help") {
        print!(
            "{}",
            subcommand_help(&["scope".to_owned(), "--help".to_owned()]).unwrap_or_default()
        );
        return Ok(());
    }
    let catalog = Arc::new(catalog::Catalog::with_default_credentials()?);
    let responder = providers::assistant_responder_from_catalog(
        Arc::clone(&catalog),
        providers::ProviderConfig::default(),
    )?;
    let config = runtime::SessionConfig {
        allow_unselected_model: true,
        no_session: true,
        enable_tools: false,
        enable_ralph: false,
        quiet: true,
        auto_cli_management: true,
        auto_read_only: sub.eq_ignore_ascii_case("status"),
        ..runtime::SessionConfig::default()
    };
    let prepared = runtime::prepare_session(catalog.as_ref(), config, Some(responder), Vec::new())?;
    let rest = if arguments.len() > 1 {
        &arguments[1..]
    } else {
        &[]
    };
    match execute_scope_subcommand(&prepared, sub, rest) {
        Ok(msg) => {
            println!("{msg}");
            Ok(())
        }
        Err(err) => Err(io::Error::other(err).into()),
    }
}

fn execute_scope_subcommand(
    prepared: &runtime::PreparedSession,
    sub: &str,
    rest: &[String],
) -> Result<String, String> {
    match sub.to_ascii_lowercase().as_str() {
        "status" => {
            let as_json = rest.iter().any(|a| a == "--json");
            let settings = prepared.auto.settings();
            let rec = prepared.auto.mission_scope();
            let agent_dir = prepared
                .config
                .agent_dir
                .clone()
                .unwrap_or_else(config::agent_dir);
            let live = auto_lifecycle::load_live_session_snapshot(
                &agent_dir,
                prepared.auto.workspace_root(),
            )
            .filter(|s| s.is_live(now_millis()));
            let ws_root = prepared.auto.workspace_root();
            if as_json {
                let drift = rec
                    .as_ref()
                    .map(|r| r.collect_roadmap_drift(ws_root))
                    .unwrap_or_default();
                let payload = serde_json::json!({
                    "defaultPolicy": settings.mission_scope.policy.as_str(),
                    "missionScope": rec,
                    "roadmapDrift": drift,
                    "livePendingScopeClarification": live.as_ref().and_then(|s| s.pending_scope_clarification.clone()),
                });
                return serde_json::to_string_pretty(&payload).map_err(|e| e.to_string());
            }
            match rec {
                Some(r) => Ok(r.format_status_report(ws_root, &settings.mission_scope)),
                None => Ok(format!(
                    "No explicit workspace mission roadmap authorized yet.\n\
                     Default policy: {} ({})\n\
                     Authorize one with `goshcoder scope authorize --roadmap ROADMAP.md` or `/scope authorize ROADMAP.md`.",
                    settings.mission_scope.policy.title(),
                    settings.mission_scope.policy.as_str()
                )),
            }
        }
        "authorize" => {
            let mut roadmap_paths = Vec::new();
            let mut objectives = Vec::new();
            let mut phases = Vec::new();
            let mut exclusions = Vec::new();
            let mut policy = None;
            let mut mission_id = None;
            let mut i = 0usize;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--roadmap" => {
                        let val = rest
                            .get(i + 1)
                            .ok_or_else(|| "--roadmap requires a relative file path".to_owned())?;
                        roadmap_paths.push(val.clone());
                        i += 2;
                    }
                    "--policy" => {
                        let val = rest
                            .get(i + 1)
                            .ok_or_else(|| "--policy requires a policy name".to_owned())?;
                        policy = Some(
                            mission_scope::ScopeAutonomyPolicy::parse(val)
                                .ok_or_else(|| format!("unknown scope policy {val:?}"))?,
                        );
                        i += 2;
                    }
                    "--objective" => {
                        let val = rest
                            .get(i + 1)
                            .ok_or_else(|| "--objective requires text".to_owned())?;
                        objectives.push(val.clone());
                        i += 2;
                    }
                    "--phase" => {
                        let val = rest
                            .get(i + 1)
                            .ok_or_else(|| "--phase requires a phase title".to_owned())?;
                        phases.push(mission_scope::AuthorizedRoadmapPhase {
                            phase_id: mission_scope::slugify_phase_id(val),
                            title: val.clone(),
                            source_document: None,
                            status: mission_scope::RoadmapPhaseStatus::AuthorizedPending,
                            objectives: Vec::new(),
                        });
                        i += 2;
                    }
                    "--exclude" => {
                        let val = rest
                            .get(i + 1)
                            .ok_or_else(|| "--exclude requires text".to_owned())?;
                        exclusions.push(val.clone());
                        i += 2;
                    }
                    "--mission-id" => {
                        let val = rest
                            .get(i + 1)
                            .ok_or_else(|| "--mission-id requires a value".to_owned())?;
                        mission_id = Some(val.clone());
                        i += 2;
                    }
                    other if !other.starts_with('-') => {
                        roadmap_paths.push(other.to_owned());
                        i += 1;
                    }
                    flag => {
                        return Err(format!("unknown option `{flag}` for `scope authorize`"));
                    }
                }
            }
            if roadmap_paths.is_empty() && objectives.is_empty() && phases.is_empty() {
                let ws_root = prepared.auto.workspace_root();
                for candidate in &prepared.auto.settings().mission_scope.default_roadmap_paths {
                    if ws_root.join(candidate).is_file() {
                        roadmap_paths.push(candidate.clone());
                        break;
                    }
                }
            }
            let rec = prepared.auto.authorize_mission_scope(
                mission_id,
                policy,
                objectives,
                &roadmap_paths,
                phases,
                exclusions,
                Some(&prepared.advisor),
            )?;
            prepared.auto.sync_live_snapshot(
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
            );
            Ok(format!(
                "Authorized mission scope `{}` (rev {}, policy={}, {} phase(s), {} roadmap doc(s)).",
                rec.mission_id,
                rec.authorization_revision,
                rec.policy.title(),
                rec.approved_phases.len(),
                rec.roadmap_documents.len()
            ))
        }
        "decide" | "approve-action" | "approve-phase" | "approve-roadmap" | "reject" | "pause" => {
            let (decision, flag_slice): (mission_scope::ScopeDecisionOption, &[String]) = if sub
                == "decide"
            {
                let raw_dec = rest.first().map(String::as_str).ok_or_else(|| {
                        "Usage: scope decide <approve-action|approve-phase|approve-roadmap|reject|pause> [--request-id <id>] [--fingerprint <fp>] [--note <text>]".to_owned()
                    })?;
                let dec = mission_scope::ScopeDecisionOption::parse(raw_dec).ok_or_else(|| {
                        format!(
                            "unknown scope decision {raw_dec:?} (expected approve-action, approve-phase, approve-roadmap, reject, or pause)"
                        )
                    })?;
                (dec, &rest[1..])
            } else {
                (
                    mission_scope::ScopeDecisionOption::parse(sub)
                        .expect("matched known decision alias"),
                    rest,
                )
            };
            // R8-05: Both `scope decide` and direct aliases parse `--request-id`,
            // `--fingerprint`, and `--note` cleanly and route through the checked
            // atomic validator (never accepting empty flag values as wildcards!).
            let mut expected_request_id: Option<String> = None;
            let mut expected_fingerprint: Option<String> = None;
            let mut note_parts: Vec<String> = Vec::new();
            let mut i = 0usize;
            while i < flag_slice.len() {
                match flag_slice[i].as_str() {
                    "--request-id" => {
                        let val = flag_slice.get(i + 1).ok_or_else(|| {
                            "--request-id requires a non-empty request ID".to_owned()
                        })?;
                        expected_request_id = Some(val.clone());
                        i += 2;
                    }
                    "--fingerprint" => {
                        let val = flag_slice.get(i + 1).ok_or_else(|| {
                            "--fingerprint requires a non-empty fingerprint".to_owned()
                        })?;
                        expected_fingerprint = Some(val.clone());
                        i += 2;
                    }
                    "--note" => {
                        let val = flag_slice
                            .get(i + 1)
                            .ok_or_else(|| "--note requires text".to_owned())?;
                        note_parts.push(val.clone());
                        i += 2;
                    }
                    other => {
                        note_parts.push(other.to_owned());
                        i += 1;
                    }
                }
            }
            let note = note_parts.join(" ");
            let applied = prepared.auto.apply_user_scope_decision_checked(
                decision,
                expected_request_id.as_deref(),
                expected_fingerprint.as_deref(),
                &note,
                Some(&prepared.runtime),
                Some(&prepared.advisor),
                prepared.ralph.as_ref(),
            )?;
            Ok(applied.summary)
        }
        "policy" => {
            let raw = rest.first().map(String::as_str).ok_or_else(|| {
                "Usage: scope policy <strict-task-scope|approved-roadmap-progression|approved-roadmap-with-bounded-improvements|ask-before-material-expansion>".to_owned()
            })?;
            let pol = mission_scope::ScopeAutonomyPolicy::parse(raw)
                .ok_or_else(|| format!("unknown scope policy {raw:?}"))?;
            let rec = prepared
                .auto
                .set_mission_scope_policy(pol, Some(&prepared.advisor))?;
            prepared.auto.sync_live_snapshot(
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
            );
            Ok(format!(
                "Updated mission scope policy to `{}` (rev {}).",
                rec.policy.title(),
                rec.authorization_revision
            ))
        }
        other => Err(format!(
            "Unknown scope subcommand {other:?}. Use `status`, `authorize`, `decide`, `approve-action`, `approve-phase`, `approve-roadmap`, `reject`, `pause`, or `policy`."
        )),
    }
}

fn execute_git_subcommand(
    prepared: &runtime::PreparedSession,
    sub: &str,
    rest: &[String],
    cancel: Option<&agent::CancellationToken>,
) -> Result<String, String> {
    match sub {
        "status" => Ok(prepared.auto.git_status_report_cancellable(cancel)),
        "checkpoint" => {
            let mut allow_unverified = false;
            let mut msg_parts = Vec::new();
            for arg in rest {
                if arg == "--allow-unverified" {
                    allow_unverified = true;
                } else {
                    msg_parts.push(arg.as_str());
                }
            }
            let proposed = (!msg_parts.is_empty()).then(|| msg_parts.join(" "));
            let key = format!("manual-{}", now_millis());
            let outcome = prepared.auto.run_git_checkpoint_cancellable(
                git_auto::GitCheckpointTrigger::Manual,
                &key,
                proposed.as_deref(),
                &prepared.advisor,
                true,
                allow_unverified,
                cancel,
            );
            let text = outcome.summary();
            match outcome {
                git_auto::GitOperationOutcome::Committed { .. }
                | git_auto::GitOperationOutcome::SkippedNoChanges
                | git_auto::GitOperationOutcome::SkippedDuplicateCheckpoint { .. } => Ok(text),
                _ => Err(text),
            }
        }
        "publish" => {
            let dry_run = rest.iter().any(|a| a == "--dry-run");
            let outcome = prepared.auto.run_git_publish_cancellable(
                &prepared.advisor,
                true,
                dry_run,
                false,
                cancel,
            );
            let text = outcome.summary();
            match outcome {
                git_auto::GitOperationOutcome::Published { .. }
                | git_auto::GitOperationOutcome::ReconciledAlreadyPublished { .. }
                | git_auto::GitOperationOutcome::AlreadyPublished { .. } => Ok(text),
                _ => Err(text),
            }
        }
        "authorize" => {
            let mut remote = "origin".to_owned();
            let mut branch = String::new();
            let mut project_scope = false;
            let mut allow_ff = false;
            let mut allow_publish = true;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--remote" => {
                        i += 1;
                        remote = rest
                            .get(i)
                            .ok_or_else(|| "--remote requires a remote name".to_owned())?
                            .clone();
                    }
                    "--branch" => {
                        i += 1;
                        branch = rest
                            .get(i)
                            .ok_or_else(|| "--branch requires a destination branch".to_owned())?
                            .clone();
                    }
                    "--project" => project_scope = true,
                    "--allow-hardening-ff" => allow_ff = true,
                    "--local-only" => allow_publish = false,
                    other => {
                        return Err(format!("unknown git authorize argument {other:?}"));
                    }
                }
                i += 1;
            }
            let scope = if project_scope {
                advisor::Scope::Project
            } else {
                advisor::Scope::Global
            };
            prepared.auto.authorize_current_git_repo_cancellable(
                scope,
                &remote,
                &branch,
                allow_publish,
                allow_ff,
                cancel,
            )
        }
        "revoke" => {
            let scope = if rest.iter().any(|a| a == "--project") {
                advisor::Scope::Project
            } else {
                advisor::Scope::Global
            };
            prepared
                .auto
                .revoke_current_git_repo_cancellable(scope, cancel)
        }
        other => Err(format!(
            "unknown git subcommand {other:?}; use status|checkpoint|publish|authorize|revoke"
        )),
    }
}

fn parse_failover_role(raw: &str) -> Result<failover::FailoverRole, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "executor" | "exec" => Ok(failover::FailoverRole::Executor),
        "advisor" | "adv" => Ok(failover::FailoverRole::Advisor),
        "arbitrator" | "arb" => Ok(failover::FailoverRole::Arbitrator),
        "summarizer" | "sum" => Ok(failover::FailoverRole::Summarizer),
        "jev" | "decision" | "decision-engine" | "decision_engine" => {
            Ok(failover::FailoverRole::DecisionEngine)
        }
        other => Err(format!(
            "unknown failover role {other:?} (use executor|advisor|arbitrator|summarizer|jev)"
        )),
    }
}

fn parse_failure_class(raw: &str) -> Result<failover::ProviderFailureClass, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "exhaustion" | "subscription-exhausted" | "quota" => {
            Ok(failover::ProviderFailureClass::ConfirmedSubscriptionExhaustion)
        }
        "rate-limit" | "429" | "ratelimit" => {
            Ok(failover::ProviderFailureClass::TemporaryRateLimit)
        }
        "outage" | "503" | "down" => Ok(failover::ProviderFailureClass::ProviderServiceOutage),
        "auth" | "auth-expired" | "expired" => {
            Ok(failover::ProviderFailureClass::ExpiredAuthentication)
        }
        "revoked" => Ok(failover::ProviderFailureClass::RevokedAuthorization),
        "unsupported" | "unsupported-model" => Ok(failover::ProviderFailureClass::UnsupportedModel),
        "model-limit" => Ok(failover::ProviderFailureClass::ProviderModelLimit),
        "network" => Ok(failover::ProviderFailureClass::NetworkFailure),
        "budget" | "metered-budget" => {
            Ok(failover::ProviderFailureClass::MeteredApiBudgetExhaustion)
        }
        other => Err(format!(
            "unknown failure class {other:?} (use exhaustion|rate-limit|outage|auth-expired|revoked|unsupported|model-limit|network|budget)"
        )),
    }
}

fn format_failover_outcome(
    outcome: &failover::FailoverOutcome,
    catalog: &catalog::Catalog,
) -> String {
    let billing_label_for = |target: &auto_config::RoleTarget| -> String {
        let ov = catalog.auth_overview(&target.provider);
        let mech = target.auth.or(ov.active);
        match mech {
            Some(m) => {
                let b = advisor::billing(&target.provider, m, &ov.environment);
                match b.kind {
                    advisor::BillingKind::Subscription => "subscription-backed".to_owned(),
                    advisor::BillingKind::AgentSignIn => {
                        format!("{} (sign-in unverified)", b.label)
                    }
                    advisor::BillingKind::ApiUsage
                    | advisor::BillingKind::Gateway
                    | advisor::BillingKind::CloudAccount => "metered API".to_owned(),
                }
            }
            None => "unconfigured authentication".to_owned(),
        }
    };
    match outcome {
        failover::FailoverOutcome::Disabled => {
            "Failover is disabled by configuration (`failover.strategy = disabled`).".to_owned()
        }
        failover::FailoverOutcome::RetrySameProvider { wait_ms, reason } => format!(
            "Transient failure — retry same provider after {} ms without team switching ({reason}).",
            wait_ms
        ),
        failover::FailoverOutcome::DeferOptionalRole { role, reason } => format!(
            "Optional role `{}` deferred without arbitration/team switch: {reason}",
            role.as_str()
        ),
        failover::FailoverOutcome::ApplyTemporaryTeam { state, summary } => {
            let metered =
                !failover::target_is_subscription_or_agent(catalog, &state.effective_team.executor);
            let billing = billing_label_for(&state.effective_team.executor);
            format!(
                "Eligible temporary team ready (non-mutating preview): {summary}\n  configured profile: {}\n  effective team: {}\n  executor billing: {billing} (metered={metered})",
                state.original_profile,
                state.effective_team.summary(),
            )
        }
        failover::FailoverOutcome::RequestUserApproval { state, summary } => {
            let metered =
                !failover::target_is_subscription_or_agent(catalog, &state.effective_team.executor);
            let billing = billing_label_for(&state.effective_team.executor);
            format!(
                "Replacement team requires explicit user approval: {summary}\n  effective team: {}\n  executor billing: {billing} (metered={metered})",
                state.effective_team.summary(),
            )
        }
        failover::FailoverOutcome::PauseSafe {
            reason,
            diagnostics,
        } => {
            let mut out = format!("Safe pause (no eligible replacement team): {reason}");
            for d in diagnostics.iter().take(6) {
                out.push_str(&format!("\n  - {d}"));
            }
            out
        }
    }
}

fn execute_failover_subcommand(
    prepared: &runtime::PreparedSession,
    sub: &str,
    rest: &[String],
) -> Result<String, String> {
    let sync = || {
        prepared.sync_auto_runtime();
    };
    match sub {
        "status" => Ok(prepared.auto.failover_status_report()),
        "test" => {
            let role = parse_failover_role(rest.first().map(String::as_str).unwrap_or(""))?;
            let class = parse_failure_class(rest.get(1).map(String::as_str).unwrap_or(""))?;
            let outcome = prepared.auto.test_failover(role, class, &prepared.runtime);
            Ok(format_failover_outcome(&outcome, prepared.auto.catalog()))
        }
        "approve" => {
            let mut proposal_id: Option<String> = None;
            let mut i = 0usize;
            while i < rest.len() {
                let arg = rest[i].as_str();
                if let Some(val) = arg.strip_prefix("--proposal-id=") {
                    if !val.trim().is_empty() {
                        proposal_id = Some(val.trim().to_owned());
                    }
                    i += 1;
                } else if arg == "--proposal-id" {
                    let Some(val) = rest.get(i + 1) else {
                        return Err("`--proposal-id` requires a proposal ID value".to_owned());
                    };
                    if !val.trim().is_empty() {
                        proposal_id = Some(val.trim().to_owned());
                    }
                    i += 2;
                } else {
                    return Err(format!(
                        "unexpected argument {arg:?}; use `failover approve --proposal-id <id>`"
                    ));
                }
            }
            prepared.auto.approve_pending_failover(
                proposal_id.as_deref(),
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
                &sync,
            )
        }
        "restore" => {
            let decision = prepared.auto.restore_failover_team(
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
                &sync,
                true,
                true,
            );
            match decision {
                failover::RestorationDecision::NoActiveFailover => {
                    Ok("No temporary failover team is active; already running configured team.".to_owned())
                }
                failover::RestorationDecision::RestoreOriginalTeam {
                    original_profile,
                    original_team,
                } => Ok(format!(
                    "Restored original configured profile `{original_profile}` ({}).",
                    original_team.summary()
                )),
                failover::RestorationDecision::WaitForSafeBoundary => Err(
                    "Cannot restore mid-turn or during an active transaction; restoration queued for next safe checkpoint."
                        .to_owned(),
                ),
                failover::RestorationDecision::HoldAntiFlapping { remaining_ms } => Err(format!(
                    "Anti-flapping cooldown active ({} s remaining).",
                    (remaining_ms / 1000).max(1)
                )),
                failover::RestorationDecision::WaitForReset { remaining_ms } => Err(format!(
                    "Original provider reset window has not elapsed ({} s remaining).",
                    (remaining_ms / 1000).max(1)
                )),
                failover::RestorationDecision::OriginalStillUnavailable { reason } => {
                    Err(format!("Original provider is still unavailable: {reason}"))
                }
                failover::RestorationDecision::RetainManualPolicy => {
                    Ok("Retention policy is manual; original team retained.".to_owned())
                }
                failover::RestorationDecision::WaitForMilestone => {
                    Ok("Waiting for milestone completion before restoring original team.".to_owned())
                }
            }
        }
        other => Err(format!(
            "unknown failover subcommand {other:?}; use status|test|approve|restore"
        )),
    }
}

fn open_setup_wizard_in_session(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    rest: &str,
    default_edit: bool,
    fullscreen: bool,
) {
    if !fullscreen {
        append_view_message(
            view,
            MessageRole::Notice,
            "The interactive configuration wizard requires fullscreen mode. Run `goshcoder setup` in a terminal, or use `/config validate|export|import`, `/git`, and `/failover` in line mode.".to_owned(),
        );
        return;
    }
    let mut options = setup_wizard::WizardOptions {
        advanced: false,
        project_scope: false,
        edit_existing: default_edit,
    };
    for tok in rest.split_whitespace() {
        match tok {
            "--advanced" | "advanced" => options.advanced = true,
            "--project" | "project" => options.project_scope = true,
            "--edit" | "edit" => options.edit_existing = true,
            "--basic" | "basic" => options.advanced = false,
            _ => {}
        }
    }
    let agent_dir = prepared.auto.agent_dir().to_path_buf();
    let workspace = Some(prepared.auto.workspace_root().to_path_buf());
    let project_trusted = config::is_project_trusted(prepared.auto.workspace_root());
    // S02: Load the selected scope cleanly so editing Global never copies project overrides!
    let target_scope = if options.project_scope {
        advisor::Scope::Project
    } else {
        advisor::Scope::Global
    };
    // S02 + R44A-03: Capture BOTH target settings AND exact baseline store snapshot atomically
    // inside ONE `with_store` lock so the wizard's draft and expected prior bytes NEVER diverge!
    let (existing, store_snapshot) = prepared
        .auto
        .with_store(|store| (store.layer_settings(target_scope), store.clone()));
    let busy = app.streaming
        || view.turn_pending
        || view.advisor_job.is_some()
        || view.auto_job.is_some()
        || prepared.auto.state_snapshot().in_flight_tx.is_some();
    app.auto_panel = None;
    app.advisor_panel = None;
    app.setup_wizard = Some(
        setup_wizard::SetupWizard::new(
            prepared.auto.catalog_arc(),
            agent_dir,
            workspace,
            project_trusted,
            existing,
            options,
            busy,
            true,
        )
        .with_baseline_from_store(&store_snapshot),
    );
}

fn run_setup_wizard_action(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    action: setup_wizard::WizardAction,
) {
    match action {
        setup_wizard::WizardAction::Continue => {}
        setup_wizard::WizardAction::Close => {
            if let Some(mut wiz) = app.setup_wizard.take() {
                wiz.cancel_background_tasks();
            }
            view.activity = "Ready".to_owned();
        }
        setup_wizard::WizardAction::SaveRequested {
            scope,
            settings,
            diff,
            unknown_fields,
            expected_prior_raw,
            expected_companion_raw,
        } => {
            let sync = || {
                prepared.sync_auto_runtime();
            };
            let result = prepared
                .auto
                .stage_or_apply_config_update_with_unknown_and_baselines(
                    scope,
                    &settings,
                    &unknown_fields,
                    Some(expected_prior_raw),
                    expected_companion_raw,
                    &prepared.runtime,
                    &prepared.advisor,
                    prepared.ralph.as_ref(),
                    &sync,
                    &diff,
                );
            match result {
                Ok((applied_now, backup, msg)) => {
                    let (committed_g, committed_p) = prepared.auto.last_committed_layer_raws();
                    let bak_note = backup
                        .as_deref()
                        .map(|p| format!(" (backup: {})", p.display()))
                        .unwrap_or_default();
                    let full = format!("{msg}{bak_note}");
                    if let Some(wiz) = app.setup_wizard.as_mut() {
                        wiz.set_save_result_with_committed_raws(
                            Ok(full.clone()),
                            Some(committed_g),
                            Some(committed_p),
                        );
                    }
                    append_view_message(view, MessageRole::Notice, full);
                    view.activity = if applied_now {
                        "Configuration saved and activated".to_owned()
                    } else {
                        "Configuration saved (activation queued for next safe checkpoint)"
                            .to_owned()
                    };
                }
                Err(err) => {
                    if let Some(wiz) = app.setup_wizard.as_mut() {
                        wiz.set_save_result(Err(err.clone()));
                    }
                    append_view_message(view, MessageRole::Error, err);
                }
            }
        }
        setup_wizard::WizardAction::RollbackRequested { scope, backup_path } => {
            let sync = || {
                prepared.sync_auto_runtime();
            };
            match prepared.auto.stage_or_apply_config_rollback(
                scope,
                &backup_path,
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
                &sync,
            ) {
                Ok((applied_now, msg)) => {
                    let (committed_g, committed_p) = prepared.auto.last_committed_layer_raws();
                    let restored = auto_config::AutoStore::load_from_verified_layers(
                        prepared.auto.agent_dir(),
                        Some(prepared.auto.workspace_root()),
                        prepared
                            .auto
                            .with_store(auto_config::AutoStore::project_trusted),
                        committed_g.as_deref().map(str::as_bytes),
                        committed_p.as_deref().map(str::as_bytes),
                    )
                    .layer_settings(scope);
                    if let Some(wiz) = app.setup_wizard.as_mut() {
                        wiz.set_rollback_result_with_committed_raws(
                            Ok((restored, msg.clone())),
                            Some(committed_g),
                            Some(committed_p),
                        );
                    }
                    append_view_message(view, MessageRole::Notice, msg);
                    view.activity = if applied_now {
                        "Configuration rolled back and activated".to_owned()
                    } else {
                        "Configuration rollback saved (activation queued)".to_owned()
                    };
                }
                Err(err) => {
                    if let Some(wiz) = app.setup_wizard.as_mut() {
                        wiz.set_rollback_result(Err(err.clone()));
                    }
                    append_view_message(view, MessageRole::Error, err);
                }
            }
        }
    }
}

fn run_config_slash_command(
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    rest: &str,
) {
    let parts: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
    let sub = parts.first().map(String::as_str).unwrap_or("validate");
    let args = if parts.len() > 1 { &parts[1..] } else { &[] };
    match sub {
        "validate" => {
            let settings = prepared.auto.settings();
            let mut issues = Vec::new();
            // S04: Include any persisted layer load/parse errors as fatal validation errors.
            prepared.auto.with_store(|store| {
                for load_err in store.load_errors() {
                    issues.push(auto_config::ValidationIssue {
                        severity: auto_config::ValidationSeverity::Error,
                        path: "config".to_owned(),
                        message: load_err.clone(),
                    });
                }
            });
            issues.extend(auto_config::validate_settings(
                &settings,
                prepared.auto.catalog(),
            ));
            let errors = issues
                .iter()
                .filter(|i| i.severity == auto_config::ValidationSeverity::Error)
                .count();
            let mut out = format!(
                "Configuration validation (schema v{}, preset={}): {} error(s), {} warning(s)",
                settings.version,
                settings.preset.as_deref().unwrap_or("custom"),
                errors,
                issues.len().saturating_sub(errors)
            );
            for issue in &issues {
                out.push_str(&format!("\n  {issue}"));
            }
            append_view_message(
                view,
                if errors > 0 {
                    MessageRole::Error
                } else {
                    MessageRole::Command
                },
                out,
            );
        }
        "export" => {
            let path = args.first().cloned().unwrap_or_else(|| {
                prepared
                    .auto
                    .agent_dir()
                    .join("exports")
                    .join(format!("goshcoder-config-{}.json", now_millis()))
                    .display()
                    .to_string()
            });
            let settings = prepared.auto.settings();
            match presets::PortableConfigBundle::export_from(
                &settings,
                presets::PortableScope::Global,
                None,
            )
            // R11-01: Always route interactive export through the checked serializer!
            .and_then(|b| b.to_json_pretty()) {
                Ok(json) => {
                    let target = config::expand_tilde(&path);
                    if let Some(parent) = target.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    match std::fs::write(&target, json) {
                        Ok(()) => append_view_message(
                            view,
                            MessageRole::Notice,
                            format!(
                                "Exported secret-free portable configuration to {}",
                                target.display()
                            ),
                        ),
                        Err(e) => append_view_message(
                            view,
                            MessageRole::Error,
                            format!("write export failed: {e}"),
                        ),
                    }
                }
                Err(e) => append_view_message(view, MessageRole::Error, e),
            }
        }
        "import" => {
            let mut src: Option<&str> = None;
            let mut confirm = false;
            let mut scope = advisor::Scope::Global;
            for arg in args {
                match arg.as_str() {
                    "--yes" | "-y" => confirm = true,
                    "--project" => scope = advisor::Scope::Project,
                    "--global" => scope = advisor::Scope::Global,
                    other if !other.starts_with('-') && src.is_none() => src = Some(other),
                    _ => {}
                }
            }
            let Some(src) = src else {
                append_view_message(
                    view,
                    MessageRole::Command,
                    "Usage: /config import <path> [--global|--project] [--yes]".to_owned(),
                );
                return;
            };
            let trust_list = config::trusted_projects_path_in(prepared.auto.agent_dir());
            if scope == advisor::Scope::Project
                && !config::is_project_trusted_in(&trust_list, prepared.auto.workspace_root())
            {
                append_view_message(
                    view,
                    MessageRole::Error,
                    "Cannot import into project scope while workspace is untrusted; run `/trust` first."
                        .to_owned(),
                );
                return;
            }
            // S02 + R43A-04 + R45A-04 + R49A1-F07: Preview and apply against ONLY the requested
            // scope layer (starting from the approved Global baseline whenever the on-disk project
            // layer is quarantined so partial imports never adopt quarantined fields!) AND bind
            // commit CAS to BOTH exact target raw bytes AND companion global raw bytes.
            let proj_quarantined_for_import = scope == advisor::Scope::Project
                && prepared.auto.is_current_project_layer_quarantined();
            let (base_layer, expected_prior_raw, expected_companion_raw) =
                prepared.auto.with_store(|s| {
                    let comp = (scope == advisor::Scope::Project)
                        .then(|| s.loaded_layer_raw(advisor::Scope::Global).map(str::to_owned));
                    let preview_base = if proj_quarantined_for_import {
                        s.layer_settings(advisor::Scope::Global)
                    } else {
                        s.layer_settings(scope)
                    };
                    (
                        preview_base,
                        s.loaded_layer_raw(scope).map(str::to_owned),
                        comp,
                    )
                });
            match std::fs::read_to_string(config::expand_tilde(src)) {
                Ok(raw) => {
                    match presets::preview_import(&raw, &base_layer, prepared.auto.catalog()) {
                        Ok(preview) => {
                            if preview.has_errors() {
                                let errs: Vec<String> = preview
                                    .validation_issues
                                    .iter()
                                    .map(ToString::to_string)
                                    .collect();
                                append_view_message(
                                    view,
                                    MessageRole::Error,
                                    format!("Import blocked:\n  {}", errs.join("\n  ")),
                                );
                                return;
                            }
                            let scope_flag = match scope {
                                advisor::Scope::Global => "--global",
                                advisor::Scope::Project => "--project",
                            };
                            if !confirm {
                                let mut msg = format!(
                                    "Import preview [{}] ({} change(s)). Re-run `/config import {src} {scope_flag} --yes` to apply:\n  {}",
                                    scope_flag.trim_start_matches("--"),
                                    preview.diff.entries.len(),
                                    preview.diff.format_lines(20).join("\n  ")
                                );
                                if !preview.stripped_authorizations.is_empty() {
                                    msg.push_str(&format!(
                                        "\nStripped authorizations: {}",
                                        preview.stripped_authorizations.join("; ")
                                    ));
                                }
                                append_view_message(view, MessageRole::Command, msg);
                                return;
                            }
                            let sync = || {
                                prepared.sync_auto_runtime();
                            };
                            match prepared
                                .auto
                                .stage_or_apply_config_update_with_unknown_and_baselines(
                                    scope,
                                    &preview.candidate_settings,
                                    &preview.bundle.unknown_fields,
                                    Some(expected_prior_raw),
                                    expected_companion_raw,
                                    &prepared.runtime,
                                    &prepared.advisor,
                                    prepared.ralph.as_ref(),
                                    &sync,
                                    &preview.diff,
                                ) {
                                Ok((_, backup, msg)) => {
                                    let bak_note = backup
                                        .as_deref()
                                        .map(|p| format!(" (backup: {})", p.display()))
                                        .unwrap_or_default();
                                    append_view_message(
                                        view,
                                        MessageRole::Notice,
                                        format!("Imported configuration: {msg}{bak_note}"),
                                    );
                                }
                                Err(e) => append_view_message(view, MessageRole::Error, e),
                            }
                        }
                        Err(e) => append_view_message(view, MessageRole::Error, e),
                    }
                }
                Err(e) => append_view_message(
                    view,
                    MessageRole::Error,
                    format!("cannot read {src}: {e}"),
                ),
            }
        }
        "backups" => {
            let list = presets::list_config_backups(prepared.auto.agent_dir());
            if list.is_empty() {
                append_view_message(
                    view,
                    MessageRole::Command,
                    "No configuration backups found.".to_owned(),
                );
            } else {
                let lines: Vec<String> = list
                    .iter()
                    .map(|b| format!("  {} ({} bytes)", b.path.display(), b.size_bytes))
                    .collect();
                append_view_message(
                    view,
                    MessageRole::Command,
                    format!("Configuration backups:\n{}", lines.join("\n")),
                );
            }
        }
        "rollback" => {
            let mut path: Option<&str> = None;
            let mut confirm = false;
            let mut scope = advisor::Scope::Global;
            for arg in args {
                match arg.as_str() {
                    "--yes" | "-y" => confirm = true,
                    "--project" => scope = advisor::Scope::Project,
                    "--global" => scope = advisor::Scope::Global,
                    other if !other.starts_with('-') && path.is_none() => path = Some(other),
                    _ => {}
                }
            }
            let Some(path) = path else {
                append_view_message(
                    view,
                    MessageRole::Command,
                    "Usage: /config rollback <backup-path> [--global|--project] [--yes]".to_owned(),
                );
                return;
            };
            let expanded = config::expand_tilde(path);
            let scope_flag = match scope {
                advisor::Scope::Global => "--global",
                advisor::Scope::Project => "--project",
            };
            if !confirm {
                if scope == advisor::Scope::Project
                    && !prepared.auto.with_store(auto_config::AutoStore::project_trusted)
                {
                    append_view_message(
                        view,
                        MessageRole::Error,
                        "Rollback preview blocked: refusing to preview or restore project configuration backup in an untrusted workspace".to_owned(),
                    );
                    return;
                }
                let preview_res = prepared.auto.with_store(|store| {
                    presets::preview_config_backup_restore(
                        store,
                        Some(prepared.auto.workspace_root()),
                        scope,
                        &expanded,
                        prepared.auto.catalog(),
                    )
                });
                match preview_res {
                    Ok((_, _, diff)) => append_view_message(
                        view,
                        MessageRole::Command,
                        format!(
                            "Rollback preview [{}] ({} change(s)). Re-run `/config rollback {path} {scope_flag} --yes` to restore:\n  {}",
                            scope_flag.trim_start_matches("--"),
                            diff.entries.len(),
                            diff.format_lines(20).join("\n  ")
                        ),
                    ),
                    Err(err) => append_view_message(
                        view,
                        MessageRole::Error,
                        format!("Rollback preview blocked: {err}"),
                    ),
                }
                return;
            }
            let sync = || {
                prepared.sync_auto_runtime();
            };
            let res = prepared.auto.stage_or_apply_config_rollback(
                scope,
                &expanded,
                &prepared.runtime,
                &prepared.advisor,
                prepared.ralph.as_ref(),
                &sync,
            );
            match res {
                Ok((_, msg)) => append_view_message(view, MessageRole::Notice, msg),
                Err(e) => append_view_message(view, MessageRole::Error, e),
            }
        }
        "abort" => match prepared.auto.abort_pending_config_activation() {
            Ok(msg) => append_view_message(view, MessageRole::Notice, msg),
            Err(e) => append_view_message(view, MessageRole::Error, e),
        },
        _ => append_view_message(
            view,
            MessageRole::Command,
            "Usage: /config <validate|export [path]|import <path> [--global|--project] [--yes]|backups|rollback <path> [--global|--project] [--yes]|abort>"
                .to_owned(),
        ),
    }
}

fn run_git_slash_command(
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    rest: &str,
    fullscreen: bool,
) {
    let parts: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
    let sub = parts.first().map(String::as_str).unwrap_or("status");
    let args = if parts.len() > 1 {
        parts[1..].to_vec()
    } else {
        Vec::new()
    };
    // W07: Run ALL `/git` commands (including `authorize` and `revoke`, which inspect
    // the repository via Git subprocesses) off the fullscreen UI thread with cooperative
    // Esc cancellation so slow repositories or remote pushes NEVER freeze rendering!
    if fullscreen
        && matches!(
            sub,
            "checkpoint" | "publish" | "status" | "authorize" | "revoke"
        )
    {
        start_auto_job(
            view,
            prepared,
            AutoJobKind::GitSlash {
                sub: sub.to_owned(),
                args,
            },
        );
        return;
    }
    match execute_git_subcommand(prepared, sub, &args, None) {
        Ok(msg) => append_view_message(view, MessageRole::Command, msg),
        Err(err) => append_view_message(view, MessageRole::Error, err),
    }
}

fn run_failover_slash_command(
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    turn_sender: Sender<Result<(), String>>,
    rest: &str,
) {
    let parts: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
    let sub = parts.first().map(String::as_str).unwrap_or("status");
    let args = if parts.len() > 1 { &parts[1..] } else { &[] };
    match execute_failover_subcommand(prepared, sub, args) {
        Ok(msg) => {
            append_view_message(view, MessageRole::Command, msg);
            // N01: When `/failover approve` succeeds and stages a recovery continuation,
            // dispatch it immediately in the interactive TUI loop (acknowledging only on delivery!).
            if sub.eq_ignore_ascii_case("approve")
                && !view.turn_pending
                && let Some((did, prompt_text)) =
                    prepared.auto.peek_pending_dispatch_if_phase_matches()
            {
                if let Err(err) = prepared.sync_extensions() {
                    append_view_message(
                        view,
                        MessageRole::Error,
                        format!(
                            "Failover approved, but extension sync before continuation failed: {err}"
                        ),
                    );
                } else {
                    begin_interactive_message_with_dispatch(
                        view,
                        prepared.runtime.agent().clone(),
                        prepared.runtime.notice_sender(),
                        turn_sender,
                        llm::Message::User(llm::UserMessage::text(prompt_text, now_millis())),
                        "Resuming after approved provider failover",
                        Some((Arc::clone(prepared), did)),
                    );
                }
            }
        }
        Err(err) => append_view_message(view, MessageRole::Error, err),
    }
}

/// Splits slash-command arguments while preserving single- and double-quoted
/// multiword tokens and Windows backslash paths (R6-23, R7-24).
///
/// Only explicit quote/backslash escapes (`\"`, `\\`, and `\'` outside double quotes)
/// are unescaped; ordinary Windows path separators such as `"docs\My Roadmap.md"`
/// are preserved verbatim!
fn split_quoted_slash_args(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' {
                        chars.next();
                        cur.push(next);
                    } else {
                        cur.push('\\');
                    }
                } else {
                    cur.push('\\');
                }
            } else if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    if let Some(&next) = chars.peek()
                        && (next == '"' || next == '\'' || next == '\\')
                    {
                        chars.next();
                        cur.push(next);
                    } else {
                        cur.push('\\');
                    }
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                c => {
                    cur.push(c);
                    in_token = true;
                }
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quoted argument in slash command".to_owned());
    }
    if in_token {
        args.push(cur);
    }
    Ok(args)
}

fn run_scope_slash_command(
    view: &mut InteractiveView,
    prepared: &Arc<runtime::PreparedSession>,
    rest: &str,
) {
    let parts = match split_quoted_slash_args(rest) {
        Ok(p) => p,
        Err(err) => {
            append_view_message(view, MessageRole::Error, err);
            return;
        }
    };
    let sub = parts.first().map(String::as_str).unwrap_or("status");
    let args = if parts.len() > 1 { &parts[1..] } else { &[] };
    match execute_scope_subcommand(prepared, sub, args) {
        Ok(msg) => append_view_message(view, MessageRole::Command, msg),
        Err(err) => append_view_message(view, MessageRole::Error, err),
    }
}

fn btw_blocks_session_change(view: &mut InteractiveView) -> bool {
    if view.pending_btw_thread.is_none() {
        return false;
    }
    append_view_message(
        view,
        MessageRole::Error,
        "Wait for the BTW side answer, or press Esc to cancel it, before changing sessions.",
    );
    true
}

/// Handles independent, in-memory side discussions without adding their turns
/// to the main session transcript.
fn dispatch_btw_slash_command<'a>(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &'a runtime::PreparedSession,
    turn_sender: Sender<Result<(), String>>,
    rest: &str,
    fullscreen: bool,
) -> CommandDispatch<'a> {
    match btw::parse_command(rest, |id| prepared.btw.thread(id).is_ok()) {
        btw::Command::List => {
            append_view_message(view, MessageRole::Command, list_btw_threads(prepared));
        }
        btw::Command::Resume { thread, question } => {
            if btw_ready(app, view, prepared) {
                match prepared.btw.resume_thread(thread) {
                    Ok(_) => start_btw_question(
                        app,
                        view,
                        prepared,
                        turn_sender,
                        thread.to_owned(),
                        question.to_owned(),
                    ),
                    Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
                }
            }
        }
        btw::Command::Bring { thread, scope } => {
            bring_btw_context(app, view, prepared, thread, scope, fullscreen);
        }
        btw::Command::Settings(command) => dispatch_btw_settings(view, prepared, command),
        btw::Command::Question(question) => {
            if btw_ready(app, view, prepared) {
                let state = prepared.runtime.agent().state();
                let created = prepared.btw.create_thread(&state);
                start_btw_question(
                    app,
                    view,
                    prepared,
                    turn_sender,
                    created.thread.id,
                    question.to_owned(),
                );
            }
        }
    }
    CommandDispatch::Handled
}

/// Whether a side question may start: nothing else is running and a side
/// model is available. Says why not, along with any settings warnings.
fn btw_ready(app: &App, view: &mut InteractiveView, prepared: &runtime::PreparedSession) -> bool {
    let state = prepared.runtime.agent().state();
    if app.streaming || view.turn_pending || state.is_streaming {
        append_view_message(
            view,
            MessageRole::Error,
            "Wait for the active response before opening /btw.",
        );
        return false;
    }
    let selection = prepared.btw.resolve_selection(&state);
    for warning in selection.warnings {
        append_view_message(view, MessageRole::Notice, warning);
    }
    // pi-btw stops with "No available model for /btw" (btw.ts) rather than
    // creating a thread whose request cannot go anywhere.
    if !runtime::model_is_selected(&selection.model) {
        append_view_message(
            view,
            MessageRole::Error,
            "No available model for /btw. Choose one with /login or /model, or set a side model with /btw settings model <provider/model>.",
        );
        return false;
    }
    true
}

/// `/btw bring`: hands a thread's exchange to the main conversation.
fn bring_btw_context(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    thread: &str,
    scope: &str,
    fullscreen: bool,
) {
    let output = match btw::parse_bring_selection(scope)
        .map_err(|error| error.to_string())
        .and_then(|scope| {
            prepared
                .btw
                .bring_to_main(thread, scope)
                .map_err(|error| error.to_string())
        }) {
        Ok(output) => output,
        Err(error) => {
            append_view_message(view, MessageRole::Error, error);
            return;
        }
    };
    let what = format!(
        "{} from {} (about {} tokens)",
        plural(output.segments.len(), "message", "messages"),
        output.thread_id,
        output.estimated_tokens
    );
    if fullscreen {
        // "Bring to main" means into the main conversation: the context goes
        // into the composer to edit and send, as the original extension does.
        app.set_input(&output.text);
        append_view_message(
            view,
            MessageRole::Notice,
            format!(
                "Brought {what} into the editor. Edit it, then press Enter to send it to the main conversation."
            ),
        );
    } else {
        // Line mode has no editor to fill (each prompt reads a fresh line),
        // so the text is shown to copy rather than silently dropped.
        append_view_message(view, MessageRole::Command, output.text);
        append_view_message(
            view,
            MessageRole::Notice,
            format!(
                "Above: {what}. Paste it into your next prompt to send it to the main conversation."
            ),
        );
    }
}

fn list_btw_threads(prepared: &runtime::PreparedSession) -> String {
    // Threads are saved as session entries, so only an unrecorded session
    // loses them on exit.
    let storage = if prepared.runtime.recording() {
        "saved with this session"
    } else {
        "kept in memory only; this session is not recorded"
    };
    let mut lines = vec![
        format!("BTW side threads ({storage}):"),
        "  /btw <question>                           start a fresh side thread".to_owned(),
        "  /btw resume <id> <question>               continue one".to_owned(),
        "  /btw bring <id> [latest|all|from:N]       bring its exchange to the main conversation"
            .to_owned(),
        "  /btw settings [model|thinking <value>]    view or change the side model and thinking"
            .to_owned(),
    ];
    let threads = prepared.btw.list_threads();
    if threads.is_empty() {
        lines.push("No side threads yet.".to_owned());
    }
    for summary in threads {
        lines.push(format!(
            "  {}  {}  {}",
            summary.id,
            plural(summary.questions, "question", "questions"),
            summary.title
        ));
    }
    lines.join("\n")
}

/// `/btw settings`: shows or changes the side model and thinking level in
/// `pi-btw.json`. `main` restores pi-btw's "Same as main thread" choice by
/// removing the override.
fn dispatch_btw_settings(
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    command: btw::SettingsCommand<'_>,
) {
    let same_as_main = |value: &str| value.eq_ignore_ascii_case("main");
    let patch = match command {
        btw::SettingsCommand::Show => {
            let settings = prepared.btw.read_settings();
            if settings.kind == btw::SettingsKind::Invalid {
                append_view_message(view, MessageRole::Error, settings.reason);
                return;
            }
            let state = prepared.runtime.agent().state();
            let model = if settings.settings.model.is_empty() {
                format!(
                    "Same as main thread (currently {})",
                    model_label(&state.model)
                )
            } else {
                settings.settings.model.clone()
            };
            let thinking = if settings.settings.thinking_level.is_empty() {
                format!("Same as main thread (currently {})", state.thinking_level)
            } else {
                settings.settings.thinking_level.clone()
            };
            append_view_message(
                view,
                MessageRole::Command,
                format!(
                    "pi-btw settings ({})\n  model: {model}\n  thinking: {thinking}\nChange them with /btw settings model <provider/model|main> or /btw settings thinking <level|main>.",
                    prepared.btw.settings_path().display(),
                ),
            );
            return;
        }
        btw::SettingsCommand::Model(value) => btw::SettingsPatch {
            model: if same_as_main(value) {
                btw::SettingChange::Clear
            } else {
                btw::SettingChange::Set(value.to_owned())
            },
            ..btw::SettingsPatch::default()
        },
        btw::SettingsCommand::Thinking(value) => btw::SettingsPatch {
            thinking_level: if same_as_main(value) {
                btw::SettingChange::Clear
            } else {
                btw::SettingChange::Set(value.to_ascii_lowercase())
            },
            ..btw::SettingsPatch::default()
        },
    };
    match prepared.btw.update_settings(patch) {
        Ok(_) => {
            view.activity = "BTW settings saved".to_owned();
            append_view_message(view, MessageRole::Notice, "BTW settings saved.");
        }
        Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
    }
}

fn start_btw_question(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &runtime::PreparedSession,
    turn_sender: Sender<Result<(), String>>,
    thread_id: String,
    question: String,
) {
    if question.trim().is_empty() {
        append_view_message(view, MessageRole::Error, "a BTW question cannot be empty");
        return;
    }
    if app.streaming || view.turn_pending || prepared.runtime.agent().state().is_streaming {
        append_view_message(
            view,
            MessageRole::Error,
            "Wait for the active response before opening /btw.",
        );
        return;
    }
    let turns_before = match prepared.btw.thread(&thread_id) {
        Ok(thread) => thread.turns.len(),
        Err(error) => {
            append_view_message(view, MessageRole::Error, error.to_string());
            return;
        }
    };
    let queued = match prepared.btw.enqueue_prompt(&thread_id, question) {
        Ok(status) => status,
        Err(error) => {
            append_view_message(view, MessageRole::Error, error.to_string());
            return;
        }
    };
    if queued.running {
        append_view_message(
            view,
            MessageRole::Notice,
            format!("Queued side question for {}.", queued.thread_id),
        );
        return;
    }

    let side_runtime = prepared.btw.clone();
    let state = prepared.runtime.agent().state();
    let worker_thread_id = thread_id.clone();
    view.pending_btw_thread = Some(thread_id);
    view.pending_btw_turn_start = Some(turns_before);
    view.turn_pending = true;
    view.activity = "BTW side thread is answering".to_owned();
    view.activity_since = Some(Instant::now());
    thread::spawn(move || {
        let completion = TurnCompletion::new(turn_sender);
        let result = match side_runtime.run_next(&state, &worker_thread_id) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err("BTW side thread did not have a queued question".to_owned()),
            Err(error) => Err(error.to_string()),
        };
        completion.finish(result);
    });
}

/// Executes slash commands that can be served without leaving the fullscreen
/// Ratatui program. Commands with an unavailable integration report that fact
/// in the transcript rather than pretending they changed runtime state.
/// `/login [provider]`: adds an API key, or OpenRouter's sign-in, without
/// replacing any other stored credential. The prompts run in a child process
/// that owns the terminal, exactly as the previous interface did.
fn dispatch_login_command<'a>(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &'a runtime::PreparedSession,
    catalog: &'a catalog::Catalog,
    rest: &str,
    fullscreen: bool,
) -> CommandDispatch<'a> {
    if rest.is_empty() {
        if fullscreen {
            // Bare `/login` opens the provider picker; the argument palette
            // lists every provider with its login method.
            app.set_input("/login ");
            return CommandDispatch::Handled;
        }
        append_view_message(
            view,
            MessageRole::Command,
            format!(
                "Usage: /login <provider> [key]\nBrowser sign-in: {}\nAdd `key` to store an API key instead; other providers always prompt for one. A coding agent GoshCoder runs keeps its own sign-in. Existing credentials are preserved.",
                oauth::implemented_provider_ids().join(", ")
            ),
        );
        return CommandDispatch::Handled;
    }
    let fields = rest.split_whitespace().collect::<Vec<_>>();
    let (provider_id, use_key) = match fields.as_slice() {
        [provider_id] => (provider_id, false),
        [provider_id, "key" | "api-key" | "apikey"] => (provider_id, true),
        _ => {
            append_view_message(view, MessageRole::Error, "usage: /login <provider> [key]");
            return CommandDispatch::Handled;
        }
    };
    if catalog.provider(provider_id).is_none() {
        append_view_message(
            view,
            MessageRole::Error,
            provider_cli::unknown_provider_message(provider_id),
        );
        return CommandDispatch::Handled;
    }
    if let Some(setup) = gateway_setup_command(provider_id) {
        append_view_message(
            view,
            MessageRole::Command,
            format!(
                "{provider_id} is a gateway, not an API-key provider; run {setup} to configure it."
            ),
        );
        return CommandDispatch::Handled;
    }
    if let Some(provider) = catalog
        .provider(provider_id)
        .filter(|provider| provider.auth_kind == catalog::AuthKind::Agent)
    {
        append_view_message(
            view,
            MessageRole::Command,
            agent_login_message(catalog, &provider),
        );
        return CommandDispatch::Handled;
    }
    let provider_id = (*provider_id).to_owned();
    let oauth = login_flow_available(&provider_id) && !use_key;
    // A login GoshCoder cannot sign in to again is not replaced by a key in
    // passing; `goshcoder auth logout` gives it up on purpose.
    if !oauth
        && let Some(retired) = provider_cli::stored_login_to_remove_first(catalog, &provider_id)
    {
        append_view_message(view, MessageRole::Error, retired);
        return CommandDispatch::Handled;
    }
    if fullscreen {
        if view.login.is_some() {
            append_view_message(
                view,
                MessageRole::Error,
                "A login is already in progress; finish it or press Esc to cancel it.",
            );
            return CommandDispatch::Handled;
        }
        // The login runs inside the interface: notices in the transcript,
        // questions in the composer, nothing printed over the screen.
        let store = catalog::CredentialStore::default_file();
        if oauth {
            match tui_login::LoginFlow::start_oauth(&provider_id, store) {
                Ok(flow) => {
                    view.activity = format!("{provider_id} login");
                    view.activity_since = Some(Instant::now());
                    view.login = Some(flow);
                }
                Err(error) => append_view_message(view, MessageRole::Error, error),
            }
        } else {
            let flow = tui_login::LoginFlow::start_api_key(
                &provider_id,
                provider_cli::cloudflare_credential_fields(&provider_id),
                store,
            );
            // A subscription token in a variable is why the provider is not
            // configured; a key stored here is what replaces it.
            let retired = catalog
                .retired_login(&provider_id)
                .map(|retired| format!("{retired}\n"))
                .unwrap_or_default();
            append_view_message(
                view,
                MessageRole::Notice,
                format!(
                    "{retired}Paste the API key for {provider_id} and press Enter; Esc cancels. It is stored in {} (mode 0600) and not shown on screen.",
                    home_relative(&config::auth_path().display().to_string())
                ),
            );
            app.prompt = flow
                .api_key_question()
                .map(|(label, secret)| state::ComposerPrompt::text(label, secret));
            view.login = Some(flow);
        }
        return CommandDispatch::Handled;
    }
    let subcommand = if oauth { "login" } else { "set" };
    CommandDispatch::Suspended(Box::new(move || {
        run_self_subprocess(&["auth", subcommand, &provider_id])?;
        providers::clear_rate_limits(&provider_id);
        if let Some(bridge) = agents::bridge() {
            bridge.on_auth_changed(&provider_id);
        }
        prepared.sync_advisor();
        Ok(after_login_message(prepared, catalog, &provider_id))
    }))
}

/// The `/login` row of a coding agent on this computer: whose plan it is,
/// and that it is used through the agent itself.
fn agent_row(provider: &catalog::Provider) -> String {
    match provider.id.as_str() {
        crate::agents_acp::COPILOT_PROVIDER_ID => {
            "your GitHub Copilot plan, through GitHub Copilot CLI on this computer".to_owned()
        }
        crate::agents_acp::KIRO_PROVIDER_ID => {
            "your Kiro plan, through the Kiro CLI on this computer".to_owned()
        }
        crate::agents_acp::KIMI_PROVIDER_ID => {
            "your Kimi Code plan, through Kimi Code CLI on this computer".to_owned()
        }
        crate::agents_acp::VIBE_PROVIDER_ID => {
            "your Mistral plan, through Mistral Vibe on this computer".to_owned()
        }
        // OpenCode is signed in to whichever provider the user chose in it.
        crate::agents_acp::OPENCODE_PROVIDER_ID => {
            "whatever OpenCode is connected to, through OpenCode on this computer".to_owned()
        }
        crate::agents_acp::GROK_PROVIDER_ID => {
            "your SuperGrok or X Premium+ plan, through Grok Build on this computer".to_owned()
        }
        crate::agents_acp::DEVIN_PROVIDER_ID => {
            "your Devin plan, through the Devin CLI on this computer".to_owned()
        }
        _ => format!(
            "your {} plan, through the {} app on this computer",
            provider.name, provider.name
        ),
    }
}

/// What `/login` says for a provider that is a coding agent on this computer:
/// GoshCoder has nothing to sign in to. The agent keeps its own sign-in, and
/// its vendor's terms want it made in the agent itself.
fn agent_login_message(catalog: &catalog::Catalog, provider: &catalog::Provider) -> String {
    let name = &provider.name;
    let program = agents::program(&provider.id);
    let sign_in = agents::sign_in_command(&provider.id);
    let overview = catalog.auth_overview(&provider.id);
    let Some(mechanism) = overview.active else {
        return format!(
            "{name} is not installed, or `{program}` is not on PATH. Install it, run `{sign_in}` once in a terminal and sign in there, then choose one of its models with /model. GoshCoder runs {name} for you and shows its work here; it never sees that sign-in."
        );
    };
    let paid = advisor::billing(&provider.id, mechanism, &overview.environment);
    let key = if mechanism == catalog::AuthMechanism::Environment {
        format!(
            "\n{} is set, and {name} uses that in preference to its own sign-in: this work is charged there, not to the plan it is signed in to. Unset it to use the plan.",
            overview.environment.join(", ")
        )
    } else {
        String::new()
    };
    format!(
        "{name} is installed and GoshCoder can run it for you: choose one of its models with /model {}/. There is nothing to sign in to here. {name} keeps its own sign-in; if it is not signed in yet, run `{sign_in}` once in a terminal and sign in there.\nPaid by: {}.{key}\nWhat it may do is {name}'s own to decide: its permissions and sandbox apply, and when it asks before a step, the question appears here.",
        provider.id, paid.label
    )
}

/// The in-chat command that configures a gateway provider; `/login` would
/// only store a key that the gateway never reads.
fn gateway_setup_command(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "aperture" => Some("/aperture onboarding"),
        "omni" => Some("/omni setup"),
        _ => None,
    }
}

/// Puts a freshly authenticated provider to use. A session that has no model
/// yet switches to the provider's curated model straight away, so the first
/// login is the whole onboarding; a provider without a curated model is left
/// to the picker, which the event loop opens; an existing selection is left
/// alone.
fn after_login_message(
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    provider_id: &str,
) -> String {
    if !catalog.is_configured(provider_id).unwrap_or(false) {
        // A subscription token pasted as a key is stored and no more usable
        // for it: say that, not how to set a key.
        let hint = catalog.retired_login(provider_id).unwrap_or_else(|| {
            catalog
                .provider(provider_id)
                .map(|provider| provider_cli::provider_setup_hint(&provider))
                .unwrap_or_default()
        });
        return format!(
            "Stored a credential for {provider_id}, but the provider is still not usable: {hint}"
        );
    }
    if runtime::model_is_selected(&prepared.runtime.agent().state().model) {
        return "Use /model or ctrl+l to switch to one of its models.".to_owned();
    }
    let Some(reference) = runtime::curated_model_reference(catalog, &[provider_id.to_owned()])
    else {
        return format!("Pick one of the {provider_id} models to start.");
    };
    match runtime::set_model(&prepared.runtime, catalog, &reference) {
        Ok(model) => format!(
            "Model set to {}/{}. Use /model or ctrl+l to switch.",
            model.provider, model.id
        ),
        Err(error) => format!("{reference} could not be selected: {error}. Pick a model to start."),
    }
}

/// Whether GoshCoder has a sign-in of its own for the provider.
fn login_flow_available(provider_id: &str) -> bool {
    oauth::login_flow(provider_id).is_some()
}

/// `/omni [status|setup [url]|sync|models|test|dashboard|config|help]`. Setup prompts for a URL and key,
/// so it owns the terminal; the rest talk to the gateway off the UI thread.
fn dispatch_omni_command<'a>(
    view: &mut InteractiveView,
    catalog: &'a catalog::Catalog,
    rest: &str,
) -> CommandDispatch<'a> {
    let arguments = rest
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if let Err(error) = omniroute::CliCommand::parse(&arguments) {
        append_view_message(view, MessageRole::Error, error.to_string());
        return CommandDispatch::Handled;
    }
    if omni_cli::needs_terminal(&arguments) {
        return CommandDispatch::Suspended(Box::new(move || {
            // The arguments travel with it: `/omni setup <url>` skips the
            // URL prompt.
            let mut child_arguments = vec!["omni"];
            child_arguments.extend(arguments.iter().map(String::as_str));
            run_self_subprocess(&child_arguments)?;
            catalog.refresh_dynamic();
            Ok("OmniRoute setup finished; its models are available under /model. Use /omni status to verify the gateway.".to_owned())
        }));
    }
    let label = format!("/omni {rest}").trim_end().to_owned();
    let catalog = catalog.clone();
    start_background_command(view, &label, move || {
        let output = omni_cli::execute(&arguments).map_err(|error| error.to_string());
        catalog.refresh_dynamic();
        output
    });
    CommandDispatch::Handled
}

/// `/aperture [subcommand]`. Onboarding prompts through the terminal; every
/// other subcommand runs off the UI thread and the catalog re-reads the
/// gateway state once it finishes.
fn dispatch_aperture_command<'a>(
    view: &mut InteractiveView,
    catalog: &'a catalog::Catalog,
    rest: &str,
) -> CommandDispatch<'a> {
    let arguments = rest
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if aperture_cli::needs_terminal(&arguments) {
        return CommandDispatch::Suspended(Box::new(move || {
            let mut child_arguments = vec!["aperture"];
            child_arguments.extend(arguments.iter().map(String::as_str));
            run_self_subprocess(&child_arguments)?;
            catalog.refresh_dynamic();
            Ok("Aperture onboarding finished.".to_owned())
        }));
    }
    let label = format!("/aperture {rest}").trim_end().to_owned();
    let catalog = catalog.clone();
    start_background_command(view, &label, move || {
        let output = aperture_cli::execute(&arguments, false)
            .map(|text| in_chat_terms(&text))
            .map_err(|error| in_chat_terms(&error.to_string()));
        catalog.refresh_dynamic();
        output
    });
    CommandDispatch::Handled
}

/// The Aperture module's text names its shell commands; inside chat the
/// same command is a slash command away, so that is what it should say.
fn in_chat_terms(text: &str) -> String {
    text.replace("`goshcoder aperture ", "`/aperture ")
}

fn dispatch_runtime_slash_command<'a>(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &'a Arc<runtime::PreparedSession>,
    catalog: &'a catalog::Catalog,
    turn_sender: Sender<Result<(), String>>,
    input: &str,
    fullscreen: bool,
) -> CommandDispatch<'a> {
    let (command, rest) = input.split_once(' ').unwrap_or((input, ""));
    let rest = rest.trim();
    // pi's extension registers `/aperture:onboarding`-style commands as well
    // as the spaced form; both reach the same handler.
    let aperture_alias;
    let (command, rest) = match command.strip_prefix("/aperture:") {
        Some(subcommand) => {
            aperture_alias = format!("{subcommand} {rest}");
            ("/aperture", aperture_alias.trim())
        }
        None => (command, rest),
    };
    match command {
        "/exit" | "/quit" => {
            if let Some(thread) = view.pending_btw_thread.as_deref() {
                let _ = prepared.btw.cancel(thread);
            }
            CommandDispatch::Quit
        }
        "/help" | "/?" => {
            append_view_message(
                view,
                MessageRole::Command,
                "Slash commands:\n  /help                 Show this help\n  /model [ref]          Open the model picker, or switch to provider/model\n  /thinking [level]     List or choose reasoning effort\n  /tools                List active tools\n  /status, /session     Show live session information\n  /sidebar [compact|expanded|overlay|focus|status]\n                        Toggle or inspect the Engineering Team sidebar\n  /messages             Show transcript summary\n  /queue                Show queued steering/follow-up messages\n  /steer <text>         Guide an active response\n  /followup <text>      Queue the next turn\n  /clear, /new          Reset this transcript\n  /compact [focus]      Summarize older context and keep recent turns\n  /name <text>          Set the persisted session name\n  /sessions             List saved sessions\n  /resume <id>          Switch to a saved session\n  /tree, /fork, /label  Inspect or rewind saved-session branches\n  /clone                Duplicate the current saved session\n  /export [path]        Save this session as HTML (.md or .jsonl by extension)\n  /import <path>        Adopt a session file and switch to it\n  /share [confirm]      Upload this session as a secret GitHub gist\n  /prompt <action>      List, save, edit, remove, back up, or restore prompts\n  /reload               Reload local context, prompts, and skills\n  /trust [off|status]   Load this workspace's own SYSTEM.md, prompts and skills\n  /permissions [ask|full] [always]\n                        Whether a coding agent GoshCoder runs asks before a step, or is allowed everything (yolo)\n  /resources            Show loaded context, prompts, and skills\n  /mcp [reconnect [name]]\n                        Show your MCP servers and their tools, or start one or all of them again\n  /ralph <subcommand>   Manage Ralph loops\n  /advisor [command]    Set up and use a second model that reviews the work (/advisor help)\n  /auto [command]       Intelligent Auto Mode powered by Jev (/auto help)\n  /setup, /settings     Open the interactive 10-stage configuration wizard\n  /config <subcommand>  Validate, export, import, or roll back configurations\n  /git <subcommand>     Git automation status, checkpoint, publish, authorize, revoke\n  /failover <cmd>       Provider failover status, test, approve, or restore original team\n  /scope <cmd>          Inspect or authorize mission scope & roadmap progression\n  /planner              Toggle planning mode\n  /planner-review [URL] Review local changes or a GitHub PR\n  /planner-annotate <target>\n                        Annotate a file, folder, or URL\n  /planner-last         Annotate the latest assistant response\n  /login [provider]     Open the provider picker, or log in to one (keeps existing logins)\n  /omni [command]       Set up, sync, or inspect an OmniRoute gateway\n  /aperture [command]   Manage a Tailscale Aperture gateway\n  /btw <question>       Ask a side question without touching the transcript\n  /hotkeys              Show keyboard shortcuts\n  /exit                 Leave chat\n\nPictures: write @ before a picture's path (@shot.png, @\"my shot.png\") to send it with your message, or drag the file onto the terminal."
                    .to_owned(),
            );
            CommandDispatch::Handled
        }
        "/hotkeys" => {
            append_view_message(view, MessageRole::Command, hotkeys_text(fullscreen));
            CommandDispatch::Handled
        }
        "/advisor" => {
            // Credentials may have changed in another terminal.
            prepared.advisor.refresh_target();
            let outcome = advisor_ui::command(prepared, rest, fullscreen);
            finish_advisor_outcome(app, view, prepared, turn_sender, outcome)
        }
        "/auto" => {
            let outcome = auto_ui::dispatch_command(prepared, rest, fullscreen);
            finish_auto_outcome(app, view, prepared, outcome);
            CommandDispatch::Handled
        }
        "/mission" => {
            match mission_cli::slash(prepared, rest) {
                Ok(text) => append_view_message(view, MessageRole::Notice, text),
                Err(error) => append_view_message(view, MessageRole::Error, error),
            }
            CommandDispatch::Handled
        }
        "/setup" | "/settings" => {
            let default_edit = command == "/settings";
            open_setup_wizard_in_session(app, view, prepared, rest, default_edit, fullscreen);
            CommandDispatch::Handled
        }
        "/config" => {
            run_config_slash_command(view, prepared, rest);
            CommandDispatch::Handled
        }
        "/git" => {
            run_git_slash_command(view, prepared, rest, fullscreen);
            CommandDispatch::Handled
        }
        "/failover" => {
            run_failover_slash_command(view, prepared, turn_sender, rest);
            CommandDispatch::Handled
        }
        "/scope" => {
            run_scope_slash_command(view, prepared, rest);
            CommandDispatch::Handled
        }
        "/clear" | "/new" => {
            if btw_blocks_session_change(view) {
                return CommandDispatch::Handled;
            }
            match prepared.start_over_with_btw(|| {
                prepared
                    .runtime
                    .agent()
                    .reset_with_reason(if command == "/new" {
                        "new session"
                    } else {
                        "clear"
                    })
            }) {
                Ok(()) => {
                    // The old conversation's notices go with it, so the
                    // screen really is empty apart from this line.
                    reset_view_transcript(view, prepared);
                    app.scroll_to_bottom();
                    view.activity = "Ready".to_owned();
                    append_view_message(view, MessageRole::Notice, "Started a fresh conversation.");
                }
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/status" | "/session" => {
            append_view_message(
                view,
                MessageRole::Command,
                session_status(prepared, catalog, &view.activity),
            );
            CommandDispatch::Handled
        }
        "/sidebar" => {
            let sub = rest.trim().to_ascii_lowercase();
            if !fullscreen || sub == "status" {
                append_view_message(
                    view,
                    MessageRole::Command,
                    session_status(prepared, catalog, &view.activity),
                );
            } else {
                match sub.as_str() {
                    "" => {
                        if app.last_terminal_width.get() > 0 && app.last_terminal_width.get() < 96 {
                            app.toggle_sidebar_overlay();
                            append_view_message(
                                view,
                                MessageRole::Notice,
                                if app.sidebar_overlay {
                                    "Opened Engineering Team overlay (F4/Esc to close).".to_owned()
                                } else {
                                    "Closed Engineering Team overlay.".to_owned()
                                },
                            );
                        } else {
                            app.toggle_sidebar_mode();
                            let mode_name = match app.sidebar_mode {
                                state::SidebarMode::Compact => "Compact roster",
                                state::SidebarMode::Expanded => "Expanded details",
                            };
                            append_view_message(
                                view,
                                MessageRole::Notice,
                                format!("Sidebar mode: {mode_name} (F2 toggles, F3 focuses)."),
                            );
                        }
                    }
                    "compact" => {
                        app.sidebar_mode = state::SidebarMode::Compact;
                        app.sidebar_scroll = 0;
                        append_view_message(
                            view,
                            MessageRole::Notice,
                            "Sidebar mode: Compact roster.".to_owned(),
                        );
                    }
                    "expanded" | "details" | "detail" => {
                        app.sidebar_mode = state::SidebarMode::Expanded;
                        app.sidebar_scroll = 0;
                        append_view_message(
                            view,
                            MessageRole::Notice,
                            "Sidebar mode: Expanded details (F3 to scroll/fold roles).".to_owned(),
                        );
                    }
                    "overlay" | "team" => {
                        app.toggle_sidebar_overlay();
                        append_view_message(
                            view,
                            MessageRole::Notice,
                            if app.sidebar_overlay {
                                "Opened full Engineering Team overlay (Esc or F4 to close)."
                                    .to_owned()
                            } else {
                                "Closed Engineering Team overlay.".to_owned()
                            },
                        );
                    }
                    "focus" => {
                        app.toggle_sidebar_focus();
                        append_view_message(
                            view,
                            MessageRole::Notice,
                            if app.sidebar_focused {
                                "Sidebar focused (↑/↓ scroll, Enter folds, Esc returns to composer)."
                                    .to_owned()
                            } else {
                                "Returned focus to composer.".to_owned()
                            },
                        );
                    }
                    _ => {
                        append_view_message(
                            view,
                            MessageRole::Command,
                            "Usage: /sidebar [compact|expanded|overlay|focus|status]\nKeys: F2 / Alt+E toggles compact/expanded · F3 / Alt+S focuses sidebar · F4 / Alt+T opens full Team overlay."
                                .to_owned(),
                        );
                    }
                }
            }
            CommandDispatch::Handled
        }
        "/messages" => {
            let state = prepared.runtime.agent().state();
            let messages = &state.messages;
            let summary = messages
                .iter()
                .enumerate()
                .map(|(index, message)| {
                    format!(
                        "{:>3}  {:<10} {}",
                        index + 1,
                        message.role(),
                        message_line(message)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            append_view_message(
                view,
                MessageRole::Command,
                if summary.is_empty() {
                    "The transcript is empty.".to_owned()
                } else {
                    summary
                },
            );
            CommandDispatch::Handled
        }
        "/model" if rest.is_empty() => {
            let choices = configured_model_references(catalog);
            if choices.is_empty() {
                append_view_message(view, MessageRole::Command, NO_MODEL_PICKER_EMPTY);
                if fullscreen {
                    app.set_input("/login ");
                }
            } else if fullscreen {
                // Bare `/model` opens the picker, as it does in pi; the
                // argument palette lists every authenticated model.
                app.set_input("/model ");
            } else {
                append_view_message(
                    view,
                    MessageRole::Command,
                    format!("Available models:\n{}", choices.join("\n")),
                );
            }
            CommandDispatch::Handled
        }
        "/model" => {
            match runtime::set_model(&prepared.runtime, catalog, rest) {
                Ok(model) => {
                    view.activity = format!("Model set to {}/{}", model.provider, model.id);
                    append_view_message(
                        view,
                        MessageRole::Notice,
                        format!("Model set to {}/{}.", model.provider, model.id),
                    );
                }
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/thinking" if rest.is_empty() && fullscreen => {
            // Like `/model`, the bare command opens its picker.
            app.set_input("/thinking ");
            CommandDispatch::Handled
        }
        "/thinking" if rest.is_empty() => {
            let state = prepared.runtime.agent().state();
            let levels = stream::supported_thinking_levels(&state.model);
            append_view_message(
                view,
                MessageRole::Command,
                format!(
                    "Thinking levels for {}/{}:\n{}",
                    state.model.provider,
                    state.model.id,
                    levels.join("\n")
                ),
            );
            CommandDispatch::Handled
        }
        "/thinking" => {
            let state = prepared.runtime.agent().state();
            let levels = stream::supported_thinking_levels(&state.model);
            if levels.iter().any(|level| level == rest) {
                prepared.runtime.agent().set_thinking_level(rest);
                view.activity = format!("Thinking set to {rest}");
            } else {
                append_view_message(
                    view,
                    MessageRole::Error,
                    format!(
                        "{rest:?} is not supported by {}/{}; choose: {}",
                        state.model.provider,
                        state.model.id,
                        levels.join(", ")
                    ),
                );
            }
            CommandDispatch::Handled
        }
        "/tools" => {
            let tools = prepared.runtime.agent().state().tools;
            append_view_message(
                view,
                MessageRole::Command,
                if tools.is_empty() {
                    "No tools are active for this session.".to_owned()
                } else {
                    tools
                        .iter()
                        .map(|tool| format!("{} — {}", tool.name, tool.description))
                        .collect::<Vec<_>>()
                        .join("\n")
                },
            );
            CommandDispatch::Handled
        }
        "/queue" => {
            let queued = prepared
                .runtime
                .agent()
                .queued_messages()
                .iter()
                .filter_map(|message| match message {
                    llm::Message::User(user) => Some(user_message_text(user)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            append_view_message(view, MessageRole::Command, queue_report(&queued));
            CommandDispatch::Handled
        }
        "/steer" if rest.is_empty() => {
            append_view_message(view, MessageRole::Error, "usage: /steer <text>");
            CommandDispatch::Handled
        }
        // With nothing running there is nothing to steer or follow: the
        // text is simply the next prompt, instead of waiting in a queue
        // that the next prompt (or a compaction) would surprise.
        "/steer" | "/followup"
            if !rest.is_empty()
                && !app.streaming
                && !view.turn_pending
                && !prepared.runtime.agent().state().is_streaming =>
        {
            if !ready_for_prompt(app, view, prepared) {
                return CommandDispatch::Handled;
            }
            start_interactive_prompt(view, prepared, turn_sender, rest.to_owned(), Vec::new())
        }
        "/steer" => {
            // R9-01: Authorize streaming steering BEFORE queueing!
            let steer_cancel = agent::CancellationToken::default();
            if let Err(reason) =
                prepared
                    .auto
                    .authorize_final_executor_dispatch(rest, false, &steer_cancel)
            {
                append_view_message(
                    view,
                    MessageRole::Notice,
                    format!("Auto Mode paused (/steer blocked): {reason}"),
                );
                view.activity = "Paused".to_owned();
                return CommandDispatch::Handled;
            }
            prepared
                .runtime
                .agent()
                .steer(llm::Message::User(llm::UserMessage::text(
                    rest,
                    now_millis(),
                )));
            view.activity = "Steering response".to_owned();
            CommandDispatch::Handled
        }
        "/followup" if rest.is_empty() => {
            append_view_message(view, MessageRole::Error, "usage: /followup <text>");
            CommandDispatch::Handled
        }
        "/followup" => {
            // R9-01: Authorize queued follow-ups BEFORE queueing!
            let fu_cancel = agent::CancellationToken::default();
            if let Err(reason) = prepared
                .auto
                .authorize_final_executor_dispatch(rest, false, &fu_cancel)
            {
                append_view_message(
                    view,
                    MessageRole::Notice,
                    format!("Auto Mode paused (/followup blocked): {reason}"),
                );
                view.activity = "Paused".to_owned();
                return CommandDispatch::Handled;
            }
            prepared
                .runtime
                .agent()
                .follow_up(llm::Message::User(llm::UserMessage::text(
                    rest,
                    now_millis(),
                )));
            view.activity = "Follow-up queued".to_owned();
            CommandDispatch::Handled
        }
        "/name" if rest.is_empty() => {
            append_view_message(
                view,
                MessageRole::Command,
                prepared
                    .runtime
                    .name()
                    .unwrap_or_else(|| "This session has no name.".to_owned()),
            );
            CommandDispatch::Handled
        }
        "/name" => {
            match prepared.runtime.set_name(rest) {
                Ok(()) => view.activity = format!("Session named {rest:?}"),
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/tree" => {
            let points = prepared.runtime.branch_points();
            append_view_message(
                view,
                MessageRole::Command,
                if points.is_empty() {
                    "No session rewind points are available.".to_owned()
                } else {
                    render_session_tree(&points)
                },
            );
            CommandDispatch::Handled
        }
        "/fork" => {
            if btw_blocks_session_change(view) {
                return CommandDispatch::Handled;
            }
            match parse_branch_index(rest).and_then(|index| {
                prepared
                    .change_session_with_btw(|| prepared.runtime.fork_to(index))
                    .map_err(|error| error.to_string())
            }) {
                Ok(point) => {
                    reset_view_transcript(view, prepared);
                    app.scroll_to_bottom();
                    if point.on_path {
                        // pi hands the rewound message back for editing
                        // rather than leaving it as a turn without a reply.
                        if fullscreen {
                            app.set_input(&point.prompt);
                        }
                        view.activity = format!("Rewound to before {}", first_line(&point.text));
                        append_view_message(
                            view,
                            MessageRole::Notice,
                            if fullscreen {
                                "Rewound. The message is back in the editor: edit it and press Enter to take the conversation another way. /tree lists every branch."
                            } else {
                                "Rewound. Send the message again (or a new one) to take the conversation another way. /tree lists every branch."
                            },
                        );
                    } else {
                        view.activity =
                            format!("Back on the branch at {}", first_line(&point.text));
                        append_view_message(
                            view,
                            MessageRole::Notice,
                            format!("Returned to the branch at \"{}\".", first_line(&point.text)),
                        );
                    }
                }
                Err(error) => append_view_message(view, MessageRole::Error, error),
            }
            CommandDispatch::Handled
        }
        "/label" => {
            // `/label <point> <name>` names a rewind point; `/label <point>`
            // alone removes its name again.
            let (index, label) = rest
                .split_once(char::is_whitespace)
                .map_or((rest, ""), |(index, label)| (index, label.trim()));
            if index.is_empty() {
                append_view_message(
                    view,
                    MessageRole::Error,
                    "usage: /label <point> [name] (no name removes the label)",
                );
                return CommandDispatch::Handled;
            }
            match index
                .parse::<usize>()
                .map_err(|_| "branch point must be a positive number".to_owned())
                .and_then(|index| {
                    let result = if label.is_empty() {
                        prepared.runtime.clear_label(index)
                    } else {
                        prepared.runtime.label(index, label)
                    };
                    result.map_err(|error| error.to_string())
                }) {
                Ok(()) if label.is_empty() => view.activity = "Branch label removed".to_owned(),
                Ok(()) => view.activity = "Branch label saved".to_owned(),
                Err(error) => append_view_message(view, MessageRole::Error, error),
            }
            CommandDispatch::Handled
        }
        "/export" => dispatch_export_command(view, prepared, rest),
        "/import" => dispatch_import_command(app, view, prepared, rest),
        "/share" => dispatch_share_command(view, prepared, rest),
        "/clone" => {
            if btw_blocks_session_change(view) {
                return CommandDispatch::Handled;
            }
            match prepared.change_session_with_btw(|| prepared.runtime.clone_session()) {
                Ok(handle) => {
                    // The runtime reports "cloned as <id>" itself.
                    view.activity = format!("Cloned session {}", short_id(&handle.id));
                }
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/resources" => {
            let resources = prepared.resources();
            append_view_message(
                view,
                MessageRole::Command,
                resources.report(&prepared.resource_paths()).render(),
            );
            CommandDispatch::Handled
        }
        "/permissions" if rest.is_empty() && fullscreen => {
            // Like `/model`, the bare command opens its choices.
            app.set_input("/permissions ");
            CommandDispatch::Handled
        }
        "/permissions" => {
            let Some(bridge) = agents::bridge() else {
                append_view_message(
                    view,
                    MessageRole::Error,
                    "This session has no coding agents to set permissions for.",
                );
                return CommandDispatch::Handled;
            };
            let settings = config::agent_settings_path();
            let mut words = rest.split_whitespace();
            let (level, lasting) = (words.next().unwrap_or_default(), words.next());
            let lasting = match lasting {
                None | Some("session") => false,
                Some("always" | "saved") => true,
                Some(_) => {
                    append_view_message(view, MessageRole::Error, PERMISSIONS_USAGE);
                    return CommandDispatch::Handled;
                }
            };
            match level {
                "" | "status" => {}
                choice => match agents::Permissions::parse(choice) {
                    Some(permissions) => {
                        // Saved first: a setting that cannot be kept is not
                        // half applied.
                        if lasting
                            && let Err(error) = agents::save_permissions(&settings, permissions)
                        {
                            append_view_message(
                                view,
                                MessageRole::Error,
                                format!(
                                    "The setting could not be saved to {}: {error}",
                                    settings.display()
                                ),
                            );
                            return CommandDispatch::Handled;
                        }
                        bridge.set_permissions(permissions);
                    }
                    None => {
                        append_view_message(view, MessageRole::Error, PERMISSIONS_USAGE);
                        return CommandDispatch::Handled;
                    }
                },
            }
            view.activity = "Agent permissions".to_owned();
            let cur_model = prepared.runtime.agent().state().model;
            let planning = prepared
                .planner
                .as_ref()
                .is_some_and(|p| p.manager().state().phase == plannotator::Phase::Planning);
            let effective_perm = bridge.effective_coding_permissions(&cur_model.provider, planning);
            let mut perm_msg = agent_permissions_message(
                bridge.permissions(),
                agents::saved_permissions(&settings),
                agents::is_agent_api(&cur_model.api),
                prepared.config.enable_tools,
            );
            if effective_perm == agents::Permissions::ReadOnly
                && bridge.permissions() != agents::Permissions::ReadOnly
            {
                let reason = if bridge.is_audit_read_only() {
                    "Independent Audit read-only enforcement"
                } else {
                    "Planner read-only mode"
                };
                perm_msg.push_str(&format!(
                    "\nEffective now: read-only ({reason}); configured base permissions apply automatically once this phase ends."
                ));
            }
            append_view_message(view, MessageRole::Notice, perm_msg);
            CommandDispatch::Handled
        }
        "/trust" => {
            let (trusted, verb) = match rest {
                "" | "on" | "yes" => (true, "Trusted"),
                "off" | "no" | "revoke" => (false, "No longer trusting"),
                "status" => {
                    let paths = prepared.resource_paths();
                    let state = if paths.trust_project {
                        "is trusted: its SYSTEM.md, prompts, skills and MCP servers load"
                    } else {
                        "is not trusted: its SYSTEM.md, prompts, skills and MCP servers are not loaded"
                    };
                    append_view_message(
                        view,
                        MessageRole::Command,
                        format!("{} {state}.", paths.project_root().display()),
                    );
                    return CommandDispatch::Handled;
                }
                _ => {
                    append_view_message(view, MessageRole::Error, "usage: /trust [off|status]");
                    return CommandDispatch::Handled;
                }
            };
            match prepared.set_project_trust(trusted) {
                Ok(resources) => {
                    let paths = prepared.resource_paths();
                    view.activity = "Project trust updated".to_owned();
                    let servers = prepared
                        .mcp_trust_note()
                        .map(|note| format!(" {note}"))
                        .unwrap_or_default();
                    append_view_message(
                        view,
                        MessageRole::Notice,
                        format!(
                            "{verb} {}. Its own instructions apply to future turns.{servers}\n\n{}",
                            paths.project_root().display(),
                            resources.report(&paths).render()
                        ),
                    );
                }
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/mcp" => {
            let (action, name) = rest
                .split_once(char::is_whitespace)
                .map_or((rest, ""), |(action, name)| (action, name.trim()));
            match action {
                "" | "list" | "status" => {
                    append_view_message(view, MessageRole::Command, prepared.mcp_overview());
                }
                "reconnect" | "restart" => {
                    match prepared.mcp_reconnect((!name.is_empty()).then_some(name)) {
                        Ok(said) => {
                            view.activity = "MCP servers".to_owned();
                            append_view_message(view, MessageRole::Notice, said);
                        }
                        Err(error) => append_view_message(view, MessageRole::Error, error),
                    }
                }
                _ => {
                    append_view_message(view, MessageRole::Error, "usage: /mcp [reconnect [name]]")
                }
            }
            CommandDispatch::Handled
        }
        "/reload" => {
            match prepared.reload_resources() {
                Ok(resources) => {
                    view.activity = "Local resources reloaded".to_owned();
                    append_view_message(
                        view,
                        MessageRole::Notice,
                        format!(
                            "Reloaded local resources. They apply to future turns.\n\n{}",
                            resources.report(&prepared.resource_paths()).render()
                        ),
                    );
                }
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/sessions" => {
            match list_interactive_sessions(prepared) {
                Ok(output) => append_view_message(view, MessageRole::Command, output),
                Err(error) => append_view_message(view, MessageRole::Error, error),
            }
            CommandDispatch::Handled
        }
        "/resume" if rest.is_empty() && fullscreen => {
            // Like `/model`, the bare command opens its picker.
            app.set_input("/resume ");
            CommandDispatch::Handled
        }
        "/resume" if rest.is_empty() => {
            match list_interactive_sessions(prepared) {
                Ok(output) => append_view_message(
                    view,
                    MessageRole::Command,
                    format!("{output}\n/resume <id> switches to a listed session."),
                ),
                Err(error) => append_view_message(view, MessageRole::Error, error),
            }
            CommandDispatch::Handled
        }
        "/resume" => {
            if btw_blocks_session_change(view) {
                return CommandDispatch::Handled;
            }
            match prepared.change_session_with_btw(|| prepared.runtime.switch_to(rest)) {
                Ok(handle) => {
                    // The previous session's notices stay with it; the
                    // runtime's own "switched to" notice is the one
                    // line this needs.
                    reset_view_transcript(view, prepared);
                    app.scroll_to_bottom();
                    view.activity = format!("Resumed session {}", short_id(&handle.id));
                    if prepared.auto.should_auto_reconcile_on_startup() {
                        start_auto_job(view, prepared, AutoJobKind::StartupReconcile);
                    }
                }
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/btw" => dispatch_btw_slash_command(app, view, prepared, turn_sender, rest, fullscreen),
        "/prompt" | "/prompts" => dispatch_prompt_slash_command(view, prepared, rest, fullscreen),
        "/ralph" => dispatch_ralph_slash_command(app, view, prepared, turn_sender, rest),
        "/planner" | "/plannator" | "/plannotator" => {
            match prepared.toggle_planner() {
                Ok(phase) => view.activity = format!("Planner: {}", phase.as_str()),
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/planner-review" | "/plannotator-review" => {
            let Some(planner) = prepared.planner.as_ref() else {
                append_view_message(
                    view,
                    MessageRole::Error,
                    "Planner is unavailable in this session. Reopen chat with planner support enabled.",
                );
                return CommandDispatch::Handled;
            };
            let workspace = planner.workspace_root().to_path_buf();
            let target = rest.to_owned();
            start_planner_review(
                app,
                view,
                prepared,
                turn_sender,
                plannotator::ReviewKind::Code,
                "Loading code review",
                move || {
                    planner_runtime::load_diff_review(workspace, &target)
                        .map(|request| ("the code changes".to_owned(), request))
                },
            )
        }
        "/planner-annotate" | "/plannotator-annotate" => {
            if rest.is_empty() {
                append_view_message(
                    view,
                    MessageRole::Error,
                    "usage: /planner-annotate <target>",
                );
                return CommandDispatch::Handled;
            }
            let Some(planner) = prepared.planner.as_ref() else {
                append_view_message(
                    view,
                    MessageRole::Error,
                    "Planner is unavailable in this session. Reopen chat with planner support enabled.",
                );
                return CommandDispatch::Handled;
            };
            let workspace = planner.workspace_root().to_path_buf();
            let target = rest.to_owned();
            start_planner_review(
                app,
                view,
                prepared,
                turn_sender,
                plannotator::ReviewKind::Annotation,
                "Collecting annotation",
                move || {
                    let collector = plannotator::TextCollector::new(&workspace)
                        .map_err(|error| error.to_string())?;
                    let collected = collector
                        .collect(&target)
                        .map_err(|error| error.to_string())?;
                    let request = collected.review_request();
                    Ok((collected.feedback_subject, request))
                },
            )
        }
        "/planner-last" | "/plannotator-last" => {
            let messages = prepared.runtime.agent().state().messages;
            start_planner_review(
                app,
                view,
                prepared,
                turn_sender,
                plannotator::ReviewKind::Annotation,
                "Opening annotation",
                move || {
                    let collected = plannotator::collect_last_assistant_response(&messages)
                        .map_err(|error| error.to_string())?;
                    let request = collected.review_request();
                    Ok((collected.feedback_subject, request))
                },
            )
        }
        "/compact" => {
            if app.streaming || view.turn_pending || prepared.runtime.agent().state().is_streaming {
                append_view_message(
                    view,
                    MessageRole::Error,
                    "Wait for the current response before compacting.",
                );
                return CommandDispatch::Handled;
            }
            let agent = prepared.runtime.agent().clone();
            let instructions = rest.to_owned();
            view.turn_pending = true;
            view.activity = "Compacting context".to_owned();
            view.activity_since = Some(Instant::now());
            // A coding agent GoshCoder runs works from its own record of
            // the conversation: that is the context to compact, and it is
            // the agent that compacts it.
            // R49A2-F08: Capture `(model, session_id, generation)` atomically on the UI thread
            // BEFORE spawning the `/compact` worker so a subsequent `/resume B` can never compact
            // session B using session A's instructions!
            let (snap_state, origin_sid, origin_gen) = agent.state_with_identity();
            let model = snap_state.model;
            if agents::is_agent_api(&model.api) {
                let session = origin_sid;
                let notices = prepared.runtime.notice_sender();
                thread::spawn(move || {
                    let completion = TurnCompletion::new(turn_sender);
                    let since = agent.abort_count();
                    let result = match agents::bridge() {
                        Some(bridge) => {
                            bridge.compact(&model.provider, &session, &instructions, &|| {
                                agent.abort_count() != since
                            })
                        }
                        None => Err("No coding agent is set up in this session.".to_owned()),
                    };
                    completion.finish(result.map(|told| notices.push("compaction", told)));
                });
                return CommandDispatch::Handled;
            }
            thread::spawn(move || {
                let completion = TurnCompletion::new(turn_sender);
                let result =
                    compaction::compact_for_session(&agent, &origin_sid, origin_gen, &instructions)
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                completion.finish(result);
            });
            CommandDispatch::Handled
        }
        "/system" if rest.is_empty() => {
            append_view_message(
                view,
                MessageRole::Command,
                prepared.runtime.agent().state().system_prompt,
            );
            CommandDispatch::Handled
        }
        "/system" => {
            match prepared.set_base_system_prompt(rest) {
                Ok(()) => {
                    view.activity = "System prompt updated for this session".to_owned();
                    append_view_message(
                        view,
                        MessageRole::Notice,
                        "The new system prompt applies to future turns in this session.",
                    );
                }
                Err(error) => append_view_message(view, MessageRole::Error, error.to_string()),
            }
            CommandDispatch::Handled
        }
        "/login" => dispatch_login_command(app, view, prepared, catalog, rest, fullscreen),
        "/omni" => dispatch_omni_command(view, catalog, rest),
        "/aperture" => dispatch_aperture_command(view, catalog, rest),
        _ if command.starts_with('/') => {
            append_view_message(
                view,
                MessageRole::Error,
                format!("unknown command {command}; /help lists the available commands"),
            );
            CommandDispatch::Handled
        }
        _ => CommandDispatch::NotCommand,
    }
}

/// Handles `/prompt` and its compatibility alias without writing directly to
/// the terminal. This keeps prompt management usable in both line mode and
/// the Ratatui alternate screen.
fn dispatch_prompt_slash_command<'a>(
    view: &mut InteractiveView,
    prepared: &'a runtime::PreparedSession,
    rest: &str,
    fullscreen: bool,
) -> CommandDispatch<'a> {
    match prompt_slash_command(prepared, rest, fullscreen) {
        Ok(PromptOutcome::Text(output)) if !output.is_empty() => {
            append_view_message(view, MessageRole::Command, output);
        }
        Ok(PromptOutcome::Text(_)) => {}
        Ok(PromptOutcome::Suspend(run)) => return CommandDispatch::Suspended(run),
        Err(error) => append_view_message(view, MessageRole::Error, error),
    }
    CommandDispatch::Handled
}

/// What a `/prompt` action produced: text to show, or an editor session the
/// fullscreen interface must hand the terminal to first.
enum PromptOutcome<'a> {
    Text(String),
    Suspend(SuspendedCommand<'a>),
}

fn prompt_slash_command<'a>(
    prepared: &'a runtime::PreparedSession,
    rest: &str,
    fullscreen: bool,
) -> Result<PromptOutcome<'a>, String> {
    let (action, argument) = split_prompt_action(rest);
    let text = match action {
        "" | "list" => prompt_list(prepared),
        "save" => prompt_save(prepared, argument),
        "rm" | "remove" | "delete" => prompt_remove(prepared, argument),
        "edit" => return prompt_edit(prepared, argument, fullscreen),
        "backup" => prompt_backup(prepared, argument),
        "restore" => prompt_restore(prepared, argument),
        action => Err(format!(
            "unknown /prompt action {action:?}; use list, save, edit, rm, backup or restore"
        )),
    }?;
    Ok(PromptOutcome::Text(text))
}

fn split_prompt_action(input: &str) -> (&str, &str) {
    let input = input.trim();
    let Some(index) = input.find(char::is_whitespace) else {
        return (input, "");
    };
    (&input[..index], input[index..].trim())
}

fn prompt_list(prepared: &runtime::PreparedSession) -> Result<String, String> {
    let resources = prepared.resources();
    if resources.templates.is_empty() {
        return Ok(
            "no saved prompts; /prompt save <name> stores the last thing you asked".to_owned(),
        );
    }
    Ok(resources
        .templates
        .iter()
        .map(|template| {
            let description = if template.description.is_empty() {
                String::new()
            } else {
                format!("  {}", template.description)
            };
            // Two spaces, not four: four mark a line to stand out (a
            // sign-in URL), which a template's path is not.
            format!(
                "/{}{}\n  {}",
                template.name,
                description,
                template.path.display()
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn prompt_save(prepared: &runtime::PreparedSession, argument: &str) -> Result<String, String> {
    let (first, after_first) = split_prompt_action(argument);
    let (scope, name_and_body) = match first {
        "--project" | "-project" => (resources::PromptScope::Workspace, after_first),
        _ => (resources::PromptScope::User, argument.trim()),
    };
    let (name, inline) = split_prompt_action(name_and_body);
    if name.is_empty() {
        return Err("/prompt save needs a name, e.g. /prompt save review".to_owned());
    }

    let captured = inline.trim().is_empty();
    let body = if captured {
        last_user_prompt(&prepared.runtime.agent().state().messages).ok_or_else(|| {
            "there is no previous message to save; pass the text after the name".to_owned()
        })?
    } else {
        inline.to_owned()
    };
    let resources = prepared.resources();
    let save = resources::save_template(
        &prepared.resource_paths(),
        name,
        &body,
        resources::SaveTemplateOptions {
            scope,
            reserved_names: reserved_prompt_names(&resources),
            literal: captured,
            ..resources::SaveTemplateOptions::default()
        },
    )
    .map_err(|error| match error {
        resources::ResourceError::TemplateExists { .. } => {
            format!("{error}; /prompt rm {name} first if you meant to replace it")
        }
        _ => error.to_string(),
    })?;
    prepared
        .reload_templates()
        .map_err(|error| format!("saved /{name}, but could not reload prompts: {error}"))?;

    let mut lines = vec![format!("saved /{name} to {}", save.path.display())];
    if captured && resources::has_placeholders(&body) {
        lines.push(
            "the captured text contains $ placeholders; they were escaped so it expands exactly as written"
                .to_owned(),
        );
    }
    if let Some(shadowed_by) = save.shadowed_by {
        lines.push(format!(
            "note: /{name} already resolves to {}, which takes precedence",
            shadowed_by.display()
        ));
    }
    Ok(lines.join("\n"))
}

fn prompt_remove(prepared: &runtime::PreparedSession, argument: &str) -> Result<String, String> {
    let (name, scope) = parse_prompt_scope(argument);
    if name.is_empty() {
        return Err("/prompt rm needs a name".to_owned());
    }
    let removed = resources::remove_template(&prepared.resource_paths(), &name, scope)
        .map_err(|error| error.to_string())?;
    prepared.reload_templates().map_err(|error| {
        format!(
            "removed {}, but could not reload prompts: {error}",
            removed.path.display()
        )
    })?;
    let mut message = format!("removed {}", removed.path.display());
    if removed.removed_symbolic_link {
        message.push_str("\nnote: removed the symbolic link itself, not its target");
    }
    Ok(message)
}

fn prompt_edit<'a>(
    prepared: &'a runtime::PreparedSession,
    argument: &str,
    fullscreen: bool,
) -> Result<PromptOutcome<'a>, String> {
    let (name, _) = parse_prompt_scope(argument);
    if name.is_empty() {
        return Err("/prompt edit needs a name".to_owned());
    }
    let resources = prepared.resources();
    let template = resources
        .find_template(&name)
        .ok_or_else(|| format!("no prompt named {name:?}; /prompt list shows what is saved"))?;
    let path = template.path.clone();
    let editor = ["VISUAL", "EDITOR"].iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    });
    let Some(editor) = editor else {
        return Ok(PromptOutcome::Text(format!(
            "set $EDITOR to edit in place; the file is {}",
            path.display()
        )));
    };
    let mut fields = editor.split_whitespace().map(str::to_owned);
    let program = fields
        .next()
        .ok_or_else(|| "$EDITOR does not contain an executable".to_owned())?;
    let arguments = fields.collect::<Vec<_>>();
    let run = move || -> Result<String, String> {
        let status = std::process::Command::new(&program)
            .args(&arguments)
            .arg(&path)
            .status()
            .map_err(|error| format!("run {editor}: {error}"))?;
        if !status.success() {
            return Err(format!("run {editor}: exited with {status}"));
        }
        prepared
            .reload_templates()
            .map_err(|error| format!("edited /{name}, but could not reload prompts: {error}"))?;
        Ok(format!("reloaded /{name}"))
    };
    if fullscreen {
        // The editor needs the real terminal; the event loop steps aside.
        Ok(PromptOutcome::Suspend(Box::new(run)))
    } else {
        run().map(PromptOutcome::Text)
    }
}

fn prompt_backup(prepared: &runtime::PreparedSession, argument: &str) -> Result<String, String> {
    let output = (!argument.trim().is_empty()).then(|| std::path::Path::new(argument.trim()));
    let (path, warnings) = prompts::backup_at(&prepared.resource_paths(), output)
        .map_err(|error| error.to_string())?;
    let mut lines = warnings
        .into_iter()
        .map(|warning| format!("warning: {warning}"))
        .collect::<Vec<_>>();
    lines.push(format!("backed up prompts to {}", path.display()));
    Ok(lines.join("\n"))
}

fn prompt_restore(prepared: &runtime::PreparedSession, argument: &str) -> Result<String, String> {
    let (archive_path, flags) = split_prompt_action(argument);
    if archive_path.is_empty() {
        return Err("/prompt restore needs an archive path".to_owned());
    }
    let options = resources::RestoreOptions {
        overwrite: flags
            .split_whitespace()
            .any(|flag| matches!(flag, "--overwrite" | "-overwrite")),
        dry_run: flags
            .split_whitespace()
            .any(|flag| matches!(flag, "--dry-run" | "-dry-run")),
        reserved_names: reserved_prompt_names(&prepared.resources()),
        ..resources::RestoreOptions::default()
    };
    let (archive, outcomes) = prompts::restore_at(
        &prepared.resource_paths(),
        std::path::Path::new(archive_path),
        &options,
    )
    .map_err(|error| error.to_string())?;
    prepared
        .reload_templates()
        .map_err(|error| format!("restored prompts, but could not reload them: {error}"))?;

    let mut lines = archive
        .warnings
        .into_iter()
        .map(|warning| format!("warning: {warning}"))
        .collect::<Vec<_>>();
    if !archive.manifest.tool.is_empty() && archive.manifest.tool != "goshcoder" {
        lines.push(format!(
            "note: this archive was written by {}",
            archive.manifest.tool
        ));
    }
    lines.extend(prompts::describe_restore(&outcomes));
    Ok(lines.join("\n"))
}

fn parse_prompt_scope(argument: &str) -> (String, resources::PromptScope) {
    let mut scope = resources::PromptScope::User;
    let mut name = String::new();
    for field in argument.split_whitespace() {
        match field {
            "--project" | "-project" => scope = resources::PromptScope::Workspace,
            "--user" | "-user" => scope = resources::PromptScope::User,
            _ if name.is_empty() => name = field.to_owned(),
            _ => {}
        }
    }
    (name, scope)
}

fn reserved_prompt_names(resources: &resources::ResourceSet) -> Vec<String> {
    let mut names = resources::RESERVED_COMMAND_NAMES
        .iter()
        .copied()
        .chain(["aperture:onboarding", "aperture:settings"])
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    names.extend(
        resources
            .skills
            .iter()
            .map(|skill| format!("skill:{}", skill.name)),
    );
    names.into_iter().collect()
}

/// Whether `input` invokes one of chat's own slash commands. These are
/// dispatched before prompt templates and skills are expanded, as pi does,
/// so a repository's prompt files cannot change what a built-in does.
fn is_builtin_command(input: &str) -> bool {
    input
        .split_whitespace()
        .next()
        .and_then(|command| command.strip_prefix('/'))
        .is_some_and(|name| {
            !name.starts_with("skill:") && resources::is_reserved_command_name(name)
        })
}

fn last_user_prompt(messages: &[llm::Message]) -> Option<String> {
    messages.iter().rev().find_map(|message| {
        let llm::Message::User(user) = message else {
            return None;
        };
        let text = user_message_text(user).trim().to_owned();
        (!text.is_empty() && advisor::gate_message(&text).is_none()).then_some(text)
    })
}

/// The session store and workspace the chat commands resolve sessions in.
fn interactive_session_store(
    prepared: &runtime::PreparedSession,
) -> Result<(sessionlog::Store, std::path::PathBuf), String> {
    let cwd =
        runtime::absolute_workdir(&prepared.config.workdir).map_err(|error| error.to_string())?;
    let store = sessionlog::Store::new(
        prepared
            .config
            .sessions_dir
            .clone()
            .unwrap_or_else(config::sessions_dir),
    );
    Ok((store, cwd))
}

/// The saved session behind this chat, or why there is none to export.
fn current_session_info(
    prepared: &runtime::PreparedSession,
) -> Result<
    (
        sessionlog::Store,
        std::path::PathBuf,
        sessionlog::SessionInfo,
    ),
    String,
> {
    let Some(path) = prepared.runtime.path() else {
        return Err(
            "Nothing to export: this session is not being saved (chat started with -no-session)."
                .to_owned(),
        );
    };
    let (store, cwd) = interactive_session_store(prepared)?;
    let info = store
        .resolve(&cwd, &path.to_string_lossy())
        .map_err(|error| error.to_string())?;
    Ok((store, cwd, info))
}

/// `/export [path]`: `.jsonl` keeps the lossless log, `.md` writes Markdown,
/// anything else writes the self-contained HTML page. Without a path the page
/// goes to `<agent dir>/exports/` rather than into the workspace as pi's
/// `/export` does (see `sessions::default_export_directory`).
fn dispatch_export_command<'a>(
    view: &mut InteractiveView,
    prepared: &'a runtime::PreparedSession,
    rest: &str,
) -> CommandDispatch<'a> {
    let outcome = current_session_info(prepared).and_then(|(store, cwd, info)| {
        let destination = if rest.trim().is_empty() {
            sessions::default_export_directory(&config::agent_dir())
                .map_err(|error| format!("create the exports directory: {error}"))?
                .join(sessions::default_export_name(
                    &info,
                    sessions::ExportFormat::Html,
                ))
        } else {
            let requested = config::expand_tilde(rest.trim());
            if requested.is_absolute() {
                requested
            } else {
                cwd.join(requested)
            }
        };
        let format = sessions::ExportFormat::for_destination(&destination);
        sessions::export_to_file(&store, &info, format, &destination)
            .map(|()| destination)
            .map_err(|error| error.to_string())
    });
    match outcome {
        Ok(destination) => {
            view.activity = "Session exported".to_owned();
            append_view_message(
                view,
                MessageRole::Notice,
                format!("Session exported to: {}", destination.display()),
            );
        }
        Err(error) => append_view_message(view, MessageRole::Error, error),
    }
    CommandDispatch::Handled
}

/// `/import <path.jsonl>`: adopts a session file into the store and switches
/// to the copy, leaving the current session on disk to resume later.
fn dispatch_import_command<'a>(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &'a runtime::PreparedSession,
    rest: &str,
) -> CommandDispatch<'a> {
    let source = rest.trim();
    if source.is_empty() {
        append_view_message(view, MessageRole::Error, "usage: /import <path.jsonl>");
        return CommandDispatch::Handled;
    }
    if btw_blocks_session_change(view) {
        return CommandDispatch::Handled;
    }
    let outcome = interactive_session_store(prepared).and_then(|(store, cwd)| {
        let requested = config::expand_tilde(source);
        let requested = if requested.is_absolute() {
            requested
        } else {
            cwd.join(requested)
        };
        let info = store
            .resolve(&cwd, &requested.to_string_lossy())
            .map_err(|error| format!("read {source}: {error}"))?;
        let mut writer = store
            .fork(&info, None, &cwd)
            .map_err(|error| error.to_string())?;
        let id = writer.id().to_owned();
        writer.close().map_err(|error| error.to_string())?;
        prepared
            .change_session_with_btw(|| prepared.runtime.switch_to(&id))
            .map_err(|error| {
                format!(
                    "imported as {} but could not switch: {error}",
                    short_id(&id)
                )
            })
    });
    match outcome {
        Ok(handle) => {
            reset_view_transcript(view, prepared);
            app.scroll_to_bottom();
            view.activity = format!("Imported session {}", short_id(&handle.id));
            append_view_message(
                view,
                MessageRole::Notice,
                format!(
                    "Session imported from {source} as {} and switched to it.",
                    short_id(&handle.id)
                ),
            );
        }
        Err(error) => append_view_message(view, MessageRole::Error, error),
    }
    CommandDispatch::Handled
}

/// `/share`: explains what would leave the machine; `/share confirm` uploads
/// the HTML export as a secret gist through `gh`, off the UI thread.
fn dispatch_share_command<'a>(
    view: &mut InteractiveView,
    prepared: &'a runtime::PreparedSession,
    rest: &str,
) -> CommandDispatch<'a> {
    let (store, _cwd, info) = match current_session_info(prepared) {
        Ok(found) => found,
        Err(error) => {
            append_view_message(view, MessageRole::Error, error.replace("export", "share"));
            return CommandDispatch::Handled;
        }
    };
    if let Some(refusal) = sessions::share_refusal(&info) {
        append_view_message(view, MessageRole::Error, refusal);
        return CommandDispatch::Handled;
    }
    match rest.trim().to_ascii_lowercase().as_str() {
        "" => append_view_message(
            view,
            MessageRole::Notice,
            format!(
                "{}\nType /share confirm to upload.",
                sessions::share_warning(&info)
            ),
        ),
        "confirm" | "yes" => {
            start_background_command(view, "/share", move || {
                sessions::share_session(&store, &info)
                    .map(|outcome| outcome.render())
                    .map_err(|error| error.to_string())
            });
        }
        _ => append_view_message(view, MessageRole::Error, "usage: /share [confirm]"),
    }
    CommandDispatch::Handled
}

fn list_interactive_sessions(prepared: &runtime::PreparedSession) -> Result<String, String> {
    let cwd =
        runtime::absolute_workdir(&prepared.config.workdir).map_err(|error| error.to_string())?;
    let store = sessionlog::Store::new(
        prepared
            .config
            .sessions_dir
            .clone()
            .unwrap_or_else(config::sessions_dir),
    );
    let sessions = session_picker::list_sessions_for_picker(&store, &cwd)
        .map_err(|error| error.to_string())?;
    Ok(render_interactive_session_list(
        &sessions,
        prepared.runtime.id().as_deref(),
    ))
}

/// The `/resume ` palette: this workspace's other saved sessions, newest
/// first, so a session can be picked instead of its id remembered.
fn resume_choices(prepared: &runtime::PreparedSession) -> Vec<state::Suggestion> {
    let Ok(cwd) = runtime::absolute_workdir(&prepared.config.workdir) else {
        return Vec::new();
    };
    let store = sessionlog::Store::new(
        prepared
            .config
            .sessions_dir
            .clone()
            .unwrap_or_else(config::sessions_dir),
    );
    let Ok(sessions) = session_picker::list_sessions_for_picker(&store, &cwd) else {
        return Vec::new();
    };
    let current = prepared.runtime.id();
    let labels = sessionlog::short_ids(&sessions);
    let choices = sessions
        .iter()
        .zip(labels)
        .filter(|(session, _)| current.as_deref() != Some(session.id.as_str()))
        .map(|(session, label)| {
            let (label, description) =
                session_picker::describe_session(session, &label, false, false);
            state::Suggestion {
                value: format!("/resume {label}"),
                label,
                description,
                execute: true,
            }
        })
        .collect::<Vec<_>>();
    if choices.is_empty() {
        // An empty picker would not open at all and leave "/resume " hanging
        // with no explanation.
        return vec![state::Suggestion {
            label: "No other saved sessions".to_owned(),
            description: "this workspace has only the current one".to_owned(),
            value: "/resume ".to_owned(),
            execute: false,
        }];
    }
    choices
}

fn render_interactive_session_list(
    sessions: &[sessionlog::SessionInfo],
    current: Option<&str>,
) -> String {
    if sessions.is_empty() {
        return "No saved sessions for this workspace.".to_owned();
    }
    const SHOWN: usize = 10;
    let labels = sessionlog::short_ids(sessions);
    let mut lines = Vec::with_capacity(SHOWN + 2);
    for (index, (session, label)) in sessions.iter().zip(labels).enumerate() {
        if index >= SHOWN {
            lines.push(format!(
                "… {} more · goshcoder sessions list",
                sessions.len() - SHOWN
            ));
            break;
        }
        let is_current = current == Some(session.id.as_str());
        let (label, description) =
            session_picker::describe_session(session, &label, false, is_current);
        lines.push(format!("{label}  {description}"));
    }
    lines.join("\n")
}

fn start_planner_review<'a, F>(
    app: &mut App,
    view: &mut InteractiveView,
    prepared: &'a runtime::PreparedSession,
    turn_sender: Sender<Result<(), String>>,
    kind: plannotator::ReviewKind,
    activity: &str,
    request: F,
) -> CommandDispatch<'a>
where
    F: FnOnce() -> Result<(String, plannotator::ReviewRequest), String> + Send + 'static,
{
    if app.streaming || view.turn_pending || prepared.runtime.agent().state().is_streaming {
        append_view_message(
            view,
            MessageRole::Error,
            "Wait for the current response or Planner review to finish.",
        );
        return CommandDispatch::Handled;
    }
    let Some(planner) = prepared.planner.as_ref() else {
        append_view_message(
            view,
            MessageRole::Error,
            "Planner is unavailable in this session. Reopen chat with planner support enabled.",
        );
        return CommandDispatch::Handled;
    };
    let review = planner.review_handle();
    let agent = prepared.runtime.agent().clone();
    view.turn_pending = true;
    view.activity = activity.to_owned();
    view.activity_since = Some(Instant::now());
    thread::spawn(move || {
        let completion = TurnCompletion::new(turn_sender);
        let result = request().and_then(|(subject, request)| {
            let decision = review.review(&request).map_err(|error| error.to_string())?;
            if let Some(feedback) = plannotator::review_feedback_prompt(kind, &subject, &decision) {
                agent.prompt(feedback).map_err(|error| error.to_string())
            } else {
                // Nothing for the agent to act on: say so without a turn.
                review.notify(if decision.approved {
                    format!("{subject} approved")
                } else {
                    format!("review of {subject} closed without feedback")
                });
                Ok(())
            }
        });
        completion.finish(result);
    });
    CommandDispatch::Handled
}

/// Adds command output or a notice at the current end of the transcript.
/// Command output shows as a notice: the "◇ Command" card is the echo of
/// what was typed ([`echo_command`]).
fn append_view_message(view: &mut InteractiveView, role: MessageRole, text: impl Into<String>) {
    let role = match role {
        MessageRole::Command => MessageRole::Notice,
        role => role,
    };
    push_notice(
        view,
        Message {
            role,
            text: text.into(),
            is_error: role == MessageRole::Error,
            ..Message::default()
        },
    );
}

/// Shows a typed slash command as a "◇ Command" card, so its output below it
/// reads as an answer to something.
fn echo_command(view: &mut InteractiveView, input: &str) {
    push_notice(
        view,
        Message {
            role: MessageRole::Command,
            text: input.to_owned(),
            ..Message::default()
        },
    );
}

fn push_notice(view: &mut InteractiveView, message: Message) {
    view.notice_edits += 1;
    view.notices.push(AnchoredNotice {
        anchor: view.message_count,
        message,
    });
    // Bounded so a long session of commands does not grow without limit;
    // the oldest are the ones furthest up the transcript.
    const MAX_NOTICES: usize = 200;
    if view.notices.len() > MAX_NOTICES {
        view.notices.drain(..view.notices.len() - MAX_NOTICES);
    }
}

/// Forgets the notices of the conversation being left (`/clear`, `/new`,
/// `/resume`, `/fork`), so they do not trail into the next one.
fn reset_view_transcript(view: &mut InteractiveView, prepared: &runtime::PreparedSession) {
    view.notices.clear();
    view.notice_edits += 1;
    view.retry = None;
    view.recent_tool.clear();
    view.message_count = prepared.runtime.agent().state().messages.len();
}

/// Interleaves agent messages and anchored notices in the order they
/// happened. A notice anchored past the end (the transcript was compacted or
/// rewound underneath it) stays at the end. Also says where a message that
/// is still arriving, which would be message number `arriving`, goes among
/// them: after everything said before it, before those left-over notices.
fn splice_transcript(
    agent: Vec<(usize, Message)>,
    notices: &[AnchoredNotice],
    arriving: usize,
) -> (Vec<Message>, usize) {
    let mut result = Vec::with_capacity(agent.len() + notices.len());
    let mut pending = notices.iter().peekable();
    for (index, message) in agent {
        while let Some(notice) = pending.next_if(|notice| notice.anchor <= index) {
            result.push(notice.message.clone());
        }
        result.push(message);
    }
    while let Some(notice) = pending.next_if(|notice| notice.anchor <= arriving) {
        result.push(notice.message.clone());
    }
    let arriving_at = result.len();
    result.extend(pending.map(|notice| notice.message.clone()));
    (result, arriving_at)
}

/// What a frame's transcript was built from, kept so that the next frame
/// builds only what changed. A long conversation is megabytes of text: to
/// copy it out of the agent, turn it into what is drawn and count its tokens
/// on every key press and sixty times a second while a reply streams cost
/// several milliseconds a frame, growing with every message.
#[derive(Default)]
struct TranscriptMemo {
    /// The agent's state, brought up to date in place.
    snapshot: agent::Snapshot,
    /// What `finished` was built from: the finished messages, the notices
    /// and the pastes remembered for shortening.
    key: Option<TranscriptKey>,
    /// The transcript without a message still arriving.
    finished: Vec<Message>,
    /// Where in `finished` a message still arriving goes: after everything
    /// said before it, before a notice left over from a conversation that
    /// was since cut short.
    arriving_at: usize,
    /// The key the interface's own copy was last made from, and whether a
    /// message still arriving was in it.
    shown: Option<(TranscriptKey, bool)>,
    /// The tokens and cost behind the context gauge, and what they were
    /// worked out from.
    context: Option<(ContextKey, (u64, f64))>,
    /// The session's title, for the finished messages and notices it was
    /// read at: reading it walks the session's tree.
    title: Option<TitleMemo>,
    /// The sidebar's activity summary of the finished messages.
    activity: Option<ActivityMemo>,
}

/// Names the finished messages something was worked out from; see
/// [`agent::Snapshot::messages_key`].
type MessagesKey = (u64, usize);
/// The finished messages, the notice edits, and the pastes: count and bytes.
type TranscriptKey = (MessagesKey, u64, (usize, usize), bool, usize);
/// The finished messages and the prompt's and tools' sizes.
type ContextKey = (MessagesKey, usize, usize);
/// Live Auto Mode state key so header titles and open Auto panels track every
/// phase, profile, pause, resume, and history transition immediately.
type AutoLabelKey = (
    bool,
    auto_lifecycle::LifecyclePhase,
    String,
    bool,
    Option<auto_lifecycle::LifecyclePhase>,
    usize,
);
/// A title, with the finished messages, notice edits, session id, and Auto label
/// state it was read at.
type TitleMemo = ((MessagesKey, u64, String, AutoLabelKey), Option<String>);
/// An activity summary and the paths it has seen, with its messages.
type ActivityMemo = (MessagesKey, (ActivitySummary, BTreeSet<String>));

/// The agent's messages and the anchored notices as the transcript shows
/// them, and where a message still arriving would go among them.
fn finished_transcript(
    state: &agent::State,
    notices: &[AnchoredNotice],
    pasted: &[String],
) -> (Vec<Message>, usize) {
    let (mut result, arriving_at) = splice_transcript(
        agent_messages_with_runtime(
            &state.messages,
            state.is_streaming,
            &state.pending_tool_calls,
        ),
        notices,
        state.messages.len(),
    );
    for message in &mut result {
        if message.role == MessageRole::User {
            message.text = summarize_large_pastes(&message.text, pasted);
        }
    }
    (result, arriving_at)
}

fn refresh_runtime_app(
    app: &mut App,
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    view: &mut InteractiveView,
) {
    // Out of the view while the view is worked on, and back at the end.
    let mut memo = std::mem::take(&mut view.transcript);
    prepared.runtime.agent().refresh(&mut memo.snapshot);
    let messages_key = memo.snapshot.messages_key();
    let Some(state) = memo.snapshot.state() else {
        view.transcript = memo;
        return;
    };
    view.message_count = state.messages.len();
    app.dynamic_suggestions = palette_suggestions(app, prepared, catalog, state, view);
    // Cloning the resource set is not free; only the slash palette needs it.
    app.command_suggestions = if app.input.starts_with('/') {
        resource_command_suggestions(prepared)
    } else {
        Vec::new()
    };
    let key: TranscriptKey = (
        messages_key,
        view.notice_edits,
        (
            app.pasted_blocks.len(),
            app.pasted_blocks.iter().map(String::len).sum(),
        ),
        state.is_streaming,
        state.pending_tool_calls.len(),
    );
    if memo.key != Some(key) {
        (memo.finished, memo.arriving_at) =
            finished_transcript(state, &view.notices, &app.pasted_blocks);
        memo.key = Some(key);
    }
    let arriving = state.streaming_message.as_ref().map(|message| {
        agent_messages_with_runtime(
            std::slice::from_ref(message),
            true,
            &state.pending_tool_calls,
        )
        .into_iter()
        .map(|(_, mut message)| {
            message.streaming = message.role == MessageRole::Assistant;
            if message.role == MessageRole::User {
                message.text = summarize_large_pastes(&message.text, &app.pasted_blocks);
            }
            message
        })
        .collect::<Vec<_>>()
    });
    match (&arriving, memo.shown) {
        // Nothing finished changed and nothing is arriving: what is shown
        // is what would be shown.
        (None, Some((shown, false))) if shown == key => {}
        // The interface's copy already starts with the finished messages:
        // only what is arriving is put in again.
        (Some(arriving), Some((shown, _))) if shown == key => {
            app.replace_messages_from(
                memo.arriving_at,
                arriving
                    .iter()
                    .chain(&memo.finished[memo.arriving_at..])
                    .cloned(),
            );
        }
        _ => {
            let mut messages = memo.finished.clone();
            if let Some(arriving) = &arriving {
                messages.splice(memo.arriving_at..memo.arriving_at, arriving.iter().cloned());
            }
            app.replace_messages(messages);
        }
    }
    memo.shown = Some((key, arriving.is_some()));
    // A browser login or off-thread Auto Mode operation is waited on like a
    // reply: active status, Esc to abort.
    app.streaming = state.is_streaming
        || view.turn_pending
        || view.advisor_job.is_some()
        || view.auto_job.is_some()
        || view
            .login
            .as_ref()
            .is_some_and(|flow| flow.started().is_some());
    app.set_recording_active(prepared.runtime.recording());
    let auto_key = prepared.auto.live_label_key();
    let live_sid = prepared.runtime.agent().session_id();
    let auto_key_changed =
        !matches!(&memo.title, Some(((_, _, _, prev_auto), _)) if *prev_auto == auto_key);
    let title_key = (messages_key, view.notice_edits, live_sid, auto_key);
    if !matches!(&memo.title, Some((known, _)) if *known == title_key) {
        memo.title = Some((title_key, session_title(prepared)));
    }
    if auto_key_changed
        && let Some(panel) = app.auto_panel.as_mut()
        && panel.is_browsing()
    {
        panel.refresh(prepared, None);
    }
    let title = memo.title.as_ref().and_then(|(_, title)| title.clone());
    app.title = title
        .clone()
        .unwrap_or_else(|| "interactive session".to_owned());
    app.queued = prepared
        .runtime
        .agent()
        .queued_messages()
        .iter()
        .filter_map(|message| match message {
            llm::Message::User(user) => Some(user_message_text(user)),
            _ => None,
        })
        .collect();
    view.queued_count = app.queued.len();
    let busy = app.streaming
        || view.background.is_some()
        || view.waiting_for_background
        || prepared.background.has_running();
    let (status_text, is_waiting) = interactive_status_with_activity(view, prepared, state, busy);
    app.status = status_text;
    app.status_waiting = is_waiting;
    if let Some(panel) = app.advisor_panel.as_mut()
        && panel.is_testing()
        && view.advisor_job.is_none()
    {
        // The worker ended without reporting (it cannot, short of a panic).
        panel.tested(&Err(advisor::Failure::new(
            advisor::FailureKind::Provider,
            "The test stopped without a result.",
        )));
    }
    let context_key: ContextKey = (messages_key, state.system_prompt.len(), state.tools.len());
    let weight = match memo.context {
        Some((known, weight)) if known == context_key => weight,
        _ => {
            let weight = context_weight(state);
            memo.context = Some((context_key, weight));
            weight
        }
    };
    let session_id = prepared.request_session_id();
    let context = context_usage_of(state, &session_id, weight);
    app.context_hint = match context.percent {
        Some(percent) => format!("{percent}% context"),
        None => "context compacted".to_owned(),
    };
    if !matches!(&memo.activity, Some((known, _)) if *known == messages_key) {
        memo.activity = Some((messages_key, activity_of(&state.messages)));
    }
    let summary = activity_with_arriving(
        &memo.activity.as_ref().expect("just filled in").1,
        state.streaming_message.as_ref(),
    );
    app.sidebar = runtime_sidebar(
        prepared,
        catalog,
        state,
        view,
        &context,
        title.as_deref(),
        &summary,
    );
    let (team_sidebar, team_hint) = build_team_sidebar(
        prepared,
        catalog,
        state,
        view,
        &context,
        title.as_deref(),
        &summary,
    );
    app.team_sidebar = team_sidebar;
    app.team_hint = team_hint;
    view.transcript = memo;
}

/// The session's live title: when Auto Mode is active and the session does not
/// carry an explicit custom `/name`, always reflects the live lifecycle phase
/// and active profile rather than a stale historical `Auto:` label.
fn session_title(prepared: &runtime::PreparedSession) -> Option<String> {
    let id = prepared.runtime.id();
    let persisted_name = prepared.runtime.name();
    let is_auto_generated = persisted_name
        .as_deref()
        .is_some_and(|n| n.starts_with("Auto:"));
    if let Some(live_auto) = prepared.auto.active_session_label()
        && (persisted_name.is_none() || is_auto_generated)
    {
        return Some(live_auto);
    }
    let effective_name = if is_auto_generated && !prepared.auto.is_active() {
        None
    } else {
        persisted_name
    };
    effective_name
        .or_else(|| prepared.runtime.title())
        .filter(|title| Some(title) != id.as_ref())
        .map(|title| first_line(&title))
}

/// Replaces a large pasted block with a one-line marker for display; the
/// message itself, as the model received it, is unchanged.
fn summarize_large_pastes(text: &str, pasted: &[String]) -> String {
    let mut text = text.to_owned();
    for block in pasted {
        let trimmed = block.trim();
        if !trimmed.is_empty() && text.contains(trimmed) {
            let marker = format!("[pasted {} lines]", trimmed.lines().count());
            text = text.replacen(trimmed, &marker, 1);
        }
    }
    text
}

/// Prompt templates and invocable skills as slash-palette entries.
fn resource_command_suggestions(prepared: &runtime::PreparedSession) -> Vec<state::Suggestion> {
    let resources = prepared.resources();
    let templates = resources.templates.iter().map(|template| {
        let description = if template.description.is_empty() {
            "Prompt template".to_owned()
        } else {
            template.description.clone()
        };
        let description = if template.argument_hint.is_empty() {
            description
        } else {
            format!("{description} · {}", template.argument_hint)
        };
        state::Suggestion {
            label: format!("/{}", template.name),
            description,
            value: format!("/{} ", template.name),
            execute: false,
        }
    });
    // A skill hidden from the model (`disable-model-invocation`) is still
    // the user's to run, so every skill is listed.
    let skills = resources.skills.iter().map(|skill| state::Suggestion {
        label: format!("/skill:{}", skill.name),
        description: if skill.description.is_empty() {
            "Skill".to_owned()
        } else {
            format!("Skill · {}", skill.description)
        },
        value: format!("/skill:{} ", skill.name),
        execute: false,
    });
    templates.chain(skills).collect()
}

/// Fills the argument palette for `/model `, `/thinking `, and `/login `.
///
/// Listing configured providers resolves credentials, which can run a
/// `!command` key, so those two lists are computed once per palette opening
/// and reused until the composer leaves the command.
fn palette_suggestions(
    app: &App,
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    state: &agent::State,
    view: &mut InteractiveView,
) -> Vec<state::Suggestion> {
    let input = app.input.as_str();
    if !input.starts_with("/model ") {
        view.model_choices = None;
    }
    if !input.starts_with("/login ") {
        view.login_choices = None;
    }
    if !input.starts_with("/resume ") {
        view.resume_choices = None;
    }
    if !input.starts_with("/advisor model ") {
        view.advisor_model_choices = None;
    }
    if !input.starts_with("/advisor arbitrator model ") {
        view.arbitrator_model_choices = None;
    }
    if state::dynamic_palette_argument(input).is_none() {
        return Vec::new();
    }
    if input.starts_with("/advisor arbitrator model ") {
        return view
            .arbitrator_model_choices
            .get_or_insert_with(|| advisor_ui::arbitrator_model_suggestions(&prepared.advisor))
            .clone();
    }
    if input.starts_with("/advisor model ") {
        return view
            .advisor_model_choices
            .get_or_insert_with(|| advisor_ui::model_suggestions(&prepared.advisor))
            .clone();
    }
    if input.starts_with("/advisor policy ") {
        return advisor_ui::policy_suggestions(&prepared.advisor);
    }
    if input.starts_with("/resume ") {
        return view
            .resume_choices
            .get_or_insert_with(|| resume_choices(prepared))
            .clone();
    }
    if input.starts_with("/permissions ") {
        let current =
            agents::bridge().map_or(agents::Permissions::Ask, |bridge| bridge.permissions());
        return permission_choices(
            current,
            agents::saved_permissions(&config::agent_settings_path()),
        );
    }
    if input.starts_with("/thinking ") {
        return stream::supported_thinking_levels(&state.model)
            .into_iter()
            .map(|level| {
                let mut description = thinking_level_description(&level).to_owned();
                if level == effective_thinking_level(state) {
                    description.push_str(" · current");
                }
                state::Suggestion {
                    value: format!("/thinking {level}"),
                    label: level,
                    description,
                    execute: true,
                }
            })
            .collect();
    }
    if input.starts_with("/model ") {
        return view
            .model_choices
            .get_or_insert_with(|| {
                let choices = interactive_models(catalog)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|model| {
                        let current =
                            model.provider == state.model.provider && model.id == state.model.id;
                        state::Suggestion {
                            label: format!("{}/{}", model.provider, model.id),
                            description: model_picker_description(&model, current),
                            value: format!("/model {}/{}", model.provider, model.id),
                            execute: true,
                        }
                    })
                    .collect::<Vec<_>>();
                if choices.is_empty() {
                    // An empty picker is a dead end; steer to the login
                    // picker instead.
                    vec![state::Suggestion {
                        label: "/login".to_owned(),
                        description: "No authenticated models yet; add a provider".to_owned(),
                        value: "/login ".to_owned(),
                        execute: false,
                    }]
                } else {
                    choices
                }
            })
            .clone();
    }
    view.login_choices
        .get_or_insert_with(|| login_choices(catalog))
        .clone()
}

/// What each reasoning level means, for the `/thinking` picker.
fn thinking_level_description(level: &str) -> &'static str {
    match level {
        "off" => "No extended reasoning",
        "minimal" => "Barely any reasoning",
        "low" => "Short reasoning budget",
        "medium" => "Balanced",
        "high" => "Larger budget for hard problems",
        "xhigh" => "Very large budget",
        "max" => "Largest budget this model accepts",
        _ => "",
    }
}

/// The level requests actually use: a model without reasoning runs with
/// thinking off whatever level the session last chose.
fn effective_thinking_level(state: &agent::State) -> String {
    let levels = stream::supported_thinking_levels(&state.model);
    if runtime::model_is_selected(&state.model) && levels.contains(&state.thinking_level) {
        state.thinking_level.clone()
    } else {
        llm::THINKING_OFF.to_owned()
    }
}

/// "Claude Sonnet 5 · 1M ctx · current"; gateway models say which gateway.
fn model_picker_description(model: &llm::Model, current: bool) -> String {
    let mut parts = Vec::new();
    match model.provider.as_str() {
        "omni" => parts.push("via OmniRoute".to_owned()),
        "aperture" => parts.push("via Aperture gateway".to_owned()),
        _ => {
            if !model.name.is_empty() && model.name != model.id {
                parts.push(model.name.clone());
            }
            if model.context_window > 0 {
                parts.push(format!("{} ctx", short_token_count(model.context_window)));
            }
        }
    }
    if current {
        parts.push("current".to_owned());
    }
    parts.join(" · ")
}

/// 1M, 200k, 1.5M: a context window as people say it.
fn short_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        if tokens.is_multiple_of(1_000_000) {
            format!("{}M", tokens / 1_000_000)
        } else {
            format!("{:.1}M", tokens as f64 / 1_000_000.0)
        }
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// Providers most people arrive with, listed first in the login picker; the
/// rest follow alphabetically.
const FEATURED_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "xai",
    "meta",
    "kimi-coding",
    "google",
    "mistral",
    "omni",
    "openrouter",
    "deepseek",
    "moonshotai",
    "zai",
    "groq",
];

/// The `/login` picker: one row per way in. A provider with a browser
/// sign-in and an API key gets a second, key row right under it, so a
/// pasted key is never hidden behind the sign-in.
fn login_choices(catalog: &catalog::Catalog) -> Vec<state::Suggestion> {
    let mut providers = catalog
        .providers()
        .into_iter()
        .filter(|provider| {
            provider
                .models()
                .iter()
                .any(|model| providers::supports_api(&model.api))
        })
        .collect::<Vec<_>>();
    providers.sort_by_key(|provider| {
        (
            FEATURED_PROVIDERS
                .iter()
                .position(|featured| *featured == provider.id)
                .unwrap_or(usize::MAX),
            provider.id.clone(),
        )
    });
    let mut primary = Vec::new();
    for provider in providers {
        let configured = catalog.has_credential(&provider.id);
        let mark = |description: String| {
            if configured {
                format!("{description} · ✓ configured")
            } else {
                description
            }
        };
        let api_key = match provider.id.as_str() {
            // Anthropic's key variables are resolved outside `env_keys`.
            "anthropic" => "API key · ANTHROPIC_API_KEY".to_owned(),
            _ => provider
                .env_keys
                .first()
                .map(|key| format!("API key · {key}"))
                .unwrap_or_else(|| "API key".to_owned()),
        };
        // A credential of a sign-in GoshCoder no longer performs is why the
        // provider reads as not configured; the row says so in place of how
        // to sign in.
        let retired = catalog.retired_login(&provider.id);
        if provider.auth_kind == catalog::AuthKind::Agent {
            primary.push(state::Suggestion {
                description: mark(agent_row(&provider)),
                value: format!("/login {}", provider.id),
                label: provider.id,
                execute: true,
            });
            continue;
        }
        if let Some(setup) = gateway_setup_command(&provider.id) {
            primary.push(state::Suggestion {
                description: mark(format!("{} gateway · {setup}", gateway_name(&provider))),
                value: format!("/login {}", provider.id),
                label: provider.id,
                execute: true,
            });
            continue;
        }
        if login_flow_available(&provider.id) {
            primary.push(state::Suggestion {
                description: mark(sign_in_description(&provider.name)),
                value: format!("/login {}", provider.id),
                label: provider.id.clone(),
                execute: true,
            });
            // The key row sits right under the sign-in row, so both ways in
            // show together instead of the key at the list's foot.
            primary.push(state::Suggestion {
                description: mark(api_key),
                value: format!("/login {} key", provider.id),
                label: provider.id,
                execute: true,
            });
            continue;
        }
        primary.push(state::Suggestion {
            description: mark(retired.unwrap_or(api_key)),
            value: format!("/login {}", provider.id),
            label: provider.id,
            execute: true,
        });
    }
    primary
}

fn gateway_name(provider: &catalog::Provider) -> String {
    match provider.id.as_str() {
        "omni" => "OmniRoute".to_owned(),
        "aperture" => "Tailscale Aperture".to_owned(),
        _ => provider.name.clone(),
    }
}

/// What the one sign-in GoshCoder has does, in the picker's words: the
/// provider's own flow for applications, whose result is an API key in the
/// user's account.
fn sign_in_description(name: &str) -> String {
    format!("{name} account · mints an API key")
}

const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
/// How often a spinner advances with nothing else on screen changing.
const SPINNER_FRAME: Duration = Duration::from_millis(100);
/// The longest a streamed delta waits to be drawn: about 30 frames a second,
/// and 20 on Windows, where every frame goes through the console host and
/// then the terminal, and a faster stream of them makes the terminal lag
/// for every tab it has open. Text arriving in a reply reads no differently
/// at these rates than at 60.
const STREAM_FRAME: Duration = Duration::from_millis(if cfg!(windows) { 50 } else { 33 });
/// How long an idle loop waits for a key before looking at the agent again.
const IDLE_POLL: Duration = Duration::from_millis(100);
/// How often the interface looks for coding agents left unused.
const AGENT_REST_CHECK: Duration = Duration::from_secs(60);

/// "12s" under a minute, "1:05" after.
fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn format_timeout_short(seconds: u64) -> String {
    if seconds >= 3600 && seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn streaming_message_has_text(state: &agent::State) -> bool {
    matches!(
        state.streaming_message.as_ref(),
        Some(llm::Message::Assistant(message))
            if message
                .content
                .iter()
                .any(|block| matches!(block, llm::ContentBlock::Text(text) if !text.text.is_empty()))
    )
}

fn streaming_message_has_thinking(state: &agent::State) -> bool {
    matches!(
        state.streaming_message.as_ref(),
        Some(llm::Message::Assistant(message))
            if message
                .content
                .iter()
                .any(|block| matches!(block, llm::ContentBlock::Thinking(t) if !t.thinking.is_empty()))
    )
}

fn interactive_status_with_activity(
    view: &InteractiveView,
    prepared: &runtime::PreparedSession,
    state: &agent::State,
    busy: bool,
) -> (String, bool) {
    let now_ms = activity::now_ms();
    let snap = prepared.activity.snapshot();
    if !busy {
        if prepared.auto.is_active() {
            let auto_state = prepared.auto.state_snapshot();
            if auto_state.paused && view.activity == "Ready" {
                let reason = auto_state
                    .pause_reason
                    .as_deref()
                    .map(first_line)
                    .unwrap_or_default();
                let label = if reason.is_empty() {
                    "Paused".to_owned()
                } else {
                    format!("Paused · {reason}")
                };
                return (label, true);
            }
        }
        return (view.activity.clone(), false);
    }

    let view_elapsed = view
        .activity_since
        .map(|started| started.elapsed())
        .unwrap_or_default();
    let queued = state_queue_suffix(view);

    if let Some(retry) = view.retry.as_ref() {
        let remaining = retry.fires_at.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            let spinner = SPINNER[(view_elapsed.as_millis() / 120) as usize % SPINNER.len()];
            return (
                format!(
                    "{spinner} Retrying provider in {}s · attempt {}/{}{queued}",
                    remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0),
                    retry.retry,
                    retry.retries
                ),
                true,
            );
        }
    }

    // Invariant guard: a consumed, rejected, or superseded approval request
    // must NEVER remain displayed in the bottom activity bar.
    if snap
        .role(activity::RoleId::Lifecycle)
        .is_some_and(|r| r.state == activity::ActivityState::WaitingForUserApproval)
        && prepared.auto.state_snapshot().pending_transition.is_none()
    {
        prepared.activity.clear_role(
            activity::RoleId::Lifecycle,
            activity::ActivityState::Idle,
            prepared.auto.state_snapshot().phase.title(),
        );
    }
    let snap = prepared.activity.snapshot();
    if let Some((role_id, role_act)) = snap.focal_active() {
        let elapsed_ms = role_act
            .elapsed_ms(now_ms)
            .unwrap_or(view_elapsed.as_millis() as u64);
        let spinner = SPINNER[(elapsed_ms / 120) as usize % SPINNER.len()];
        let mut effective_state = role_act.state;
        let mut summary = role_act.display_summary();
        if role_id == activity::RoleId::Executor
            && effective_state == activity::ActivityState::ReceivingModelOutput
            && !streaming_message_has_text(state)
        {
            if streaming_message_has_thinking(state) {
                summary = "Thinking".to_owned();
            } else {
                effective_state = activity::ActivityState::WaitingForModel;
                summary = "Waiting for model".to_owned();
            }
        }
        let mut headline = match role_id {
            activity::RoleId::Executor => summary,
            activity::RoleId::Advisor => {
                if summary.to_ascii_lowercase().starts_with("advisor") {
                    summary
                } else {
                    format!("Advisor · {summary}")
                }
            }
            activity::RoleId::Arbitrator => format!("Arbitrator · {summary}"),
            activity::RoleId::DecisionEngine => format!("Jev · {summary}"),
            activity::RoleId::Summarizer => format!("Summarizer · {summary}"),
            activity::RoleId::BackgroundJobs => format!("Background · {summary}"),
            activity::RoleId::Lifecycle => format!("Lifecycle · {summary}"),
            activity::RoleId::MissionManager => format!("Ralph · {summary}"),
        };
        if let Some(blocking) = role_act
            .blocking_operation
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !headline.contains(s))
        {
            headline.push_str(&format!(" · {blocking}"));
        }
        if let Some((attempt, max)) = role_act.retry_attempt {
            if let Some(retry_at) = role_act.retry_at_ms
                && retry_at > now_ms
            {
                let rem_s = ((retry_at - now_ms) as u64).div_ceil(1000);
                headline.push_str(&format!(" · retry {attempt}/{max} in {rem_s}s"));
            } else {
                headline.push_str(&format!(" · attempt {attempt}/{max}"));
            }
        }
        if let Some(timeout_s) = role_act.timeout_seconds
            && elapsed_ms >= 5_000
        {
            headline.push_str(&format!(" · timeout {}", format_timeout_short(timeout_s)));
        }
        if let Some(age_ms) = role_act.since_last_event_ms(now_ms)
            && age_ms >= 5_000
        {
            headline.push_str(&format!(
                " · last event {}",
                activity::format_age_ms(age_ms)
            ));
        }
        return (
            format!(
                "{spinner} {headline}{queued} · {}",
                activity::format_elapsed_ms(elapsed_ms)
            ),
            effective_state.is_waiting(),
        );
    }

    if !state.is_streaming
        && !view.turn_pending
        && view.auto_job.is_none()
        && view.background.is_none()
        && let Some(job) = prepared
            .background
            .list()
            .into_iter()
            .find(|j| j.status.is_active())
    {
        let elapsed_ms = job.elapsed_ms(now_ms);
        let spinner = SPINNER[(elapsed_ms / 120) as usize % SPINNER.len()];
        let short_label = if job.label.chars().count() > 18 {
            format!("{}…", job.label.chars().take(17).collect::<String>())
        } else {
            job.label.clone()
        };
        return (
            format!(
                "{spinner} Background: {short_label} · {}",
                activity::format_elapsed_ms(elapsed_ms)
            ),
            true,
        );
    }

    let activity_label = live_activity(view, state);
    if activity_label == "Ready" {
        return ("Ready".to_owned(), false);
    }
    let spinner = SPINNER[(view_elapsed.as_millis() / 120) as usize % SPINNER.len()];
    let lower = activity_label.to_ascii_lowercase();
    let is_waiting = lower.starts_with("waiting")
        || lower.starts_with("starting")
        || lower.starts_with("connecting")
        || lower.starts_with("consulting")
        || lower.starts_with("retrying")
        || lower.starts_with("rate limit")
        || lower.contains("waiting for");
    (
        format!(
            "{spinner} {activity_label}{queued} · {}",
            format_elapsed(view_elapsed)
        ),
        is_waiting,
    )
}

/// "· 1 queued" while steering or follow-up messages wait.
fn state_queue_suffix(view: &InteractiveView) -> String {
    if view.queued_count == 0 {
        String::new()
    } else {
        format!(" · {} queued", view.queued_count)
    }
}

/// The current step in words. Never claims "Responding" before non-empty text
/// blocks have actually arrived from the model.
fn live_activity(view: &InteractiveView, state: &agent::State) -> String {
    if view.activity == "Composing response" && state.streaming_message.is_some() {
        return if streaming_message_has_text(state) {
            "Receiving model output".to_owned()
        } else if streaming_message_has_thinking(state) {
            "Thinking".to_owned()
        } else {
            "Waiting for model".to_owned()
        };
    }
    if view.activity == "Composing response" {
        return "Waiting for model".to_owned();
    }
    view.activity.clone()
}

#[cfg(test)]
fn agent_messages(messages: &[llm::Message]) -> Vec<(usize, Message)> {
    agent_messages_with_runtime(messages, false, &[])
}

fn agent_messages_with_runtime(
    messages: &[llm::Message],
    is_streaming: bool,
    pending_tool_calls: &[String],
) -> Vec<(usize, Message)> {
    let pairing = llm::ToolPairing::new(messages.iter().map(Some));
    let last_assistant_index = messages
        .iter()
        .rposition(|m| matches!(m, llm::Message::Assistant(_)));
    let mut result = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let mut push = |message: Message| result.push((index, message));
        match message {
            llm::Message::User(user) => {
                if compaction::is_summary_message(message) {
                    continue;
                }
                let text = user_message_text(user);
                // pi renders a branch summary as its own compact entry, not
                // as something the user said.
                if let Some(summary) = session::branch_summary_text(&text) {
                    push(Message {
                        role: MessageRole::Summary,
                        title: "branch summary".to_owned(),
                        text: summary.to_owned(),
                        ..Message::default()
                    });
                    continue;
                }
                // Nor did the user type the advisor policy's own reminders.
                if let Some(reminder) = advisor::gate_message(&text) {
                    push(Message {
                        role: MessageRole::Summary,
                        title: "advisor gate".to_owned(),
                        text: reminder.to_owned(),
                        ..Message::default()
                    });
                    continue;
                }
                push(Message {
                    role: MessageRole::User,
                    text: with_pictures_noted(text, &user.content),
                    ..Message::default()
                });
            }
            llm::Message::Assistant(assistant) => {
                let mut thinking = String::new();
                let mut text = String::new();
                for content in &assistant.content {
                    match content {
                        llm::ContentBlock::Thinking(content) => {
                            thinking.push_str(&content.thinking)
                        }
                        llm::ContentBlock::Text(content) => text.push_str(&content.text),
                        llm::ContentBlock::Image(_) | llm::ContentBlock::ToolCall(_) => {}
                    }
                }
                if !thinking.is_empty() {
                    push(Message {
                        role: MessageRole::Thinking,
                        text: thinking,
                        ..Message::default()
                    });
                }
                if !text.is_empty() {
                    push(Message {
                        role: MessageRole::Assistant,
                        text,
                        ..Message::default()
                    });
                }
                if assistant.stop_reason == stream::STOP_ABORTED {
                    // The user stopped it; that is not an error to alarm
                    // anyone with.
                    push(Message {
                        role: MessageRole::Summary,
                        title: "Interrupted".to_owned(),
                        text: "stopped before the reply finished".to_owned(),
                        ..Message::default()
                    });
                } else if !assistant.error_message.is_empty() {
                    push(Message {
                        role: MessageRole::Error,
                        text: assistant.error_message.clone(),
                        is_error: true,
                        ..Message::default()
                    });
                }
                for (block, content) in assistant.content.iter().enumerate() {
                    let llm::ContentBlock::ToolCall(call) = content else {
                        continue;
                    };
                    let matched =
                        pairing.result_for(index, block).and_then(|answer| {
                            match &messages[answer] {
                                llm::Message::ToolResult(result) => Some(result.as_ref()),
                                _ => None,
                            }
                        });
                    let unmatched_label = if assistant.stop_reason == stream::STOP_ABORTED {
                        "cancelled"
                    } else if assistant.stop_reason == stream::STOP_ERROR {
                        "failed (interrupted)"
                    } else if is_streaming
                        && (pending_tool_calls.iter().any(|id| id == &call.id)
                            || last_assistant_index == Some(index))
                    {
                        "running…"
                    } else {
                        "unknown (no completion event)"
                    };
                    push(tool_view_message_with_status(
                        call,
                        matched,
                        unmatched_label,
                    ));
                }
            }
            llm::Message::ToolResult(tool_result) => {
                if pairing.is_answer(index) {
                    continue;
                }
                push(unmatched_tool_view_message(tool_result));
            }
        }
    }
    result
}

/// Moves every queued steering and follow-up message back into the editor,
/// ahead of whatever was being typed, and returns how many there were.
fn restore_queued_messages_to_editor(app: &mut App, agent: &agent::Agent) -> usize {
    let queued = agent
        .take_queued_messages()
        .iter()
        .filter_map(|message| match message {
            llm::Message::User(user) => Some(user_message_text(user)),
            _ => None,
        })
        // The advisor policy's own reminder is not the user's to edit.
        .filter(|text| !text.trim().is_empty() && advisor::gate_message(text).is_none())
        .collect::<Vec<_>>();
    if queued.is_empty() {
        return 0;
    }
    let count = queued.len();
    let mut parts = queued;
    let current = app.input.trim();
    if !current.is_empty() {
        parts.push(current.to_owned());
    }
    app.set_input(&parts.join("\n\n"));
    count
}

/// One line about a message for `/messages`: the start of what it says,
/// or, for one that says nothing, what it is made of: the tools a reply
/// called, the pictures a message carried.
fn message_line(message: &llm::Message) -> String {
    let said = first_line(&message.text_preview());
    if !said.trim().is_empty() {
        return said;
    }
    match message {
        llm::Message::Assistant(assistant) => {
            let calls = assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    llm::ContentBlock::ToolCall(call) => Some(
                        agents::local_view(call)
                            .map_or_else(|| call.name.clone(), |call| call.name),
                    ),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if calls.is_empty() {
                String::new()
            } else {
                format!("→ {}", calls.join(", "))
            }
        }
        llm::Message::User(user) => match attachments::images_of(&user.content).len() {
            0 => String::new(),
            1 => "[picture]".to_owned(),
            count => format!("[{count} pictures]"),
        },
        llm::Message::ToolResult(_) => String::new(),
    }
}

/// A user message as the transcript shows it: its words, then a line for
/// each picture that went with it, which cannot be drawn here.
fn with_pictures_noted(text: String, content: &llm::UserContent) -> String {
    let pictures = attachments::images_of(content)
        .iter()
        .map(|image| {
            format!(
                "[picture · {} · {}]",
                attachments::kind_name(&image.mime_type),
                attachments::size_words(attachments::decoded_len(image))
            )
        })
        .collect::<Vec<_>>();
    if pictures.is_empty() {
        return text;
    }
    if text.is_empty() {
        pictures.join("\n")
    } else {
        format!("{text}\n{}", pictures.join("\n"))
    }
}

fn user_message_text(message: &llm::UserMessage) -> String {
    match &message.content {
        llm::UserContent::Text(text) => text.clone(),
        llm::UserContent::Blocks(blocks) => content_text(blocks),
    }
}

fn content_text(content: &[llm::ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            llm::ContentBlock::Text(text) => Some(text.text.as_str()),
            llm::ContentBlock::Thinking(thinking) => Some(thinking.thinking.as_str()),
            llm::ContentBlock::Image(_) | llm::ContentBlock::ToolCall(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
fn tool_view_message(call: &llm::ToolCall, result: Option<&llm::ToolResultMessage>) -> Message {
    tool_view_message_with_status(call, result, "running…")
}

fn tool_view_message_with_status(
    call: &llm::ToolCall,
    result: Option<&llm::ToolResultMessage>,
    unmatched_label: &str,
) -> Message {
    // A call a driven agent made reads as GoshCoder's own tool of that kind.
    let local = agents::local_view(call);
    let call = local.as_ref().unwrap_or(call);
    if call.name == advisor::TOOL_NAME {
        return advisor_ui::card_with_status(call, result, unmatched_label);
    }
    if call.name == advisor::RESPONSE_TOOL_NAME {
        return advisor_ui::response_card(call, result);
    }
    let detail = result.map_or_else(String::new, |result| content_text(&result.content));
    let is_error = result
        .map(|result| result.is_error)
        .unwrap_or_else(|| unmatched_label.starts_with("failed"));
    // A successful edit shows the change itself, as pi's edit renderer does,
    // rather than the one-line "Edited path" the model receives.
    if call.name == "edit"
        && !is_error
        && let Some(result) = result
        && let Some(diff) = edit_diff(call, result)
    {
        return Message {
            role: MessageRole::Tool,
            title: tool_title(call),
            text: diff.lines().take(3).collect::<Vec<_>>().join("\n"),
            detail: diff,
            is_error,
            ..Message::default()
        };
    }
    let text = match result {
        None => unmatched_label.to_owned(),
        Some(_) if is_error => first_line(&detail),
        Some(_)
            if matches!(
                call.name.as_str(),
                "bash"
                    | "read"
                    | "grep"
                    | "find"
                    | "ls"
                    | "list"
                    | "planner_submit_plan"
                    | "web_search"
            ) =>
        {
            detail.lines().take(3).collect::<Vec<_>>().join("\n")
        }
        Some(_) => first_line(&detail),
    };
    Message {
        role: MessageRole::Tool,
        title: tool_title(call),
        text,
        detail,
        is_error,
        ..Message::default()
    }
}

/// A unified-style diff of an edit call: a hunk header when the tool
/// reported where the change landed (`firstChangedLine`, as in pi's edit
/// details), then the removed and added lines with the unchanged lines at
/// either end left out.
fn edit_diff(call: &llm::ToolCall, result: &llm::ToolResultMessage) -> Option<String> {
    // The edit tool reports its own diff, which covers every `edits[]`
    // entry; the arguments are only read for results recorded before it did.
    if let Some(diff) = result
        .details
        .as_ref()
        .and_then(|details| details.get("diff"))
        .and_then(serde_json::Value::as_str)
        .filter(|diff| !diff.is_empty())
    {
        return Some(diff.to_owned());
    }
    let text = |name: &str| call.arguments.get(name).and_then(serde_json::Value::as_str);
    let old_text = text("old_text").or_else(|| text("oldText"))?;
    let new_text = text("new_text").or_else(|| text("newText"))?;
    let old_lines = old_text.lines().collect::<Vec<_>>();
    let new_lines = new_text.lines().collect::<Vec<_>>();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(old, new)| old == new)
        .count();
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let removed = &old_lines[prefix..old_lines.len() - suffix];
    let added = &new_lines[prefix..new_lines.len() - suffix];
    let mut diff = Vec::new();
    if let Some(first) = result
        .details
        .as_ref()
        .and_then(|details| details.get("firstChangedLine"))
        .and_then(serde_json::Value::as_u64)
    {
        let start = first as usize + prefix;
        diff.push(format!(
            "@@ -{start},{} +{start},{} @@",
            removed.len(),
            added.len()
        ));
    }
    diff.extend(removed.iter().map(|line| format!("-{line}")));
    diff.extend(added.iter().map(|line| format!("+{line}")));
    (!diff.is_empty()).then(|| diff.join("\n"))
}

fn unmatched_tool_view_message(result: &llm::ToolResultMessage) -> Message {
    let detail = content_text(&result.content);
    Message {
        role: MessageRole::Tool,
        title: result.tool_name.clone(),
        text: first_line(&detail),
        detail,
        is_error: result.is_error,
        ..Message::default()
    }
}

fn tool_title(call: &llm::ToolCall) -> String {
    let argument = |name: &str| {
        call.arguments
            .get(name)
            .map(|value| {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned)
            })
            .unwrap_or_default()
    };
    match call.name.as_str() {
        "read" | "write" | "edit" | "ls" | "list" => {
            let path = argument("path");
            if path.is_empty() {
                call.name.clone()
            } else {
                format!("{} {path}", call.name)
            }
        }
        "grep" => {
            let pattern = argument("pattern");
            let path = argument("path");
            if path.is_empty() {
                format!("grep /{pattern}/")
            } else {
                format!("grep /{pattern}/ in {path}")
            }
        }
        "find" => format!("find {}", argument("pattern")),
        "bash" => format!("bash {}", first_line(&argument("command"))),
        "planner_submit_plan" => format!("submit plan {}", argument("filePath")),
        _ => {
            let arguments = summarize_tool_arguments(&call.arguments);
            if arguments.is_empty() {
                call.name.clone()
            } else {
                format!("{} {arguments}", call.name)
            }
        }
    }
}

/// Context use of the active session against the model's effective window.
/// `tokens` and `percent` are `None` right after a coding agent reports
/// compaction without a post-compaction token count yet.
struct ContextUsage {
    tokens: Option<u64>,
    limit: u64,
    percent: Option<u8>,
    cost: f64,
}

/// The part of [`ContextUsage`] that reads every message: the estimated
/// tokens of the next request and what the conversation has cost. Worth
/// keeping between frames; see [`TranscriptMemo`].
fn context_weight(state: &agent::State) -> (u64, f64) {
    // Before the first message nothing has been sent; the system prompt
    // alone is not "context used" to anyone reading the bar.
    let tokens = if state.messages.is_empty() {
        0
    } else {
        let tools = state
            .tools
            .iter()
            .map(agent::Tool::llm_tool)
            .collect::<Vec<_>>();
        stream::estimate_context_tokens_from(&state.system_prompt, &state.messages, &tools).tokens
    };
    (
        tokens,
        compaction::conversation_cost(&state.messages, &state.compactions),
    )
}

fn context_usage_of(state: &agent::State, session_id: &str, weight: (u64, f64)) -> ContextUsage {
    let live = if agents::is_agent_api(&state.model.api) {
        agents::bridge().and_then(|bridge| {
            bridge.context_usage(&state.model.provider, &state.model.id, session_id)
        })
    } else {
        None
    };
    context_usage_with(state, live, weight)
}

fn context_usage_with(
    state: &agent::State,
    live: Option<agents::ContextUsage>,
    (estimated_tokens, cost): (u64, f64),
) -> ContextUsage {
    let limit = live
        .and_then(|usage| usage.window)
        .filter(|&window| window > 0)
        .unwrap_or_else(|| context_limit(&state.model));
    let tokens = if state.messages.is_empty() {
        Some(0)
    } else {
        match live.map(|usage| usage.occupancy) {
            Some(agents::ContextOccupancy::Measured(used)) => Some(used),
            Some(agents::ContextOccupancy::UnknownAfterCompaction) => None,
            Some(agents::ContextOccupancy::Unreported) | None => Some(estimated_tokens),
        }
    };
    let percent = tokens.map(|used| {
        if limit == 0 {
            0
        } else {
            used.saturating_mul(100).saturating_div(limit).min(100) as u8
        }
    });
    ContextUsage {
        tokens,
        limit,
        percent,
        cost,
    }
}

/// How many tokens the model's context holds. For a coding agent GoshCoder
/// runs that is what the agent itself has said, once it has: the catalog's
/// figure for a model reached through an agent is a guess, and the agent
/// reports its tokens against its own.
fn context_limit(model: &llm::Model) -> u64 {
    if agents::is_agent_api(&model.api)
        && let Some(window) =
            agents::bridge().and_then(|bridge| bridge.window(&model.provider, &model.id))
    {
        return window;
    }
    model.context_window
}

/// What the session has done so far, for the sidebar's Activity section.
#[derive(Clone, Default)]
struct ActivitySummary {
    turns: usize,
    tools: usize,
    failed: usize,
    last_tool: Option<String>,
    files: Vec<(String, state::FileStatus)>,
    /// Cumulative tokens reported across assistant completions in this session
    /// (for native models; coding agents report authoritative totals via Bridge).
    session_tokens: u64,
}

#[cfg(test)]
fn activity_summary(messages: &[llm::Message]) -> ActivitySummary {
    activity_of(messages).0
}

/// The summary of a transcript, and every path its tool calls named: what
/// [`activity_with_arriving`] needs to add a reply that is still arriving.
/// This reads every message, so the sidebar keeps it between frames.
fn activity_of(messages: &[llm::Message]) -> (ActivitySummary, BTreeSet<String>) {
    let mut summary = ActivitySummary::default();
    let pairing = llm::ToolPairing::new(messages.iter().map(Some));
    let mut seen_paths = BTreeSet::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            llm::Message::User(user) => {
                let text = user_message_text(user);
                if !compaction::is_summary_message(message)
                    && session::branch_summary_text(&text).is_none()
                    && advisor::gate_message(&text).is_none()
                {
                    summary.turns += 1;
                }
            }
            llm::Message::Assistant(assistant) => {
                let u = &assistant.usage;
                let turn_tokens = if u.total_tokens > 0 {
                    u.total_tokens
                } else {
                    u.input
                        .saturating_add(u.output)
                        .saturating_add(u.cache_read)
                        .saturating_add(u.cache_write)
                };
                summary.session_tokens = summary.session_tokens.saturating_add(turn_tokens);
                for (block, content) in assistant.content.iter().enumerate() {
                    let llm::ContentBlock::ToolCall(call) = content else {
                        continue;
                    };
                    let failed = pairing.result_for(index, block).is_some_and(|answer| {
                        matches!(&messages[answer], llm::Message::ToolResult(result) if result.is_error)
                    });
                    note_tool_call(&mut summary, &mut seen_paths, call, failed);
                }
            }
            llm::Message::ToolResult(_) => {}
        }
    }
    (summary, seen_paths)
}

/// Counts one tool call in a summary.
fn note_tool_call(
    summary: &mut ActivitySummary,
    seen_paths: &mut BTreeSet<String>,
    call: &llm::ToolCall,
    failed: bool,
) {
    let local = agents::local_view(call);
    let call = local.as_ref().unwrap_or(call);
    summary.tools += 1;
    summary.last_tool = Some(tool_title(call));
    if failed {
        summary.failed += 1;
    }
    let path = call
        .arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if path.is_empty() {
        return;
    }
    let known = !seen_paths.insert(path.clone());
    if failed || !matches!(call.name.as_str(), "edit" | "write") {
        return;
    }
    // A write to a path the session never touched before is most likely a
    // new file; anything else is a change.
    let status = if call.name == "write" && !known {
        state::FileStatus::Added
    } else {
        state::FileStatus::Modified
    };
    if !summary.files.iter().any(|(file, _)| *file == path) {
        summary.files.push((path, status));
    }
}

/// A transcript's summary with a reply that is still arriving counted in:
/// its tool calls have no results yet, so none of them has failed.
fn activity_with_arriving(
    (finished, seen_paths): &(ActivitySummary, BTreeSet<String>),
    arriving: Option<&llm::Message>,
) -> ActivitySummary {
    let mut summary = finished.clone();
    if let Some(llm::Message::Assistant(assistant)) = arriving {
        let calls = assistant
            .content
            .iter()
            .filter_map(|content| match content {
                llm::ContentBlock::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect::<Vec<_>>();
        if !calls.is_empty() {
            let mut seen_paths = seen_paths.clone();
            for call in calls {
                note_tool_call(&mut summary, &mut seen_paths, call, false);
            }
        }
    }
    summary
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// 12,480: a token count as the sidebar prints it.
fn grouped_number(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// A path with the home directory written as `~`.
fn home_relative(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            let rest = &path[home.len()..];
            if rest.is_empty() || rest.starts_with('/') {
                format!("~{rest}")
            } else {
                path.to_owned()
            }
        }
        _ => path.to_owned(),
    }
}

/// What `/permissions` says: what holds now, and what that means.
const PERMISSIONS_USAGE: &str = "usage: /permissions [ask|full] [always]\n  ask           a coding agent asks before a step (the default)\n  full          yolo: it is allowed everything and asks nothing, for this session\n  full always   the same in every session on this computer, until you choose `ask always`";

/// The choices `/permissions` offers, with the one in force and the one
/// saved marked.
fn permission_choices(
    current: agents::Permissions,
    saved: agents::Permissions,
) -> Vec<state::Suggestion> {
    use agents::Permissions::{Ask, Full};
    [
        ("ask", "Agents ask before a step · this session", Ask, false),
        (
            "full",
            "Yolo: agents are allowed everything and ask nothing · this session",
            Full,
            false,
        ),
        (
            "full always",
            "Yolo in every session on this computer",
            Full,
            true,
        ),
        (
            "ask always",
            "Ask in every session, which is the default",
            Ask,
            true,
        ),
    ]
    .into_iter()
    .map(|(label, description, level, lasting)| {
        let mark = match (lasting, level == current, level == saved) {
            (false, true, _) => " · current",
            (true, _, true) => " · saved",
            _ => "",
        };
        state::Suggestion {
            label: label.to_owned(),
            description: format!("{description}{mark}"),
            value: format!("/permissions {label}"),
            execute: true,
        }
    })
    .collect()
}

fn agent_permissions_message(
    permissions: agents::Permissions,
    saved: agents::Permissions,
    agent_selected: bool,
    tools: bool,
) -> String {
    let kept = match (permissions, saved) {
        (agents::Permissions::Full, agents::Permissions::Full) => {
            "\nSaved: full in every session on this computer. `/permissions ask always` undoes that."
        }
        (_, agents::Permissions::Full) => {
            "\nSaved: full in every session on this computer, so the next session starts with it. `/permissions ask always` undoes that."
        }
        (agents::Permissions::Full, _) => {
            "\nThis session only. `/permissions full always` keeps it for every session."
        }
        _ => "",
    };
    let applies = if !agent_selected {
        "\nThis applies to the coding agents GoshCoder runs for you (claude-code, codex-cli, copilot-cli, grok-build, kimi-cli, mistral-vibe, opencode-cli, devin-cli, antigravity, kiro-cli, muse-code). The model selected now is not one of them."
    } else if !tools {
        "\nTools are off in this session (-tools=false), so an agent here is only consulted, read-only, and this changes nothing. Start without -tools=false to let it act."
    } else {
        ""
    };
    match permissions {
        agents::Permissions::Full => format!(
            "Agent permissions: full. From your next message on, a coding agent GoshCoder runs is allowed everything: all of its tools, nothing asked first, and no sandbox where its mode lifts one. Each is given them its own way: Claude Code bypassPermissions (--dangerously-skip-permissions); Codex approval policy never with the danger-full-access sandbox; Muse Code its Unrestricted profile; Antigravity, GitHub Copilot CLI and Grok Build started with their own switch for it; Kimi Code CLI, Mistral Vibe and Devin put in their own mode for it; Kiro its allow-all preset. OpenCode asks about nothing unless its own permissions say so, and what it then asks is answered yes.\nUse it only where a mistake cannot hurt: a container, or a checkout you can throw away. What the agent reads can tell it to do things, and nothing here will stop it. What an agent still refuses or asks in that mode (a deny rule of yours, Claude Code removing a critical path) is its own doing.\nPlanning and the advisor stay read-only. `/permissions ask` turns this off.{kept}{applies}"
        ),
        _ => format!(
            "Agent permissions: ask. A coding agent GoshCoder runs follows its own rules, and what it asks before a step is put to you. `/permissions full` lets it run without asking.{kept}{applies}"
        ),
    }
}

fn primary_billing(catalog: &catalog::Catalog, model: &llm::Model) -> Option<advisor::Billing> {
    if !runtime::model_is_selected(model) {
        return None;
    }
    let reference = format!("{}/{}", model.provider, model.id);
    let resolved = catalog.resolve_model(&reference).ok()?;
    let env_names: Vec<String> = resolved.auth().environment().keys().cloned().collect();
    Some(advisor::billing(
        &model.provider,
        resolved.auth().mechanism(),
        &env_names,
    ))
}

fn allowance_for_target(
    catalog: &catalog::Catalog,
    provider: &str,
    model_id: &str,
    required_auth: Option<catalog::AuthMechanism>,
) -> Option<agents::AllowanceSnapshot> {
    if provider.is_empty() || model_id.is_empty() {
        return None;
    }
    if let Some(bridge) = agents::bridge()
        && bridge.handles_provider(provider)
    {
        return Some(bridge.allowance(provider));
    }
    let reference = format!("{provider}/{model_id}");
    let resolved = match required_auth {
        Some(auth) => catalog.resolve_model_requiring(&reference, auth).ok(),
        None => catalog.resolve_model(&reference).ok(),
    }?;
    let scope = providers::auth_scope_for_resolved(&resolved);
    providers::rate_limits(provider, &scope)
}

fn effective_session_tokens(state: &agent::State, session_id: &str, summary_tokens: u64) -> u64 {
    if agents::is_agent_api(&state.model.api) {
        agents::bridge()
            .map(|bridge| {
                bridge
                    .session_tokens(&state.model.provider, &state.model.id, session_id)
                    .effective_total()
            })
            .unwrap_or(0)
    } else {
        summary_tokens
    }
}

fn runtime_sidebar(
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    state: &agent::State,
    view: &InteractiveView,
    context: &ContextUsage,
    title: Option<&str>,
    summary: &ActivitySummary,
) -> Vec<state::SidebarLine> {
    let now_ms = agents::now_epoch_ms();
    let name = title.unwrap_or("New Session").to_owned();
    let storage = if prepared.runtime.recording() {
        prepared.runtime.id().map_or_else(
            || "recording".to_owned(),
            |id| format!("recording · {}", short_id(&id)),
        )
    } else if prepared.runtime.read_only() {
        "read-only session".to_owned()
    } else {
        "not recording".to_owned()
    };
    let cwd = prepared
        .workspace
        .as_ref()
        .map(|workspace| workspace.root().display().to_string())
        .unwrap_or_else(|| prepared.config.workdir.display().to_string());
    let planner_state = prepared
        .planner
        .as_ref()
        .map(|planner| planner.manager().state());
    let mode = match planner_state.as_ref().map(|state| &state.phase) {
        Some(plannotator::Phase::Planning | plannotator::Phase::Executing) => "planner",
        _ => "normal",
    };
    let model = if runtime::model_is_selected(&state.model) {
        model_label(&state.model)
    } else {
        "no model".to_owned()
    };
    let billing = primary_billing(catalog, &state.model);
    let is_metered = billing.as_ref().is_some_and(|b| {
        matches!(
            b.kind,
            advisor::BillingKind::ApiUsage
                | advisor::BillingKind::CloudAccount
                | advisor::BillingKind::Gateway
        )
    });
    let mut lines = vec![
        state::SidebarLine::title(name),
        state::SidebarLine::accent(model),
    ];
    if let Some(b) = billing.as_ref() {
        lines.push(state::SidebarLine::meta(format!(
            "{} · {} thinking · {mode}",
            b.kind.short(),
            effective_thinking_level(state)
        )));
    } else {
        lines.push(state::SidebarLine::meta(format!(
            "{} thinking · {mode}",
            effective_thinking_level(state)
        )));
    }
    lines.push(state::SidebarLine::meta(storage));
    // Reflect the actual effective permission policy for the current phase.
    if agents::is_agent_api(&state.model.api)
        && let Some(bridge) = agents::bridge()
    {
        let planning = prepared
            .planner
            .as_ref()
            .is_some_and(|p| p.manager().state().phase == plannotator::Phase::Planning);
        match bridge.effective_coding_permissions(&state.model.provider, planning) {
            agents::Permissions::ReadOnly => {
                let tag = if bridge.is_audit_read_only() {
                    "read-only · independent audit"
                } else {
                    "read-only · planning"
                };
                lines.push(state::SidebarLine::meta(tag));
            }
            agents::Permissions::Full => {
                lines.push(state::SidebarLine::accent("full permissions · allow all"));
            }
            agents::Permissions::Ask => {}
        }
    }
    let token_line = match context.tokens {
        Some(tokens) => format!(
            "{} / {} tokens",
            grouped_number(tokens),
            grouped_number(context.limit)
        ),
        None => format!("— / {} tokens", grouped_number(context.limit)),
    };
    // Never show `$0.0000 spent` on subscription or coding-agent sessions:
    // zero metered API spend does not mean zero subscription usage.
    let percent_line = match context.percent {
        Some(percent) if is_metered && context.cost > 0.0 => {
            format!("{percent}% context · ${:.4} spent", context.cost)
        }
        Some(percent) => format!("{percent}% context"),
        None if is_metered && context.cost > 0.0 => {
            format!("compacted · ${:.4} spent", context.cost)
        }
        None => "compacted · awaiting update".to_owned(),
    };
    lines.extend([
        state::SidebarLine::blank(),
        state::SidebarLine::section("Context"),
        state::SidebarLine::progress(context.percent.unwrap_or(0)),
        state::SidebarLine::meta(token_line),
        state::SidebarLine::meta(percent_line),
    ]);
    let session_id = prepared.request_session_id();
    let sess_tokens = effective_session_tokens(state, &session_id, summary.session_tokens);
    if sess_tokens > 0 {
        lines.push(state::SidebarLine::meta(format!(
            "session: {} tokens",
            compact_number(sess_tokens)
        )));
    }
    if runtime::model_is_selected(&state.model) {
        let primary_allowance =
            allowance_for_target(catalog, &state.model.provider, &state.model.id, None);
        let show_unavailable = agents::is_agent_api(&state.model.api)
            || billing
                .as_ref()
                .is_some_and(|b| b.kind == advisor::BillingKind::Subscription);
        lines.extend(advisor_ui::allowance_lines(
            primary_allowance.as_ref(),
            show_unavailable,
            now_ms,
        ));
    }

    let busy = state.is_streaming || view.turn_pending || view.background.is_some();
    if busy || summary.tools > 0 {
        lines.extend([
            state::SidebarLine::blank(),
            state::SidebarLine::section("Activity"),
        ]);
        if busy {
            let activity = if view.retry.is_some() {
                "Retrying".to_owned()
            } else {
                live_activity(view, state)
            };
            lines.push(state::SidebarLine {
                kind: state::SidebarKind::Active,
                value: activity,
            });
        }
        let mut counts = vec![if busy {
            format!("turn {}", summary.turns.max(1))
        } else {
            plural(summary.turns, "turn", "turns")
        }];
        counts.push(plural(summary.tools, "tool", "tools"));
        if !summary.files.is_empty() {
            counts.push(format!(
                "{} changed",
                plural(summary.files.len(), "file", "files")
            ));
        }
        if summary.failed > 0 {
            counts.push(format!("{} failed", summary.failed));
        }
        lines.push(state::SidebarLine::meta(counts.join(" · ")));
        if view.queued_count > 0 {
            lines.push(state::SidebarLine::meta(format!(
                "follow-up queued: {}",
                view.queued_count
            )));
        }
        if let Some(tool) = &summary.last_tool {
            lines.push(state::SidebarLine::meta(first_line(tool)));
        }
        const SHOWN_FILES: usize = 6;
        for (path, status) in summary.files.iter().rev().take(SHOWN_FILES) {
            lines.push(state::SidebarLine {
                kind: state::SidebarKind::File { status: *status },
                value: path.clone(),
            });
        }
        if summary.files.len() > SHOWN_FILES {
            lines.push(state::SidebarLine::meta(format!(
                "… {} more",
                summary.files.len() - SHOWN_FILES
            )));
        }
    }
    let advisor_overview = prepared.advisor.overview();
    let advisor_allowance = if advisor_overview.settings.enabled {
        let target = advisor_overview.settings.target();
        allowance_for_target(catalog, &target.provider, &target.model, target.auth)
    } else {
        None
    };
    let advisor_lines =
        advisor_ui::sidebar_with_allowance(&advisor_overview, advisor_allowance.as_ref(), now_ms);
    if !advisor_lines.is_empty() {
        lines.push(state::SidebarLine::blank());
        lines.extend(advisor_lines);
        // A coding agent has no tool of GoshCoder's: it reaches the advisor
        // through the helper it is given, and GoshCoder asks for it when a
        // turn that changed files ends. Said, since neither can be seen
        // until it happens.
        if agents::is_agent_api(&state.model.api) && agents_relay::advises() {
            lines.push(state::SidebarLine::meta("the agent can consult it"));
            lines.push(state::SidebarLine::meta("reviewed when a turn ends"));
        }
    }
    let arbitrator_allowance =
        if advisor_overview.settings.enabled && advisor_overview.settings.arbitrator.enabled {
            let target = advisor_overview.settings.arbitrator.target();
            allowance_for_target(catalog, &target.provider, &target.model, target.auth)
        } else {
            None
        };
    let arbitrator_lines = advisor_ui::arbitrator_sidebar_with_allowance(
        &advisor_overview,
        arbitrator_allowance.as_ref(),
        now_ms,
    );
    if !arbitrator_lines.is_empty() {
        lines.push(state::SidebarLine::blank());
        lines.extend(arbitrator_lines);
    }
    if prepared.auto.is_active() {
        let auto_overview = prepared.auto.overview(
            &prepared.runtime,
            &prepared.advisor,
            prepared.ralph.as_ref(),
        );
        let auto_lines = auto_ui::sidebar_lines(&auto_overview);
        if !auto_lines.is_empty() {
            lines.push(state::SidebarLine::blank());
            lines.extend(auto_lines);
        }
    }
    if let Some(planner_state) = planner_state
        && !planner_state.items.is_empty()
    {
        lines.extend([
            state::SidebarLine::blank(),
            state::SidebarLine::section("Plan"),
        ]);
        lines.extend(planner_state.items.iter().map(|item| state::SidebarLine {
            kind: state::SidebarKind::Todo {
                complete: item.completed,
            },
            value: item.text.clone(),
        }));
    }
    lines.extend([
        state::SidebarLine::blank(),
        state::SidebarLine::section("Workspace"),
        state::SidebarLine::path(home_relative(&cwd)),
        state::SidebarLine::blank(),
        state::SidebarLine::brand(format!("● GoshCoder v{}", ui_version())),
    ]);
    lines
}

fn format_reasoning_badge(level: &str) -> String {
    let trimmed = level.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        trimmed.to_ascii_uppercase()
    }
}

/// Converts verbose provider/model identifiers (such as
/// `openrouter/google/gemini-neon`, `gpt-6.3-astra`, or
/// `typesafe/jev-1.14-20261014`) into a readable 1-line display name for the
/// compact Engineering Team roster, while keeping full raw identifiers in the
/// expanded detail view.
fn short_team_model_name(provider: &str, id: &str, display_name: Option<&str>) -> String {
    let raw = if !id.trim().is_empty() {
        id.trim()
    } else if let Some(name) = display_name.filter(|n| !n.trim().is_empty()) {
        name.trim()
    } else {
        provider.trim()
    };
    agents::humanize_model_name(raw, display_name)
}

/// Resolved model name, delivery mechanism, billing designation, provenance,
/// and effective reasoning effort for one Engineering Team role card.
struct RoleIdentityDisplay {
    model_short: String,
    provider_subtitle: String,
    provider_name: String,
    billing_label: String,
    model_detail: String,
    identity_detail: Option<String>,
    effective_thinking: String,
    reasoning_detail: String,
}

fn provider_clamped_effort(provider: &str, requested: &str) -> String {
    let req = requested.trim();
    if req.is_empty() {
        return String::new();
    }
    match (
        provider.trim().to_ascii_lowercase().as_str(),
        req.to_ascii_lowercase().as_str(),
    ) {
        ("codex-cli", "max") => "xhigh".to_owned(),
        ("claude-code", "minimal") => "low".to_owned(),
        _ => req.to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_role_identity_display(
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    provider: &str,
    model_id: &str,
    display_name: Option<&str>,
    required_auth: Option<catalog::AuthMechanism>,
    requested_thinking: &str,
    allowance: Option<&agents::AllowanceSnapshot>,
) -> RoleIdentityDisplay {
    let provider = provider.trim();
    let model_id = model_id.trim();
    let provider_name = provider_usage::short_provider_name(provider);

    // Resolve billing designation from catalog auth without mutating billing identity.
    let reference = if !provider.is_empty() && !model_id.is_empty() {
        format!("{provider}/{model_id}")
    } else {
        String::new()
    };
    let catalog_billing = if !reference.is_empty() {
        let resolved = match required_auth {
            Some(auth) => catalog.resolve_model_requiring(&reference, auth).ok(),
            None => catalog.resolve_model(&reference).ok(),
        };
        if let Some(ref res) = resolved {
            let env_names: Vec<String> = res.auth().environment().keys().cloned().collect();
            Some(advisor::billing(
                provider,
                res.auth().mechanism(),
                &env_names,
            ))
        } else if let Ok(Some(ra)) = catalog.resolve_auth(provider) {
            let env_names: Vec<String> = ra.environment().keys().cloned().collect();
            Some(advisor::billing(provider, ra.mechanism(), &env_names))
        } else {
            None
        }
    } else {
        None
    };

    if agents::is_agent_provider(provider) {
        let cwd = prepared
            .workspace
            .as_ref()
            .map(|w| w.root())
            .or(Some(prepared.config.workdir.as_path()));
        let resolved = agents::bridge()
            .map(|b| b.resolve_model_identity(provider, model_id))
            .unwrap_or_else(|| agents::resolve_agent_model_identity(provider, model_id, cwd));
        let model_short = resolved.display_model_name();
        let has_reported_plan = allowance.is_some_and(|s| {
            s.kind == agents::AllowanceKind::Reported
                || s.plan_label
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty())
        });
        let billing_label = if let Some(ref detail) = resolved.billing_detail {
            detail.clone()
        } else {
            match catalog_billing.as_ref().map(|b| b.kind) {
                Some(advisor::BillingKind::ApiUsage) => "API key".to_owned(),
                Some(advisor::BillingKind::CloudAccount) => "Cloud API".to_owned(),
                Some(advisor::BillingKind::Gateway) => "Gateway".to_owned(),
                Some(advisor::BillingKind::Subscription) => "Subscription".to_owned(),
                Some(advisor::BillingKind::AgentSignIn) | None => {
                    if has_reported_plan
                        || matches!(
                            provider.to_ascii_lowercase().as_str(),
                            "claude-code" | "muse-code"
                        )
                    {
                        "Subscription".to_owned()
                    } else {
                        "Agent sign-in".to_owned()
                    }
                }
            }
        };
        let provider_subtitle = match resolved.source.compact_tag() {
            Some(tag) => format!("{provider_name} · {billing_label} · {tag}"),
            None => format!("{provider_name} · {billing_label}"),
        };
        let model_detail = match resolved.resolved_id.as_deref() {
            Some(actual) if !actual.eq_ignore_ascii_case(model_id) && !model_id.is_empty() => {
                format!("{provider}/{actual} (via {model_id})")
            }
            Some(actual) => format!("{provider}/{actual}"),
            None => format!("{provider}/{model_id} (unverified)"),
        };

        // Determine effective reasoning effort including any provider-side clamping.
        let req_clean = requested_thinking.trim();
        let clamped_static = provider_clamped_effort(provider, req_clean);
        let (effective_thinking, reasoning_detail) =
            if let Some(ref clamped_from) = resolved.effort_clamped_from {
                if let Some(ref eff) = resolved.effective_effort {
                    (
                        eff.clone(),
                        format!("{clamped_from} (effective: {eff} · provider-clamped)"),
                    )
                } else {
                    (
                        clamped_static.clone(),
                        format!("{clamped_from} (provider default · clamped)"),
                    )
                }
            } else if let Some(ref rt_eff) = resolved.effective_effort {
                if !req_clean.is_empty() && !rt_eff.eq_ignore_ascii_case(req_clean) {
                    (rt_eff.clone(), format!("{req_clean} (effective: {rt_eff})"))
                } else {
                    (rt_eff.clone(), rt_eff.clone())
                }
            } else if !req_clean.is_empty() && !clamped_static.eq_ignore_ascii_case(req_clean) {
                (
                    clamped_static.clone(),
                    format!("{req_clean} (effective: {clamped_static} · provider-clamped)"),
                )
            } else {
                (req_clean.to_owned(), req_clean.to_owned())
            };

        return RoleIdentityDisplay {
            model_short,
            provider_subtitle,
            provider_name,
            billing_label,
            model_detail,
            identity_detail: Some(resolved.source.detail_label().to_owned()),
            effective_thinking,
            reasoning_detail,
        };
    }

    // Standard direct / gateway / metered API provider.
    let model_short = short_team_model_name(provider, model_id, display_name);
    let billing_label = match catalog_billing.as_ref().map(|b| b.kind) {
        Some(advisor::BillingKind::Subscription) => "Subscription".to_owned(),
        Some(advisor::BillingKind::Gateway) => "Gateway".to_owned(),
        Some(advisor::BillingKind::CloudAccount) => "Cloud API".to_owned(),
        Some(advisor::BillingKind::AgentSignIn) => "Agent sign-in".to_owned(),
        Some(advisor::BillingKind::ApiUsage) | None => "Metered API".to_owned(),
    };
    let provider_subtitle = if !provider_name.is_empty() {
        format!("{provider_name} · {billing_label}")
    } else {
        String::new()
    };
    let req_clean = requested_thinking.trim().to_owned();
    RoleIdentityDisplay {
        model_short,
        provider_subtitle,
        provider_name,
        billing_label,
        model_detail: if !reference.is_empty() {
            reference
        } else {
            model_id.to_owned()
        },
        identity_detail: None,
        effective_thinking: req_clean.clone(),
        reasoning_detail: req_clean,
    }
}

fn format_last_event_detail(role_act: Option<&activity::RoleActivity>, now_ms: i64) -> String {
    match role_act {
        Some(act) => match act.since_last_event_ms(now_ms) {
            Some(age) if !act.last_activity.trim().is_empty() => format!(
                "{} ago ({})",
                activity::format_age_ms(age),
                first_line(&act.last_activity)
            ),
            Some(age) => format!("{} ago", activity::format_age_ms(age)),
            None if !act.last_activity.trim().is_empty() => first_line(&act.last_activity),
            None => "none yet".to_owned(),
        },
        None => "none yet".to_owned(),
    }
}

fn format_jev_compact_status(d: &auto_lifecycle::DecisionHistoryEntry) -> (String, bool) {
    let outcome_word = match d.policy_outcome.as_str() {
        "accepted" | "transitioned" => "Accepted",
        "retained" | "retained-low-confidence" => "Retained",
        "paused-low-confidence" | "paused-budget" | "paused" => "Paused",
        "deterministic-hardening-complete" => "Completed",
        "deterministic-policy" => "Policy",
        "user-override" => "User override",
        "profile-reapplied" | "profile-reapplied-audit-restarted" => "Profile reapplied",
        "awaiting-approval" => "Awaiting approval",
        "audit-recovered" => "Recovered",
        other if !other.is_empty() => other,
        _ => "Recorded",
    };
    let is_det = matches!(
        d.decision_authority,
        auto_lifecycle::DecisionAuthority::DeterministicPolicy
            | auto_lifecycle::DecisionAuthority::DeterministicFallback
    );
    let is_override = d.decision_authority == auto_lifecycle::DecisionAuthority::UserOverride;
    let warn = d.policy_outcome.contains("paused") || d.policy_outcome.contains("error");
    match (d.effective_confidence(), d.applied_threshold) {
        (Some(conf), Some(thr)) => (
            format!(
                "{outcome_word} · {:.0}% / {:.0}%",
                conf * 100.0,
                thr * 100.0
            ),
            warn,
        ),
        (Some(conf), None) => (format!("{outcome_word} · {:.0}%", conf * 100.0), warn),
        (None, _) if is_override => (outcome_word.to_owned(), warn),
        (None, _) if is_det => {
            if outcome_word == "Policy" {
                ("Deterministic policy".to_owned(), warn)
            } else {
                (format!("Deterministic · {outcome_word}"), warn)
            }
        }
        (None, _) => (format!("{outcome_word} · conf unavailable"), warn),
    }
}

fn build_team_sidebar(
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    state: &agent::State,
    view: &InteractiveView,
    context: &ContextUsage,
    title: Option<&str>,
    summary: &ActivitySummary,
) -> (state::TeamSidebarView, String) {
    use activity::{ActivityState, RoleId};

    let now_ms = activity::now_ms();
    let act_snap = prepared.activity.snapshot();
    let auto_overview = prepared.auto.overview(
        &prepared.runtime,
        &prepared.advisor,
        prepared.ralph.as_ref(),
    );
    let auto_state = prepared.auto.state_snapshot();
    let advisor_overview = prepared.advisor.overview();
    let bg_jobs = prepared.background.list();
    let session_id = prepared.request_session_id();
    let sess_tokens = effective_session_tokens(state, &session_id, summary.session_tokens);
    let billing = primary_billing(catalog, &state.model);
    let is_metered = billing.as_ref().is_some_and(|b| {
        matches!(
            b.kind,
            advisor::BillingKind::ApiUsage
                | advisor::BillingKind::CloudAccount
                | advisor::BillingKind::Gateway
        )
    });
    let storage = if prepared.runtime.recording() {
        prepared.runtime.id().map_or_else(
            || "recording".to_owned(),
            |id| format!("recording · {}", short_id(&id)),
        )
    } else if prepared.runtime.read_only() {
        "read-only".to_owned()
    } else {
        "not recording".to_owned()
    };
    let cwd = prepared
        .workspace
        .as_ref()
        .map(|workspace| workspace.root().display().to_string())
        .unwrap_or_else(|| prepared.config.workdir.display().to_string());
    let planner_state = prepared
        .planner
        .as_ref()
        .map(|planner| planner.manager().state());
    let plan_items = planner_state
        .as_ref()
        .map(|p| {
            p.items
                .iter()
                .map(|i| (i.completed, i.text.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let primary_allowance = if runtime::model_is_selected(&state.model) {
        allowance_for_target(catalog, &state.model.provider, &state.model.id, None)
    } else {
        None
    };
    let advisor_target = advisor_overview.settings.target();
    let advisor_allowance = if advisor_overview.settings.enabled && advisor_target.is_configured() {
        allowance_for_target(
            catalog,
            &advisor_target.provider,
            &advisor_target.model,
            advisor_target.auth,
        )
    } else {
        None
    };
    let arb_target = advisor_overview.settings.arbitrator.target();
    let arb_allowance = if advisor_overview.settings.enabled
        && advisor_overview.settings.arbitrator.enabled
        && arb_target.is_configured()
    {
        allowance_for_target(
            catalog,
            &arb_target.provider,
            &arb_target.model,
            arb_target.auth,
        )
    } else {
        None
    };

    // Detect if another role is actively blocking the executor turn so the
    // Executor card never falsely appears to be generating output independently.
    let advisor_act = act_snap.role(RoleId::Advisor);
    let arb_act = act_snap.role(RoleId::Arbitrator);
    let jev_act = act_snap.role(RoleId::DecisionEngine);
    let sum_act = act_snap.role(RoleId::Summarizer);
    let exec_act = act_snap.role(RoleId::Executor);

    let advisor_busy = advisor_act.is_some_and(|a| a.state.is_active())
        || advisor_overview
            .active
            .as_ref()
            .is_some_and(|a| a.kind == advisor_runtime::ActiveKind::Consultation);
    let arb_busy = arb_act.is_some_and(|a| a.state.is_active())
        || advisor_overview
            .active
            .as_ref()
            .is_some_and(|a| a.kind == advisor_runtime::ActiveKind::Arbitration);
    let jev_busy = jev_act.is_some_and(|a| a.state.is_active());
    let sum_busy = sum_act.is_some_and(|a| a.state.is_active());

    // -----------------------------------------------------------------------
    // 1. Executor role card
    let exec_eff_thinking = effective_thinking_level(state);
    let exec_identity = if runtime::model_is_selected(&state.model) {
        Some(resolve_role_identity_display(
            prepared,
            catalog,
            &state.model.provider,
            &state.model.id,
            Some(&state.model.name),
            None,
            &exec_eff_thinking,
            primary_allowance.as_ref(),
        ))
    } else {
        None
    };
    let exec_model_short = exec_identity
        .as_ref()
        .map(|i| i.model_short.clone())
        .unwrap_or_else(|| "No model".to_owned());
    let exec_provider_subtitle = exec_identity
        .as_ref()
        .map(|i| i.provider_subtitle.clone())
        .unwrap_or_default();
    let exec_badge_thinking = exec_identity
        .as_ref()
        .map(|i| i.effective_thinking.as_str())
        .filter(|t| !t.is_empty())
        .unwrap_or(&exec_eff_thinking);
    let (exec_status, exec_elapsed, exec_active, exec_waiting, exec_warning, exec_error) =
        if advisor_busy && !exec_act.is_some_and(|a| a.state == ActivityState::ExecutingTool) {
            (
                "Waiting for advisor".to_owned(),
                None,
                false,
                true,
                false,
                false,
            )
        } else if arb_busy {
            (
                "Waiting for arbitration".to_owned(),
                None,
                false,
                true,
                false,
                false,
            )
        } else if jev_busy {
            (
                "Waiting for Jev".to_owned(),
                None,
                false,
                true,
                false,
                false,
            )
        } else if sum_busy {
            (
                "Waiting for summarizer".to_owned(),
                None,
                false,
                true,
                false,
                false,
            )
        } else if let Some(act) = exec_act.filter(|a| a.state.is_active()) {
            let mut st = act.state;
            let mut txt = act.display_summary_at(now_ms);
            if st == ActivityState::ReceivingModelOutput && !streaming_message_has_text(state) {
                if streaming_message_has_thinking(state) {
                    txt = "Thinking".to_owned();
                } else {
                    st = ActivityState::WaitingForModel;
                    txt = "Waiting for model".to_owned();
                }
            }
            let el = act.elapsed_ms(now_ms).map(activity::format_elapsed_ms);
            (
                txt,
                el,
                !st.is_waiting(),
                st.is_waiting(),
                matches!(
                    st,
                    ActivityState::RateLimited | ActivityState::RetryingProvider
                ),
                false,
            )
        } else if state.is_streaming || view.turn_pending {
            let txt = live_activity(view, state);
            let el = view
                .activity_since
                .map(|s| activity::format_elapsed_ms(s.elapsed().as_millis() as u64));
            let wait = txt.starts_with("Waiting");
            (txt, el, !wait, wait, false, false)
        } else if auto_overview.active_background_jobs > 0
            && (view.waiting_for_background
                || auto_state.phase == auto_lifecycle::LifecyclePhase::Hardening)
        {
            (
                "Waiting for background job".to_owned(),
                None,
                false,
                true,
                false,
                false,
            )
        } else if auto_state.paused {
            ("Paused".to_owned(), None, false, false, true, false)
        } else if exec_act.is_some_and(|a| a.state == ActivityState::Failed) {
            ("Failed".to_owned(), None, false, false, false, true)
        } else {
            ("Ready".to_owned(), None, false, false, false, false)
        };

    let exec_spend = if is_metered {
        format!(
            "session ${:.4} · task exec ${:.4}",
            context.cost, auto_overview.executor_cost_usd
        )
    } else if auto_overview.executor_is_subscription
        || billing
            .as_ref()
            .is_some_and(|b| b.kind == advisor::BillingKind::Subscription)
    {
        "subscription-backed (metered $0.0000)".to_owned()
    } else if context.cost > 0.0 {
        format!("session ${:.4}", context.cost)
    } else {
        "unavailable / $0.0000".to_owned()
    };
    let exec_reasoning_detail = if let Some(ref id) = exec_identity {
        if !state
            .thinking_level
            .eq_ignore_ascii_case(&id.effective_thinking)
        {
            format!(
                "{} (effective: {})",
                state.thinking_level, id.effective_thinking
            )
        } else {
            id.reasoning_detail.clone()
        }
    } else if state.thinking_level == exec_eff_thinking {
        exec_eff_thinking.clone()
    } else {
        format!("{} (effective: {exec_eff_thinking})", state.thinking_level)
    };
    let mut exec_details = vec![
        (
            "Model".to_owned(),
            exec_identity
                .as_ref()
                .map(|i| i.model_detail.clone())
                .unwrap_or_else(|| model_label(&state.model)),
        ),
        (
            "Provider".to_owned(),
            exec_identity
                .as_ref()
                .map(|i| i.provider_name.clone())
                .unwrap_or_else(|| "none".to_owned()),
        ),
        ("Reasoning".to_owned(), exec_reasoning_detail),
        (
            "Billing".to_owned(),
            exec_identity
                .as_ref()
                .map(|i| i.billing_label.clone())
                .or_else(|| billing.as_ref().map(|b| b.label.clone()))
                .unwrap_or_else(|| "unknown".to_owned()),
        ),
        ("Activity".to_owned(), exec_status.clone()),
        (
            "Last event".to_owned(),
            format_last_event_detail(exec_act, now_ms),
        ),
        ("Context".to_owned(), format_status_context(context)),
        (
            "Tools".to_owned(),
            format!(
                "{} · {} · {} failed",
                plural(summary.turns, "turn", "turns"),
                plural(summary.tools, "tool", "tools"),
                summary.failed
            ),
        ),
        (
            "Session tokens".to_owned(),
            if sess_tokens > 0 {
                compact_number(sess_tokens)
            } else {
                "0".to_owned()
            },
        ),
        ("Expenditure".to_owned(), exec_spend),
        (
            "Rate limits".to_owned(),
            advisor_ui::format_allowance_summary(primary_allowance.as_ref(), now_ms),
        ),
    ];
    if let Some(ident) = exec_identity
        .as_ref()
        .and_then(|i| i.identity_detail.as_ref())
    {
        exec_details.insert(1, ("Identity".to_owned(), ident.clone()));
    }
    if let Some(diff) = auto_overview
        .profile_drift
        .diffs
        .iter()
        .find(|d| d.role == "executor")
    {
        exec_details.insert(
            1,
            (
                "Configured".to_owned(),
                format!(
                    "{} (DRIFT vs runtime {}; run /auto profile reapply)",
                    diff.configured, diff.effective
                ),
            ),
        );
    }
    if let Some(tool) = summary.last_tool.as_deref() {
        exec_details.insert(5, ("Current/Last tool".to_owned(), first_line(tool)));
    }
    if let Some(el) = exec_elapsed.as_deref() {
        exec_details.insert(6, ("Turn duration".to_owned(), el.to_owned()));
    }
    if let Some(blocking) = exec_act.and_then(|a| a.blocking_operation.as_deref()) {
        exec_details.insert(5, ("Blocking".to_owned(), blocking.to_owned()));
    }

    let exec_card = state::TeamRoleCard {
        role: RoleId::Executor,
        role_label: "Executor".to_owned(),
        reasoning_badge: format_reasoning_badge(exec_badge_thinking),
        model_short: exec_model_short,
        provider_subtitle: exec_provider_subtitle,
        elapsed: exec_elapsed,
        status_line: exec_status,
        active: exec_active,
        waiting: exec_waiting,
        warning: exec_warning,
        error: exec_error,
        details: exec_details,
    };

    // -----------------------------------------------------------------------
    // 2. Advisor role card (NEVER appears consulting merely because configured!)
    let adv_enabled = advisor_overview.settings.enabled && advisor_target.is_configured();
    let adv_identity = adv_enabled.then(|| {
        resolve_role_identity_display(
            prepared,
            catalog,
            &advisor_target.provider,
            &advisor_target.model,
            None,
            advisor_target.auth,
            &advisor_overview.settings.thinking,
            advisor_allowance.as_ref(),
        )
    });
    let adv_model_short = adv_identity
        .as_ref()
        .map(|i| i.model_short.clone())
        .unwrap_or_else(|| "Off".to_owned());
    let adv_provider_subtitle = adv_identity
        .as_ref()
        .map(|i| i.provider_subtitle.clone())
        .unwrap_or_default();
    let adv_badge = adv_identity
        .as_ref()
        .map(|i| format_reasoning_badge(&i.effective_thinking))
        .unwrap_or_default();
    let (adv_status, adv_elapsed, adv_active, adv_waiting, adv_warning, adv_error) =
        if let Some(act) = advisor_act.filter(|a| a.state.is_active()) {
            let el = act.elapsed_ms(now_ms).map(activity::format_elapsed_ms);
            (
                act.display_summary_at(now_ms),
                el,
                !act.state.is_waiting(),
                act.state.is_waiting(),
                matches!(
                    act.state,
                    ActivityState::RateLimited | ActivityState::RetryingProvider
                ),
                false,
            )
        } else if let Some(active) = advisor_overview
            .active
            .as_ref()
            .filter(|a| a.kind == advisor_runtime::ActiveKind::Consultation)
        {
            let detail = if !active.note.is_empty() {
                active.note.clone()
            } else if !active.reason.is_empty() {
                first_line(&active.reason)
            } else {
                "Consulting advisor".to_owned()
            };
            (
                detail,
                Some(activity::format_elapsed_ms(
                    active.elapsed.as_millis() as u64
                )),
                true,
                false,
                false,
                false,
            )
        } else if !adv_enabled {
            ("Off".to_owned(), None, false, false, false, false)
        } else if advisor_overview.snapshot.standoff {
            (
                "Standoff · paused".to_owned(),
                None,
                false,
                false,
                true,
                false,
            )
        } else if let Some(obj) = advisor_overview.snapshot.objection.as_ref() {
            (
                format!("Objection #{} pending", obj.consultation),
                None,
                false,
                false,
                true,
                false,
            )
        } else if let Some(fail) = advisor_overview.last_failure.as_ref() {
            (
                format!("Unavailable · {}", first_line(&fail.failure)),
                None,
                false,
                false,
                false,
                true,
            )
        } else if let Some(last) = advisor_overview.last.as_ref() {
            (
                format!("Standby · last: {}", last.status),
                None,
                false,
                false,
                false,
                false,
            )
        } else {
            ("Standby".to_owned(), None, false, false, false, false)
        };

    let adv_role_mode = if advisor_overview
        .last
        .as_ref()
        .is_some_and(|r| r.substituted_by_arbitrator)
    {
        "substitute (arbitrator)"
    } else if advisor_overview
        .last
        .as_ref()
        .is_some_and(|r| !r.fallback.is_empty())
    {
        "fallback"
    } else {
        "primary"
    };
    let adv_last_verdict = advisor_overview.last.as_ref().map_or_else(
        || "none yet".to_owned(),
        |r| format!("#{} {} ({})", r.id, r.status, first_line(&r.summary)),
    );
    let adv_objection_detail = advisor_overview.snapshot.objection.as_ref().map_or_else(
        || "none".to_owned(),
        |o| {
            format!(
                "#{} {} — {}",
                o.consultation,
                o.status.as_str(),
                first_line(&o.summary)
            )
        },
    );
    let adv_spend = if auto_overview.advisor_is_subscription {
        "subscription-backed".to_owned()
    } else {
        format!(
            "session ${:.4} · task ${:.4}",
            advisor_overview.totals.metered_cost_usd, auto_overview.advisor_cost_usd
        )
    };
    let mut adv_details = vec![
        (
            "Model".to_owned(),
            adv_identity
                .as_ref()
                .map(|i| i.model_detail.clone())
                .unwrap_or_else(|| "off".to_owned()),
        ),
        (
            "Provider".to_owned(),
            adv_identity
                .as_ref()
                .map(|i| format!("{} · {}", i.provider_name, i.billing_label))
                .unwrap_or_else(|| "off".to_owned()),
        ),
        (
            "Reasoning".to_owned(),
            adv_identity
                .as_ref()
                .map(|i| i.reasoning_detail.clone())
                .unwrap_or_else(|| "off".to_owned()),
        ),
        ("Role status".to_owned(), adv_role_mode.to_owned()),
        ("Phase".to_owned(), adv_status.clone()),
        (
            "Duration".to_owned(),
            adv_elapsed.clone().unwrap_or_else(|| {
                advisor_overview
                    .last
                    .as_ref()
                    .map(|r| format!("last {}", activity::format_elapsed_ms(r.duration_ms)))
                    .unwrap_or_else(|| "idle".to_owned())
            }),
        ),
        (
            "Counts / Limits".to_owned(),
            format!(
                "task {}/{} · sess {}/{} · rev {}/{}",
                advisor_overview.snapshot.task_requests,
                advisor_overview.snapshot.limits.per_task,
                advisor_overview.snapshot.session_requests,
                advisor_overview.snapshot.limits.per_session,
                advisor_overview.snapshot.rounds,
                advisor_overview.settings.max_revision_rounds
            ),
        ),
        ("Latest verdict".to_owned(), adv_last_verdict),
        ("Pending objection".to_owned(), adv_objection_detail),
        (
            "Timeout / Retries".to_owned(),
            format!(
                "{}s · {} retries (timeout retry: {})",
                advisor_overview.settings.timeout_seconds,
                advisor_overview.settings.retries,
                if advisor_overview.settings.retry_on_timeout {
                    "on"
                } else {
                    "off"
                }
            ),
        ),
        (
            "Last event".to_owned(),
            format_last_event_detail(advisor_act, now_ms),
        ),
        ("Expenditure".to_owned(), adv_spend),
        (
            "Rate limits".to_owned(),
            advisor_ui::format_allowance_summary(advisor_allowance.as_ref(), now_ms),
        ),
    ];
    if let Some(ident) = adv_identity
        .as_ref()
        .and_then(|i| i.identity_detail.as_ref())
    {
        adv_details.insert(1, ("Identity".to_owned(), ident.clone()));
    }
    let advisor_card = state::TeamRoleCard {
        role: RoleId::Advisor,
        role_label: "Advisor".to_owned(),
        reasoning_badge: adv_badge,
        model_short: adv_model_short,
        provider_subtitle: adv_provider_subtitle,
        elapsed: adv_elapsed,
        status_line: adv_status,
        active: adv_active,
        waiting: adv_waiting,
        warning: adv_warning,
        error: adv_error,
        details: adv_details,
    };

    // -----------------------------------------------------------------------
    // 3. Arbitrator role card (standby must NEVER appear busy)
    let arb_enabled = advisor_overview.settings.enabled
        && advisor_overview.settings.arbitrator.enabled
        && arb_target.is_configured();
    let arb_identity = arb_enabled.then(|| {
        resolve_role_identity_display(
            prepared,
            catalog,
            &arb_target.provider,
            &arb_target.model,
            None,
            arb_target.auth,
            &advisor_overview.settings.arbitrator.thinking,
            arb_allowance.as_ref(),
        )
    });
    let arb_model_short = arb_identity
        .as_ref()
        .map(|i| i.model_short.clone())
        .unwrap_or_else(|| "Off".to_owned());
    let arb_provider_subtitle = arb_identity
        .as_ref()
        .map(|i| i.provider_subtitle.clone())
        .unwrap_or_default();
    let arb_badge = arb_identity
        .as_ref()
        .map(|i| format_reasoning_badge(&i.effective_thinking))
        .unwrap_or_default();
    let arb_problem = advisor_overview
        .arbitrator_target
        .as_ref()
        .and_then(|t| t.problem.as_ref());
    let (arb_status, arb_elapsed, arb_active, arb_waiting, arb_warning, arb_error) =
        if let Some(act) = arb_act.filter(|a| a.state.is_active()) {
            let el = act.elapsed_ms(now_ms).map(activity::format_elapsed_ms);
            (
                act.display_summary_at(now_ms),
                el,
                !act.state.is_waiting(),
                act.state.is_waiting(),
                matches!(
                    act.state,
                    ActivityState::RateLimited | ActivityState::RetryingProvider
                ),
                false,
            )
        } else if let Some(active) = advisor_overview
            .active
            .as_ref()
            .filter(|a| a.kind == advisor_runtime::ActiveKind::Arbitration)
        {
            (
                if active.note.is_empty() {
                    "Consulting arbitrator".to_owned()
                } else {
                    active.note.clone()
                },
                Some(activity::format_elapsed_ms(
                    active.elapsed.as_millis() as u64
                )),
                true,
                false,
                false,
                false,
            )
        } else if !arb_enabled {
            ("Off".to_owned(), None, false, false, false, false)
        } else if arb_problem.is_some() {
            ("Unavailable".to_owned(), None, false, false, true, false)
        } else {
            ("Standby".to_owned(), None, false, false, false, false)
        };

    let arb_substitute_conflict = if advisor_overview
        .last
        .as_ref()
        .is_some_and(|r| r.substituted_by_arbitrator)
    {
        "barred from arbitrating own substitute verdict"
    } else if advisor_overview.settings.allow_arbitrator_as_substitute {
        "authorized substitute (conflict-barred if used)"
    } else {
        "independent only (substitution off)"
    };
    let arb_last_outcome = advisor_overview.last_arbitration.as_ref().map_or_else(
        || "none yet".to_owned(),
        |r| format!("#{} {} — {}", r.id, r.outcome, first_line(&r.summary)),
    );
    let mut arb_details = vec![
        (
            "Model".to_owned(),
            arb_identity
                .as_ref()
                .map(|i| i.model_detail.clone())
                .unwrap_or_else(|| "off".to_owned()),
        ),
        (
            "Provider".to_owned(),
            arb_identity
                .as_ref()
                .map(|i| format!("{} · {}", i.provider_name, i.billing_label))
                .unwrap_or_else(|| "off".to_owned()),
        ),
        (
            "Reasoning".to_owned(),
            arb_identity
                .as_ref()
                .map(|i| i.reasoning_detail.clone())
                .unwrap_or_else(|| "off".to_owned()),
        ),
        ("State".to_owned(), arb_status.clone()),
        (
            "Counts / Limits".to_owned(),
            format!(
                "task {}/{} · sess {}/{}",
                advisor_overview.snapshot.arbitrations_task,
                advisor_overview.snapshot.arbitration_limits.per_task,
                advisor_overview.snapshot.arbitrations_session,
                advisor_overview.snapshot.arbitration_limits.per_session
            ),
        ),
        (
            "Current dispute".to_owned(),
            advisor_overview
                .snapshot
                .last_dispute
                .map(|d| d.title().to_owned())
                .unwrap_or_else(|| "none".to_owned()),
        ),
        (
            "Substitute rule".to_owned(),
            arb_substitute_conflict.to_owned(),
        ),
        ("Latest outcome".to_owned(), arb_last_outcome),
        (
            "Expenditure".to_owned(),
            if auto_overview.arbitrator_is_subscription {
                "subscription-backed".to_owned()
            } else {
                format!(
                    "session ${:.4} · task ${:.4}",
                    advisor_overview.arbitration_totals.metered_cost_usd,
                    auto_overview.arbitrator_cost_usd
                )
            },
        ),
        (
            "Rate limits".to_owned(),
            advisor_ui::format_allowance_summary(arb_allowance.as_ref(), now_ms),
        ),
    ];
    if let Some(ident) = arb_identity
        .as_ref()
        .and_then(|i| i.identity_detail.as_ref())
    {
        arb_details.insert(1, ("Identity".to_owned(), ident.clone()));
    }
    let arbitrator_card = state::TeamRoleCard {
        role: RoleId::Arbitrator,
        role_label: "Arbitrator".to_owned(),
        reasoning_badge: arb_badge,
        model_short: arb_model_short,
        provider_subtitle: arb_provider_subtitle,
        elapsed: arb_elapsed,
        status_line: arb_status,
        active: arb_active,
        waiting: arb_waiting,
        warning: arb_warning,
        error: arb_error,
        details: arb_details,
    };

    // -----------------------------------------------------------------------
    // 4. Decision engine (Jev) role card
    let jev_provider_id = match auto_overview.settings.decision.provider {
        decision::DecisionProvider::OpenRouter => "openrouter",
        decision::DecisionProvider::TypeSafe => "typesafe",
    };
    let jev_model_id = if !auto_overview.decision_engine.trim().is_empty() {
        auto_overview.decision_engine.as_str()
    } else if !auto_overview.settings.decision.model.trim().is_empty() {
        auto_overview.settings.decision.model.as_str()
    } else {
        "Jev"
    };
    let jev_identity = resolve_role_identity_display(
        prepared,
        catalog,
        jev_provider_id,
        jev_model_id,
        None,
        auto_overview.settings.decision.auth,
        "",
        None,
    );
    let jev_model_short = jev_identity.model_short;
    let jev_provider_subtitle = jev_identity.provider_subtitle;
    let (jev_status, jev_elapsed, jev_active, jev_waiting, jev_warning, jev_error) =
        if let Some(act) = jev_act.filter(|a| a.state.is_active()) {
            let el = act.elapsed_ms(now_ms).map(activity::format_elapsed_ms);
            (
                act.display_summary_at(now_ms),
                el,
                !act.state.is_waiting(),
                act.state.is_waiting(),
                matches!(
                    act.state,
                    ActivityState::RateLimited | ActivityState::RetryingProvider
                ),
                false,
            )
        } else if let Some(last) = auto_overview.last_decision.as_ref() {
            let (st, warn) = format_jev_compact_status(last);
            (st, None, false, false, warn, false)
        } else if !prepared.auto.is_active() {
            ("Idle (Manual)".to_owned(), None, false, false, false, false)
        } else {
            ("Idle".to_owned(), None, false, false, false, false)
        };

    let mut jev_details = vec![
        (
            "Requested model".to_owned(),
            auto_overview.settings.decision.model.clone(),
        ),
        (
            "Resolved model".to_owned(),
            auto_overview.decision_engine.clone(),
        ),
        ("State".to_owned(), jev_status.clone()),
        (
            "Last event".to_owned(),
            format_last_event_detail(jev_act, now_ms),
        ),
    ];
    if let Some(last) = auto_overview.last_decision.as_ref() {
        jev_details.push(("Trigger".to_owned(), last.trigger.clone()));
        jev_details.push((
            "Jev recommendation".to_owned(),
            if last.jev_recommendation.is_empty() {
                last.selected_profile.clone()
            } else {
                last.jev_recommendation.clone()
            },
        ));
        jev_details.push(("Confidence".to_owned(), last.format_confidence()));
        jev_details.push((
            "Required threshold".to_owned(),
            last.applied_threshold
                .map(|t| format!("{:.0}%", t * 100.0))
                .unwrap_or_else(|| "n/a".to_owned()),
        ));
        jev_details.push(("Policy outcome".to_owned(), last.policy_outcome.clone()));
        jev_details.push((
            "Authority".to_owned(),
            last.decision_authority.as_str().to_owned(),
        ));
    }
    jev_details.push((
        "Decisions".to_owned(),
        format!(
            "task {}/{} · session {}/{}",
            auto_overview.decisions_task,
            auto_overview.settings.decision.max_decisions_per_task,
            auto_overview.decisions_session,
            auto_overview.settings.decision.max_decisions_per_session
        ),
    ));
    jev_details.push((
        "Metered spend".to_owned(),
        format!("${:.4}", auto_overview.decision_cost_usd),
    ));
    let jev_card = state::TeamRoleCard {
        role: RoleId::DecisionEngine,
        role_label: "Decision engine".to_owned(),
        reasoning_badge: String::new(),
        model_short: jev_model_short,
        provider_subtitle: jev_provider_subtitle,
        elapsed: jev_elapsed,
        status_line: jev_status,
        active: jev_active,
        waiting: jev_waiting,
        warning: jev_warning,
        error: jev_error,
        details: jev_details,
    };

    // -----------------------------------------------------------------------
    // 5. Context summarizer (Haiku) role card
    let sum_cfg = &auto_overview.settings.summarizer;
    let sum_configured = sum_cfg.enabled || !sum_cfg.model.trim().is_empty();
    let sum_identity = sum_configured.then(|| {
        resolve_role_identity_display(
            prepared,
            catalog,
            &sum_cfg.provider,
            &sum_cfg.model,
            None,
            sum_cfg.auth,
            &sum_cfg.thinking,
            None,
        )
    });
    let sum_model_short = sum_identity
        .as_ref()
        .map(|i| i.model_short.clone())
        .unwrap_or_else(|| "Off".to_owned());
    let sum_provider_subtitle = sum_identity
        .as_ref()
        .map(|i| i.provider_subtitle.clone())
        .unwrap_or_default();
    let sum_badge = if sum_configured {
        if sum_cfg.thinking.trim().is_empty() {
            "OFF".to_owned()
        } else {
            format_reasoning_badge(&sum_cfg.thinking)
        }
    } else {
        String::new()
    };
    let (sum_status, sum_elapsed, sum_active, sum_waiting, sum_warning, sum_error) =
        if let Some(act) = sum_act.filter(|a| a.state.is_active()) {
            let el = act.elapsed_ms(now_ms).map(activity::format_elapsed_ms);
            (
                act.display_summary_at(now_ms),
                el,
                !act.state.is_waiting(),
                act.state.is_waiting(),
                matches!(
                    act.state,
                    ActivityState::RateLimited | ActivityState::RetryingProvider
                ),
                false,
            )
        } else if sum_act.is_some_and(|a| a.state == ActivityState::Failed) {
            ("Failed".to_owned(), None, false, false, false, true)
        } else if !sum_cfg.enabled {
            ("Off".to_owned(), None, false, false, false, false)
        } else {
            ("Idle".to_owned(), None, false, false, false, false)
        };
    let sum_details = vec![
        (
            "Model".to_owned(),
            if sum_configured {
                auto_overview.summarizer.clone()
            } else {
                "off".to_owned()
            },
        ),
        (
            "Reasoning".to_owned(),
            if sum_cfg.thinking.trim().is_empty() {
                "off".to_owned()
            } else {
                sum_cfg.thinking.clone()
            },
        ),
        ("State".to_owned(), sum_status.clone()),
        (
            "Last event".to_owned(),
            format_last_event_detail(sum_act, now_ms),
        ),
        (
            "Tokens".to_owned(),
            format!(
                "in {} · out {}",
                compact_number(auto_state.budgets.summarizer.input_tokens),
                compact_number(auto_state.budgets.summarizer.output_tokens)
            ),
        ),
        (
            "Calls / Limits".to_owned(),
            format!(
                "task {}/{} · session {}/{}",
                auto_overview.summarizations_task,
                sum_cfg.max_calls_per_task,
                auto_state.summarizations_in_session,
                sum_cfg.max_calls_per_session
            ),
        ),
        (
            "Last summary".to_owned(),
            auto_state
                .last_handover
                .as_ref()
                .map(|h| first_line(&h.authoritative.original_user_objective))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "none yet".to_owned()),
        ),
        (
            "Metered spend".to_owned(),
            format!("${:.4}", auto_overview.summarizer_cost_usd),
        ),
    ];
    let summarizer_card = state::TeamRoleCard {
        role: RoleId::Summarizer,
        role_label: "Summarizer".to_owned(),
        reasoning_badge: sum_badge,
        model_short: sum_model_short,
        provider_subtitle: sum_provider_subtitle,
        elapsed: sum_elapsed,
        status_line: sum_status,
        active: sum_active,
        waiting: sum_waiting,
        warning: sum_warning,
        error: sum_error,
        details: sum_details,
    };

    // -----------------------------------------------------------------------
    // 6. Mission manager (Ralph) role card — driven directly by authoritative
    //    `auto_overview.ralph_status` so compact & expanded sidebar match CLI!
    let ralph_loop = prepared
        .ralph
        .as_ref()
        .and_then(|r| r.current().ok().flatten());
    let (ralph_status, ralph_active, ralph_warning, ralph_error, ralph_details) =
        match &auto_overview.ralph_status {
            auto_lifecycle::RalphLifecycleStatus::Active {
                name,
                iteration,
                max_iterations,
                owned_by_other_session,
            } => {
                let max_str = if *max_iterations > 0 {
                    max_iterations.to_string()
                } else {
                    "∞".to_owned()
                };
                let status = if *owned_by_other_session {
                    format!("Active (prior session) · iter {iteration}/{max_str}")
                } else {
                    format!("Active · iter {iteration}/{max_str}")
                };
                let mut details = vec![
                    ("State".to_owned(), status.clone()),
                    ("Mission".to_owned(), name.clone()),
                    (
                        "Iteration".to_owned(),
                        if *max_iterations > 0 {
                            format!("{iteration} / {max_iterations}")
                        } else {
                            format!("{iteration} (unbounded)")
                        },
                    ),
                ];
                if let Some(ref lp) = ralph_loop
                    && lp.reflect_every > 0
                {
                    details.push((
                        "Reflection".to_owned(),
                        format!(
                            "every {} · last at {}",
                            lp.reflect_every, lp.last_reflection_at
                        ),
                    ));
                }
                (status, true, false, false, details)
            }
            auto_lifecycle::RalphLifecycleStatus::Suspended {
                name,
                iteration,
                max_iterations,
            } => {
                let max_str = if *max_iterations > 0 {
                    max_iterations.to_string()
                } else {
                    "∞".to_owned()
                };
                let status = format!("Suspended · iter {iteration}/{max_str}");
                let details = vec![
                    ("State".to_owned(), status.clone()),
                    ("Mission".to_owned(), name.clone()),
                    (
                        "Iteration".to_owned(),
                        if *max_iterations > 0 {
                            format!("{iteration} / {max_iterations} (preserved)")
                        } else {
                            format!("{iteration} (preserved)")
                        },
                    ),
                    (
                        "Suspension".to_owned(),
                        format!(
                            "{} phase (preserves exact iteration count)",
                            auto_state.phase.title()
                        ),
                    ),
                    (
                        "Resumes when".to_owned(),
                        "required audit/hardening gates pass".to_owned(),
                    ),
                ];
                (status, false, false, false, details)
            }
            auto_lifecycle::RalphLifecycleStatus::NotYetCreated => {
                let status = if auto_state.ralph_mission_authorized {
                    "Authorized · not created".to_owned()
                } else {
                    "Not created".to_owned()
                };
                let details = vec![("State".to_owned(), status.clone())];
                (status, false, false, false, details)
            }
            auto_lifecycle::RalphLifecycleStatus::DisabledByConfig => {
                let status = "Disabled".to_owned();
                let details = vec![("State".to_owned(), status.clone())];
                (status, false, false, false, details)
            }
            auto_lifecycle::RalphLifecycleStatus::MissingOrDamaged { detail } => {
                let status = "Damaged".to_owned();
                let details = vec![
                    ("State".to_owned(), status.clone()),
                    ("Error".to_owned(), detail.clone()),
                ];
                (status, false, true, true, details)
            }
        };
    let ralph_card = state::TeamRoleCard {
        role: RoleId::MissionManager,
        role_label: "Mission manager".to_owned(),
        reasoning_badge: String::new(),
        model_short: "Ralph".to_owned(),
        provider_subtitle: String::new(),
        elapsed: None,
        status_line: ralph_status,
        active: ralph_active,
        waiting: false,
        warning: ralph_warning,
        error: ralph_error,
        details: ralph_details,
    };

    // -----------------------------------------------------------------------
    // 7. Lifecycle card
    let mut lifecycle_details = vec![
        ("Phase".to_owned(), auto_overview.phase.title().to_owned()),
        (
            "Stage state".to_owned(),
            auto_overview.stage_state.title().to_owned(),
        ),
        (
            "Active profile".to_owned(),
            if auto_overview.active_profile.is_empty() {
                "none".to_owned()
            } else {
                auto_overview.active_profile.clone()
            },
        ),
        ("Mode source".to_owned(), auto_overview.mode_source.clone()),
    ];
    if let Some(ref prereq) = auto_overview.unmet_prerequisite {
        lifecycle_details.push(("Prerequisite".to_owned(), first_line(prereq)));
    }
    if auto_overview.profile_drift.has_drift() {
        lifecycle_details.push((
            "Profile drift".to_owned(),
            format!(
                "{} (run /auto profile reapply)",
                auto_overview.profile_drift.summary_line()
            ),
        ));
    }
    if let Some(ref ret) = auto_state.return_profile {
        lifecycle_details.push(("Return profile".to_owned(), ret.clone()));
    }
    if let Some(ref cat) = auto_overview.current_category {
        let cx = auto_overview
            .current_complexity
            .map(|c| format!(" (complexity {c}/10)"))
            .unwrap_or_default();
        lifecycle_details.push(("Classification".to_owned(), format!("{cat}{cx}")));
    }
    if let Some(ref audit_st) = auto_overview.active_audit_status {
        lifecycle_details.push(("Audit status".to_owned(), audit_st.clone()));
    }
    if let Some(ref ap) = auto_overview.audit_advisor_approval_summary {
        lifecycle_details.push(("Audit approval".to_owned(), first_line(ap)));
    }
    lifecycle_details.push((
        "Audit cycles".to_owned(),
        format!(
            "{}/{} unique · {} attempts · {} restarts",
            auto_overview.audits_completed,
            auto_overview.settings.audit.max_audits_per_task,
            auto_overview.audit_attempts,
            auto_overview.audit_restarts,
        ),
    ));
    if let Some(ref prev_reason) = auto_overview.next_audit_schedule.previous_audit_reason {
        lifecycle_details.push(("Previous audit".to_owned(), prev_reason.clone()));
    }
    lifecycle_details.push((
        "Next audit".to_owned(),
        auto_overview.next_audit_schedule.summary.clone(),
    ));
    lifecycle_details.push((
        "Findings".to_owned(),
        format!(
            "open {} · blocking {} · suspected {}",
            auto_overview.open_audit_findings,
            auto_overview.blocking_audit_findings,
            auto_overview.suspected_audit_findings
        ),
    ));
    if auto_state.phase == auto_lifecycle::LifecyclePhase::Hardening
        || auto_overview.hardening_cycles > 0
    {
        lifecycle_details.push((
            "Hardening".to_owned(),
            format!(
                "cycles {} · turns {}/{} · resolved={} · advisor={}",
                auto_overview.hardening_cycles,
                auto_overview.hardening_continuation_turns,
                auto_overview.settings.max_hardening_continuation_turns,
                auto_overview.hardening_resolution_submitted,
                auto_overview.hardening_advisor_reviewed
            ),
        ));
    }
    lifecycle_details.push((
        "Next checkpoint".to_owned(),
        auto_overview.next_checkpoint.clone(),
    ));
    lifecycle_details.push((
        "Known metered task".to_owned(),
        format!(
            "${:.4} (exec ${:.4} · adv ${:.4} · arb ${:.4} · jev ${:.4} · sum ${:.4})",
            auto_overview.total_metered_cost_usd,
            auto_overview.executor_cost_usd,
            auto_overview.advisor_cost_usd,
            auto_overview.arbitrator_cost_usd,
            auto_overview.decision_cost_usd,
            auto_overview.summarizer_cost_usd
        ),
    ));
    if let Some(ref reason) = auto_overview.pause_reason {
        lifecycle_details.push(("Pause reason".to_owned(), first_line(reason)));
    }
    if let Some(ref rec) = auto_overview.paused_verified_hardening_notice {
        lifecycle_details.push(("Recovery ready".to_owned(), first_line(rec)));
    }
    if let Some(ref rec) = auto_overview.completed_stage1_recovery_notice {
        lifecycle_details.push(("Recovery ready".to_owned(), first_line(rec)));
    }
    if let Some(ref rec) = auto_overview.completed_stage2_recovery_notice {
        lifecycle_details.push(("Recovery ready".to_owned(), first_line(rec)));
    }
    let lifecycle_card = state::LifecycleCard {
        phase_label: auto_overview.phase.title().to_owned(),
        profile_label: auto_overview.active_profile.clone(),
        findings_open: auto_overview.open_audit_findings,
        blocking_open: auto_overview.blocking_audit_findings,
        jobs_running: auto_overview.active_background_jobs,
        paused: auto_overview.paused,
        active: prepared.auto.is_active()
            && !auto_overview.paused
            && !auto_overview.phase.is_terminal_or_halted(),
        details: lifecycle_details,
    };

    // -----------------------------------------------------------------------
    // 8. Background verification card (present when jobs exist)
    let background_card = if !bg_jobs.is_empty() {
        let primary_job = bg_jobs
            .iter()
            .find(|j| j.status.is_active())
            .or_else(|| bg_jobs.last());
        primary_job.map(|job| {
            let elapsed = Some(activity::format_elapsed_ms(job.elapsed_ms(now_ms)));
            let (status_line, active, warning) = match job.status {
                background::BackgroundJobStatus::Running => {
                    let note = if !job.last_activity_note.trim().is_empty()
                        && !job.last_activity_note.starts_with("Started")
                    {
                        first_line(&job.last_activity_note)
                    } else {
                        "Waiting for completion before continuing".to_owned()
                    };
                    (note, true, false)
                }
                background::BackgroundJobStatus::UnmonitoredExternal => (
                    "External job (provider hides PID/exit)".to_owned(),
                    true,
                    true,
                ),
                background::BackgroundJobStatus::Completed => {
                    let msg = match job.exit_code {
                        Some(0) => "Completed · exit 0".to_owned(),
                        Some(code) => format!("Completed · exit {code}"),
                        None => format!("Completed · {}", job.verification_status.as_str()),
                    };
                    (
                        msg,
                        false,
                        job.verification_status != background::BackgroundVerificationStatus::Passed,
                    )
                }
                background::BackgroundJobStatus::Failed => (
                    format!(
                        "Failed{}",
                        job.exit_code
                            .map(|c| format!(" (exit {c})"))
                            .unwrap_or_default()
                    ),
                    false,
                    true,
                ),
                background::BackgroundJobStatus::TimedOut => (
                    "Timed out · verification unconfirmed".to_owned(),
                    false,
                    true,
                ),
                background::BackgroundJobStatus::Cancelled => {
                    ("Cancelled".to_owned(), false, false)
                }
                background::BackgroundJobStatus::Unverifiable => (
                    "Unverifiable · fresh verification required".to_owned(),
                    false,
                    true,
                ),
            };
            let mut details = vec![
                (
                    "Counts".to_owned(),
                    format!(
                        "{} running · {} completed",
                        auto_overview.active_background_jobs,
                        auto_overview.completed_background_jobs
                    ),
                ),
                ("Job ID".to_owned(), job.id.clone()),
                ("Label".to_owned(), job.display_label()),
                ("Phase".to_owned(), job.lifecycle_phase.clone()),
                ("Executor".to_owned(), job.executor.clone()),
                ("Status".to_owned(), job.status.as_str().to_owned()),
                (
                    "Verification".to_owned(),
                    job.verification_status.as_str().to_owned(),
                ),
                (
                    "Timeout".to_owned(),
                    format_timeout_short(job.timeout_seconds),
                ),
            ];
            if let Some(pid) = job.pid {
                let pgid_note = job.pgid.map(|g| format!(" (pgid {g})")).unwrap_or_default();
                details.push(("Process".to_owned(), format!("pid {pid}{pgid_note}")));
            }
            if let Some(ref log) = job.log_path {
                details.push(("Log".to_owned(), home_relative(log)));
            }
            if let Some(code) = job.exit_code {
                details.push(("Exit code".to_owned(), code.to_string()));
            }
            if let Some(ref lim) = job.monitoring_limitation {
                details.push(("Limitation".to_owned(), first_line(lim)));
            }
            if let Some(ref res) = job.completion_result {
                details.push(("Result".to_owned(), first_line(res)));
            }
            state::BackgroundCard {
                running_count: auto_overview.active_background_jobs,
                completed_count: auto_overview.completed_background_jobs,
                elapsed,
                headline: job.display_label(),
                status_line,
                active,
                warning,
                details,
            }
        })
    } else {
        None
    };

    let provider_usage = build_provider_usage_for_sidebar(
        prepared,
        catalog,
        state,
        &auto_overview,
        &auto_state,
        &advisor_overview,
        &session_id,
        now_ms,
    );
    let context_summary = match context.percent {
        Some(pct) => format!("{pct}% · {}", format_status_context(context)),
        None => format_status_context(context),
    };
    let failover_card = auto_overview.active_failover.as_ref().map(|af| {
        let reset_note = af.known_reset_at_ms.map(|ms| {
            let rem = ms.saturating_sub(now_ms);
            if rem > 0 {
                format!("resets in {}", activity::format_elapsed_ms(rem as u64))
            } else {
                "reset window reached".to_owned()
            }
        });
        // S14: Determine billing label from actual resolved/pinned authentication & billing
        // mechanism rather than assuming every coding agent is subscription-backed!
        let exec_prov = &af.effective_team.executor.provider;
        let exec_ov = catalog.auth_overview(exec_prov);
        let eff_mech = af.effective_team.executor.auth.or(exec_ov.active);
        let billing_note = match eff_mech {
            Some(mech) => {
                let b = advisor::billing(exec_prov, mech, &exec_ov.environment);
                match b.kind {
                    advisor::BillingKind::Subscription => "Subscription-backed".to_owned(),
                    advisor::BillingKind::AgentSignIn => {
                        format!("{} (sign-in unverified)", b.label)
                    }
                    advisor::BillingKind::ApiUsage
                    | advisor::BillingKind::Gateway
                    | advisor::BillingKind::CloudAccount => "Authorized metered API".to_owned(),
                }
            }
            None => "Unconfigured authentication".to_owned(),
        };
        let mut details = vec![
            ("Original profile".to_owned(), af.original_profile.clone()),
            ("Original team".to_owned(), af.original_team.summary()),
            ("Failed role".to_owned(), af.failed_role.as_str().to_owned()),
            (
                "Failure class".to_owned(),
                af.failure_class.as_str().to_owned(),
            ),
            (
                "Restoration policy".to_owned(),
                auto_overview
                    .settings
                    .failover
                    .restoration_policy
                    .as_str()
                    .to_owned(),
            ),
        ];
        if af.awaiting_user_approval {
            details.push(("Proposal ID".to_owned(), af.failover_id.clone()));
            details.push((
                "Action".to_owned(),
                format!(
                    "Run /failover approve --proposal-id {} or /failover restore",
                    af.failover_id
                ),
            ));
        }
        state::FailoverStatusCard {
            configured_profile: af.original_profile.clone(),
            effective_summary: af.effective_team.summary(),
            reason: af.reason.clone(),
            billing_note,
            reset_note,
            awaiting_approval: af.awaiting_user_approval,
            pending_restore: af.restoration_pending,
            details,
        }
    });

    let git_card = if auto_overview.settings.git.mode != git_auto::GitAutomationMode::Manual
        || auto_overview.git_state.last_checkpoint.is_some()
        || auto_overview.git_state.pending_publication.is_some()
        || auto_overview.git_state.last_failure.is_some()
    {
        let last_cp = auto_overview
            .git_state
            .last_checkpoint
            .as_ref()
            .map(|c| c.short_sha.clone());
        let last_pub = auto_overview
            .git_state
            .last_published
            .as_ref()
            .map(|c| c.short_sha.clone());
        let pend_pub = auto_overview
            .git_state
            .pending_publication
            .as_ref()
            .map(|p| {
                format!(
                    "{} -> {}/{}",
                    &p.target_sha[..p.target_sha.len().min(10)],
                    p.remote_name,
                    p.destination_branch
                )
            });
        let fail_note = auto_overview.git_state.last_failure.clone();
        let summary_line = if fail_note.is_some() {
            "publish failed".to_owned()
        } else if pend_pub.is_some() {
            "push pending".to_owned()
        } else if let Some(ref p) = last_pub {
            format!("pub {p}")
        } else if let Some(ref c) = last_cp {
            format!("cp {c}")
        } else {
            "ready".to_owned()
        };
        let mut details = vec![
            (
                "Mode".to_owned(),
                auto_overview.settings.git.mode.title().to_owned(),
            ),
            (
                "Checkpoints".to_owned(),
                auto_overview.git_state.checkpoints_in_task.to_string(),
            ),
            (
                "Publications".to_owned(),
                auto_overview.git_state.publications_in_task.to_string(),
            ),
            (
                "Authorized repos".to_owned(),
                auto_overview
                    .settings
                    .git
                    .authorized_repositories
                    .len()
                    .to_string(),
            ),
        ];
        if let Some(ref pub_rec) = auto_overview.git_state.last_published {
            details.push((
                "Target branch".to_owned(),
                format!("{}/{}", pub_rec.remote_name, pub_rec.destination_branch),
            ));
        }
        Some(state::GitStatusCard {
            mode_label: auto_overview.settings.git.mode.title().to_owned(),
            summary_line,
            last_checkpoint: last_cp,
            last_publication: last_pub,
            pending_publication: pend_pub,
            failure_note: fail_note.clone(),
            warning: auto_overview.git_state.pending_publication.is_some(),
            error: fail_note.is_some(),
            details,
        })
    } else {
        None
    };

    let pending_config = auto_overview
        .pending_config_activation
        .as_ref()
        .map(|p| format!("{} ({} keys)", p.summary, p.changed_keys_count));

    let team_sidebar = state::TeamSidebarView {
        enabled: true,
        mode_badge: prepared.auto.mode().title().to_owned(),
        session_title: title.unwrap_or("New Session").to_owned(),
        storage_note: storage,
        context_percent: context.percent,
        context_summary,
        roles: vec![
            exec_card,
            advisor_card,
            arbitrator_card,
            jev_card,
            summarizer_card,
            ralph_card,
        ],
        lifecycle: lifecycle_card,
        background: background_card,
        failover: failover_card,
        git_status: git_card,
        pending_config,
        provider_usage,
        workspace_path: home_relative(&cwd),
        version: ui_version().to_owned(),
        plan_items,
    };

    // Concise status-bar summary for narrow (<96-column) terminals where the
    // right-hand sidebar collapses behind F3/F4.
    let mut hint_parts = Vec::new();
    if prepared.auto.is_active() {
        hint_parts.push(prepared.auto.mode().title().to_owned());
        hint_parts.push(auto_overview.phase.title().to_owned());
        if auto_overview.blocking_audit_findings > 0 {
            hint_parts.push(format!("{}B", auto_overview.blocking_audit_findings));
        }
    }
    if auto_overview.active_failover.is_some() {
        hint_parts.push("FAILOVER".to_owned());
    }
    if auto_overview.settings.git.mode != git_auto::GitAutomationMode::Manual {
        hint_parts.push(format!("git:{}", auto_overview.settings.git.mode.as_str()));
    }
    if auto_overview.pending_config_activation.is_some() {
        hint_parts.push("cfg-pending".to_owned());
    }
    if auto_overview
        .mission_scope
        .as_ref()
        .is_some_and(|m| m.pending_clarification.is_some())
    {
        hint_parts.push("scope-pending".to_owned());
    }
    if auto_overview.active_background_jobs > 0 {
        hint_parts.push(format!("{} bg", auto_overview.active_background_jobs));
    }
    if let Some(pct) = context.percent {
        hint_parts.push(format!("{pct}% ctx"));
    }
    let team_hint = hint_parts.join(" · ");
    (team_sidebar, team_hint)
}

#[allow(clippy::too_many_arguments)]
fn build_provider_usage_for_sidebar(
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    state: &agent::State,
    auto_overview: &auto_runtime::AutoOverview,
    auto_state: &auto_lifecycle::PersistedAutoState,
    advisor_overview: &advisor_runtime::Overview,
    session_id: &str,
    now_ms: i64,
) -> provider_usage::ProviderUsageView {
    let mut configured_targets = Vec::new();
    let mut push_target = |role_label: &str,
                           provider: &str,
                           model: &str,
                           model_name: Option<&str>,
                           required_auth: Option<catalog::AuthMechanism>,
                           is_active_role: bool| {
        let provider = provider.trim();
        let model = model.trim();
        if provider.is_empty() || model.is_empty() {
            return;
        }
        let reference = format!("{provider}/{model}");
        let resolved = match required_auth {
            Some(auth) => catalog.resolve_model_requiring(&reference, auth).ok(),
            None => catalog.resolve_model(&reference).ok(),
        };
        let (billing_kind, auth_scope) = if let Some(ref res) = resolved {
            let env_names: Vec<String> = res.auth().environment().keys().cloned().collect();
            let b = advisor::billing(provider, res.auth().mechanism(), &env_names);
            (b.kind, providers::auth_scope_for_resolved(res))
        } else if agents::is_agent_provider(provider) {
            (advisor::BillingKind::AgentSignIn, "agent-signin".to_owned())
        } else if let Ok(Some(ra)) = catalog.resolve_auth(provider) {
            let env_names: Vec<String> = ra.environment().keys().cloned().collect();
            let b = advisor::billing(provider, ra.mechanism(), &env_names);
            let scope =
                providers::auth_scope_for(ra.mechanism().as_str(), ra.source(), ra.api_key());
            (b.kind, scope)
        } else if catalog.auth_overview(provider).active == Some(catalog::AuthMechanism::OauthLogin)
        {
            (advisor::BillingKind::Subscription, "oauth".to_owned())
        } else {
            (advisor::BillingKind::ApiUsage, "api".to_owned())
        };
        let allowance = allowance_for_target(catalog, provider, model, required_auth);
        let openrouter_balance = if provider.eq_ignore_ascii_case("openrouter") {
            providers::openrouter_balance(&auth_scope)
        } else {
            None
        };
        let (model_id_effective, model_short, billing_detail) =
            if agents::is_agent_provider(provider) {
                let cwd = prepared
                    .workspace
                    .as_ref()
                    .map(|w| w.root())
                    .or(Some(prepared.config.workdir.as_path()));
                let ident = agents::bridge()
                    .map(|b| b.resolve_model_identity(provider, model))
                    .unwrap_or_else(|| agents::resolve_agent_model_identity(provider, model, cwd));
                let eff_id = ident.effective_id_or_requested().to_owned();
                let short = ident.display_model_name();
                (eff_id, short, ident.billing_detail)
            } else {
                (
                    model.to_owned(),
                    short_team_model_name(provider, model, model_name),
                    None,
                )
            };
        configured_targets.push(provider_usage::ConfiguredProviderTarget {
            role_label: role_label.to_owned(),
            provider_id: provider.to_owned(),
            model_id: model_id_effective,
            model_short,
            billing_kind,
            billing_detail,
            auth_scope,
            allowance,
            openrouter_balance,
            is_active_role,
        });
    };

    // 1. Active roles first (highest visual ordering priority).
    if runtime::model_is_selected(&state.model) {
        push_target(
            "Executor",
            &state.model.provider,
            &state.model.id,
            Some(&state.model.name),
            None,
            true,
        );
    }
    if advisor_overview.settings.enabled {
        let adv_t = advisor_overview.settings.target();
        if adv_t.is_configured() {
            push_target(
                "Advisor",
                &adv_t.provider,
                &adv_t.model,
                None,
                adv_t.auth,
                true,
            );
        }
        if let Some(fb) = advisor_overview.settings.fallback.as_ref()
            && fb.is_configured()
        {
            push_target(
                "Fallback advisor",
                &fb.provider,
                &fb.model,
                None,
                fb.auth,
                true,
            );
        }
        for fb in &advisor_overview.settings.fallback_advisors {
            if fb.is_configured() {
                push_target(
                    "Fallback advisor",
                    &fb.provider,
                    &fb.model,
                    None,
                    fb.auth,
                    true,
                );
            }
        }
        if advisor_overview.settings.arbitrator.enabled {
            let arb_t = advisor_overview.settings.arbitrator.target();
            if arb_t.is_configured() {
                push_target(
                    "Arbitrator",
                    &arb_t.provider,
                    &arb_t.model,
                    None,
                    arb_t.auth,
                    true,
                );
            }
        }
    }
    if prepared.auto.is_active() {
        let dec_prov = match auto_overview.settings.decision.provider {
            decision::DecisionProvider::OpenRouter => "openrouter",
            decision::DecisionProvider::TypeSafe => "typesafe",
        };
        push_target(
            "Decision engine",
            dec_prov,
            &auto_overview.settings.decision.model,
            None,
            auto_overview.settings.decision.auth,
            true,
        );
    }
    if auto_overview.settings.summarizer.enabled
        && auto_overview.settings.summarizer.is_configured()
    {
        push_target(
            "Summarizer",
            &auto_overview.settings.summarizer.provider,
            &auto_overview.settings.summarizer.model,
            None,
            auto_overview.settings.summarizer.auth,
            true,
        );
    }
    // 2. Other configured Auto Mode profile targets so all configured subscription
    //    accounts and metered API providers stay visible across profile switches.
    if prepared.auto.is_active() {
        for prof in auto_overview.settings.profiles.values() {
            if prof.executor.is_configured() {
                push_target(
                    "Executor",
                    &prof.executor.provider,
                    &prof.executor.model,
                    None,
                    prof.executor.auth,
                    false,
                );
            }
            if prof.advisor_enabled
                && let Some(adv) = prof.advisor.as_ref()
                && adv.is_configured()
            {
                push_target("Advisor", &adv.provider, &adv.model, None, adv.auth, false);
            }
            if prof.advisor_enabled
                && let Some(fb) = prof.advisor_fallback.as_ref()
                && fb.is_configured()
            {
                push_target(
                    "Fallback advisor",
                    &fb.provider,
                    &fb.model,
                    None,
                    fb.auth,
                    false,
                );
            }
            if prof.arbitrator_enabled
                && let Some(arb) = prof.arbitrator.as_ref()
                && arb.is_configured()
            {
                push_target(
                    "Arbitrator",
                    &arb.provider,
                    &arb.model,
                    None,
                    arb.auth,
                    false,
                );
            }
        }
    }

    // 3. Collect live current-session & unwatermarked task deltas without double-counting.
    let auto_active = prepared.auto.is_active();
    let exec_wm = if auto_active
        && auto_state.executor_msg_watermark_session.as_deref() == Some(session_id)
    {
        auto_state.executor_msg_watermark_count
    } else {
        0
    };
    let adv_wm = if auto_active
        && auto_state.advisor_sync_watermark_session.as_deref() == Some(session_id)
    {
        auto_state.advisor_sync_watermark_consultations as usize
    } else {
        0
    };
    let arb_wm = if auto_active
        && auto_state.advisor_sync_watermark_session.as_deref() == Some(session_id)
    {
        auto_state.advisor_sync_watermark_arbitrations as usize
    } else {
        0
    };

    let mut pending_task_deltas = Vec::new();
    let mut current_session_deltas = Vec::new();

    for (idx, msg) in state.messages.iter().enumerate() {
        let llm::Message::Assistant(a) = msg else {
            continue;
        };
        if agents::is_agent_api(&a.api) || agents::is_agent_provider(&a.provider) {
            continue;
        }
        let is_oauth_sub = catalog.auth_overview(&a.provider).active
            == Some(catalog::AuthMechanism::OauthLogin)
            && advisor::billing(&a.provider, catalog::AuthMechanism::OauthLogin, &[]).kind
                == advisor::BillingKind::Subscription;
        if is_oauth_sub && a.usage.cost.total <= 0.0 {
            continue;
        }
        let tok = a
            .usage
            .input
            .saturating_add(a.usage.cache_read)
            .saturating_add(a.usage.cache_write)
            .saturating_add(a.usage.output);
        let cost = if a.usage.cost.total.is_finite() && a.usage.cost.total > 0.0 {
            a.usage.cost.total
        } else {
            0.0
        };
        let unknown = u32::from(cost == 0.0 && tok > 0);
        if cost > 0.0 || unknown > 0 {
            let delta = provider_usage::MeteredModelDelta {
                provider: a.provider.clone(),
                model: a.model.clone(),
                role: "Executor".to_owned(),
                cost_usd: cost,
                unknown_cost_calls: unknown,
            };
            if auto_active && idx >= exec_wm {
                pending_task_deltas.push(delta.clone());
            }
            current_session_deltas.push(delta);
        }
    }

    for (idx, rec) in prepared.advisor.history().into_iter().enumerate() {
        let Some((prov, model_id)) = rec.target.split_once('/') else {
            continue;
        };
        let bill_low = rec.billing.to_ascii_lowercase();
        if agents::is_agent_provider(prov)
            || bill_low.contains("subscription")
            || bill_low.contains("agent sign-in")
        {
            continue;
        }
        let tok = rec
            .input_tokens
            .saturating_add(rec.output_tokens)
            .saturating_add(rec.cache_read_tokens);
        let cost = if rec.metered_cost_usd.is_finite() && rec.metered_cost_usd > 0.0 {
            rec.metered_cost_usd
        } else {
            0.0
        };
        let unknown = u32::from(cost == 0.0 && tok > 0);
        if cost > 0.0 || unknown > 0 {
            let delta = provider_usage::MeteredModelDelta {
                provider: prov.to_owned(),
                model: model_id.to_owned(),
                role: "Advisor".to_owned(),
                cost_usd: cost,
                unknown_cost_calls: unknown,
            };
            if auto_active && idx >= adv_wm {
                pending_task_deltas.push(delta.clone());
            }
            current_session_deltas.push(delta);
        }
    }

    for (idx, arb) in prepared.advisor.arbitrations().into_iter().enumerate() {
        let Some((prov, model_id)) = arb.target.split_once('/') else {
            continue;
        };
        let bill_low = arb.billing.to_ascii_lowercase();
        if agents::is_agent_provider(prov)
            || bill_low.contains("subscription")
            || bill_low.contains("agent sign-in")
        {
            continue;
        }
        let tok = arb
            .input_tokens
            .saturating_add(arb.output_tokens)
            .saturating_add(arb.cache_read_tokens);
        let cost = if arb.metered_cost_usd.is_finite() && arb.metered_cost_usd > 0.0 {
            arb.metered_cost_usd
        } else {
            0.0
        };
        let unknown = u32::from(cost == 0.0 && tok > 0);
        if cost > 0.0 || unknown > 0 {
            let delta = provider_usage::MeteredModelDelta {
                provider: prov.to_owned(),
                model: model_id.to_owned(),
                role: "Arbitrator".to_owned(),
                cost_usd: cost,
                unknown_cost_calls: unknown,
            };
            if auto_active && idx >= arb_wm {
                pending_task_deltas.push(delta.clone());
            }
            current_session_deltas.push(delta);
        }
    }

    provider_usage::build_provider_usage(&provider_usage::ProviderUsageInput {
        auto_mode_active: auto_active,
        configured_targets,
        persisted_budgets: auto_state.budgets.clone(),
        pending_task_deltas,
        current_session_deltas,
        configured_task_budget_usd: auto_active
            .then_some(auto_overview.settings.budgets.total_task.max_spend_usd)
            .flatten(),
        now_ms,
    })
}

fn format_status_context(usage: &ContextUsage) -> String {
    match (usage.tokens, usage.limit) {
        (Some(tokens), 0) => format!("{} tokens", compact_number(tokens)),
        (Some(tokens), limit) => format!(
            "{} / {} tokens",
            compact_number(tokens),
            compact_number(limit)
        ),
        (None, 0) => "compacted (awaiting update)".to_owned(),
        (None, limit) => format!(
            "compacted (awaiting update) / {} tokens",
            compact_number(limit)
        ),
    }
}

fn session_status(
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    activity: &str,
) -> String {
    let now_ms = agents::now_epoch_ms();
    let state = prepared.runtime.agent().state();
    let session_id = prepared.request_session_id();
    let usage = context_usage_of(&state, &session_id, context_weight(&state));
    let (summary, _) = activity_of(&state.messages);
    let sess_tokens = effective_session_tokens(&state, &session_id, summary.session_tokens);
    let billing = primary_billing(catalog, &state.model);
    let primary_allowance =
        allowance_for_target(catalog, &state.model.provider, &state.model.id, None);
    let storage = if prepared.runtime.recording() {
        prepared.runtime.id().map_or_else(
            || "recording".to_owned(),
            |id| format!("recording {}", short_id(&id)),
        )
    } else if prepared.runtime.read_only() {
        "read-only".to_owned()
    } else {
        "not recording".to_owned()
    };
    let context = format_status_context(&usage);
    let planner = prepared.planner.as_ref().map_or_else(
        || "Planner: unavailable".to_owned(),
        planner_runtime::PlannerRuntime::status_line,
    );
    let ralph = match prepared.ralph.as_ref() {
        Some(ralph_runtime) => match ralph_runtime.current() {
            Ok(Some(state)) => format!("Ralph: {}", state.summary()),
            Ok(None) => "Ralph: no active loop".to_owned(),
            Err(error) => format!("Ralph: unavailable ({error})"),
        },
        None => "Ralph: disabled".to_owned(),
    };
    let overview = prepared.advisor.overview();
    let advisor = if !overview.settings.enabled {
        "Advisor: off".to_owned()
    } else if overview.settings.target().is_configured() {
        let target = overview.settings.target();
        let adv_allow = allowance_for_target(catalog, &target.provider, &target.model, target.auth);
        let allow_note = if adv_allow.is_some() {
            format!(
                " · allowance: {}",
                advisor_ui::format_allowance_summary(adv_allow.as_ref(), now_ms)
            )
        } else {
            String::new()
        };
        format!(
            "Advisor: {} · policy {} · {} this session{allow_note} (/advisor status)",
            target.reference(),
            overview.settings.policy.title(),
            plural(
                overview.totals.consultations as usize,
                "consultation",
                "consultations"
            )
        )
    } else {
        "Advisor: on, no model chosen (/advisor)".to_owned()
    };
    let arbitrator = if !overview.settings.enabled || !overview.settings.arbitrator.enabled {
        "Arbitrator: off".to_owned()
    } else if overview.settings.arbitrator.target().is_configured() {
        let target = overview.settings.arbitrator.target();
        let arb_allow = allowance_for_target(catalog, &target.provider, &target.model, target.auth);
        let allow_note = advisor_ui::format_allowance_summary(arb_allow.as_ref(), now_ms);
        format!(
            "Arbitrator: {} · {}/{} task · {}/{} session · allowance: {} (/advisor arbitrator status)",
            target.reference(),
            overview.snapshot.arbitrations_task,
            overview.snapshot.arbitration_limits.per_task,
            overview.snapshot.arbitrations_session,
            overview.snapshot.arbitration_limits.per_session,
            allow_note,
        )
    } else {
        "Arbitrator: on, no model chosen (/advisor)".to_owned()
    };
    let agents = {
        let cur_model = prepared.runtime.agent().state().model;
        let planning = prepared
            .planner
            .as_ref()
            .is_some_and(|p| p.manager().state().phase == plannotator::Phase::Planning);
        let (base_perm, eff_perm, audit_ro) = agents::bridge().map_or(
            (agents::Permissions::Ask, agents::Permissions::Ask, false),
            |bridge| {
                (
                    bridge.permissions(),
                    bridge.effective_coding_permissions(&cur_model.provider, planning),
                    bridge.is_audit_read_only(),
                )
            },
        );
        let saved = agents::saved_permissions(&config::agent_settings_path());
        let kept = match (base_perm, saved) {
            (agents::Permissions::Full, agents::Permissions::Full) => ", saved for every session",
            (agents::Permissions::Full, _) => ", this session only",
            (_, agents::Permissions::Full) => ", this session only; full is saved for the next",
            _ => "",
        };
        let eff_str = match eff_perm {
            agents::Permissions::ReadOnly if audit_ro => "read-only (independent audit)",
            agents::Permissions::ReadOnly => "read-only (planning)",
            agents::Permissions::Full => "full permissions (yolo)",
            agents::Permissions::Ask => "ask before a step",
        };
        format!("Coding agents: {eff_str}{kept} (/permissions)")
    };
    let auto_line = if prepared.auto.is_active() {
        let st = prepared.auto.state_snapshot();
        let prof = if st.active_profile.is_empty() {
            "none".to_owned()
        } else {
            st.active_profile.clone()
        };
        let paused_note = if st.paused { " [PAUSED]" } else { "" };
        let audit_note = st
            .active_audit
            .as_ref()
            .map(|a| format!(" · audit={}", a.status.as_str()))
            .unwrap_or_default();
        format!(
            "\nAuto Mode: {} · phase {} · profile {}{paused_note}{audit_note} (/auto status)",
            prepared.auto.mode().title(),
            st.phase.title(),
            prof
        )
    } else {
        String::new()
    };
    let billing_line = billing
        .as_ref()
        .map(|b| format!("\nBilling: {}", b.label))
        .unwrap_or_default();
    let session_tokens_line = if sess_tokens > 0 {
        format!("\nSession tokens: {} tokens", compact_number(sess_tokens))
    } else {
        String::new()
    };
    let allowance_line = format!(
        "\nAllowance: {}",
        advisor_ui::format_allowance_summary(primary_allowance.as_ref(), now_ms)
    );
    let act_snap = prepared.activity.snapshot();
    let live_activity_str = if let Some((role, role_act)) = act_snap.focal_active() {
        let el = role_act
            .elapsed_ms(now_ms)
            .map(|m| format!(" ({})", activity::format_elapsed_ms(m)))
            .unwrap_or_default();
        format!("{}: {}{el}", role.title(), role_act.display_summary())
    } else {
        activity.to_owned()
    };
    let bg_jobs = prepared.background.list();
    let bg_line = if bg_jobs.is_empty() {
        String::new()
    } else {
        let running = bg_jobs.iter().filter(|j| j.status.is_active()).count();
        let latest = bg_jobs
            .iter()
            .find(|j| j.status.is_active())
            .or_else(|| bg_jobs.last())
            .map(|j| format!(" · {} [{}]", j.display_label(), j.status.as_str()))
            .unwrap_or_default();
        format!(
            "\nBackground jobs: {running} running / {} total{latest}",
            bg_jobs.len()
        )
    };
    format!(
        "Session: {}\nModel: {}{billing_line}\nThinking: {}{auto_line}\n{planner}\n{ralph}\n{advisor}\n{arbitrator}\n{agents}\nContext: {context}{session_tokens_line}{allowance_line}{bg_line}\nActivity: {live_activity_str}\nStorage: {storage}",
        prepared
            .runtime
            .id()
            .map_or_else(|| "temporary".to_owned(), |id| short_id(&id).to_owned()),
        model_label(&state.model),
        state.thinking_level,
    )
}

/// First-run guidance shown when chat opens without an authenticated provider.
const NO_MODEL_WELCOME: &str = "No provider is authenticated yet. Choose one and press Enter; the API-key or sign-in flow runs here, and the first login selects that provider's default model.";

const NO_MODEL_PROMPT_REFUSED: &str = "No model is selected yet. Choose a provider with /login first; the first login also selects a model.";

const NO_MODEL_PICKER_EMPTY: &str =
    "No authenticated models are available yet. Use /login to add a provider.";

/// `provider/id`, or a placeholder for the unselected model.
fn model_label(model: &llm::Model) -> String {
    if runtime::model_is_selected(model) {
        format!("{}/{}", model.provider, model.id)
    } else {
        "no model selected".to_owned()
    }
}

fn configured_model_references(catalog: &catalog::Catalog) -> Vec<String> {
    let configured = catalog
        .configured_provider_ids()
        .unwrap_or_default()
        .into_iter()
        .collect::<BTreeSet<_>>();
    catalog
        .providers()
        .into_iter()
        .filter(|provider| configured.contains(&provider.id))
        .flat_map(|provider| {
            provider.models().into_iter().map(move |model| {
                let reference = format!("{}/{}", provider.id, model.id);
                if providers::supports_api(&model.api) {
                    reference
                } else {
                    format!("{reference}\n  [unsupported protocol {}]", model.api)
                }
            })
        })
        .collect()
}

fn interactive_models(catalog: &catalog::Catalog) -> Result<Vec<llm::Model>, String> {
    let configured = catalog
        .configured_provider_ids()
        .map_err(|error| error.to_string())?
        .into_iter()
        .collect::<BTreeSet<_>>();
    let mut models = catalog
        .providers()
        .into_iter()
        .filter(|provider| configured.contains(&provider.id))
        .flat_map(|provider| provider.models())
        .filter(|model| providers::supports_api(&model.api))
        .collect::<Vec<_>>();
    models.sort_by(|left, right| (&left.provider, &left.id).cmp(&(&right.provider, &right.id)));
    Ok(models)
}

fn cycle_interactive_model(
    runtime: &session::SessionRuntime,
    catalog: &catalog::Catalog,
    direction: i8,
) -> Result<String, String> {
    let models = interactive_models(catalog)?;
    if models.is_empty() {
        return Err(NO_MODEL_PICKER_EMPTY.to_owned());
    }
    let state = runtime.agent().state();
    let current = models
        .iter()
        .position(|model| model.provider == state.model.provider && model.id == state.model.id);
    let next = match (current, direction < 0) {
        (Some(index), true) => (index + models.len() - 1) % models.len(),
        (Some(index), false) => (index + 1) % models.len(),
        (None, _) => 0,
    };
    let model = &models[next];
    let reference = format!("{}/{}", model.provider, model.id);
    runtime::set_model(runtime, catalog, &reference).map_err(|error| error.to_string())?;
    Ok(reference)
}

fn cycle_interactive_thinking(runtime: &session::SessionRuntime) -> Option<String> {
    let state = runtime.agent().state();
    let levels = stream::supported_thinking_levels(&state.model);
    if levels.len() <= 1 {
        return None;
    }
    let current = levels
        .iter()
        .position(|level| level == &state.thinking_level)
        .unwrap_or(levels.len() - 1);
    let next = levels[(current + 1) % levels.len()].clone();
    runtime.agent().set_thinking_level(next.clone());
    Some(next)
}

/// `/tree`: every user message, branches indented under the point they
/// split from, the current path marked, abandoned branches dimmed by a
/// trailing note.
fn render_session_tree(points: &[session::BranchPoint]) -> String {
    let mut lines = points
        .iter()
        .map(|point| {
            let label = point
                .label
                .as_deref()
                .map(|label| format!(" [{label}]"))
                .unwrap_or_default();
            let marker = if point.current {
                "  ← current"
            } else if point.on_path {
                ""
            } else {
                "  (other branch)"
            };
            format!(
                "{}{:>2}. {}{label}{marker}",
                "  ".repeat(point.depth),
                point.index,
                first_line(&point.text),
            )
        })
        .collect::<Vec<_>>();
    lines.push(
        "/fork N rewinds to before message N on this branch, or returns to another branch."
            .to_owned(),
    );
    lines.join("\n")
}

fn parse_branch_index(value: &str) -> Result<usize, String> {
    let index = value
        .trim()
        .parse::<usize>()
        .map_err(|_| "usage: /fork <positive branch point>".to_owned())?;
    if index == 0 {
        return Err("branch point must be at least 1".to_owned());
    }
    Ok(index)
}

fn compact_number(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

fn short_id(id: &str) -> &str {
    sessionlog::short_id(id)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn event(kind: agent::EventKind) -> agent::Event {
        agent::Event {
            kind,
            message: None,
            assistant_event: None,
            assistant_was_streamed: false,
            messages: Vec::new(),
            kept: Vec::new(),
            compaction: None,
            tool_call_id: String::new(),
            tool_name: String::new(),
            arguments: BTreeMap::new(),
            result: None,
            is_error: false,
            provider: String::new(),
            model_id: String::new(),
            thinking_level: String::new(),
            reason: String::new(),
            session_id: String::new(),
            session_id_captured: false,
            recorded_in_session_log: false,
        }
    }

    #[test]
    fn unknown_commands_suggest_the_nearest_subcommand() {
        assert_eq!(
            unknown_command_message("provider"),
            "unknown command \"provider\"; did you mean `goshcoder providers`? Run `goshcoder help` for usage"
        );
        assert!(unknown_command_message("sessionss").contains("`goshcoder sessions`"));
        // A slip of the fingers is still recognised.
        assert!(unknown_command_message("provders").contains("`goshcoder providers`"));
        assert!(unknown_command_message("modles").contains("`goshcoder models`"));
        assert!(unknown_command_message("turst").contains("`goshcoder trust`"));
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(
            unknown_command_message("bogus"),
            "unknown command \"bogus\"; run `goshcoder help` for usage"
        );
    }

    /// Muse Code is reached by running Muse Code itself (`muse-code`), which
    /// needs no login of GoshCoder's. There is no sign-in as Muse Code here.
    #[test]
    fn the_login_picker_offers_the_meta_api_and_no_sign_in_as_muse_code() {
        let catalog = catalog::Catalog::with_environment(
            Some(std::sync::Arc::new(catalog::CredentialStore::in_memory())),
            std::sync::Arc::new(|_| None),
        )
        .expect("catalog")
        .with_dynamic_paths(catalog::DynamicPaths::disabled());
        let choices = login_choices(&catalog);
        let values = choices
            .iter()
            .map(|choice| choice.value.as_str())
            .collect::<Vec<_>>();
        assert!(
            !values.iter().any(|value| value.contains("meta-muse")),
            "{values:?}"
        );
        assert!(catalog.provider("meta-muse").is_none());
        // The Meta Model API takes a key and nothing else: one row, and no
        // sign-in beside it.
        let position = |value: &str| values.iter().position(|candidate| *candidate == value);
        let meta = position("/login meta").expect("Meta key row");
        assert_eq!(choices[meta].description, "API key · META_API_KEY");
        assert!(!values.contains(&"/login meta key"));
        assert!(!login_flow_available("meta"));
        // A provider this version no longer has is not offered at all.
        for removed in ["grok-cli", "openai-codex", "github-copilot"] {
            assert!(
                !values.iter().any(|value| value.contains(removed)),
                "{removed}: {values:?}"
            );
            assert!(catalog.provider(removed).is_none());
        }
    }

    /// The picker has one sign-in, OpenRouter's, with its key row beneath
    /// it. Every other provider is a key, a gateway to set up, or a coding
    /// agent that signs in by itself: there is no row that signs in to a
    /// ChatGPT, Copilot, Grok or Kimi plan from here.
    #[test]
    fn the_login_picker_has_one_sign_in_and_it_mints_a_key() {
        let catalog = catalog::Catalog::with_environment(
            Some(std::sync::Arc::new(catalog::CredentialStore::in_memory())),
            std::sync::Arc::new(|_| None),
        )
        .expect("catalog")
        .with_dynamic_paths(catalog::DynamicPaths::disabled());
        let choices = login_choices(&catalog);
        let row = |value: &str| {
            choices
                .iter()
                .find(|choice| choice.value == value)
                .map(|choice| choice.description.as_str())
        };
        // A sign-in is a provider with a second row for its key.
        let sign_ins = choices
            .iter()
            .filter_map(|choice| choice.value.strip_suffix(" key"))
            .collect::<Vec<_>>();
        assert_eq!(sign_ins, ["/login openrouter"]);
        assert_eq!(
            row("/login openrouter"),
            Some("OpenRouter account · mints an API key")
        );
        assert_eq!(
            row("/login openrouter key"),
            Some("API key · OPENROUTER_API_KEY")
        );
        assert!(login_flow_available("openrouter"));
        // xAI and Kimi For Coding take a key, like any other provider.
        for (provider, variable) in [("xai", "XAI_API_KEY"), ("kimi-coding", "KIMI_API_KEY")] {
            assert!(!login_flow_available(provider));
            assert_eq!(
                row(&format!("/login {provider}")),
                Some(format!("API key · {variable}").as_str())
            );
            assert_eq!(row(&format!("/login {provider} key")), None);
        }
        assert!(!login_flow_available("radius"));
        // The plans are reached through the agents, which have their rows.
        for agent in [
            "codex-cli",
            "copilot-cli",
            "grok-build",
            "kimi-cli",
            "claude-code",
            "muse-code",
        ] {
            let description = row(&format!("/login {agent}")).expect("an agent row");
            assert!(description.contains("on this computer"), "{description}");
        }
        // No row promises a sign-in that is gone.
        for choice in &choices {
            for gone in ["ChatGPT", "device code", "subscription · OAuth"] {
                assert!(
                    !choice.description.contains(gone),
                    "{}: {}",
                    choice.value,
                    choice.description
                );
            }
        }
    }

    /// Anthropic, Meta, xAI and Kimi For Coding take an API key and have no
    /// sign-in. A login an earlier version stored is not used, is not
    /// replaced in passing, and its row says what to do instead of how to
    /// sign in.
    #[test]
    fn the_login_picker_explains_a_login_goshcoder_no_longer_uses() {
        let catalog_with = |store: catalog::CredentialStore, values: &'static [(&str, &str)]| {
            catalog::Catalog::with_environment(
                Some(std::sync::Arc::new(store)),
                std::sync::Arc::new(move |name| {
                    values
                        .iter()
                        .find(|(candidate, _)| *candidate == name)
                        .map(|(_, value)| (*value).to_owned())
                }),
            )
            .expect("catalog")
            .with_dynamic_paths(catalog::DynamicPaths::disabled())
        };
        let row = |catalog: &catalog::Catalog, value: &str| {
            login_choices(catalog)
                .into_iter()
                .find(|choice| choice.value == value)
                .unwrap_or_else(|| panic!("{value} row"))
                .description
        };

        // Nothing stored: a key row, and no second row for a sign-in.
        let plain = catalog_with(catalog::CredentialStore::in_memory(), &[]);
        assert_eq!(
            row(&plain, "/login anthropic"),
            "API key · ANTHROPIC_API_KEY"
        );
        assert!(
            !login_choices(&plain)
                .iter()
                .any(|choice| choice.value == "/login anthropic key")
        );
        assert!(!login_flow_available("anthropic"));
        assert!(provider_cli::stored_login_to_remove_first(&plain, "anthropic").is_none());

        // A stored login, with an API key in the environment behind it.
        for (provider, variable, agent) in [
            ("anthropic", "ANTHROPIC_API_KEY", "claude-code/default"),
            ("meta", "META_API_KEY", "muse-code/default"),
            ("xai", "XAI_API_KEY", "grok-build/default"),
            ("kimi-coding", "KIMI_API_KEY", "kimi-cli/default"),
        ] {
            let store = catalog::CredentialStore::in_memory();
            store
                .put(
                    provider,
                    catalog::Credential::oauth("access", "refresh", i64::MAX),
                )
                .expect("store");
            let values: &'static [(&str, &str)] = match provider {
                "anthropic" => &[("ANTHROPIC_API_KEY", "sk-ant-api03-key")],
                "meta" => &[("META_API_KEY", "meta-key")],
                "xai" => &[("XAI_API_KEY", "xai-key")],
                _ => &[("KIMI_API_KEY", "kimi-key")],
            };
            let catalog = catalog_with(store, values);
            let description = row(&catalog, &format!("/login {provider}"));
            assert_eq!(
                Some(description.as_str()),
                catalog.retired_login(provider).as_deref()
            );
            assert!(description.contains(agent), "{description}");
            assert!(description.contains(variable), "{description}");
            assert!(!description.contains("configured"), "{description}");
            assert!(!login_flow_available(provider));
            assert!(
                !login_choices(&catalog)
                    .iter()
                    .any(|choice| choice.value == format!("/login {provider} key")),
                "{provider} has one row"
            );
            // Storing a key over it is refused until it is removed.
            let refusal =
                provider_cli::stored_login_to_remove_first(&catalog, provider).expect("refused");
            assert!(
                refusal.contains(&format!("goshcoder auth logout {provider}"))
                    && refusal.ends_with("Nothing was changed."),
                "{refusal}"
            );
        }

        // A subscription token in the variable: explained, and a key may be
        // stored, since nothing in auth.json is replaced.
        let variable = catalog_with(
            catalog::CredentialStore::in_memory(),
            &[("ANTHROPIC_OAUTH_TOKEN", "sk-ant-oat01-token")],
        );
        assert!(row(&variable, "/login anthropic").contains("ANTHROPIC_OAUTH_TOKEN"));
        assert!(provider_cli::stored_login_to_remove_first(&variable, "anthropic").is_none());
    }

    /// The setting for the coding agents: asking or yolo, for this session
    /// or saved for every one, with what is in force and what is saved
    /// marked.
    #[test]
    fn the_permission_setting_offers_this_session_or_always_and_says_which_holds() {
        use agents::Permissions::{Ask, Full};
        let described = |current, saved| {
            permission_choices(current, saved)
                .into_iter()
                .map(|choice| {
                    assert!(choice.execute);
                    assert_eq!(choice.value, format!("/permissions {}", choice.label));
                    (choice.label, choice.description)
                })
                .collect::<Vec<_>>()
        };
        let fresh = described(Ask, Ask);
        assert_eq!(
            fresh
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["ask", "full", "full always", "ask always"]
        );
        assert!(fresh[0].1.ends_with("· current"), "{fresh:?}");
        assert!(fresh[3].1.ends_with("· saved"), "{fresh:?}");
        assert!(!fresh[1].1.contains("current") && !fresh[2].1.contains("saved"));
        // Yolo for this session, with asking still what is saved.
        let session = described(Full, Ask);
        assert!(session[1].1.ends_with("· current"), "{session:?}");
        assert!(session[3].1.ends_with("· saved"), "{session:?}");
        // Saved, and switched off for this session.
        let saved = described(Ask, Full);
        assert!(saved[0].1.ends_with("· current"), "{saved:?}");
        assert!(saved[2].1.ends_with("· saved"), "{saved:?}");

        let message = agent_permissions_message(Full, Ask, true, true);
        assert!(message.contains("This session only"), "{message}");
        let message = agent_permissions_message(Full, Full, true, true);
        assert!(
            message.contains("Saved: full in every session"),
            "{message}"
        );
        let message = agent_permissions_message(Ask, Full, true, true);
        assert!(
            message.contains("the next session starts with it"),
            "{message}"
        );
        let message = agent_permissions_message(Ask, Ask, true, true);
        assert!(!message.contains("Saved"), "{message}");
    }

    /// `/messages` says something of every message: a reply that only
    /// called tools names them, as GoshCoder's own where an agent made the
    /// call, and a message that was only a picture says so.
    #[test]
    fn the_message_list_says_what_a_wordless_message_is() {
        let call = |name: &str| {
            llm::ContentBlock::ToolCall(llm::ToolCall {
                id: "c".to_owned(),
                name: name.to_owned(),
                ..llm::ToolCall::default()
            })
        };
        let reply = |content| {
            llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content,
                ..llm::AssistantMessage::default()
            }))
        };
        assert_eq!(
            message_line(&reply(vec![call("write"), call("claude_bash")])),
            "→ write, bash"
        );
        assert_eq!(
            message_line(&reply(vec![llm::ContentBlock::text("Done."), call("bash")])),
            "Done."
        );
        assert_eq!(message_line(&reply(Vec::new())), "");
        let picture = llm::ImageContent {
            data: "AAAA".to_owned(),
            mime_type: "image/png".to_owned(),
        };
        assert_eq!(
            message_line(&attachments::user_message("", vec![picture.clone()], 0)),
            "[picture]"
        );
        assert_eq!(
            message_line(&attachments::user_message("look", vec![picture], 0)),
            "look"
        );
    }

    #[test]
    fn the_unselected_model_is_labelled_instead_of_rendering_a_bare_slash() {
        assert_eq!(
            model_label(&runtime::unselected_model()),
            "no model selected"
        );
        let model = llm::Model {
            provider: "anthropic".to_owned(),
            id: "claude-sonnet-5".to_owned(),
            ..llm::Model::default()
        };
        assert_eq!(model_label(&model), "anthropic/claude-sonnet-5");
    }

    #[test]
    fn aborting_restores_queued_messages_to_the_editor_ahead_of_the_draft() {
        let agent = agent::Agent::new(agent::AgentOptions::default());
        let mut app = App::new();
        assert_eq!(restore_queued_messages_to_editor(&mut app, &agent), 0);
        assert!(app.input.is_empty());

        agent.steer(llm::Message::User(llm::UserMessage::text("steer this", 1)));
        agent.follow_up(llm::Message::User(llm::UserMessage::text("then this", 2)));
        agent.follow_up(llm::Message::User(llm::UserMessage::text("   ", 3)));
        app.set_input("half-typed draft");
        assert_eq!(restore_queued_messages_to_editor(&mut app, &agent), 2);
        assert_eq!(app.input, "steer this\n\nthen this\n\nhalf-typed draft");
        assert!(!agent.has_queued_messages());
    }

    #[test]
    fn keys_that_arrive_without_a_pause_are_told_apart_as_pasted_or_typed_ahead() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        // What a key types: letters with or without Shift, a bare Enter or
        // Tab. Anything with Control or Alt is a command.
        assert_eq!(
            typed_character(&key(KeyCode::Char('a'), KeyModifiers::NONE)),
            Some('a')
        );
        assert_eq!(
            typed_character(&key(KeyCode::Char('A'), KeyModifiers::SHIFT)),
            Some('A')
        );
        assert_eq!(
            typed_character(&key(KeyCode::Enter, KeyModifiers::NONE)),
            Some('\n')
        );
        assert_eq!(
            typed_character(&key(KeyCode::Tab, KeyModifiers::NONE)),
            Some('\t')
        );
        for command in [
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            key(KeyCode::Enter, KeyModifiers::SHIFT),
            key(KeyCode::Enter, KeyModifiers::ALT),
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Up, KeyModifiers::NONE),
        ] {
            assert_eq!(typed_character(&command), None, "{command:?}");
        }

        // A line typed ahead while the interface was busy: its Enter comes
        // last and still sends it.
        assert!(!is_paste("run the tests\n", false));
        assert!(!is_paste("y", false));
        // A pasted prompt: a line break with more after it. Every line stays
        // in one message, a final line break included.
        assert!(is_paste(
            "You are a QA engineer.\n\n## Core requirement\n",
            false
        ));
        assert!(is_paste("line one\nline two", false));
        // One line is typed however long it is: a script sends a prompt and
        // its Enter in one go, and that must still send it.
        assert!(!is_paste(&format!("{}\n", "x".repeat(400)), false));
        // The next piece of a long paste, whatever it looks like on its own.
        assert!(is_paste("tail\n", true));
    }

    #[test]
    fn help_and_version_are_non_interactive() {
        assert!(USAGE.contains("goshcoder omni <subcommand>"));
        assert!(USAGE.contains("OMNIROUTE_URL"));
        // The manifest carries a plain release version; `make build` is what
        // stamps a `-dev+<commit>` suffix on it.
        let parts = env!("CARGO_PKG_VERSION").split('.').collect::<Vec<_>>();
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert!(
            parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())),
            "{parts:?}"
        );
    }

    #[test]
    fn prompt_command_parsing_preserves_inline_text_and_scopes() {
        assert_eq!(
            split_prompt_action("save review   inspect the parser carefully"),
            ("save", "review   inspect the parser carefully")
        );
        assert_eq!(split_prompt_action("  list  "), ("list", ""));
        assert_eq!(
            parse_prompt_scope("review --project"),
            ("review".to_owned(), resources::PromptScope::Workspace)
        );
        assert_eq!(
            parse_prompt_scope("--user review"),
            ("review".to_owned(), resources::PromptScope::User)
        );
    }

    #[test]
    fn prompt_names_reserve_all_builtin_and_skill_commands() {
        let resources = resources::ResourceSet {
            skills: vec![resources::Skill {
                name: "deploy".to_owned(),
                description: "Deploy safely".to_owned(),
                path: std::path::PathBuf::from("/tmp/deploy/SKILL.md"),
                body: String::new(),
                disable_model_invocation: false,
            }],
            ..resources::ResourceSet::default()
        };
        let names = reserved_prompt_names(&resources);
        for name in [
            "model",
            "prompt",
            "aperture:onboarding",
            "plannotator-review",
            "skill:deploy",
        ] {
            assert!(names.iter().any(|reserved| reserved == name), "{name}");
        }
    }

    #[test]
    fn prompt_capture_uses_the_last_nonempty_user_message() {
        let messages = vec![
            llm::Message::User(llm::UserMessage::text("first", 1)),
            llm::Message::Assistant(Box::default()),
            llm::Message::User(llm::UserMessage::text("  final request  ", 2)),
        ];
        assert_eq!(
            last_user_prompt(&messages),
            Some("final request".to_owned())
        );
    }

    #[test]
    fn the_advisor_policys_own_reminder_is_not_treated_as_something_the_user_typed() {
        let reminder = format!(
            "{}: a final review is required before this task is reported complete: the task made 2 file-changing calls and has had no final review.\nCall consult_advisor with category `final_verification`.",
            advisor::GATE_PREFIX
        );
        let messages = vec![
            llm::Message::User(llm::UserMessage::text("add the endpoint", 1)),
            llm::Message::Assistant(Box::default()),
            llm::Message::User(llm::UserMessage::text(reminder, 2)),
        ];

        // It is shown as the application's line, with what it asks for.
        let view = agent_messages(&messages);
        let shown = view
            .iter()
            .map(|(_, message)| (message.role, message.title.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            shown,
            [
                (MessageRole::User, ""),
                (MessageRole::Summary, "advisor gate"),
            ]
        );
        assert!(
            view[1]
                .1
                .text
                .starts_with("a final review is required before this task is reported complete"),
            "{}",
            view[1].1.text
        );
        // It is not a turn the user took, and `/prompt save` does not pick
        // it up as the last thing they asked.
        assert_eq!(activity_summary(&messages).turns, 1);
        assert_eq!(
            last_user_prompt(&messages),
            Some("add the endpoint".to_owned())
        );
        // A user's own sentence that merely mentions the gate stays theirs.
        assert!(advisor::gate_message("Advisor gateway settings look off").is_none());
        assert!(advisor::gate_message("why did it say Advisor gate: paused?").is_none());
    }

    #[test]
    fn interactive_session_list_is_bounded_and_actionable() {
        let sessions = (0..12)
            .map(|index| sessionlog::SessionInfo {
                id: format!("session-{index:02}-0000-7000-8000-000000000000"),
                path: std::path::PathBuf::from(format!("/sessions/{index}.jsonl")),
                cwd: "/workspace".to_owned(),
                name: format!("session {index}"),
                first_message: String::new(),
                created: None,
                modified: UNIX_EPOCH,
                messages: index as usize + 1,
                cleared: 0,
                size: 0,
                search_text: String::new(),
                locked: false,
                owner: sessionlog::LockOwner::default(),
            })
            .collect::<Vec<_>>();

        let rendered = render_interactive_session_list(&sessions, None);

        assert!(rendered.contains("session 0"));
        assert!(rendered.contains("… 2 more · goshcoder sessions list"));
        assert!(!rendered.contains("session 10"));
    }

    #[test]
    fn built_in_commands_are_recognised_before_templates() {
        for input in [
            "/clear",
            "/share confirm",
            "/aperture:settings",
            "/Status",
            " /model x",
        ] {
            assert!(is_builtin_command(input), "{input}");
        }
        for input in ["/deploy", "/skill:deploy", "clear", "hello /clear", "/"] {
            assert!(!is_builtin_command(input), "{input}");
        }
    }

    #[test]
    fn every_palette_command_is_reserved_against_templates() {
        for (name, _, _) in state::PALETTE_COMMANDS {
            assert!(
                resources::is_reserved_command_name(name),
                "{name} is offered by the palette but a template could shadow it"
            );
        }
    }

    #[test]
    fn live_submission_updates_history_without_placeholder_messages() {
        let mut app = App::new();
        let prior_messages = app.messages.clone();
        app.set_input("build this");

        app.record_submission("build this");

        assert_eq!(app.messages, prior_messages);
        assert_eq!(app.history, ["build this"]);
        assert!(app.input.is_empty());
    }

    #[test]
    fn run_renderer_keeps_assistant_text_pipeable() {
        let assistant = llm::AssistantMessage {
            content: vec![
                llm::ContentBlock::Thinking(llm::ThinkingContent {
                    thinking: "reasoning".to_owned(),
                    ..llm::ThinkingContent::default()
                }),
                llm::ContentBlock::text("answer"),
            ],
            usage: llm::Usage {
                input: 12,
                output: 4,
                total_tokens: 16,
                cost: llm::UsageCost {
                    total: 0.0123,
                    ..llm::UsageCost::default()
                },
                ..llm::Usage::default()
            },
            ..llm::AssistantMessage::default()
        };
        let mut completed = event(agent::EventKind::MessageEnd);
        completed.message = Some(llm::Message::Assistant(Box::new(assistant.clone())));
        completed.assistant_was_streamed = true;
        let mut ended = event(agent::EventKind::AgentEnd);
        ended.messages = vec![llm::Message::Assistant(Box::new(assistant))];
        let mut thinking_delta = event(agent::EventKind::MessageUpdate);
        thinking_delta.assistant_event = Some(stream::AssistantMessageEvent {
            event_type: stream::EVENT_THINKING_DELTA.to_owned(),
            delta: "reasoning".to_owned(),
            ..stream::AssistantMessageEvent::default()
        });
        let mut thinking_end = event(agent::EventKind::MessageUpdate);
        thinking_end.assistant_event = Some(stream::AssistantMessageEvent {
            event_type: stream::EVENT_THINKING_END.to_owned(),
            ..stream::AssistantMessageEvent::default()
        });
        let mut text_delta = event(agent::EventKind::MessageUpdate);
        text_delta.assistant_event = Some(stream::AssistantMessageEvent {
            event_type: stream::EVENT_TEXT_DELTA.to_owned(),
            delta: "answer".to_owned(),
            ..stream::AssistantMessageEvent::default()
        });

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_run_event(&thinking_delta, &mut stdout, &mut stderr, false, false)
            .expect("render thinking delta");
        render_run_event(&thinking_end, &mut stdout, &mut stderr, false, false)
            .expect("render thinking end");
        render_run_event(&text_delta, &mut stdout, &mut stderr, false, false)
            .expect("render text delta");
        render_run_event(&completed, &mut stdout, &mut stderr, false, false)
            .expect("render message");
        render_run_event(
            &event(agent::EventKind::TurnEnd),
            &mut stdout,
            &mut stderr,
            false,
            false,
        )
        .expect("render turn end");
        render_run_event(&ended, &mut stdout, &mut stderr, false, false).expect("render agent end");

        assert_eq!(String::from_utf8(stdout).expect("stdout"), "answer\n");
        let stderr = String::from_utf8(stderr).expect("stderr");
        assert!(stderr.contains("reasoning"));
        assert!(stderr.contains("tokens: 12 in / 4 out  cost: $0.0123"));

        // A reply the user stopped is an interruption, not an error.
        let mut aborted = event(agent::EventKind::MessageEnd);
        aborted.message = Some(llm::Message::Assistant(Box::new(llm::AssistantMessage {
            stop_reason: stream::STOP_ABORTED.to_owned(),
            error_message: "request aborted".to_owned(),
            ..llm::AssistantMessage::default()
        })));
        aborted.assistant_was_streamed = true;
        let mut stderr = Vec::new();
        render_run_event(&aborted, &mut Vec::new(), &mut stderr, false, false)
            .expect("render abort");
        let stderr = String::from_utf8(stderr).expect("stderr");
        assert!(
            stderr.contains("(interrupted)") && !stderr.contains("error"),
            "{stderr}"
        );
    }

    #[test]
    fn run_output_never_passes_escape_sequences_to_a_terminal() {
        let hostile = "ok\u{1b}]52;c;cHduZWQ=\u{7}\u{1b}[2J done";
        let mut delta = event(agent::EventKind::MessageUpdate);
        delta.assistant_event = Some(stream::AssistantMessageEvent {
            event_type: stream::EVENT_TEXT_DELTA.to_owned(),
            delta: hostile.to_owned(),
            ..stream::AssistantMessageEvent::default()
        });
        let mut tool_end = event(agent::EventKind::ToolExecutionEnd);
        tool_end.tool_name = "bash".to_owned();
        tool_end.result = Some(agent::ToolResult::text(hostile));

        // A terminal on stdout: sanitised everywhere.
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        render_run_event(&delta, &mut stdout, &mut stderr, false, true).expect("delta");
        render_run_event(&tool_end, &mut stdout, &mut stderr, false, true).expect("tool end");
        let (stdout, stderr) = (
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        );
        assert!(!stdout.contains('\u{1b}') && stdout.contains("ok") && stdout.contains("done"));
        assert!(
            !stderr.contains('\u{1b}') && stderr.contains("bash"),
            "{stderr:?}"
        );

        // A pipe on stdout gets the bytes unchanged; stderr is still clean.
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        render_run_event(&delta, &mut stdout, &mut stderr, false, false).expect("delta");
        render_run_event(&tool_end, &mut stdout, &mut stderr, false, false).expect("tool end");
        assert_eq!(String::from_utf8(stdout).unwrap(), hostile);
        assert!(!String::from_utf8(stderr).unwrap().contains('\u{1b}'));
    }

    fn notice(anchor: usize, text: &str) -> AnchoredNotice {
        AnchoredNotice {
            anchor,
            message: Message {
                role: MessageRole::Notice,
                text: text.to_owned(),
                ..Message::default()
            },
        }
    }

    #[test]
    fn notices_interleave_with_the_transcript_in_the_order_they_happened() {
        let agent = vec![
            (
                0,
                Message {
                    role: MessageRole::User,
                    text: "first".to_owned(),
                    ..Message::default()
                },
            ),
            (
                1,
                Message {
                    text: "first reply".to_owned(),
                    ..Message::default()
                },
            ),
            (
                2,
                Message {
                    role: MessageRole::User,
                    text: "second".to_owned(),
                    ..Message::default()
                },
            ),
            (
                3,
                Message {
                    text: "second reply".to_owned(),
                    ..Message::default()
                },
            ),
        ];
        let notices = [
            notice(0, "startup"),
            notice(2, "/help output"),
            notice(9, "anchored past a rewind"),
        ];
        // A reply arriving now would be message 4: below everything said
        // so far, above the notice left over from a longer conversation.
        let (order, arriving_at) = splice_transcript(agent, &notices, 4);
        assert_eq!(order[arriving_at].text, "anchored past a rewind");
        let order = order
            .into_iter()
            .map(|message| message.text)
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            [
                "startup",
                "first",
                "first reply",
                // /help ran after the first exchange: the later reply comes
                // below it, not above.
                "/help output",
                "second",
                "second reply",
                "anchored past a rewind",
            ]
        );
    }

    #[test]
    fn command_output_is_a_notice_and_the_typed_command_its_own_card() {
        let mut view = InteractiveView {
            message_count: 4,
            ..InteractiveView::default()
        };
        echo_command(&mut view, "/hotkeys");
        append_view_message(&mut view, MessageRole::Command, "Enter send");
        append_view_message(&mut view, MessageRole::Error, "boom");
        let roles = view
            .notices
            .iter()
            .map(|notice| (notice.anchor, notice.message.role))
            .collect::<Vec<_>>();
        assert_eq!(
            roles,
            [
                (4, MessageRole::Command),
                (4, MessageRole::Notice),
                (4, MessageRole::Error)
            ]
        );
        assert!(echoes_command("/help"));
        assert!(echoes_command("/login xai"));
        assert!(!echoes_command("/login"));
        assert!(!echoes_command("/model omni/auto"));
        assert!(!echoes_command("/clear"));
    }

    #[test]
    fn retry_notices_become_a_countdown_with_retry_numbers() {
        let (retry, summary) =
            parse_retry_notice("retry 1 of 3 in 2s: anthropic returned 529 overloaded")
                .expect("parsed");
        assert_eq!((retry.retry, retry.retries), (1, 3));
        assert_eq!(summary, "anthropic returned 529 overloaded");
        let remaining = retry.fires_at.saturating_duration_since(Instant::now());
        assert!(remaining <= Duration::from_secs(2) && remaining > Duration::from_secs(1));
        assert!(parse_retry_notice("giving up after 3 attempt(s): boom").is_none());
    }

    #[test]
    fn edits_render_as_a_diff_with_the_reported_line() {
        let call = llm::ToolCall {
            name: "edit".to_owned(),
            arguments: BTreeMap::from([
                ("path".to_owned(), serde_json::json!("src/session.rs")),
                (
                    "old_text".to_owned(),
                    serde_json::json!("fn a() {\n    old();\n}"),
                ),
                (
                    "new_text".to_owned(),
                    serde_json::json!("fn a() {\n    new();\n    more();\n}"),
                ),
            ]),
            ..llm::ToolCall::default()
        };
        let result = llm::ToolResultMessage {
            details: Some(serde_json::json!({ "firstChangedLine": 410 })),
            content: vec![llm::ContentBlock::text("Edited src/session.rs")],
            ..llm::ToolResultMessage::default()
        };
        let card = tool_view_message(&call, Some(&result));
        assert_eq!(
            card.detail,
            "@@ -411,1 +411,2 @@\n-    old();\n+    new();\n+    more();"
        );
        assert_eq!(card.title, "edit src/session.rs");
        // Without the line the diff still shows; a failed edit shows its error.
        let plain = llm::ToolResultMessage {
            details: None,
            ..result.clone()
        };
        assert!(
            tool_view_message(&call, Some(&plain))
                .detail
                .starts_with("-    old();")
        );
        let failed = llm::ToolResultMessage {
            is_error: true,
            content: vec![llm::ContentBlock::text("old_text was not found")],
            ..result
        };
        assert_eq!(
            tool_view_message(&call, Some(&failed)).detail,
            "old_text was not found"
        );
    }

    #[test]
    fn branch_summaries_and_aborts_are_not_shown_as_turns_or_errors() {
        let summary = "The following is a summary of a branch that this conversation came back from:\n\n<summary>\nrewound to before \"x\"</summary>";
        let aborted = llm::AssistantMessage {
            stop_reason: stream::STOP_ABORTED.to_owned(),
            error_message: "request aborted".to_owned(),
            ..llm::AssistantMessage::default()
        };
        let failed = llm::AssistantMessage {
            stop_reason: stream::STOP_ERROR.to_owned(),
            error_message: "529 overloaded".to_owned(),
            ..llm::AssistantMessage::default()
        };
        let view = agent_messages(&[
            llm::Message::User(llm::UserMessage::text(summary, 1)),
            llm::Message::Assistant(Box::new(aborted)),
            llm::Message::Assistant(Box::new(failed)),
        ]);
        let shown = view
            .iter()
            .map(|(index, message)| (*index, message.role, message.title.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            shown,
            [
                (0, MessageRole::Summary, "branch summary"),
                (1, MessageRole::Summary, "Interrupted"),
                (2, MessageRole::Error, ""),
            ]
        );
        assert_eq!(view[0].1.text, "rewound to before \"x\"");
    }

    #[test]
    fn activity_summary_counts_turns_tools_failures_and_changed_files() {
        let call = |id: &str, name: &str, path: &str| {
            llm::ContentBlock::ToolCall(llm::ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments: BTreeMap::from([("path".to_owned(), serde_json::json!(path))]),
                ..llm::ToolCall::default()
            })
        };
        let result = |id: &str, is_error: bool| {
            llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
                tool_call_id: id.to_owned(),
                is_error,
                ..llm::ToolResultMessage::default()
            }))
        };
        let messages = vec![
            llm::Message::User(llm::UserMessage::text("go", 1)),
            llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content: vec![
                    call("1", "read", "src/a.rs"),
                    call("2", "edit", "src/a.rs"),
                    call("3", "write", "src/new.rs"),
                    call("4", "edit", "src/broken.rs"),
                ],
                ..llm::AssistantMessage::default()
            })),
            result("1", false),
            result("2", false),
            result("3", false),
            result("4", true),
        ];
        let summary = activity_summary(&messages);
        assert_eq!((summary.turns, summary.tools, summary.failed), (1, 4, 1));
        assert_eq!(
            summary.files,
            [
                ("src/a.rs".to_owned(), state::FileStatus::Modified),
                ("src/new.rs".to_owned(), state::FileStatus::Added),
            ]
        );
        assert_eq!(summary.last_tool.as_deref(), Some("edit src/broken.rs"));

        // A reply still arriving is counted on top of what is kept for the
        // finished messages: its calls have no results, so none has failed,
        // and a path the session touched before is a change, not a new file.
        let finished = activity_of(&messages);
        let arriving = llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![
                call("5", "write", "src/a.rs"),
                call("6", "write", "src/other.rs"),
            ],
            ..llm::AssistantMessage::default()
        }));
        let summary = activity_with_arriving(&finished, Some(&arriving));
        assert_eq!((summary.turns, summary.tools, summary.failed), (1, 6, 1));
        assert_eq!(
            summary.files,
            [
                ("src/a.rs".to_owned(), state::FileStatus::Modified),
                ("src/new.rs".to_owned(), state::FileStatus::Added),
                ("src/other.rs".to_owned(), state::FileStatus::Added),
            ]
        );
        assert_eq!(summary.last_tool.as_deref(), Some("write src/other.rs"));
        // What is kept is not changed by having been added to.
        assert_eq!(activity_with_arriving(&finished, None).tools, 4);
    }

    #[test]
    fn queue_report_lists_what_will_run_next() {
        assert!(queue_report(&[]).starts_with("Nothing is queued."));
        assert_eq!(
            queue_report(&[
                "fix the test\nand rerun".to_owned(),
                "then commit".to_owned()
            ]),
            "2 messages queued:\n  1. fix the test ...\n  2. then commit"
        );
    }

    #[test]
    fn tool_cards_pair_results_by_turn_when_a_server_reuses_call_ids() {
        // Some OpenAI-compatible servers number calls per message, so the
        // same id comes back every turn; each card must keep its own output.
        let turn = |command: &str| {
            llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content: vec![llm::ContentBlock::ToolCall(llm::ToolCall {
                    id: "call_0".to_owned(),
                    name: "bash".to_owned(),
                    arguments: BTreeMap::from([("command".to_owned(), serde_json::json!(command))]),
                    ..llm::ToolCall::default()
                })],
                ..llm::AssistantMessage::default()
            }))
        };
        let result = |output: &str, is_error: bool| {
            llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
                tool_call_id: "call_0".to_owned(),
                tool_name: "bash".to_owned(),
                content: vec![llm::ContentBlock::Text(llm::TextContent {
                    text: output.to_owned(),
                    ..llm::TextContent::default()
                })],
                is_error,
                ..llm::ToolResultMessage::default()
            }))
        };
        let messages = vec![
            llm::Message::User(llm::UserMessage::text("one", 1)),
            turn("echo first"),
            result("first output", false),
            llm::Message::User(llm::UserMessage::text("two", 2)),
            turn("false"),
            result("second failure", true),
        ];
        let cards = agent_messages(&messages)
            .into_iter()
            .map(|(_, message)| message)
            .filter(|message| message.role == MessageRole::Tool)
            .collect::<Vec<_>>();
        assert_eq!(cards.len(), 2, "no result may render as an orphan");
        assert!(cards[0].detail.contains("first output"), "{:?}", cards[0]);
        assert!(!cards[0].is_error);
        assert!(cards[1].detail.contains("second failure"), "{:?}", cards[1]);
        assert!(cards[1].is_error);

        let summary = activity_summary(&messages);
        assert_eq!((summary.tools, summary.failed), (2, 1));
    }

    #[test]
    fn session_tree_indents_branches_and_marks_the_current_path() {
        let point = |index, text: &str, depth, on_path, current| session::BranchPoint {
            index,
            id: format!("id{index}"),
            text: text.to_owned(),
            prompt: text.to_owned(),
            label: None,
            children: 0,
            current,
            on_path,
            depth,
        };
        let rendered = render_session_tree(&[
            point(1, "first", 0, true, false),
            point(2, "abandoned", 1, false, false),
            point(3, "new direction", 1, true, true),
        ]);
        let lines = rendered.lines().collect::<Vec<_>>();
        assert_eq!(lines[0], " 1. first");
        assert_eq!(lines[1], "   2. abandoned  (other branch)");
        assert_eq!(lines[2], "   3. new direction  ← current");
        assert!(lines[3].starts_with("/fork N"));
    }

    #[test]
    fn line_mode_hotkeys_list_only_line_mode_keys() {
        let line = hotkeys_text(false);
        assert!(line.contains("Ctrl-C"));
        assert!(!line.contains("Ctrl-L"));
        assert!(!line.contains("Shift-Tab"));
        let fullscreen = hotkeys_text(true);
        assert!(fullscreen.contains("Ctrl-J"));
        assert!(fullscreen.contains("Ctrl-Home/Ctrl-End"));
        assert!(
            !fullscreen.contains("Shift-Enter insert"),
            "Shift-Enter is only promised where the terminal reports it"
        );
    }

    #[test]
    fn numbers_and_durations_read_as_in_the_sidebar() {
        assert_eq!(grouped_number(0), "0");
        assert_eq!(grouped_number(12_480), "12,480");
        assert_eq!(grouped_number(1_000_000), "1,000,000");
        assert_eq!(format_elapsed(Duration::from_secs(12)), "12s");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "1:05");
        assert_eq!(short_token_count(1_000_000), "1M");
        assert_eq!(short_token_count(200_000), "200k");
        assert_eq!(
            summarize_large_pastes("see\nA\nB\nend", &["A\nB".to_owned()]),
            "see\n[pasted 2 lines]\nend"
        );
    }

    #[test]
    fn picker_rows_are_described_in_plain_words() {
        assert_eq!(
            sign_in_description("OpenRouter"),
            "OpenRouter account · mints an API key"
        );
        assert_eq!(thinking_level_description("medium"), "Balanced");
    }

    #[test]
    fn tool_summary_is_stable_and_bounded() {
        let arguments = BTreeMap::from([
            ("a".to_owned(), serde_json::json!("value")),
            ("z".to_owned(), serde_json::json!("x".repeat(80))),
        ]);

        let summary = summarize_tool_arguments(&arguments);
        assert!(summary.starts_with("a=\"value\" z=\""));
        assert!(summary.ends_with("..."));
        assert!(summary.len() <= "a=\"value\" z=".len() + 63);
    }

    #[test]
    fn muse_context_usage_prefers_live_occupancy_and_effective_window_over_transcript_estimate() {
        let model = llm::Model {
            id: "muse-ember-1.1".to_owned(),
            name: "Muse Ember 1.1".to_owned(),
            api: agents::API.to_owned(),
            provider: agents_muse::PROVIDER_ID.to_owned(),
            context_window: 1_048_576,
            ..llm::Model::default()
        };
        let mut state = agent::State {
            system_prompt: String::new(),
            model,
            thinking_level: llm::THINKING_OFF.to_owned(),
            tools: Vec::new(),
            messages: vec![llm::Message::User(llm::UserMessage::text("keep going", 1))],
            compactions: Vec::new(),
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: Vec::new(),
            error_message: String::new(),
        };

        // Live Muse occupancy + effective window override BOTH a stale 348,215 transcript
        // estimate AND the static 1,048,576 catalog window.
        let live = context_usage_with(
            &state,
            Some(agents::ContextUsage {
                occupancy: agents::ContextOccupancy::Measured(32_400),
                window: Some(1_007_997),
            }),
            (348_215, 0.0),
        );
        assert_eq!(live.tokens, Some(32_400));
        assert_eq!(live.limit, 1_007_997);
        assert_eq!(live.percent, Some(3));
        assert_eq!(format_status_context(&live), "32.4k / 1.0M tokens");

        // Immediately after compaction without a new token count yet, never fall back to
        // stale pre-compaction transcript estimation.
        let compacted = context_usage_with(
            &state,
            Some(agents::ContextUsage {
                occupancy: agents::ContextOccupancy::UnknownAfterCompaction,
                window: Some(1_007_997),
            }),
            (348_215, 0.0),
        );
        assert_eq!(compacted.tokens, None);
        assert_eq!(compacted.limit, 1_007_997);
        assert_eq!(compacted.percent, None);
        assert_eq!(
            format_status_context(&compacted),
            "compacted (awaiting update) / 1.0M tokens"
        );

        // Unreported live occupancy falls back cleanly to the transcript estimate and
        // still applies a live/model-list window when known.
        let unreported = context_usage_with(
            &state,
            Some(agents::ContextUsage {
                occupancy: agents::ContextOccupancy::Unreported,
                window: Some(200_000),
            }),
            (40_000, 0.0),
        );
        assert_eq!(unreported.tokens, Some(40_000));
        assert_eq!(unreported.limit, 200_000);
        assert_eq!(unreported.percent, Some(20));

        // Empty conversation (e.g. `/new` in `--no-session` mode) always reports 0 tokens.
        state.messages.clear();
        let fresh = context_usage_with(
            &state,
            Some(agents::ContextUsage {
                occupancy: agents::ContextOccupancy::Measured(32_400),
                window: Some(1_007_997),
            }),
            (0, 0.0),
        );
        assert_eq!(fresh.tokens, Some(0));
        assert_eq!(fresh.limit, 1_007_997);
        assert_eq!(fresh.percent, Some(0));
    }

    #[test]
    fn short_team_model_name_produces_compact_readable_labels() {
        assert_eq!(
            short_team_model_name("claude-code", "claude-opus-5-5", None),
            "Opus 5.5"
        );
        assert_eq!(
            short_team_model_name("openrouter", "google/gemini-neon", None),
            "Gemini Neon"
        );
        assert_eq!(
            short_team_model_name("muse-code", "muse-wonder-full", None),
            "Wonder Full"
        );
        assert_eq!(
            short_team_model_name("muse-code", "muse-ember-1.1", None),
            "Ember 1.1"
        );
        assert_eq!(
            short_team_model_name("typesafe", "typesafe/jev-1.14-20261014", None),
            "Jev 1.14"
        );
        assert_eq!(
            short_team_model_name("openrouter", "anthropic/claude-haiku-5-5", None),
            "Haiku 5.5"
        );
        assert_eq!(short_team_model_name("", "off", None), "Off");
    }

    #[test]
    fn live_activity_never_claims_responding_on_empty_streaming_message() {
        let view = InteractiveView {
            activity: "Composing response".to_owned(),
            ..InteractiveView::default()
        };
        let mut state = agent::State {
            system_prompt: String::new(),
            model: llm::Model::default(),
            thinking_level: llm::THINKING_OFF.to_owned(),
            tools: Vec::new(),
            messages: Vec::new(),
            compactions: Vec::new(),
            is_streaming: true,
            streaming_message: Some(llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content: Vec::new(),
                ..llm::AssistantMessage::default()
            }))),
            pending_tool_calls: Vec::new(),
            error_message: String::new(),
        };
        assert_eq!(live_activity(&view, &state), "Waiting for model");

        state.streaming_message = Some(llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![llm::ContentBlock::Thinking(llm::ThinkingContent {
                thinking: "Analyzing NVMe PRP alignment".to_owned(),
                thinking_signature: String::new(),
                redacted: false,
            })],
            ..llm::AssistantMessage::default()
        })));
        assert_eq!(live_activity(&view, &state), "Thinking");

        state.streaming_message = Some(llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![llm::ContentBlock::Text(llm::TextContent {
                text: "Found root cause.".to_owned(),
                text_signature: String::new(),
            })],
            ..llm::AssistantMessage::default()
        })));
        assert_eq!(live_activity(&view, &state), "Receiving model output");
    }

    #[test]
    fn jev_compact_status_never_displays_fabricated_zero_percent_confidence() {
        let det = auto_lifecycle::DecisionHistoryEntry {
            confidence: 0.0,
            jev_confidence: None,
            confidence_kind: "deterministic-policy".to_owned(),
            applied_threshold: Some(0.70),
            decision_authority: auto_lifecycle::DecisionAuthority::DeterministicPolicy,
            policy_outcome: "retained".to_owned(),
            ..auto_lifecycle::DecisionHistoryEntry::default()
        };
        let (label, warn) = format_jev_compact_status(&det);
        assert!(!label.contains("0%"), "must never display 0%: {label}");
        assert!(label.contains("Deterministic"));
        assert!(!warn);

        let retained = auto_lifecycle::DecisionHistoryEntry {
            confidence: 0.57,
            jev_confidence: Some(0.57),
            confidence_kind: "checkpoint-situation".to_owned(),
            applied_threshold: Some(0.70),
            decision_authority: auto_lifecycle::DecisionAuthority::DeterministicPolicy,
            policy_outcome: "retained".to_owned(),
            ..auto_lifecycle::DecisionHistoryEntry::default()
        };
        let (label2, _) = format_jev_compact_status(&retained);
        assert_eq!(label2, "Retained · 57% / 70%");
    }

    #[test]
    fn v236_external_tool_calls_never_stick_as_running_after_completion_abort_or_orphan() {
        let make_call = |id: &str| {
            llm::ContentBlock::ToolCall(llm::ToolCall {
                id: id.to_owned(),
                name: "codex_shell".to_owned(),
                namespace: String::new(),
                arguments: BTreeMap::from([(
                    "command".to_owned(),
                    serde_json::json!("cargo test"),
                )]),
                thought_signature: String::new(),
            })
        };
        // 1. Aborted assistant turn -> unmatched tool renders "cancelled", never "running…"
        let aborted = vec![llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![make_call("c_abort")],
            stop_reason: stream::STOP_ABORTED.to_owned(),
            ..llm::AssistantMessage::default()
        }))];
        let rendered_abort = agent_messages_with_runtime(&aborted, false, &[]);
        assert!(
            rendered_abort
                .iter()
                .any(|(_, m)| m.role == MessageRole::Tool
                    && m.text.contains("cancelled")
                    && !m.text.contains("running")),
            "aborted tool call must display cancelled: {rendered_abort:?}"
        );

        // 2. Errored assistant turn -> unmatched tool renders "failed (interrupted)"
        let errored = vec![llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![make_call("c_err")],
            stop_reason: stream::STOP_ERROR.to_owned(),
            error_message: "stream dropped".to_owned(),
            ..llm::AssistantMessage::default()
        }))];
        let rendered_err = agent_messages_with_runtime(&errored, false, &[]);
        assert!(
            rendered_err.iter().any(
                |(_, m)| m.role == MessageRole::Tool && m.text.contains("failed (interrupted)")
            ),
            "errored tool call must display failed (interrupted): {rendered_err:?}"
        );

        // 3. Turn ended cleanly without tool result -> explicit "unknown (no completion event)"
        let orphaned = vec![llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![make_call("c_orphan")],
            stop_reason: stream::STOP_STOP.to_owned(),
            ..llm::AssistantMessage::default()
        }))];
        let rendered_orphan = agent_messages_with_runtime(&orphaned, false, &[]);
        assert!(
            rendered_orphan
                .iter()
                .any(|(_, m)| m.role == MessageRole::Tool
                    && m.text.contains("unknown (no completion event)")
                    && !m.text.contains("running")),
            "orphaned tool call must display unknown (no completion event): {rendered_orphan:?}"
        );

        // 4. Actively streaming + listed in pending_tool_calls -> displays "running…"
        let pending = vec!["c_live".to_owned()];
        let live = vec![llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![make_call("c_live")],
            stop_reason: String::new(),
            ..llm::AssistantMessage::default()
        }))];
        let rendered_live = agent_messages_with_runtime(&live, true, &pending);
        assert!(
            rendered_live
                .iter()
                .any(|(_, m)| m.role == MessageRole::Tool && m.text.contains("running")),
            "live pending tool call must display running…: {rendered_live:?}"
        );

        // 5. Parallel tool calls with >56-char shared prefix get distinct SHA-256 suffixed IDs
        let id_a =
            agents::call_id("item_very_long_shared_prefix_0123456789abcdefghijklmnopqrstuvwxyz_A");
        let id_b =
            agents::call_id("item_very_long_shared_prefix_0123456789abcdefghijklmnopqrstuvwxyz_B");
        assert_ne!(id_a, id_b, "long colliding-prefix IDs must remain distinct");
        assert!(id_a.len() <= 64 && id_b.len() <= 64);
    }

    #[test]
    fn v236_ralph_sidebar_displays_suspended_iteration_and_all_lifecycle_states() {
        let dir =
            std::env::temp_dir().join(format!("goshcoder-ralph-sidebar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let catalog = catalog::Catalog::with_environment(
            None,
            Arc::new(|key| (key == "OPENAI_API_KEY").then(|| "sk-test-ralph-sidebar".to_owned())),
        )
        .unwrap();
        let cfg = runtime::SessionConfig {
            workdir: dir.join("work"),
            sessions_dir: Some(dir.join("agent/sessions")),
            no_session: true,
            enable_tools: true,
            enable_ralph: true,
            ..Default::default()
        };
        let prepared = runtime::prepare_session(&catalog, cfg, None, Vec::new()).unwrap();
        let state = prepared.runtime.agent().state();
        let view = InteractiveView::default();

        // Write a paused `.ralph/goshdos-next.state.json` at iteration 10/50 matching production.
        let ralph_dir = dir.join("work/.ralph");
        std::fs::create_dir_all(&ralph_dir).unwrap();
        std::fs::write(ralph_dir.join("goshdos-next.md"), "# GoshDOS\n- [ ] work\n").unwrap();
        std::fs::write(
            ralph_dir.join("goshdos-next.state.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "name": "goshdos-next",
                "taskFile": ".ralph/goshdos-next.md",
                "iteration": 10,
                "maxIterations": 50,
                "itemsPerIteration": 1,
                "reflectEvery": 5,
                "reflectInstructions": "",
                "active": false,
                "status": "paused",
                "startedAt": "2026-12-13T00:00:00Z",
                "lastReflectionAt": 10,
                "ownerSessionId": "prior-session"
            }))
            .unwrap(),
        )
        .unwrap();

        let (team, _) = build_team_sidebar(
            &prepared,
            &catalog,
            &state,
            &view,
            &ContextUsage {
                tokens: None,
                limit: 200_000,
                percent: None,
                cost: 0.0,
            },
            None,
            &ActivitySummary::default(),
        );
        let ralph_card = team
            .roles
            .iter()
            .find(|r| r.role == activity::RoleId::MissionManager)
            .expect("Ralph role card");
        assert!(
            ralph_card.status_line.contains("Suspended")
                && ralph_card.status_line.contains("10/50"),
            "compact sidebar must show Suspended · iter 10/50 instead of Inactive, got {:?}",
            ralph_card.status_line
        );

        // Stale WaitingForUserApproval on RoleId::Lifecycle with no pending transition must clear!
        prepared.activity.set_role(
            activity::RoleId::Lifecycle,
            activity::ActivityState::WaitingForUserApproval,
            "Auto Mode",
            "Awaiting transition approval",
            Some("Run /auto approve or /auto reject".to_owned()),
            None,
        );
        let (bar, _) = interactive_status_with_activity(&view, &prepared, &state, false);
        assert!(
            !bar.contains("Awaiting transition approval"),
            "stale approval indicator must be cleared immediately when no pending transition exists: {bar}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
