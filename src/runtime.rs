//! Shared command-line and session construction for `run` and `chat`.
//!
//! This module intentionally keeps terminal rendering out of the command
//! parser.  Both the pipeable runner and the Ratatui frontend therefore use
//! the same flag semantics, model-selection rules, local-resource snapshot,
//! workspace tools, and pi-compatible session lifecycle.

use std::{
    collections::BTreeSet,
    env, fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};

use crate::{
    advisor,
    advisor_runtime::{self, AdvisorRuntime, AdvisorUse},
    agent, aperture, aperture_cli, aperture_mcp, aperture_tools, btw_runtime,
    catalog::Catalog,
    computeruse, config, llm, mcp, mcp_config, omni_cli, omniroute, planner_runtime, plannotator,
    ralph, ralph_runtime,
    resources::{self, ResourcePaths, ResourceSet},
    session::{SessionNoticeSender, SessionOptions, SessionRuntime, SessionSelection},
    stream,
    tools::Workspace,
    webaccess,
};

/// Registers tools that arrive after a session started, from whichever
/// thread fetched them.
pub type ToolRegistrar = Arc<dyn Fn(Vec<agent::Tool>) + Send + Sync>;

/// Takes tools that arrived after a session started out of it again, by
/// name, from whichever thread learned they are gone.
pub type ToolRemover = Arc<dyn Fn(&[String]) + Send + Sync>;

/// The command path that supplied a shared session configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvocationKind {
    Run,
    Chat,
}

/// Parsed command-line inputs shared by the pipeable and interactive runners.
///
/// The field names intentionally track the previous Go configuration, making
/// the policy visible without coupling it to a particular terminal frontend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionConfig {
    pub model_ref: String,
    pub system_prompt: String,
    pub thinking: String,
    pub workdir: PathBuf,
    pub enable_tools: bool,
    pub enable_ralph: bool,
    pub enable_planner: bool,
    pub load_planner: bool,
    /// Whether `-ralph` was given explicitly. `-tools=false` otherwise turns
    /// Ralph off too: its tools write loop state into the workspace.
    pub ralph_from_flag: bool,
    pub fullscreen: bool,
    pub quiet: bool,
    pub session_ref: Option<String>,
    pub continue_session: bool,
    pub resume: bool,
    pub no_session: bool,
    pub read_only: bool,
    pub session_name: Option<String>,
    pub sessions_dir: Option<PathBuf>,
    /// Distinguishes an explicit `-m` override from a model filled in from
    /// the remembered default. Resuming is allowed to restore the latter.
    pub model_from_flag: bool,
    /// Lets an interactive session open on [`unselected_model`] when no
    /// provider is authenticated yet, so the user can log in and pick a model
    /// from inside the interface instead of being refused at startup.
    pub allow_unselected_model: bool,
    /// Prints session notices to stderr as they happen. `run` has no screen
    /// to queue them on, and a retry's backoff otherwise passes in silence.
    pub live_notices: bool,
    /// Whether the session may use the model advisor: as saved for `chat`,
    /// only when the settings allow it for `run`, and never by default.
    /// `-advisor` and `-advisor=false` decide it for one session.
    pub advisor: AdvisorUse,
    /// Whether a coding agent GoshCoder runs asks before a step (the
    /// default) or runs in its own mode for allowing everything: every
    /// tool, nothing asked, no sandbox where the mode lifts it. Only ever
    /// the user's choice for one session: `-agent-permissions full`,
    /// `-yolo`, or `/permissions` once inside. No settings file, project or
    /// variable turns it on.
    pub agent_permissions: crate::agents::Permissions,
    /// Whether `-tools` was given, either way. Full permissions for an
    /// agent otherwise bring tools with them: without tools an agent is
    /// only consulted, which is not what was asked for.
    pub tools_from_flag: bool,
    /// Whether `-yolo` or `-agent-permissions` was given, either way. Said
    /// for this session, it stands; unsaid, what the user saved in the
    /// interface (`/permissions … always`) applies.
    pub permissions_from_flag: bool,
    /// Optional session override for Auto Mode (`-auto`, `-auto=assisted`, `-auto=full`, `-auto=manual`).
    /// Default `None` respects saved configuration (which defaults to `Manual`).
    pub auto_mode: Option<crate::auto_config::OperatingMode>,
    /// Optional isolated agent configuration directory override (used by tests to
    /// guarantee hermeticity without reading or writing `~/.goshcoder/agent`).
    pub agent_dir: Option<PathBuf>,
    /// True when invoked from a `goshcoder auto <subcommand>` management CLI
    /// command so `prepare_session` remains free of startup Auto Mode mutations
    /// (such as auto-pausing or silently applying profiles before dispatch).
    pub auto_cli_management: bool,
    /// True for strictly read-only CLI inspection commands (`auto status`, `git status`,
    /// `failover status`, `scope status`) so startup NEVER mutates workspace state, bumps
    /// `state_revision`, restores config files, or prunes journals of a concurrently active session.
    pub auto_read_only: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            model_ref: String::new(),
            system_prompt: String::new(),
            // pi's `DEFAULT_THINKING_LEVEL`; each model clamps it to what it supports.
            thinking: llm::THINKING_MEDIUM.to_owned(),
            workdir: PathBuf::from("."),
            enable_tools: false,
            enable_ralph: false,
            enable_planner: false,
            load_planner: false,
            ralph_from_flag: false,
            fullscreen: false,
            quiet: false,
            session_ref: None,
            continue_session: false,
            resume: false,
            no_session: false,
            read_only: false,
            session_name: None,
            sessions_dir: None,
            model_from_flag: false,
            allow_unselected_model: false,
            live_notices: false,
            advisor: AdvisorUse::Off,
            agent_permissions: crate::agents::Permissions::Ask,
            tools_from_flag: false,
            permissions_from_flag: false,
            auto_mode: None,
            agent_dir: None,
            auto_cli_management: false,
            auto_read_only: false,
        }
    }
}

/// The parsed invocation before its model or terminal is initialized.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invocation {
    pub kind: InvocationKind,
    pub config: SessionConfig,
    /// The joined one-shot prompt for `run`.
    pub prompt: Option<String>,
}

thread_local! {
    /// R33-P0-02: Tracks whether `PreparedSession.trust_op_lock` is currently held on this thread
    /// so Catalog environment lookups and Advisor target refreshes NEVER invoke external callbacks
    /// while `trust_op_lock` is held (eliminating re-entrant `reload_templates()` self-deadlocks!).
    static TRUST_OP_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn is_trust_op_lock_active_on_current_thread() -> bool {
    TRUST_OP_LOCK_DEPTH.with(std::cell::Cell::get) > 0
}

struct TrustOpLockGuard<'a> {
    _guard: std::sync::MutexGuard<'a, ()>,
}

impl<'a> TrustOpLockGuard<'a> {
    fn lock(mutex: &'a Mutex<()>) -> Self {
        let guard = lock_value(mutex);
        TRUST_OP_LOCK_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        Self { _guard: guard }
    }

    fn try_lock(mutex: &'a Mutex<()>) -> std::result::Result<Self, ()> {
        let guard = match mutex.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err(()),
        };
        TRUST_OP_LOCK_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        Ok(Self { _guard: guard })
    }
}

impl Drop for TrustOpLockGuard<'_> {
    fn drop(&mut self) {
        TRUST_OP_LOCK_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// An initialized session plus the objects whose lifetime must outlast tools.
pub struct PreparedSession {
    /// Unified live activity tracker shared across Executor, Advisor, Arbitrator,
    /// Jev, Summarizer, Ralph, Lifecycle, and Background Jobs.
    pub activity: crate::activity::ActivityTracker,
    /// Authoritative background job registry and long-running test monitor.
    pub background: crate::background::BackgroundJobManager,
    /// Optional Auto Mode intelligent orchestration runtime (Manual / off by default).
    pub auto: crate::auto_runtime::AutoRuntime,
    /// The 3.0 three-model engine for this workspace.
    pub mission: crate::mission_runtime::MissionRuntime,
    /// The model advisor: gates, the `consult_advisor` tool and the
    /// session's advisory history. Declared before the agent runtime so its
    /// event subscription and prompt applier are released first.
    pub advisor: AdvisorRuntime,
    /// Session-local, in-memory side discussion runtime used by `/btw`.
    pub btw: btw_runtime::Runtime,
    /// Session-owned Ralph integration. It is dropped before the agent runtime
    /// so its post-turn subscription always unregisters cleanly.
    pub ralph: Option<ralph_runtime::RalphRuntime>,
    /// Session-owned planner integration when chat or `-planner` requested it.
    /// It also drops before the agent runtime for the same subscription reason.
    pub planner: Option<planner_runtime::PlannerRuntime>,
    /// Event subscription tracking live tool execution and background processes.
    /// Declared before `runtime` so it unregisters cleanly on drop.
    _runtime_sub: agent::Subscription,
    pub runtime: SessionRuntime,
    pub workspace: Option<Workspace>,
    /// Behind a lock because `/trust` changes whether the workspace's own
    /// instructions load; [`PreparedSession::resource_paths`] hands out a copy.
    resource_paths: Mutex<ResourcePaths>,
    resources: Mutex<ResourceSet>,
    /// R31-P0-04C: Non-blocking trust-operation serializer + monotonic trust generation so
    /// concurrent grant/revocation calls can NEVER interleave resource/prompt/MCP publication!
    trust_op_lock: Mutex<()>,
    trust_generation: std::sync::atomic::AtomicU64,
    explicit_system_prompt: Mutex<String>,
    pub config: SessionConfig,
    /// The catalog this session resolves models through; background work
    /// (the Aperture refresh) reads the same gateway state the picker shows.
    pub catalog: Catalog,
    /// The lazily spawned computer-use-linux server behind the `mcp` tool.
    /// Closed with the session so the desktop server never outlives it.
    desktop: Option<computeruse::McpSession>,
    /// The user's own MCP servers, in a session that has tools. Ended with
    /// the session.
    mcp: Option<mcp::Manager>,
    /// The absolute working directory, which paths the user names are
    /// resolved in.
    cwd: PathBuf,
}

impl PreparedSession {
    /// The absolute directory the session works in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Runs `change`, which opens another session or branch (`/resume`,
    /// `/fork`, `/import`, `/clone`), with the side threads detached, then
    /// gives them the threads that session saved. pi-btw ties side threads to
    /// the session lifetime (session-lifetime.ts), so an answer still in
    /// flight never lands in the session switched to. A failed change keeps
    /// the current threads.
    pub fn change_session_with_btw<T, E>(
        &self,
        change: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        self.btw.detach();
        let result = change();
        if result.is_ok() {
            self.btw
                .replace_threads(restored_btw_threads(&self.runtime));
            // Advisory history belongs to the session it was given in.
            self.advisor.session_changed();
            // R32-P0-06: Serialize saved-mode restoration with `trust_op_lock` and atomic
            // trust-checked AutoRuntime state validation so concurrent `set_project_trust(false)`
            // can NEVER be overwritten by a stale pre-revocation mode snapshot!
            {
                let _trust_guard = TrustOpLockGuard::lock(&self.trust_op_lock);
                self.auto
                    .restore_saved_mode_for_session_change_atomic(self.config.auto_mode.is_none());
            }
            if self.auto.is_active() {
                self.auto.sync_session_label(&self.runtime);
                self.sync_auto_runtime();
                self.auto
                    .sync_live_snapshot(&self.runtime, &self.advisor, self.ralph.as_ref());
            }
        }
        result
    }

    /// Runs `reset`, which starts the conversation over (`/new`, `/clear`),
    /// and then discards the side threads as pi-btw does, recording that so
    /// reopening the session does not bring them back.
    pub fn start_over_with_btw<T, E>(
        &self,
        reset: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        self.btw.detach();
        let result = reset();
        if result.is_ok() {
            self.btw.discard_threads();
            self.advisor.session_changed();
            if self.auto.is_active() {
                self.auto
                    .sync_live_snapshot(&self.runtime, &self.advisor, self.ralph.as_ref());
            }
        }
        result
    }

    /// Brings the session in line with the advisor's settings: offers
    /// `consult_advisor` to the primary model exactly when the advisor is on
    /// and its policy involves the model, and re-applies the system prompt
    /// when the advisor's part of it changed. Called at start and after
    /// every change to the settings, a login, or the project's trust.
    /// Returns whether the tool is offered.
    pub fn sync_advisor(&self) -> bool {
        self.advisor.refresh_target();
        self.sync_advisor_without_catalog_refresh()
    }

    /// R33-P0-02: Synchronizes advisor tool registration, relay state, and composed prompt
    /// WITHOUT invoking Catalog environment callbacks (safe while `trust_op_lock` is held;
    /// callers refresh catalog target statuses strictly after dropping `trust_op_lock`).
    fn sync_advisor_without_catalog_refresh(&self) -> bool {
        let wanted = self.advisor.wants_tool();
        // A coding agent cannot be given the tool below: it is answered
        // through the helper GoshCoder gives it, while the tool is wanted.
        crate::agents_relay::set_advisor(wanted.then(|| self.advisor.agent_advisor()));
        if let Some(bridge) = crate::agents::bridge() {
            bridge.set_advises(wanted);
        }
        let offered = match self.planner.as_ref() {
            Some(planner) => planner.has_normal_tool(advisor::TOOL_NAME),
            None => self
                .runtime
                .agent()
                .state()
                .tools
                .iter()
                .any(|tool| tool.name == advisor::TOOL_NAME),
        };
        if wanted && !offered {
            self.register_tools(self.advisor.tools());
        } else if !wanted && offered {
            const NAMES: [&str; 2] = [advisor::TOOL_NAME, advisor::RESPONSE_TOOL_NAME];
            match self.planner.as_ref() {
                Some(planner) => planner.remove_normal_tools(&NAMES),
                None => {
                    // R24-P1-08: Use atomic `update_tools` so concurrent MCP tool registrations/removals
                    // can never be overwritten by a stale tool-list snapshot!
                    self.runtime.agent().update_tools(|tools| {
                        tools.retain(|tool| !NAMES.contains(&tool.name.as_str()));
                    });
                }
            }
        }
        self.advisor.apply_prompt();
        wanted
    }

    /// Synchronizes Auto Mode's structured audit/hardening tools (`submit_audit_result`,
    /// `resolve_audit_findings`) with both the native agent tool set and the MCP relay
    /// for driven coding agents.
    pub fn sync_auto_tools(&self) {
        let wanted = self.auto.wants_auto_tools();
        let st = self.auto.state_snapshot();
        // Keep read-only audit protection active even if paused mid-audit so
        // pausing can never silently unlock write permissions for an audit turn.
        let in_audit = self.auto.is_active()
            && (st.phase.is_audit()
                || (matches!(
                    st.phase,
                    crate::auto_lifecycle::LifecyclePhase::Paused
                        | crate::auto_lifecycle::LifecyclePhase::Blocked
                ) && st
                    .pre_pause_phase
                    .is_some_and(crate::auto_lifecycle::LifecyclePhase::is_audit)));
        crate::agents_relay::set_auto_tool(wanted.then(|| self.auto.agent_auto_tool()));
        if let Some(bridge) = crate::agents::bridge() {
            bridge.set_auto_tools(wanted);
            bridge.set_audit_read_only(in_audit);
        }
        const AUTO_TOOL_NAMES: [&str; 2] = [
            crate::auto_lifecycle::AUDIT_RESULT_TOOL_NAME,
            crate::auto_lifecycle::HARDENING_RESOLUTION_TOOL_NAME,
        ];
        // Remove stale Auto Mode tools first so phase changes (Audit <-> Hardening <-> Implementation)
        // always expose the exact set required for the current lifecycle phase.
        match self.planner.as_ref() {
            Some(planner) => planner.remove_normal_tools(&AUTO_TOOL_NAMES),
            None => {
                // R24-P1-08: Use atomic `update_tools` so concurrent MCP tool removals cannot be
                // resurrected by a stale snapshot!
                self.runtime.agent().update_tools(|tools| {
                    tools.retain(|tool| !AUTO_TOOL_NAMES.contains(&tool.name.as_str()));
                });
            }
        }
        if wanted {
            let tools = self.auto.tools();
            if !tools.is_empty() {
                self.register_tools(tools);
            }
        }
    }

    /// Synchronizes advisor settings/tools, Auto Mode audit/hardening tools, and
    /// extensions after any Auto Mode profile or lifecycle phase transition.
    pub fn sync_auto_runtime(&self) {
        self.auto.sync_advisor_review_evidence(&self.advisor);
        self.auto.sync_advisor_mission_scope(&self.advisor);
        self.advisor
            .set_phase_context(self.auto.state_snapshot().phase);
        self.sync_advisor();
        self.sync_auto_tools();
        let _ = self.sync_extensions();
    }

    /// The session id this session's provider requests carry. It follows
    /// `/resume`, `/fork` and `/import`; empty without a session log.
    pub fn request_session_id(&self) -> String {
        self.runtime.agent().session_id()
    }

    /// Returns a consistent snapshot of the resources currently available to
    /// this session. Resource changes are serialized so a slash command can
    /// save a prompt while the terminal event loop continues to inspect it.
    pub fn resources(&self) -> ResourceSet {
        lock_resources(&self.resources).clone()
    }

    /// Expands a prompt template or Agent Skill from the current resource
    /// snapshot.
    pub fn expand_resource_input(&self, input: &str) -> Result<Option<String>> {
        expand_resource_input(&lock_resources(&self.resources), input)
    }

    /// R47A-2-03 + R48A-2-05: Validates that live repository-root identity AND canonical workspace
    /// containment on disk have not drifted away from the session's startup-frozen canonical project
    /// root while project trust is active (detecting BOTH `.git` removal/creation AND retargeted
    /// symlinks/junctions!). Trust revocation (`set_project_trust(false)`) intentionally bypasses
    /// this check and revokes the startup-frozen canonical root cleanly.
    fn ensure_trusted_project_root_not_drifted(
        &self,
        paths: &ResourcePaths,
        action: &str,
    ) -> std::result::Result<(), String> {
        if !paths.trust_project {
            return Ok(());
        }
        let bound_canonical = paths.bound_project_root_canonical();
        let live_root = paths.discover_live_project_root();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let live_canonical = canon(&live_root);
        let ws_canonical = canon(&paths.workspace);
        if live_canonical != bound_canonical || !ws_canonical.starts_with(&bound_canonical) {
            return Err(format!(
                "cannot {action}: repository root drifted from `{}` (bound at startup) to `{}` while project trust is active; run `/trust off` or restart the session to rebind project identity safely",
                bound_canonical.display(),
                live_canonical.display()
            ));
        }
        Ok(())
    }

    /// Re-reads only prompt templates after a prompt-management operation.
    ///
    /// Template changes do not alter the active system prompt or tool set, so
    /// this is safe while an agent turn is in progress and does not disturb
    /// extension state.
    pub fn reload_templates(&self) -> Result<ResourceSet> {
        // R32-P0-06 + R33-P0-02: Serialize template reloads with `trust_op_lock` so a concurrent
        // trust revocation cannot be overwritten by stale project templates.
        let _trust_guard = TrustOpLockGuard::lock(&self.trust_op_lock);
        let paths = self.resource_paths();
        self.ensure_trusted_project_root_not_drifted(&paths, "reload project templates")
            .map_err(RuntimeError::Resource)?;
        let mut resources = lock_resources(&self.resources);
        let updated = resources::reload_templates(&resources, &paths)
            .map_err(|error| RuntimeError::Resource(error.to_string()))?;
        *resources = updated.clone();
        Ok(updated)
    }

    /// Synchronizes the active extension layers before a new model request.
    /// A Ralph store that cannot be read is reported as a notice and the
    /// request goes ahead on the base prompt: it must not refuse every
    /// prompt of the session.
    pub fn sync_extensions(&self) -> Result<()> {
        if let Some(ralph) = self.ralph.as_ref() {
            ralph.sync_agent_reporting();
        } else if let Some(planner) = self.planner.as_ref() {
            planner.sync_agent();
        }
        Ok(())
    }

    /// Replaces the user-controlled prompt and reloads derived local context.
    ///
    /// `SYSTEM.md`, `APPEND_SYSTEM.md`, context files, and skills remain
    /// layered beneath the explicit prompt just as they are at startup.
    pub fn set_base_system_prompt(&self, prompt: impl Into<String>) -> Result<()> {
        let prompt = prompt.into();
        let previous = {
            let mut explicit = lock_value(&self.explicit_system_prompt);
            std::mem::replace(&mut *explicit, prompt)
        };
        if let Err(error) = self.reload_resources() {
            *lock_value(&self.explicit_system_prompt) = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Re-discovers local context, prompts, and skills, then rebuilds the
    /// active system prompt without changing the current session or tools.
    pub fn reload_resources(&self) -> Result<ResourceSet> {
        // R32-P0-06: Snapshot `trust_generation` before unlocked discovery, then acquire
        // `trust_op_lock` for publication and re-discover under lock if project trust changed
        // concurrently so stale pre-revocation resources/instructions NEVER overwrite revocation!
        let trust_gen_before = self
            .trust_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let mut paths = self.resource_paths();
        self.ensure_trusted_project_root_not_drifted(&paths, "reload workspace resources")
            .map_err(RuntimeError::Resource)?;
        let mut updated = resources::discover(&paths)
            .map_err(|error| RuntimeError::Resource(error.to_string()))?;
        // R35-P0-04: Defer Advisor `PromptApplier` publication strictly until AFTER `trust_op_lock`
        // is released so a prompt applier invoking `reload_templates()` can NEVER self-deadlock!
        let deferred_advisor_prompt = self.advisor.defer_prompt_apply();
        let trust_guard = TrustOpLockGuard::lock(&self.trust_op_lock);
        if self
            .trust_generation
            .load(std::sync::atomic::Ordering::Acquire)
            != trust_gen_before
        {
            paths = self.resource_paths();
            self.ensure_trusted_project_root_not_drifted(&paths, "reload workspace resources")
                .map_err(RuntimeError::Resource)?;
            updated = resources::discover(&paths)
                .map_err(|error| RuntimeError::Resource(error.to_string()))?;
        } else {
            self.ensure_trusted_project_root_not_drifted(&paths, "reload workspace resources")
                .map_err(RuntimeError::Resource)?;
        }
        let explicit = lock_value(&self.explicit_system_prompt).clone();
        let tool_names = self
            .runtime
            .agent()
            .state()
            .tools
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        let system_prompt =
            updated.build_system_prompt(&explicit, &paths.workspace, tool_names.iter());
        self.advisor
            .set_project_instructions(project_instructions(&updated));
        self.apply_resource_system_prompt(system_prompt)?;
        *lock_resources(&self.resources) = updated.clone();
        drop(trust_guard);
        deferred_advisor_prompt.flush();
        Ok(updated)
    }

    /// The resource roots, with the workspace's current trust.
    pub fn resource_paths(&self) -> ResourcePaths {
        lock_value(&self.resource_paths).clone()
    }

    /// Records whether this workspace's own instructions may load (`/trust`),
    /// for this session and every later one, and reloads them.
    ///
    /// R25-P1-10 + R26-P1-08 + R30-P0-04 + R30-P1-01 + R31-P0-04C + R31-P1-01: Coordinates
    /// runtime reloads as one strictly serialized, recoverable transition:
    /// - Acquires non-blocking `trust_op_lock` across the ENTIRE trust transition including final
    ///   resource/instruction/prompt/MCP publication (preventing grant-vs-revocation reordering!).
    /// - Reserves exclusive lifecycle ownership BEFORE publishing ANY trust mutation.
    /// - Captures exact live in-memory snapshots (`AdvisorStore`, `FullOverrideSnapshot` including
    ///   `unavailable_cooldowns`, `ResourceSet`, executor model/auth/thinking) and uses ONE
    ///   unified rollback helper on EVERY failure branch after the first live mutation!
    pub fn set_project_trust(&self, trusted: bool) -> Result<ResourceSet> {
        // R49A2-F11: Reject drifted repository root BEFORE preloading project `.mcp.json` when
        // granting trust so an untrusted retargeted workspace's `.mcp.json` is never even opened!
        if trusted {
            let paths_pre = self.resource_paths();
            if paths_pre.project_root_is_drifted() {
                let bound_canonical = paths_pre.bound_project_root_canonical();
                let live_root = paths_pre.discover_live_project_root();
                let live_canonical = std::fs::canonicalize(&live_root).unwrap_or(live_root);
                return Err(RuntimeError::Resource(format!(
                    "cannot grant project trust: repository root drifted from `{}` (bound at startup) to `{}`; reopen or restart the session to rebind project identity safely",
                    bound_canonical.display(),
                    live_canonical.display()
                )));
            }
        }
        // R33-P0-02: Snapshot catalog environment/file lookups AND pre-expand MCP config env
        // lookups STRICTLY BEFORE acquiring `trust_op_lock` so a Catalog callback invoking
        // `PreparedSession::reload_templates()`, `reload_resources()`, or `mcp_reconnect()` can
        // NEVER self-deadlock on nonrecursive `trust_op_lock`!
        let snap_catalog = self.catalog.snapshot_env_unlocked();
        let preloaded_mcp = self
            .mcp
            .as_ref()
            .map(|_| self.load_mcp_config_for_trust(trusted));
        // R43A-2-02: Always pre-load the untrusted global-only MCP configuration BEFORE acquiring
        // `trust_op_lock` so rollback after an independent peer revocation can tear down project
        // MCP servers unconditionally (even when THIS call was `/trust on`!).
        let preloaded_untrusted_mcp = if trusted {
            self.mcp
                .as_ref()
                .map(|_| self.load_mcp_config_for_trust(false))
        } else {
            None
        };
        // R34-P0-08B + R35-P0-04: Defer BOTH synchronous Agent event listeners AND Advisor
        // `PromptApplier` callbacks strictly across the ENTIRE `trust_op_guard` critical section
        // (including success, rollback, and early `?` returns via LIFO drop order!) so callbacks
        // invoking `reload_templates()` or `reload_resources()` NEVER run while `trust_op_lock` is held!
        let mut deferred_agent_events = self.runtime.agent().defer_events();
        let deferred_advisor_prompt = self.advisor.defer_prompt_apply();
        let trust_op_guard = TrustOpLockGuard::try_lock(&self.trust_op_lock).map_err(|_| {
            RuntimeError::Resource(
                "cannot change project trust while another project trust change is already in progress"
                    .to_owned(),
            )
        })?;
        let trust_lifecycle_guard = self
            .runtime
            .reserve_lifecycle_transition("project trust change")
            .map_err(|err| {
                RuntimeError::Resource(format!(
                    "cannot change project trust while session lifecycle ownership is busy: {err}"
                ))
            })?;
        let (bound_root, bound_canonical, bound_trust_key, live_root, ws_path, prev_trusted) = {
            let paths = lock_value(&self.resource_paths);
            (
                self.auto.workspace_root().to_path_buf(),
                paths.bound_project_root_canonical(),
                paths.bound_trust_key(),
                paths.discover_live_project_root(),
                paths.workspace.clone(),
                paths.trust_project,
            )
        };
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let live_canonical = canon(&live_root);
        let ws_canonical = canon(&ws_path);
        if trusted
            && (live_canonical != bound_canonical || !ws_canonical.starts_with(&bound_canonical))
        {
            return Err(RuntimeError::Resource(format!(
                "cannot grant project trust: repository root drifted from `{}` (bound at startup) to `{}`; reopen or restart the session to rebind project identity safely",
                bound_canonical.display(),
                live_canonical.display()
            )));
        }
        // R48A-2-05 + R49A2-F12: Always persist, compare, and compensate trust against the
        // immutable startup-frozen `bound_trust_key` so neither retargeting a startup alias NOR
        // replacing the canonical directory itself can misdirect `/trust off` onto another key!
        let root = bound_root;
        let agent_dir = self.auto.agent_dir().to_path_buf();
        // R30-P1-01 + R31-P1-01: Snapshot ACTUAL live in-memory Advisor store, full override state
        // (including `unavailable_cooldowns`!), ResourceSet, and executor bindings BEFORE any write.
        let prev_advisor_store = self.advisor.snapshot_store();
        let prev_resources = lock_resources(&self.resources).clone();
        let new_advisor_store = advisor::Store::load(&agent_dir, Some(&root), trusted);
        let prev_adv_override = self.advisor.snapshot_full_override_state();
        let (prev_exec_model, prev_exec_thinking, prev_exec_auth) =
            self.runtime.agent().model_thinking_and_auth();
        let trust_list = config::trusted_projects_path_in(&agent_dir);

        let rollback_all =
            |mut msg: String,
             published_trust: Option<config::TrustPublishReport>,
             auto_rb: Option<crate::auto_runtime::AutoTrustRollbackSnapshot>,
             restore_exec: bool,
             trust_guard: TrustOpLockGuard<'_>,
             mut deferred_events: agent::AgentEventDeferGuard,
             deferred_adv_prompt: crate::advisor_runtime::AdvisorPromptDeferGuard|
             -> RuntimeError {
                // R40-P0-16 + R41A-P0-09 + R41A-P1-08 + R42A-2-02 + R42A-2-06:
                // 1. Compensate disk trust ONLY when THIS call actually mutated on-disk trust
                //    (`report.disk_mutated`) AND on-disk trust + durable write identity STILL match
                //    what THIS call published (`compensate_project_trust_in_if_unchanged`),
                //    preventing ABA regrant after an intervening peer grant+revocation!
                // 2. Reconcile authoritative on-disk trust (`disk_trusted_now`) UNCONDITIONALLY on
                //    EVERY rollback path — including pre-publication failures (`published_trust == None`)
                //    where another process already revoked trust — and NEVER restore stale trusted
                //    resources, system prompt, advisor, auto, or MCP bindings when disk trust
                //    diverged from cached `prev_trusted`!
                let mut allow_restore_live_prev = true;
                let mut post_drop_recovery_pause: Option<String> = None;
                let had_published_trust = published_trust.is_some();
                let disk_trusted_now = if let Some(report) = published_trust {
                    if report.disk_mutated {
                        match config::compensate_trust_key_in_if_unchanged(
                            &trust_list,
                            &bound_trust_key,
                            trusted,
                            report.prev_disk_trusted,
                            report.publish_write_id.as_deref(),
                        ) {
                            Ok(cur) => cur,
                            Err(rb_err) => {
                                msg.push_str(&format!(
                                    "; WARNING: trust file rollback ALSO failed ({rb_err})"
                                ));
                                config::is_trust_key_trusted_in(&trust_list, &bound_trust_key)
                            }
                        }
                    } else {
                        config::read_trust_key_checked(&trust_list, &bound_trust_key)
                            .unwrap_or(report.prev_disk_trusted)
                    }
                } else {
                    config::read_trust_key_checked(&trust_list, &bound_trust_key)
                        .unwrap_or(prev_trusted)
                };
                if disk_trusted_now != prev_trusted || had_published_trust {
                    {
                        let mut paths = lock_value(&self.resource_paths);
                        paths.trust_project = disk_trusted_now;
                    }
                    self.trust_generation
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
                if disk_trusted_now != prev_trusted {
                    allow_restore_live_prev = false;
                    let synced_paths = self.resource_paths();
                    let synced_resources = resources::discover(&synced_paths)
                        .unwrap_or_else(|_| resources::ResourceSet::default());
                    let explicit = lock_value(&self.explicit_system_prompt).clone();
                    let tool_names = self
                        .runtime
                        .agent()
                        .state()
                        .tools
                        .into_iter()
                        .map(|tool| tool.name)
                        .collect::<Vec<_>>();
                    let rebuilt_system_prompt = synced_resources.build_system_prompt(
                        &explicit,
                        &synced_paths.workspace,
                        tool_names.iter(),
                    );
                    self.advisor
                        .set_project_instructions(project_instructions(&synced_resources));
                    let _ = self.apply_resource_system_prompt(rebuilt_system_prompt);
                    *lock_resources(&self.resources) = synced_resources;
                    if !disk_trusted_now {
                        // R43A-2-02: Unconditionally strip ALL trusted project capabilities when
                        // authoritative disk trust is `false` (regardless of whether THIS call was
                        // `/trust on` or `/trust off`, AND even when Auto reload or persistence
                        // fails due to peer ownership contention or disk errors!).
                        let untrusted_adv = advisor::Store::load(&agent_dir, Some(&root), false);
                        if let Err(adv_err) = self.advisor.reload_store(untrusted_adv.clone()) {
                            // R44A-2-05: Even if `advisor-store-edit.lock` is inaccessible,
                            // unconditionally enforce the untrusted advisor store in memory so
                            // revoked project advisor overrides can NEVER survive or reappear on
                            // `clear_profile_override_without_prompt`!
                            self.advisor
                                .force_untrusted_store_without_file_lock(untrusted_adv);
                            msg.push_str(&format!(
                                "; WARNING: untrusted advisor reload failed ({adv_err}); enforced untrusted in-memory advisor store"
                            ));
                        }
                        if let Err(auto_err) = self.auto.reload_trust_with_rollback_snapshot(false)
                        {
                            msg.push_str(&format!(
                                "; WARNING: untrusted auto reload failed ({auto_err}); enforced untrusted in-memory safe mode"
                            ));
                            self.auto.force_untrusted_in_memory_safe_mode(&msg);
                        }
                        self.advisor.clear_profile_override_without_prompt();
                        self.sync_advisor_without_catalog_refresh();
                        self.runtime
                            .agent()
                            .set_model_and_auth(llm::Model::default(), None);
                        self.runtime.agent().set_thinking_level(String::new());
                        let untrusted_mcp_cfg = if !trusted {
                            preloaded_mcp.as_ref()
                        } else {
                            preloaded_untrusted_mcp.as_ref()
                        };
                        if let (Some(manager), Some(loaded)) =
                            (self.mcp.as_ref(), untrusted_mcp_cfg)
                        {
                            let _ = manager.apply(loaded.clone(), mcp::Restart::Changed);
                            self.sync_mcp();
                        }
                    }
                    post_drop_recovery_pause = Some(format!(
                        "Recovery required: {msg}; disk project trust remains `{disk_trusted_now}` so live runtime stayed synchronized with disk trust and paused autonomous progression."
                    ));
                }
                if allow_restore_live_prev {
                    if let Err(rb_err) = self.advisor.reload_store(prev_advisor_store.clone()) {
                        if !prev_trusted {
                            // R45A-2-01: When rolling back a failed `/trust on` from an initially
                            // untrusted runtime and `advisor-store-edit.lock` is inaccessible,
                            // unconditionally enforce the pre-existing untrusted advisor store in
                            // memory so trusted project advisor overrides NEVER survive!
                            self.advisor.force_untrusted_store_without_file_lock(
                                prev_advisor_store.clone(),
                            );
                        }
                        msg.push_str(&format!(
                            "; WARNING: advisor trust rollback ALSO failed ({rb_err})"
                        ));
                    }
                    if let Some(snap) = auto_rb
                        && let Err(rb_err) = self.auto.restore_trust_rollback_snapshot(snap)
                    {
                        if !prev_trusted {
                            self.auto.force_untrusted_in_memory_safe_mode(&format!(
                                "auto trust rollback failed ({rb_err})"
                            ));
                        }
                        msg.push_str(&format!(
                            "; WARNING: auto trust rollback ALSO failed ({rb_err})"
                        ));
                    }
                    *lock_resources(&self.resources) = prev_resources.clone();
                    if restore_exec {
                        self.runtime
                            .agent()
                            .set_model_and_auth(prev_exec_model.clone(), prev_exec_auth);
                        self.runtime
                            .agent()
                            .set_thinking_level(prev_exec_thinking.clone());
                    }
                    // R31-P1-01 + R33-P0-02: Restore complete live Advisor snapshot (including cooldowns!)
                    // under `trust_op_lock`, then DROP `trust_op_lock` BEFORE refreshing catalog target
                    // statuses so Catalog callbacks NEVER execute while `trust_op_lock` is held!
                    self.advisor
                        .restore_full_override_state_without_prompt(prev_adv_override);
                }
                drop(trust_guard);
                deferred_events.discard();
                deferred_adv_prompt.flush();
                self.advisor.refresh_target_statuses_unlocked();
                self.advisor.publish_composed_prompt();
                if let Some(pause_reason) = post_drop_recovery_pause {
                    self.auto.install_transition_recovery_pause(pause_reason);
                }
                RuntimeError::Resource(msg)
            };

        // 1. Reload Advisor runtime (Rank 2) FIRST — route errors through unified `rollback_all`
        //    so peer revocation is STILL reconciled unconditionally even when advisor reload fails
        //    (`R43A-2-02`)!
        if let Err(error) = self.advisor.reload_store(new_advisor_store) {
            drop(trust_lifecycle_guard);
            return Err(rollback_all(
                format!("reload advisor trust: {error}"),
                None,
                None,
                false,
                trust_op_guard,
                deferred_agent_events,
                deferred_advisor_prompt,
            ));
        }
        // 2. Reload Auto runtime (Rank 1 -> Rank 3) — defer revocation `state.json` persistence
        //    until Step 4 (after `trusted-projects.json` publishes in Step 3) so a Step-3
        //    pre-publish failure NEVER leaves a mutated `state.json` on disk!
        let auto_rollback = match self
            .auto
            .reload_trust_with_rollback_snapshot_deferred_persist(trusted)
        {
            Ok(snap) => snap,
            Err(error) => {
                drop(trust_lifecycle_guard);
                return Err(rollback_all(
                    format!("reload auto trust: {error}"),
                    None,
                    None,
                    false,
                    trust_op_guard,
                    deferred_agent_events,
                    deferred_advisor_prompt,
                ));
            }
        };
        // 3. Persist trust boundary — R38-P0-09: distinguish pre-publish failures (disk unchanged;
        //    rollback safe) from post-rename Unix parent-directory sync failures (rename ALREADY
        //    visibly published the trust decision on disk!).
        //    - Failed GRANT after publish: immediately revert disk back to `prev_trusted` (`false`)
        //      BEFORE rolling back live runtime so restart NEVER observes an effective grant that
        //      was reported failed!
        //    - Failed REVOCATION after publish: disk ALREADY records revocation (`false`), so NEVER
        //      roll live runtime back to trusted resources; complete live revocation, bump
        //      generation, and surface an explicit durability warning notice!
        let mut trust_dir_sync_warning: Option<String> = None;
        let mut grant_published_revert_failed_reason: Option<String> = None;
        let trust_publish_report = match config::apply_trust_key_in_checked(
            &trust_list,
            &bound_trust_key,
            trusted,
            prev_trusted,
        ) {
            Ok(report) => {
                match &report.outcome {
                    config::TrustPublishOutcome::Clean => {}
                    config::TrustPublishOutcome::RevocationDirSyncWarning(warn) => {
                        trust_dir_sync_warning = Some(warn.clone());
                    }
                    config::TrustPublishOutcome::GrantPublishedRevertFailed {
                        dir_err,
                        revert_err,
                    } => {
                        let warn = format!(
                            "Recovery required: project trust grant published on disk (parent directory durability sync failed: {dir_err}) AND compensating revert failed ({revert_err}); synchronizing live runtime with on-disk trust state and pausing autonomous progression — run `/trust off` once filesystem recovers if undesired."
                        );
                        trust_dir_sync_warning = Some(warn.clone());
                        grant_published_revert_failed_reason = Some(warn);
                    }
                }
                report
            }
            Err(err_msg) => {
                drop(trust_lifecycle_guard);
                return Err(rollback_all(
                    err_msg,
                    None,
                    Some(auto_rollback),
                    false,
                    trust_op_guard,
                    deferred_agent_events,
                    deferred_advisor_prompt,
                ));
            }
        };
        self.auto.mark_trust_file_authoritative();
        {
            let mut paths = lock_value(&self.resource_paths);
            paths.trust_project = trusted;
        }
        let discovered_paths = self.resource_paths();
        let resources = match resources::discover(&discovered_paths)
            .map_err(|error| RuntimeError::Resource(error.to_string()))
        {
            Ok(res) => res,
            Err(error) => {
                drop(trust_lifecycle_guard);
                return Err(rollback_all(
                    format!("reload resources after trust change: {error}"),
                    Some(trust_publish_report),
                    Some(auto_rollback),
                    false,
                    trust_op_guard,
                    deferred_agent_events,
                    deferred_advisor_prompt,
                ));
            }
        };
        // R28-P1-06 + R29-P0-04 + R30-P0-04 + R30-P1-01 + R33-P0-02: On trust revocation, reconcile
        // live executor and advisor bindings against newly permitted global-only settings using our
        // pre-lock `snap_catalog` and ALREADY-HELD `trust_lifecycle_guard` (zero live Catalog
        // callbacks while `trust_op_lock` is held!). On error, atomically restore every exact
        // in-memory snapshot!
        if !trusted {
            let persist_pending_revocation_state = auto_rollback.deferred_revocation_state_persist;
            if let Err(error) = self
                .auto
                .reconcile_live_bindings_after_trust_revocation_with_guard_and_catalog(
                    &snap_catalog,
                    &self.runtime,
                    &self.advisor,
                    trust_lifecycle_guard,
                    persist_pending_revocation_state,
                )
            {
                return Err(rollback_all(
                    format!("reconcile live bindings after trust revocation: {error}"),
                    Some(trust_publish_report),
                    Some(auto_rollback),
                    true,
                    trust_op_guard,
                    deferred_agent_events,
                    deferred_advisor_prompt,
                ));
            }
        } else {
            drop(trust_lifecycle_guard);
        }
        let my_trust_gen = self
            .trust_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        // Publish discovered resources & prompt strictly AFTER releasing `trust_lifecycle_guard`,
        // while STILL holding `trust_op_guard` and checking `trust_generation` so a concurrent
        // revocation can NEVER be overwritten by an older grant!
        let explicit = lock_value(&self.explicit_system_prompt).clone();
        let tool_names = self
            .runtime
            .agent()
            .state()
            .tools
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        let system_prompt = resources.build_system_prompt(
            &explicit,
            &discovered_paths.workspace,
            tool_names.iter(),
        );
        if self
            .trust_generation
            .load(std::sync::atomic::Ordering::Acquire)
            == my_trust_gen
        {
            self.advisor
                .set_project_instructions(project_instructions(&resources));
            let _ = self.apply_resource_system_prompt(system_prompt);
            *lock_resources(&self.resources) = resources.clone();
            self.sync_advisor_without_catalog_refresh();
            // A project's `.mcp.json` is read only while it is trusted: its
            // servers start now, or end. Uses `preloaded_mcp` expanded strictly before acquiring
            // `trust_op_lock` so zero live Catalog callbacks execute under `trust_op_lock`.
            if let (Some(manager), Some(loaded)) = (self.mcp.as_ref(), preloaded_mcp) {
                let _ = manager.apply(loaded, mcp::Restart::Changed);
                self.sync_mcp();
            }
        }
        // R33-P0-02 + R34-P0-08B + R35-P0-04: Release `trust_op_guard` BEFORE flushing deferred
        // Agent event listeners, Advisor prompt appliers, or Catalog target refresh callbacks!
        deferred_agent_events.commit();
        drop(trust_op_guard);
        deferred_agent_events.flush();
        deferred_advisor_prompt.flush();
        self.advisor.refresh_target();
        if let Some(reason) = grant_published_revert_failed_reason {
            self.auto.install_transition_recovery_pause(reason);
        }
        if let Some(warn) = trust_dir_sync_warning {
            self.runtime.notice_sender().push("Trust", warn);
        }
        Ok(resources)
    }

    /// Applies a complete resource-derived prompt while keeping active Ralph
    /// and Planner layers composed in their Go-compatible order.
    ///
    /// The advisor's layer sits directly on the resource prompt, beneath
    /// both: the advisor composes it and hands the result to the applier
    /// built by [`advisor_prompt_applier`], which does the layering above.
    fn apply_resource_system_prompt(&self, prompt: String) -> Result<()> {
        self.advisor.set_base_prompt(prompt);
        Ok(())
    }

    /// Toggles planning mode and reapplies any active Ralph suffix afterward.
    pub fn toggle_planner(&self) -> Result<plannotator::Phase> {
        let planner = self.planner.as_ref().ok_or_else(|| {
            RuntimeError::Session(
                "Planner is unavailable in this session. Reopen chat with planner support enabled."
                    .to_owned(),
            )
        })?;
        let phase = planner.toggle();
        self.sync_extensions()?;
        Ok(phase)
    }
}

#[derive(Debug)]
pub enum RuntimeError {
    Usage(String),
    Catalog(String),
    Resource(String),
    Session(String),
    Io(std::io::Error),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message)
            | Self::Catalog(message)
            | Self::Resource(message)
            | Self::Session(message) => formatter.write_str(message),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for RuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Usage(_) | Self::Catalog(_) | Self::Resource(_) | Self::Session(_) => None,
        }
    }
}

impl From<std::io::Error> for RuntimeError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

pub type Result<T> = std::result::Result<T, RuntimeError>;

/// Parses `goshcoder run [flags] <prompt>`.
///
/// Like Go's `flag` package, parsing stops at the first non-flag argument.
/// That keeps prompt text that happens to begin with a dash intact.
pub fn parse_run(arguments: &[String]) -> Result<Invocation> {
    let mut config = SessionConfig {
        // A script did not ask for a second model's bill: `run` uses the
        // advisor only where the settings say non-interactive use is wanted.
        advisor: AdvisorUse::NonInteractive,
        ..SessionConfig::default()
    };
    let positionals = parse_session_flags(arguments, &mut config)?;
    validate_session_config(&config)?;

    if config.resume {
        return Err(RuntimeError::Usage(
            "-resume needs an interactive session; use `goshcoder chat -resume`, or -session <id> with run"
                .to_owned(),
        ));
    }

    let prompt = positionals.join(" ").trim().to_owned();
    if prompt.is_empty() {
        return Err(RuntimeError::Usage("a prompt is required".to_owned()));
    }

    // One-shot commands are commonly used from scripts. Persist only when the
    // caller explicitly selected or named a session.
    if !config.continue_session && config.session_ref.is_none() && config.session_name.is_none() {
        config.no_session = true;
    }

    Ok(Invocation {
        kind: InvocationKind::Run,
        config,
        prompt: Some(prompt),
    })
}

/// Parses `goshcoder chat [flags]` and its implicit no-subcommand form.
pub fn parse_chat(arguments: &[String]) -> Result<Invocation> {
    let mut config = SessionConfig {
        enable_tools: true,
        enable_ralph: true,
        load_planner: true,
        fullscreen: true,
        advisor: AdvisorUse::Settings,
        ..SessionConfig::default()
    };
    let positionals = parse_session_flags(arguments, &mut config)?;
    if !config.enable_tools && !config.ralph_from_flag {
        config.enable_ralph = false;
    }
    validate_session_config(&config)?;
    if !positionals.is_empty() {
        return Err(RuntimeError::Usage(format!(
            "unexpected chat argument {}; use a quoted prompt with `goshcoder run`",
            positionals[0]
        )));
    }
    Ok(Invocation {
        kind: InvocationKind::Chat,
        config,
        prompt: None,
    })
}

/// Validates combinations that otherwise silently change persistence policy.
pub fn validate_session_config(config: &SessionConfig) -> Result<()> {
    if config.no_session {
        if config.continue_session {
            return Err(RuntimeError::Usage(
                "-no-session and -continue ask for opposite things; drop one".to_owned(),
            ));
        }
        if config.resume {
            return Err(RuntimeError::Usage(
                "-no-session and -resume ask for opposite things; drop one".to_owned(),
            ));
        }
        if config.session_ref.is_some() {
            return Err(RuntimeError::Usage(
                "-no-session and -session ask for opposite things; drop one".to_owned(),
            ));
        }
        if config.session_name.is_some() {
            return Err(RuntimeError::Usage(
                "-name has nothing to name when -no-session is given".to_owned(),
            ));
        }
    }
    if config.continue_session && config.session_ref.is_some() {
        return Err(RuntimeError::Usage(
            "-continue and -session both choose a session; use one".to_owned(),
        ));
    }
    if config.resume && config.session_ref.is_some() {
        return Err(RuntimeError::Usage(
            "-resume and -session both choose a session; use one".to_owned(),
        ));
    }
    if config.resume && config.continue_session {
        return Err(RuntimeError::Usage(
            "-resume and -continue both choose a session; use one".to_owned(),
        ));
    }
    if !thinking_level_names().contains(&config.thinking.as_str()) {
        return Err(RuntimeError::Usage(format!(
            "unknown -thinking level {:?}; use one of: {}",
            config.thinking,
            thinking_level_names().join(", ")
        )));
    }
    if config.agent_permissions == crate::agents::Permissions::Full
        && config.tools_from_flag
        && !config.enable_tools
    {
        return Err(RuntimeError::Usage(
            "-yolo (full permissions) lets a coding agent do anything, and -tools=false keeps it to reading and answering; drop one".to_owned(),
        ));
    }
    Ok(())
}

/// Converts persisted-session switches into the lifecycle module's selection.
///
/// `-resume` is intentionally excluded: it needs an interactive picker before
/// a session can be opened.
pub fn session_selection(config: &SessionConfig) -> Result<SessionSelection> {
    if config.resume {
        return Err(RuntimeError::Usage(
            "-resume requires an interactive session picker".to_owned(),
        ));
    }
    if config.no_session {
        return Ok(SessionSelection::NoSession);
    }
    if config.continue_session {
        return Ok(SessionSelection::Continue);
    }
    if let Some(reference) = &config.session_ref {
        return Ok(SessionSelection::Session(reference.clone()));
    }
    Ok(SessionSelection::New)
}

/// Resolves the remembered/default chat model using the same preference order
/// as the previous implementation, for a session that must have a model: a
/// run nobody is watching start.
///
/// Such a run does not go ahead on some other provider when its default
/// model is out of reach because GoshCoder no longer signs in to the plan it
/// ran on ([`passed_over_default_model`]): that would spend from an API key
/// in place of the plan the user had chosen before anyone could read why. It
/// is refused with the reason, and `-m` names the model to use instead.
pub fn default_chat_model_reference(
    catalog: &Catalog,
    environment_model: Option<&str>,
    remembered_model: &str,
) -> Result<String> {
    if let Some((reference, why)) =
        passed_over_default_model(catalog, environment_model, remembered_model)
    {
        return Err(RuntimeError::Catalog(format!(
            "{reference}, the default model, cannot be used. {why} To run on another model, pass -m provider/model."
        )));
    }
    optional_default_chat_model_reference(catalog, environment_model, remembered_model)?.ok_or_else(
        || {
            RuntimeError::Catalog(
                "no authenticated model is available; run `goshcoder auth set <provider>` or set a provider API-key environment variable, then pass -m provider/model"
                    .to_owned(),
            )
        },
    )
}

/// The default model (`GOSHCODER_MODEL`, then the remembered one) when it is
/// passed over because GoshCoder no longer signs in to the plan it ran on,
/// with the explanation: its provider's credential belongs to a sign-in that
/// is gone ([`Catalog::retired_login`]), or the provider itself is
/// ([`crate::catalog::removed_provider`]). An interactive session then opens
/// on another provider's model or on none, which must not happen without a
/// word: it may change who is billed.
pub fn passed_over_default_model(
    catalog: &Catalog,
    environment_model: Option<&str>,
    remembered_model: &str,
) -> Option<(String, String)> {
    use crate::catalog::CatalogError;
    for reference in [environment_model.unwrap_or_default(), remembered_model] {
        let reference = reference.trim();
        if reference.is_empty() {
            continue;
        }
        match catalog.resolve_model(reference) {
            // This is the model the session starts on.
            Ok(_) => return None,
            Err(
                CatalogError::RetiredLogin { message, .. }
                | CatalogError::UnknownModel {
                    removed: Some(message),
                    ..
                },
            ) => {
                return Some((reference.to_owned(), message));
            }
            Err(_) => {}
        }
    }
    None
}

/// What a session starts on once its default model is passed over
/// ([`passed_over_default_model`]), and how that is paid for. It is said in
/// the same notice: the default ran on a plan, and what takes its place is
/// often an API key billed per use, which nobody chose for this session.
fn started_instead(catalog: &Catalog, started: Option<&str>) -> String {
    let Some(reference) = started.map(str::trim).filter(|started| !started.is_empty()) else {
        return "This session starts with no model selected.".to_owned();
    };
    let provider = reference
        .split_once('/')
        .map_or(reference, |(provider, _)| provider);
    let overview = catalog.auth_overview(provider);
    match overview.active {
        Some(mechanism) => format!(
            "This session starts on {reference} instead, which uses: {}. `/model` chooses another.",
            crate::advisor::billing(provider, mechanism, &overview.environment).label
        ),
        None => format!("This session starts on {reference} instead. `/model` chooses another."),
    }
}

/// [`default_chat_model_reference`] that reports an unconfigured setup as
/// `Ok(None)` instead of an error, so an interactive frontend can tell "nothing
/// is authenticated yet" apart from a catalog failure.
pub fn optional_default_chat_model_reference(
    catalog: &Catalog,
    environment_model: Option<&str>,
    remembered_model: &str,
) -> Result<Option<String>> {
    // Validated like the remembered model: a stale value in a shell profile
    // must not stop chat from opening. The session reports the skipped value
    // (see `ignored_environment_model`).
    if let Some(model) = environment_model
        .map(str::trim)
        .filter(|model| !model.is_empty() && catalog.resolve_model(model).is_ok())
    {
        return Ok(Some(model.to_owned()));
    }

    let remembered = remembered_model.trim();
    if !remembered.is_empty() && catalog.resolve_model(remembered).is_ok() {
        return Ok(Some(remembered.to_owned()));
    }

    let configured = catalog
        .configured_provider_ids()
        .map_err(|error| RuntimeError::Catalog(error.to_string()))?;
    Ok(preferred_model_reference(catalog, &configured))
}

/// The kind of a startup notice about a credential.
const LOGIN_NOTICE_KIND: &str = "Login";

/// The model a provider starts on right after it is authenticated, for the
/// providers where the choice is obvious. Order is priority when several are
/// configured. A provider missing here opens the model picker instead of
/// guessing, because "the last model in the list" is an audio model for
/// Mistral and a router for Fireworks. A test checks every entry against the
/// catalog so a regeneration cannot leave a stale id behind.
pub const CURATED_MODELS: &[(&str, &str)] = &[
    // pi's `defaultModelPerProvider` (coding-agent/src/core/model-resolver.ts)
    // as of pi 1.8.0, for every provider both carry. Where the provider has
    // since deprecated or scheduled the shutdown of pi's pick, the
    // 2026-12-08 catalog check replaced it
    // (google, zai, moonshotai, minimax, mistral; sources in
    // data/catalog_sources.md). A provider may have several rows: the first
    // one its listing offers wins.
    ("anthropic", "claude-opus-5-5"),
    ("kimi-coding", "kimi-for-coding"),
    ("openai", "gpt-6.2-sol"),
    ("azure-openai-responses", "gpt-6.2-sol"),
    ("deepseek", "deepseek-v4-pro"),
    ("xai", "grok-4.7"),
    ("meta", "muse-spark-1.3"),
    ("google", "gemini-4-carbon"),
    ("google-vertex", "gemini-4-argon"),
    ("zai", "glm-5.4"),
    ("zai-coding-cn", "glm-5.4"),
    ("moonshotai", "kimi-k3.1-pro"),
    ("moonshotai-cn", "kimi-k3.1-pro"),
    ("minimax", "MiniMax-M4"),
    ("minimax-cn", "MiniMax-M4"),
    ("mistral", "mistral-large-latest"),
    ("xiaomi", "mimo-v2.6-pro"),
    ("opencode", "kimi-k3.1-pro"),
    ("opencode-go", "kimi-k3.1-pro"),
    ("amazon-bedrock", "us.anthropic.claude-opus-5-5"),
    ("cloudflare-ai-gateway", "workers-ai/@cf/zai-org/glm-5.3"),
    ("cloudflare-workers-ai", "@cf/zai-org/glm-5.3"),
];

/// The curated model for the first configured provider that has one.
pub fn curated_model_reference(catalog: &Catalog, configured: &[String]) -> Option<String> {
    CURATED_MODELS
        .iter()
        .find(|(provider, model)| {
            // Listed, not merely known: a gateway route may serve only some
            // of a provider's models.
            configured.iter().any(|configured| configured == provider)
                && catalog
                    .provider(provider)
                    .is_some_and(|listed| listed.model(model).is_some())
        })
        .map(|(provider, model)| format!("{provider}/{model}"))
}

/// The model a session starts on when nothing was remembered: the curated
/// defaults first, then a gateway's own router, then the last model the first
/// configured provider lists.
pub fn preferred_model_reference(catalog: &Catalog, configured: &[String]) -> Option<String> {
    if let Some(reference) = curated_model_reference(catalog, configured) {
        return Some(reference);
    }
    for provider_id in configured {
        let Some(provider) = catalog.provider(provider_id) else {
            continue;
        };
        let models = provider.models();
        // OmniRoute's `auto` alias is the gateway choosing for you; the last
        // synced model is whatever its upstream happened to sort last.
        let router = GATEWAY_ROUTERS
            .iter()
            .find(|(gateway, _)| gateway == provider_id)
            .and_then(|(_, router)| models.iter().find(|model| model.id == *router));
        if let Some(model) = router.or_else(|| models.last()) {
            return Some(format!("{provider_id}/{}", model.id));
        }
    }
    None
}

/// Gateways whose catalog is synced at runtime (so they cannot be curated)
/// but which carry a routing alias that is the sensible first model.
const GATEWAY_ROUTERS: &[(&str, &str)] = &[("omni", "auto")];

/// The model an interactive session runs on before any provider is
/// authenticated. Its empty provider and id keep it out of the session log
/// (initial settings skip an empty model) and let the frontend hold prompts
/// back until `/login` and `/model` have chosen a real one.
pub fn unselected_model() -> llm::Model {
    llm::Model {
        name: "no model selected".to_owned(),
        ..llm::Model::default()
    }
}

/// Whether `model` is a real catalog model rather than [`unselected_model`].
pub fn model_is_selected(model: &llm::Model) -> bool {
    !model.provider.is_empty() && !model.id.is_empty()
}

/// Reads process-level default-model sources. It is split from
/// [`default_chat_model_reference`] so tests and embedded frontends can supply
/// explicit values without modifying global environment state.
pub fn process_default_chat_model_reference(catalog: &Catalog) -> Result<String> {
    let environment_model = env::var("GOSHCODER_MODEL").ok();
    default_chat_model_reference(
        catalog,
        environment_model.as_deref(),
        &config::read_default_model(),
    )
}

/// What a session says at startup about the workspace's own instructions:
/// the ones an untrusted workspace was refused, and a workspace `SYSTEM.md`
/// that replaced the whole system prompt (which `/resources` alone would
/// otherwise be the only place to learn).
pub fn project_resource_notices(
    paths: &ResourcePaths,
    resources: &ResourceSet,
) -> Vec<(&'static str, String)> {
    let mut notices = Vec::new();
    let relative = |path: &Path| {
        path.strip_prefix(&paths.workspace).map_or_else(
            |_| path.display().to_string(),
            |path| path.display().to_string(),
        )
    };
    if !resources.untrusted.is_empty() {
        let listed = resources
            .untrusted
            .iter()
            .map(|path| format!("  {}", relative(path)))
            .collect::<Vec<_>>()
            .join("\n");
        let servers = resources
            .untrusted
            .iter()
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name == mcp_config::PROJECT_FILE)
            })
            .count();
        let what = match (servers, resources.untrusted.len() - servers) {
            (0, _) => "instructions",
            (_, 0) => "MCP servers",
            _ => "instructions and MCP servers",
        };
        notices.push((
            "Project",
            format!(
                "This workspace has its own {what}, which are not loaded until you trust it:\n{listed}\nCheck them, then /trust to load them (remembered for {}).",
                paths.project_root().display()
            ),
        ));
    }
    if let Some(source) = resources
        .custom_system_source
        .as_deref()
        .filter(|source| source.starts_with(&paths.workspace))
    {
        notices.push((
            "Project",
            format!(
                "{} replaces GoshCoder's whole system prompt in this workspace.",
                relative(source)
            ),
        ));
    }
    notices
}

/// The `GOSHCODER_MODEL` value a session skipped because it does not name an
/// available model, when `-m` did not override it anyway.
pub fn ignored_environment_model(
    catalog: &Catalog,
    config: &SessionConfig,
    environment_model: Option<&str>,
) -> Option<String> {
    let model = environment_model
        .map(str::trim)
        .filter(|model| !model.is_empty())?;
    (config.model_ref.trim().is_empty() && catalog.resolve_model(model).is_err())
        .then(|| model.to_owned())
}

/// Returns independently owned catalog model records for session restoration.
pub fn available_models(catalog: &Catalog) -> Vec<llm::Model> {
    catalog
        .providers()
        .into_iter()
        .flat_map(|provider| provider.models())
        .collect()
}

/// The model a session starts on: the one named, else the default.
fn starting_model_reference(catalog: &Catalog, config: &SessionConfig) -> Result<Option<String>> {
    if !config.model_ref.trim().is_empty() {
        Ok(Some(config.model_ref.clone()))
    } else if config.allow_unselected_model {
        let environment_model = env::var("GOSHCODER_MODEL").ok();
        optional_default_chat_model_reference(
            catalog,
            environment_model.as_deref(),
            &config::read_default_model(),
        )
    } else {
        Ok(Some(process_default_chat_model_reference(catalog)?))
    }
}

/// Whether the session starts on a coding agent GoshCoder runs.
fn starts_on_a_driven_agent(catalog: &Catalog, config: &SessionConfig) -> bool {
    starting_model_reference(catalog, config)
        .ok()
        .flatten()
        .and_then(|reference| {
            let (provider, model) = reference.split_once('/')?;
            catalog.model(provider, model)
        })
        .is_some_and(|model| crate::agents::is_agent_api(&model.api))
}

/// Resolves a model reference and turns it into an agent session option set.
///
/// Authentication is deliberately owned by the supplied responder: this
/// function never stores or logs the secret-bearing catalog `Auth`.
pub fn session_options(
    catalog: &Catalog,
    config: &SessionConfig,
    cwd: PathBuf,
    system_prompt: String,
    tools: Vec<agent::Tool>,
    responder: Option<agent::AssistantResponder>,
) -> Result<SessionOptions> {
    let model_ref = starting_model_reference(catalog, config)?;
    let model = match model_ref {
        Some(model_ref) => {
            let resolved = catalog
                .resolve_model(&model_ref)
                .map_err(|error| RuntimeError::Catalog(error.to_string()))?;
            resolved.into_parts().0
        }
        None => unselected_model(),
    };
    let thinking_level = stream::clamp_thinking_level(&model, &config.thinking);

    Ok(SessionOptions {
        cwd,
        sessions_dir: config.sessions_dir.clone(),
        selection: session_selection(config)?,
        read_only: config.read_only,
        name: config.session_name.clone(),
        system_prompt,
        model,
        model_is_explicit: config.model_from_flag,
        available_models: available_models(catalog),
        model_resolver: None,
        thinking_level,
        tools,
        responder,
        steering_mode: agent::QueueMode::OneAtATime,
        follow_up_mode: agent::QueueMode::OneAtATime,
        tool_execution: agent::ToolExecutionMode::Parallel,
        on_notice: config.live_notices.then(|| {
            Arc::new(|notice: crate::session::SessionNotice| {
                // "retry 1 of 3 in 2s: …" already says what it is.
                if notice.text.starts_with(&notice.kind) {
                    eprintln!("{}", notice.text);
                } else {
                    eprintln!("{}: {}", notice.kind, notice.text);
                }
            }) as crate::session::SessionNoticeCallback
        }),
    })
}

/// Builds a session with a resource-derived prompt and confined workspace
/// tools. Extra tools (Ralph, planner, web search, MCP proxies) are supplied by
/// their integration modules and stay live for the returned session's lifetime.
pub fn prepare_session(
    catalog: &Catalog,
    config: SessionConfig,
    responder: Option<agent::AssistantResponder>,
    extra_tools: Vec<agent::Tool>,
) -> Result<PreparedSession> {
    prepare_session_with_advisor(catalog, config, responder, extra_tools, None)
}

/// [`prepare_session`] with the advisor's settings supplied instead of read
/// from the agent directory and the project: for embedding, and for tests
/// that must not depend on the files of whoever runs them.
pub fn prepare_session_with_advisor(
    catalog: &Catalog,
    config: SessionConfig,
    responder: Option<agent::AssistantResponder>,
    extra_tools: Vec<agent::Tool>,
    advisor_store: Option<advisor::Store>,
) -> Result<PreparedSession> {
    let mut config = config;
    // Nothing said for this session: what the user saved in the interface
    // for every session applies. It is their own setting, in their agent
    // directory; a project has no say in it.
    let mut saved_full = false;
    if !config.permissions_from_flag
        && crate::agents::saved_permissions(&config::agent_settings_path())
            == crate::agents::Permissions::Full
    {
        config.agent_permissions = crate::agents::Permissions::Full;
        saved_full = true;
    }
    // Full permissions are for an agent that acts. A run that asked for
    // them on its command line and said nothing of tools (`goshcoder run
    // -yolo`, where tools are off unless asked for) gets tools: without
    // them the agent would only be consulted, read-only, which is the
    // opposite of the request. A saved setting does not do this: a run
    // that asks a question still only asks.
    if config.agent_permissions == crate::agents::Permissions::Full
        && config.permissions_from_flag
        && !config.enable_tools
        && !config.tools_from_flag
        && starts_on_a_driven_agent(catalog, &config)
    {
        config.enable_tools = true;
    }
    let cwd = absolute_workdir(&config.workdir)?;
    let agent_dir = config.agent_dir.clone().unwrap_or_else(config::agent_dir);
    let mut resource_paths = ResourcePaths::new(&cwd, agent_dir.clone())
        .map_err(|error| RuntimeError::Resource(error.to_string()))?;
    let trust_list = config::trusted_projects_path_in(&agent_dir);
    resource_paths.trust_project =
        config::is_project_trusted_in(&trust_list, &resource_paths.project_root());
    let resources = resources::discover(&resource_paths)
        .map_err(|error| RuntimeError::Resource(error.to_string()))?;

    let needs_workspace = config.enable_tools || config.enable_planner || config.load_planner;
    let workspace = needs_workspace
        .then(|| Workspace::new(&cwd))
        .transpose()
        .map_err(|error| RuntimeError::Resource(error.to_string()))?;

    let mut tools = workspace
        .as_ref()
        .filter(|_| config.enable_tools)
        .map(Workspace::all)
        .unwrap_or_default();
    let mut startup_notices = Vec::new();
    startup_notices.extend(project_resource_notices(&resource_paths, &resources));
    // Said at the start of every session it applies to, so that a setting
    // saved long ago is never a surprise.
    if saved_full && config.enable_tools {
        startup_notices.push((
            "Agents",
            "full permissions are on, as you saved them: a coding agent GoshCoder runs is allowed everything and asks nothing. `/permissions` changes that.".to_owned(),
        ));
    }
    if let Some(model) = ignored_environment_model(
        catalog,
        &config,
        env::var("GOSHCODER_MODEL").ok().as_deref(),
    ) {
        startup_notices.push((
            "Model",
            format!(
                "GOSHCODER_MODEL={model} is not an available model (unknown, or its provider has no credentials); using the default instead."
            ),
        ));
    }
    if config.model_ref.trim().is_empty()
        && let Some((reference, why)) = passed_over_default_model(
            catalog,
            env::var("GOSHCODER_MODEL").ok().as_deref(),
            &config::read_default_model(),
        )
    {
        let started = starting_model_reference(catalog, &config).ok().flatten();
        startup_notices.push((
            LOGIN_NOTICE_KIND,
            format!(
                "{reference}, the default model, is not what this session starts on. {why} {}",
                started_instead(catalog, started.as_deref())
            ),
        ));
    }
    let mut desktop = None;
    if config.enable_tools {
        tools.push(native_web_search_tool(catalog)?);
        if let Some((tool, session)) = desktop_mcp_tool(catalog, config.quiet, &mut startup_notices)
        {
            tools.push(tool);
            desktop = Some(session);
        }
    }
    tools.extend(extra_tools);

    // The advisor is built before the session is opened: the tools the
    // policy gates are wrapped where they enter the session, and the first
    // system prompt already carries the advisor's instructions.
    let advisor_store = advisor_store.unwrap_or_else(|| {
        advisor::Store::load(
            &agent_dir,
            Some(&resource_paths.project_root()),
            resource_paths.trust_project,
        )
    });
    for warning in &advisor_store.warnings {
        startup_notices.push((advisor_runtime::NOTICE_KIND, warning.clone()));
    }
    let mut advisor = AdvisorRuntime::new(advisor_runtime::Setup {
        catalog: catalog.clone(),
        store: advisor_store,
        usage: config.advisor,
        cwd: cwd.clone(),
        workspace: workspace.clone().filter(|_| config.enable_tools),
    });
    advisor.set_project_instructions(project_instructions(&resources));
    if config.advisor == AdvisorUse::On && !advisor.wants_tool() {
        let overview = advisor.overview();
        startup_notices.push((
            advisor_runtime::NOTICE_KIND,
            if overview.settings.target().is_configured() {
                "-advisor was given, but the saved policy is Disabled, so the primary model will not consult; change it with /advisor policy.".to_owned()
            } else {
                "-advisor was given, but no advisor model is selected yet; choose one with /advisor.".to_owned()
            },
        ));
    }
    let tools = tools
        .into_iter()
        .map(|tool| advisor.gate(tool))
        .collect::<Vec<_>>();

    let tool_names = tools.iter().map(|tool| tool.name.as_str());
    let system_prompt =
        advisor.compose(&resources.build_system_prompt(&config.system_prompt, &cwd, tool_names));
    let options = session_options(
        catalog,
        &config,
        cwd.clone(),
        system_prompt.clone(),
        tools,
        responder,
    )?;
    let runtime =
        SessionRuntime::open(options).map_err(|error| RuntimeError::Session(error.to_string()))?;
    // A session resumed on a model whose provider's credential is a sign-in
    // GoshCoder no longer performs opens, and says why it cannot answer.
    let started_on = runtime.agent().state().model;
    if let Some(retired) = catalog.retired_login(&started_on.provider)
        && !startup_notices
            .iter()
            .any(|(_, text)| text.contains(&retired))
    {
        startup_notices.push((
            LOGIN_NOTICE_KIND,
            format!(
                "{}/{}, the model of this session, cannot be used. {retired}",
                started_on.provider, started_on.id
            ),
        ));
    }
    for (kind, text) in startup_notices {
        runtime.notice_sender().push(kind, text);
    }
    advisor.attach(&runtime);
    // A coding agent GoshCoder drives makes its own tool calls; the agent
    // loop hands the waiting for them back to the bridge.
    {
        let environment = catalog.clone();
        let bridge = crate::agents::install_default(Arc::new(move |name: &str| {
            environment.environment_value(name)
        }));
        bridge.set_workspace(Some(cwd.clone()));
        bridge.set_permissions(config.agent_permissions);
        // An agent that a variable sends to a paid key says so in its
        // first reply, not only where it is chosen.
        let billed = catalog.clone();
        bridge.set_billing_note(Some(Arc::new(move |provider: &str| {
            let overview = billed.auth_overview(provider);
            (overview.active == Some(crate::catalog::AuthMechanism::Environment)).then(|| {
                let name = billed
                    .provider(provider)
                    .map_or_else(|| provider.to_owned(), |provider| provider.name);
                let several = overview.environment.len() > 1;
                format!(
                    "This work is paid by: {}. {name} uses that instead of the account it is signed in to because {} set; unset {} and start GoshCoder again to use the account.",
                    crate::advisor::billing(
                        provider,
                        crate::catalog::AuthMechanism::Environment,
                        &overview.environment
                    )
                    .label,
                    if several {
                        format!("{} are", overview.environment.join(" and "))
                    } else {
                        format!("{} is", overview.environment.join(""))
                    },
                    if several { "them" } else { "it" },
                )
            })
        })));
        runtime.agent().set_external_tools(bridge.external_tools());
    }
    let btw = btw_runtime::Runtime::with_catalog(
        runtime.agent().responder(),
        catalog.clone(),
        btw_options(&runtime),
    );
    let ralph_store = config
        .enable_ralph
        .then(|| ralph::Store::for_session(&cwd, runtime.agent().session_id_source()));
    if let Some(store) = ralph_store.as_ref() {
        let queue: ralph::SharedQueue = Arc::new(runtime.agent().weak_follow_up_queue());
        let mut runtime_tools = runtime.agent().state().tools;
        runtime_tools.extend(
            store
                .tools(Some(queue))
                .into_iter()
                .map(|tool| advisor.gate(tool)),
        );
        runtime.agent().set_tools(runtime_tools);
    }
    let planner = if config.load_planner || config.enable_planner {
        let workspace = workspace.as_ref().expect(
            "planner configuration always creates a workspace before session initialization",
        );
        let agent_state = runtime.agent().state();
        Some(
            planner_runtime::PlannerRuntime::attach(
                &runtime,
                workspace.clone(),
                agent_state.tools,
                agent_state.system_prompt,
                config.enable_planner,
            )
            .map_err(|error| RuntimeError::Session(format!("initialize planner: {error}")))?,
        )
    } else {
        None
    };
    if let Some(planner) = planner.as_ref() {
        // A plan goes past the advisor before it goes to the user, and the
        // advisor needs to know when the only file being written is a plan.
        let manager = planner.manager().clone();
        manager.set_submit_gate(Some(advisor.gate_callback()));
        manager.set_agent_plan_check(Some(advisor.plan_check_callback()));
        planner.sync_agent();
        advisor.set_planner_probe(Arc::new(move || {
            let state = manager.state();
            advisor_runtime::PlannerView {
                planning: state.phase == plannotator::Phase::Planning,
                plan_path: state.plan_path,
            }
        }));
    }
    let ralph = ralph_store
        .map(|store| {
            let system_prompt_sync: ralph_runtime::VersionedSystemPromptSync =
                planner.as_ref().map_or_else(
                    || {
                        let agent = runtime.agent().clone();
                        Arc::new(move |prompt_gen, prompt| {
                            agent.set_system_prompt_for_generation(prompt_gen, prompt)
                        })
                    },
                    planner_runtime::PlannerRuntime::system_prompt_sync_versioned,
                );
            // On a coding agent the loop decides at each turn's end whether
            // the work goes on, and asks the advisor's policy as it does:
            // the advisor leaves that turn's end to it.
            let probe = store.clone();
            advisor.set_loop_probe(Arc::new(move || {
                matches!(
                    probe.current_owned_readonly(),
                    Ok(Some(state)) if state.status == ralph::LoopStatus::Active
                )
            }));
            ralph_runtime::RalphRuntime::attach_versioned(
                &runtime,
                store,
                system_prompt.clone(),
                system_prompt_sync,
                Some(advisor.loop_checkpoint()),
            )
        })
        .transpose()
        .map_err(|error| RuntimeError::Session(format!("initialize Ralph: {error}")))?;

    advisor.bind_prompt_agent(runtime.agent().clone());
    advisor.set_versioned_prompt_applier(advisor_prompt_applier_versioned(
        runtime.agent(),
        planner.as_ref(),
        ralph.as_ref(),
    ));
    // Without tools there are no MCP servers either: nothing is read.
    let mcp = config.enable_tools.then(|| {
        let notices = runtime.notice_sender();
        mcp::Manager::new(
            cwd.clone(),
            tool_sink(runtime.agent(), planner.as_ref()),
            Arc::new(move |text| notices.push(mcp::NOTICE_KIND, text)),
        )
    });
    let activity = crate::activity::ActivityTracker::new();
    runtime.agent().set_activity_tracker(activity.clone());
    advisor.set_activity_tracker(activity.clone());
    let background = crate::background::BackgroundJobManager::new();
    let project_root = resource_paths.project_root().to_path_buf();
    let startup_seq_replies = runtime.agent().sequenced_executor_replies_snapshot();
    let attached_session_id = runtime.id();
    let attached_session_path = runtime.handle().map(|h| h.path);
    let attached_session_repaired_or_skipped = runtime.startup_repaired_or_skipped();
    // R37-P0-01 + R39-P0-01: Allocate ONE unique runtime transition-owner token, acquire the
    // continuous cross-process owner lock under THAT token BEFORE constructing `AutoRuntime`, and
    // pass the exact token into `AutoRuntime` so nested startup/recovery/state saves share the
    // exact runtime owner capability while strictly blocking concurrent peer processes/runtimes!
    let startup_owner_token = crate::auto_lifecycle::allocate_transition_owner_token();
    let (_startup_tx_owner_lock, startup_owner_state) = if config.auto_read_only {
        (
            None,
            crate::auto_runtime::StartupOwnerGuardState::AcquireHere,
        )
    } else {
        match crate::auto_lifecycle::try_lock_transition_owner_for(
            &agent_dir,
            &project_root,
            startup_owner_token,
        ) {
            Ok(Some(guard)) => (
                Some(guard),
                crate::auto_runtime::StartupOwnerGuardState::HeldByCaller(startup_owner_token),
            ),
            Ok(None) => (
                None,
                crate::auto_runtime::StartupOwnerGuardState::ContendedByPeer,
            ),
            Err(err) => (
                None,
                crate::auto_runtime::StartupOwnerGuardState::LockCheckFailed(err),
            ),
        }
    };
    let attached_sids: Vec<&str> = attached_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .into_iter()
        .collect();
    let startup_advisor_gates =
        advisor.hardening_gate_observation_for_hardening(&[], true, &attached_sids, 0);
    let mission = crate::mission_runtime::MissionRuntime::open(
        &agent_dir,
        &cwd,
        resource_paths.trust_project,
        catalog.clone(),
        runtime.agent().responder(),
        activity.clone(),
        background.clone(),
        runtime.notice_sender(),
        config.auto_read_only,
    );
    let auto = crate::auto_runtime::AutoRuntime::new_with_startup_owner_guard(
        agent_dir,
        project_root,
        cwd.clone(),
        resource_paths.trust_project,
        catalog.clone(),
        runtime.agent().responder(),
        runtime.notice_sender(),
        runtime.custom_recorder(),
        config.auto_mode,
        activity.clone(),
        background.clone(),
        config.auto_read_only,
        Some(startup_seq_replies),
        attached_session_id.as_deref(),
        attached_session_path.as_deref(),
        attached_session_repaired_or_skipped,
        !config.no_session,
        startup_owner_state,
        Some(&startup_advisor_gates),
    );
    auto.set_startup_model_from_flag(config.model_from_flag);
    auto.set_advisor_evidence_sync(advisor.evidence_sync_handle());
    if !config.auto_read_only && !auto.startup_writes_deferred() {
        auto.reconcile_pending_compaction_recording_with_owner(&runtime, true);
        auto.reconcile_quarantined_external_sessions_with_owner(true);
        auto.reconcile_ralph_ownership_after_recovery_with_owner(ralph.as_ref(), true);
    }
    auto.sync_advisor_review_evidence(&advisor);
    auto.set_advisor_mission_scope_sync(advisor.mission_scope_sync_handle());
    auto.set_advisor_objective_sync(advisor.authoritative_objective_sync_handle());
    auto.sync_advisor_mission_scope(&advisor);
    // R23-P2-01: Strict read-only status sessions MUST NOT create journal directories or lock files!
    if !config.auto_read_only {
        advisor.attach_accounting_journal(
            auto.agent_dir().to_path_buf(),
            auto.workspace_root().to_path_buf(),
            auto.advisor_accounting_hwm(),
        );
    }
    {
        // R11-02 (Round 17): Immediately persist failed advisor accounting journal fallback
        // events alongside `accounting_recovery_blocker` in workspace state so a crash before
        // sync or journal repair NEVER loses advisor/arbitrator expenditure!
        let auto_adv_err = auto.clone();
        advisor.set_accounting_journal_error_hook(Some(Arc::new(move |ev, err| {
            auto_adv_err.record_advisor_journal_fallback(ev, err);
        })));
    }
    {
        let auto_bound = auto.clone();
        advisor.set_mission_boundary_guard(Some(Arc::new(move |path| {
            auto_bound.check_mission_workspace_boundary(path)
        })));
    }
    {
        // R7-12 + R10-04: Gate every advisor AND arbitrator attempt against their distinct
        // live Auto Mode budgets with atomic in-flight reservation!
        let auto_budget = auto.clone();
        advisor.set_attempt_budget_gate(Some(Arc::new(
            move |target, prior_calls, usage, billing_kind, reserve| {
                auto_budget.check_advisor_attempt_budget(
                    target,
                    prior_calls,
                    usage,
                    billing_kind,
                    reserve,
                )
            },
        )));
        let auto_arb_budget = auto.clone();
        advisor.set_arbitrator_attempt_budget_gate(Some(Arc::new(
            move |target, prior_calls, usage, billing_kind, reserve| {
                auto_arb_budget.check_arbitrator_attempt_budget(
                    target,
                    prior_calls,
                    usage,
                    billing_kind,
                    reserve,
                )
            },
        )));
    }
    if let Some(ref ralph_rt) = ralph {
        // R7-01 + R10-01: Enforce mission-scope authorization on exact immutable queued Ralph
        // iteration payloads BEFORE `next_iteration` advances or queues follow-ups!
        let auto_dispatch = auto.clone();
        ralph_rt.set_dispatch_guard(Some(Arc::new(move |payload, auto_owned| {
            let cancel = crate::agent::CancellationToken::default();
            auto_dispatch
                .authorize_final_ralph_dispatch_with_provenance(payload, auto_owned, &cancel)
        })));
        // 2.4.3: Append authoritative parent-mission, lifecycle restoration, delegated
        // engineering authority, and Git policy context after every Ralph iteration footer.
        let auto_ctx = auto.clone();
        ralph_rt.set_prompt_context_provider(Some(Arc::new(move || {
            auto_ctx.format_authoritative_mission_context_block()
        })));
        // 2.4.3: Intelligently triage `<promise>BLOCKED</promise>` before Full Auto suspends
        // an active Ralph loop, distinguishing routine/authorized decisions from genuine
        // human authorization boundaries.
        let auto_blk = auto.clone();
        let adv_weak = advisor.weak_handle();
        ralph_rt.set_blocked_handler(Some(Arc::new(move |loop_state, assistant| {
            let adv_view = adv_weak.upgrade();
            auto_blk.handle_executor_ralph_blocked(loop_state, assistant, adv_view.as_ref())
        })));
    }
    if let Some(ref dispute) = auto.state_snapshot().pending_arbitration_dispute {
        advisor.restore_pending_standoff_arbitration(dispute);
    }
    if let Some(bridge) = crate::agents::bridge() {
        bridge.set_background_wait(std::time::Duration::from_secs(
            auto.settings().background_max_wait_seconds,
        ));
    }
    let _runtime_sub = {
        fn extract_git_edit_paths(
            tool_name: &str,
            arguments: &std::collections::BTreeMap<String, serde_json::Value>,
        ) -> Vec<String> {
            let tool_lower = tool_name.to_ascii_lowercase();
            let is_edit_tool = matches!(
                tool_lower.as_str(),
                "write"
                    | "edit"
                    | "multiedit"
                    | "notebookedit"
                    | "patch"
                    | "apply_patch"
                    | "create_file"
                    | "write_file"
                    | "edit_file"
                    | "replace_file_content"
                    | "multi_replace_file_content"
            ) || tool_lower.ends_with("_write")
                || tool_lower.ends_with("_edit")
                || tool_lower.ends_with("_multiedit")
                || tool_lower.contains("file_change")
                || tool_lower.contains("filechange");
            if !is_edit_tool {
                return Vec::new();
            }
            let mut out = Vec::new();
            for key in [
                "path",
                "file_path",
                "filePath",
                "target_file",
                "TargetFile",
                "filename",
                "notebook_path",
            ] {
                if let Some(p) = arguments.get(key).and_then(serde_json::Value::as_str)
                    && !p.trim().is_empty()
                {
                    out.push(p.trim().to_owned());
                }
            }
            if let Some(files) = arguments.get("files").and_then(serde_json::Value::as_array) {
                for item in files {
                    if let Some(p) = item.as_str().or_else(|| {
                        item.get("path")
                            .or_else(|| item.get("file_path"))
                            .and_then(serde_json::Value::as_str)
                    }) && !p.trim().is_empty()
                    {
                        out.push(p.trim().to_owned());
                    }
                }
            }
            out
        }
        let act = activity.clone();
        let bg = background.clone();
        let auto_ref = auto.clone();
        let adv_bg_reconcile = advisor.background_reconciler();
        let agent_ref = runtime.agent().clone();
        let git_turn_before: std::sync::Arc<
            std::sync::Mutex<std::collections::BTreeMap<String, String>>,
        > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
        runtime.agent().subscribe(move |event| {
            use crate::activity::{ActivityState, RoleId};
            match event.kind {
                agent::EventKind::AgentStart => {
                    if auto_ref.settings().git.mode != crate::git_auto::GitAutomationMode::Manual {
                        let snap = auto_ref.capture_git_turn_baseline();
                        if let Ok(mut guard) = git_turn_before.lock() {
                            *guard = snap;
                        }
                    }
                }
                agent::EventKind::AgentEnd => {
                    if auto_ref.settings().git.mode != crate::git_auto::GitAutomationMode::Manual {
                        let before = git_turn_before
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        auto_ref.attribute_git_turn_changes(&before);
                    }
                }
                agent::EventKind::ToolExecutionStart => {
                    if event.tool_name != advisor::TOOL_NAME {
                        let (model, _, _, _) = agent_ref.model_and_streaming_meta();
                        act.set_role(
                            RoleId::Executor,
                            ActivityState::ExecutingTool,
                            crate::auto_runtime::short_model_display(&model.id),
                            format!("Running {}", event.tool_name),
                            Some(format!("Executing tool `{}`", event.tool_name)),
                            None,
                        );
                    }
                    // B01 + 2.4.3: Validate previously agent-owned paths BEFORE a subsequent
                    // editing tool executes so intervening human edits are permanently
                    // detected and marked ambiguous. For external coding agents (muse-code,
                    // claude-code, codex-cli) whose `ToolExecutionStart` JSON events arrive
                    // asynchronously concurrently with or after the external agent writes to
                    // disk, validate against the synchronous `AgentStart` pre-turn snapshot
                    // instead of hashing the mid-write disk file against HEAD.
                    if auto_ref.settings().git.mode != crate::git_auto::GitAutomationMode::Manual {
                        let (model, _, _, _) = agent_ref.model_and_streaming_meta();
                        let is_external_agent = crate::agents::is_agent_provider(&model.provider);
                        if is_external_agent {
                            let before = git_turn_before
                                .lock()
                                .map(|g| g.clone())
                                .unwrap_or_default();
                            for p in extract_git_edit_paths(&event.tool_name, &event.arguments) {
                                auto_ref.validate_git_pre_edit_external_turn(Path::new(&p), &before);
                            }
                        } else {
                            let cancel = agent_ref.run_cancellation();
                            for p in extract_git_edit_paths(&event.tool_name, &event.arguments) {
                                auto_ref.validate_git_pre_edit_cancellable(Path::new(&p), Some(&cancel));
                            }
                        }
                    }
                }
                agent::EventKind::ToolExecutionEnd => {
                    // Record agent-owned modified paths for deterministic Git provenance.
                    // R6-10: Prefer exact preimage/postimage fingerprints captured inside
                    // `FILE_MUTATIONS` lock by `tools.rs` so intervening pre-read and
                    // post-write external modifications are NEVER absorbed as agent-owned!
                    if !event.is_error
                        && auto_ref.settings().git.mode
                            != crate::git_auto::GitAutomationMode::Manual
                    {
                        let exact_prov = event
                            .result
                            .as_ref()
                            .and_then(|r| r.details.as_ref())
                            .and_then(|d| d.get("gitProvenance"))
                            .and_then(|gp| {
                                let p = gp.get("path")?.as_str()?;
                                let pre = gp.get("preFingerprint")?.as_str()?;
                                let pre_existed =
                                    gp.get("preExisted").and_then(serde_json::Value::as_bool).unwrap_or(true);
                                let post = gp.get("postFingerprint")?.as_str()?;
                                Some((p.to_owned(), pre.to_owned(), pre_existed, post.to_owned()))
                            });
                        let cancel = agent_ref.run_cancellation();
                        if let Some((path_s, pre_fp, pre_existed, post_fp)) = exact_prov {
                            auto_ref.record_git_exact_agent_edit_cancellable(
                                Path::new(&path_s),
                                &pre_fp,
                                pre_existed,
                                &post_fp,
                                Some(&cancel),
                            );
                        } else {
                            for p in extract_git_edit_paths(&event.tool_name, &event.arguments) {
                                auto_ref.record_git_agent_edit_cancellable(
                                    Path::new(&p),
                                    Some(&cancel),
                                );
                            }
                        }
                    }
                    let tool_result_text = event
                        .result
                        .as_ref()
                        .map(|r| {
                            r.content
                                .iter()
                                .filter_map(llm::ContentBlock::plain_text)
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    let lower_tool = event.tool_name.to_ascii_lowercase();
                    if !event.is_error
                        && (lower_tool.ends_with("taskstop") || lower_tool.ends_with("killshell"))
                        && let Some(ext_tid) = event
                            .arguments
                            .get("task_id")
                            .or_else(|| event.arguments.get("shell_id"))
                            .or_else(|| event.arguments.get("id"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        && let Some(cancelled) = bg.cancel_by_external_task_id(
                            ext_tid,
                            format!("Stopped via {} ({ext_tid}).", event.tool_name),
                            format!("{}:{ext_tid}", event.tool_name),
                        )
                    {
                        adv_bg_reconcile(
                            cancelled.tool_call_id.as_deref(),
                            &cancelled.command,
                            crate::advisor_policy::BackgroundReconcileOutcome::Cancelled,
                        );
                        if bg.active_jobs().is_empty() {
                            act.clear_role(
                                RoleId::BackgroundJobs,
                                ActivityState::Idle,
                                "No active background jobs",
                            );
                        }
                        auto_ref.persist_background_jobs();
                    }
                    match crate::agents::background_of(&event.arguments, event.result.as_ref()) {
                        crate::agents::Background::Started if !event.is_error => {
                            let details = event.result.as_ref().and_then(|r| r.details.as_ref());
                            let command = event
                                .arguments
                                .get("command")
                                .and_then(serde_json::Value::as_str)
                                .or_else(|| {
                                    details
                                        .and_then(|d| d.get("command"))
                                        .and_then(serde_json::Value::as_str)
                                })
                                .unwrap_or(&event.tool_name)
                                .to_owned();
                            let pid = details
                                .and_then(|d| d.get("backgroundPid"))
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok());
                            let pgid = details
                                .and_then(|d| d.get("backgroundPgid"))
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok());
                            let (ext_task_id, parsed_log_path) =
                                crate::background::parse_claude_background_launch(
                                    &tool_result_text,
                                );
                            let (model, _, _, _) = agent_ref.model_and_streaming_meta();
                            let sid = agent_ref.session_id();
                            let phase = auto_ref.state_snapshot().phase.as_str().to_owned();
                            let timeout = auto_ref.settings().background_max_wait_seconds;
                            let owned = pid.is_some() || pgid.is_some();
                            let limitation = if owned || model.provider == "muse-code" {
                                None
                            } else {
                                Some(format!(
                                    "External provider `{}` does not expose background PID or out-of-turn exit notifications.",
                                    model.provider
                                ))
                            };
                            let rec = bg.register(
                                command,
                                None,
                                sid,
                                phase,
                                format!("{}/{}", model.provider, model.id),
                                model.provider.clone(),
                                pid,
                                pgid,
                                owned,
                                parsed_log_path.clone(),
                                Some(timeout),
                                limitation,
                            );
                            bg.set_external_metadata(
                                &rec.id,
                                (!event.tool_call_id.is_empty())
                                    .then(|| event.tool_call_id.clone()),
                                ext_task_id,
                                parsed_log_path,
                            );
                            if let Some(watch_target) = pid.or(pgid) {
                                bg.watch_pid(rec.id.clone(), watch_target, pgid, rec.timeout_seconds);
                            }
                            act.set_role(
                                RoleId::BackgroundJobs,
                                ActivityState::WaitingForBackgroundProcess,
                                rec.display_label(),
                                if rec.status
                                    == crate::background::BackgroundJobStatus::UnmonitoredExternal
                                {
                                    "External background task (unmonitored)"
                                } else {
                                    "Running in background"
                                },
                                Some(format!("Background job `{}` running", rec.display_label())),
                                Some(rec.timeout_seconds),
                            );
                            auto_ref.persist_background_jobs();
                        }
                        crate::agents::Background::Ended { call, confirmed } => {
                            let command = event
                                .arguments
                                .get("command")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or(&event.tool_name);
                            let exit_code = if confirmed
                                && !event.is_error
                                && !crate::background::is_cancelled_output_marker(&tool_result_text)
                            {
                                Some(0)
                            } else {
                                None
                            };
                            let _ = bg.complete_by_call_or_command(
                                Some(&call),
                                command,
                                event.is_error,
                                exit_code,
                                confirmed,
                                &tool_result_text,
                            );
                            if bg.active_jobs().is_empty() {
                                act.clear_role(
                                    RoleId::BackgroundJobs,
                                    ActivityState::Idle,
                                    "No active background jobs",
                                );
                            }
                            auto_ref.persist_background_jobs();
                        }
                        _ => {
                            if event.tool_name != advisor::TOOL_NAME {
                                let finish_note = if event.is_error {
                                    format!("Failed {}", event.tool_name)
                                } else {
                                    format!("Finished {}", event.tool_name)
                                };
                                // Leave `ExecutingTool` cleanly so completed tools
                                // do not stay displayed as "Running ..." until turn end.
                                act.set_role(
                                    RoleId::Executor,
                                    ActivityState::WaitingForModel,
                                    "",
                                    "Processing tool result",
                                    Some(finish_note),
                                    None,
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        })
    };
    // R9-01: Install engine-level final executor authorization boundary on `runtime.agent()`
    // so EVERY executor send (prompts, streaming steering, `/steer`, `/followup`, queued
    // follow-ups, interactive workers, and merged dispatches) passes scope & block checks!
    {
        let auto_send_guard = auto.clone();
        let mission_send_guard = mission.clone();
        runtime
            .agent()
            .set_before_executor_send(Some(Arc::new(move |pending, cancel| {
                // A 3.0 mission owns its own dispatches; the 2.x gate has
                // nothing to say about them.
                if mission_send_guard.is_active() {
                    let mut logical: Vec<(usize, llm::Message)> =
                        pending.originating_turn_users.clone();
                    logical.extend(pending.existing_trailing_users.iter().cloned());
                    return Ok(crate::agent::ValidatedSendBinding {
                        auth_fingerprint: String::new(),
                        trailing_users_digest: crate::agent::trailing_users_digest(
                            &pending.session_id,
                            &logical,
                        ),
                        validated_user_entries: Vec::new(),
                    });
                }
                auto_send_guard.authorize_pending_executor_messages(pending, cancel)
            })));
        // R10-01 + R11-02: Install per-provider-request admission & executor/audit/specialist
        // budget gate so mission scope/policy changes AND post-tool continuations inside a
        // single turn are atomically enforced immediately before `responder(...)`!
        let auto_req_budget = auto.clone();
        let mission_req_guard = mission.clone();
        runtime.agent().set_before_provider_request(Some(Arc::new(
            move |model, auth, expected_binding, session_id, _cancel| {
                if mission_req_guard.is_active() {
                    return Ok(crate::agent::ExecutorRequestLease::noop());
                }
                auto_req_budget.check_and_reserve_executor_request_with_binding(
                    model,
                    auth,
                    expected_binding,
                    Some(session_id),
                )
            },
        )));
    }
    let prepared = PreparedSession {
        activity,
        background,
        auto,
        mission,
        advisor,
        btw,
        ralph,
        planner,
        _runtime_sub,
        runtime,
        workspace,
        resource_paths: Mutex::new(resource_paths),
        resources: Mutex::new(resources),
        trust_op_lock: Mutex::new(()),
        trust_generation: std::sync::atomic::AtomicU64::new(0),
        explicit_system_prompt: Mutex::new(config.system_prompt.clone()),
        config,
        catalog: catalog.clone(),
        desktop,
        mcp,
        cwd: cwd.clone(),
    };
    prepared.aperture_session_start();
    prepared.omni_session_start();
    prepared.mcp_session_start();
    // When resuming an existing session (`-continue` / `-resume`) without an
    // explicit `-auto=...` override, restore the workspace's active Auto Mode
    // mission so interrupted audits/hardening do not silently drop into Manual
    // mode with `submit_audit_result` disabled.
    let st_initial = prepared.auto.state_snapshot();
    let has_active_mission = !matches!(
        st_initial.phase,
        crate::auto_lifecycle::LifecyclePhase::Idle
            | crate::auto_lifecycle::LifecyclePhase::Completed
            | crate::auto_lifecycle::LifecyclePhase::Cancelled
    ) && (st_initial.task_id > 0
        || !st_initial.active_profile.is_empty()
        || st_initial.active_audit.is_some());
    // R36-P0-01 + R36-P1-09: Carry BOTH startup transition-owner fencing (`startup_writes_deferred`)
    // AND mixed-config safe-mode enforcement (`startup_safe_mode_forced`) through complete session
    // preparation so resumed-session startup can NEVER write through a live transition owner OR
    // silently reactivate `Full` mode while conflicting configuration markers remain unresolved!
    if (prepared.config.continue_session || prepared.config.session_ref.is_some())
        && prepared.config.auto_mode.is_none()
        && has_active_mission
        && !prepared.auto.startup_writes_deferred()
        && !prepared.auto.startup_safe_mode_forced()
    {
        // Restore the previously authorized mission mode when resuming that
        // mission — even if the global default differs (e.g. Assisted default
        // when the resumed mission was authorized in Full Auto, or deliberate
        // Manual/Assisted choice when global is Full Auto). Never silently
        // elevate autonomy when no prior authorized mode was persisted unless
        // recovering a legacy pre-2.3.4 active mission opened under Manual.
        // R30-P0-04 + R31-P0-04A: Use the single centralized resumed-mode trust predicate shared
        // with `PreparedSession::change_session_with_btw()` so untrusted project modes are NEVER
        // restored on startup OR interactive session switch!
        let trust_allows_resumed_mode = prepared
            .auto
            .is_saved_mode_authorized_for_resume(&st_initial);
        let restore_target = if !trust_allows_resumed_mode {
            None
        } else {
            match st_initial.last_effective_mode {
                Some(saved_mode) if saved_mode != prepared.auto.mode() => Some(saved_mode),
                None if !prepared.auto.is_active() => Some(crate::auto_config::OperatingMode::Full),
                _ => None,
            }
        };
        if let Some(restored) = restore_target {
            prepared
                .auto
                .set_session_mode_with_source(restored, "resumed-mission");
            prepared.runtime.notice_sender().push(
                crate::auto_runtime::NOTICE_KIND,
                format!(
                    "Restored {} for resumed active mission (phase: {}, profile: {}). Pass `-auto=manual` to open in Manual mode.",
                    restored.title(),
                    st_initial.phase.title(),
                    if st_initial.active_profile.is_empty() {
                        "none"
                    } else {
                        &st_initial.active_profile
                    }
                ),
            );
        }
    } else if !prepared.auto.is_active()
        && (st_initial.phase.is_audit()
            || st_initial
                .pre_pause_phase
                .is_some_and(crate::auto_lifecycle::LifecyclePhase::is_audit))
    {
        prepared.runtime.notice_sender().push(
            crate::auto_runtime::NOTICE_KIND,
            "Active independent audit is persisted for this workspace, but Auto Mode is Manual: structured audit registration (`submit_audit_result`) and lifecycle progression are inactive until you run `/auto full` or `/auto resume`.".to_owned(),
        );
    }

    if prepared.auto.is_active() && !prepared.config.auto_cli_management {
        let st = prepared.auto.state_snapshot();
        if !st.active_profile.is_empty() && !prepared.auto.startup_writes_deferred() {
            prepared
                .auto
                .enforce_startup_profile_and_audit_independence(
                    &prepared.runtime,
                    &prepared.advisor,
                    &|| prepared.sync_auto_runtime(),
                    prepared.config.model_from_flag,
                );
        }
        if let Some(notice) = st.inconsistent_audit_notice {
            prepared
                .runtime
                .notice_sender()
                .push(crate::auto_runtime::NOTICE_KIND, notice);
        }
        if let Some(notice) = prepared.auto.paused_verified_hardening_recovery_notice() {
            prepared
                .runtime
                .notice_sender()
                .push(crate::auto_runtime::NOTICE_KIND, notice);
        }
        if let Some(notice) = prepared.auto.completed_stage1_recovery_notice() {
            prepared
                .runtime
                .notice_sender()
                .push(crate::auto_runtime::NOTICE_KIND, notice);
        }
        if let Some(notice) = prepared.auto.completed_stage2_recovery_notice() {
            prepared
                .runtime
                .notice_sender()
                .push(crate::auto_runtime::NOTICE_KIND, notice);
        }
        if let Some(notice) = prepared.auto.mismatched_profile_phase_recovery_notice() {
            prepared
                .runtime
                .notice_sender()
                .push(crate::auto_runtime::NOTICE_KIND, notice);
        }
    }
    prepared.sync_auto_runtime();
    if !prepared.config.no_session && !prepared.auto.startup_writes_deferred() {
        prepared.auto.sync_live_snapshot(
            &prepared.runtime,
            &prepared.advisor,
            prepared.ralph.as_ref(),
        );
    }
    drop(_startup_tx_owner_lock);
    Ok(prepared)
}

/// How tools that arrive after a session started join it, and leave it
/// again. With a planner attached they join its ordinary set, so a phase
/// change neither unregisters them nor offers them while a plan is made;
/// otherwise they are merged into the live agent directly.
fn tool_sink(
    agent: &agent::Agent,
    planner: Option<&planner_runtime::PlannerRuntime>,
) -> mcp::ToolSink {
    if let Some(planner) = planner {
        return mcp::ToolSink {
            add: planner.tool_extender(),
            remove: planner.tool_remover(),
        };
    }
    let adds = agent.clone();
    let removes = agent.clone();
    mcp::ToolSink {
        add: Arc::new(move |tools| {
            adds.update_tools(|current| {
                let mut names = current
                    .iter()
                    .map(|tool| tool.name.clone())
                    .collect::<BTreeSet<_>>();
                current.extend(
                    tools
                        .iter()
                        .filter(|tool| names.insert(tool.name.clone()))
                        .cloned(),
                );
            });
        }),
        remove: Arc::new(move |names| {
            removes.update_tools(|current| current.retain(|tool| !names.contains(&tool.name)));
        }),
    }
}

/// The project's instruction files, as the advisor is shown them.
fn project_instructions(resources: &ResourceSet) -> Vec<(String, String)> {
    resources
        .context_files
        .iter()
        .map(|file| (file.path.display().to_string(), file.content.clone()))
        .collect()
}

/// How a prompt composed by the advisor reaches the agent: through the
/// Planner and Ralph layers when they exist, in the order
/// [`PreparedSession::apply_resource_system_prompt`] has always used, and
/// straight to the agent otherwise. A callback, because a compaction on the
/// agent's thread has to be able to re-apply the prompt too.
/// R37-P0-06: Generation-stamped prompt applier routing Advisor's composed prompt through
/// Planner, Ralph, and `Agent::set_system_prompt_for_generation` under one monotonic generation.
fn advisor_prompt_applier_versioned(
    agent: &agent::Agent,
    planner: Option<&planner_runtime::PlannerRuntime>,
    ralph: Option<&ralph_runtime::RalphRuntime>,
) -> advisor_runtime::VersionedPromptApplier {
    let planner = planner.map(planner_runtime::PlannerRuntime::base_prompt_setter_versioned);
    let ralph = ralph.map(ralph_runtime::RalphRuntime::base_prompt_setter_versioned);
    let agent = agent.clone();
    Arc::new(move |prompt_gen: u64, prompt: String| {
        if let Some(planner) = planner.as_ref() {
            planner(prompt_gen, prompt.clone());
        }
        if let Some(ralph) = ralph.as_ref() {
            ralph(prompt_gen, prompt);
        } else if planner.is_none() {
            let _ = agent.set_system_prompt_for_generation(prompt_gen, prompt);
        }
    })
}

impl Drop for PreparedSession {
    fn drop(&mut self) {
        // R7-13 + R7-12 + R7-01 + R9-01: Explicitly break ALL cross-runtime callbacks on session teardown.
        self.runtime.agent().set_before_executor_send(None);
        self.advisor.set_mission_boundary_guard(None);
        self.advisor.set_attempt_budget_gate(None);
        self.advisor.set_arbitrator_attempt_budget_gate(None);
        if let Some(ref ralph_rt) = self.ralph {
            ralph_rt.set_dispatch_guard(None);
            ralph_rt.set_prompt_context_provider(None);
            ralph_rt.set_blocked_handler(None);
        }
        self.mission.cancel_inflight_work();
        self.auto.clear_live_snapshot();
        if let Some(desktop) = self.desktop.take() {
            desktop.close();
        }
        // The user's MCP servers end with the session that started them.
        if let Some(mcp) = self.mcp.take() {
            self.runtime.agent().set_before_request(None);
            mcp.shutdown();
        }
    }
}

/// What `/mcp` says in a session that has no tools.
const MCP_OFF: &str = "MCP servers are not used in this session: its tools are off (-tools=false).";

impl PreparedSession {
    /// Reads the user's `mcp.json` and, for a trusted project, its
    /// `.mcp.json`. A catalog with no agent directory (tests, embedders)
    /// reads no user file, so such sessions never start what is set up on
    /// the host.
    fn load_mcp_config(&self) -> mcp_config::Loaded {
        let resources = self.resource_paths();
        self.load_mcp_config_for_trust(resources.trust_project)
    }

    fn load_mcp_config_for_trust(&self, project_trusted: bool) -> mcp_config::Loaded {
        let resources = self.resource_paths();
        let paths = mcp_config::Paths {
            user_file: self
                .catalog
                .dynamic_paths()
                .agent_dir
                .as_ref()
                .map(|directory| directory.join(mcp_config::USER_FILE)),
            workspace: self.cwd.clone(),
            project_root: resources.project_root(),
            project_trusted,
        };
        mcp_config::load(&paths, &|name| self.catalog.environment_value(name))
    }

    /// The session_start of the user's MCP servers: they are read, what
    /// cannot be used is said, and the rest start in the background. With
    /// no server set up this is one small file read and nothing else.
    fn mcp_session_start(&self) {
        if let Some(manager) = self.mcp.as_ref() {
            let loaded = self.load_mcp_config();
            let notices = self.runtime.notice_sender();
            for notice in mcp::startup_notices(&loaded) {
                notices.push(mcp::NOTICE_KIND, notice);
            }
            let _ = manager.apply(loaded, mcp::Restart::Changed);
        }
        self.sync_mcp();
    }

    /// Brings the rest of the session in line with the servers that are
    /// set up: the coding agents GoshCoder runs are handed them, model
    /// requests wait for the ones still starting, and they start, unless
    /// the session is on a coding agent, which runs its own copies. They
    /// start then with the first request to one of GoshCoder's own models,
    /// and are ended again when the work goes back to an agent.
    fn sync_mcp(&self) {
        let servers = self
            .mcp
            .as_ref()
            .map(mcp::Manager::agent_servers)
            .unwrap_or_default();
        if let Some(bridge) = crate::agents::bridge() {
            bridge.set_mcp_servers(servers);
        }
        let Some(manager) = self.mcp.as_ref() else {
            return;
        };
        let agent = self.runtime.agent();
        if !manager.has_servers() {
            agent.set_before_request(None);
            return;
        }
        let waiter = manager.waiter();
        agent.set_before_request(Some(Arc::new(move |model, cancellation| {
            if crate::agents::is_agent_api(&model.api) {
                waiter.pause();
            } else {
                waiter.before_request(cancellation);
            }
        })));
        if !crate::agents::is_agent_api(&agent.state().model.api) {
            manager.start();
        }
    }

    /// What a change of the project's trust means for its `.mcp.json`, to
    /// say with the rest of what `/trust` says. Nothing when the project
    /// has no such file or the session has no tools.
    pub fn mcp_trust_note(&self) -> Option<String> {
        self.mcp.as_ref()?;
        let paths = self.resource_paths();
        let file = mcp_config::project_file(&self.cwd, &paths.project_root())?;
        Some(if paths.trust_project {
            format!("{} is read now: /mcp shows its servers.", file.display())
        } else {
            format!(
                "{} is no longer read, and its servers are ended.",
                file.display()
            )
        })
    }

    /// `/mcp`: the servers, where each is from, how it stands and its tools.
    pub fn mcp_overview(&self) -> String {
        let Some(manager) = self.mcp.as_ref() else {
            return MCP_OFF.to_owned();
        };
        let mut overview = manager.overview();
        let model = self.runtime.agent().state().model;
        if manager.has_servers()
            && crate::agents::is_agent_api(&model.api)
            && let Some(bridge) = crate::agents::bridge()
            && let Some(driver) = bridge.driver(&model.provider)
        {
            let name = driver.name();
            overview.push_str(&if driver.takes_mcp_servers() {
                format!(
                    "\n{name} is given these servers for its work (not while a plan is made, and not when it is only consulted) and runs them itself."
                )
            } else {
                format!(
                    "\n{name} uses the MCP servers set up in {name} itself: GoshCoder's are not passed to it."
                )
            });
        }
        overview
    }

    /// `/mcp reconnect [name]`: reads the configuration again and starts
    /// one server, or all of them, afresh. What was added to a file since
    /// starts, and what was taken out of it ends.
    pub fn mcp_reconnect(&self, name: Option<&str>) -> std::result::Result<String, String> {
        let Some(manager) = self.mcp.as_ref() else {
            return Err(MCP_OFF.to_owned());
        };
        // R32-P0-06 + R33-P0-02: Load/expand MCP config strictly OUTSIDE `trust_op_lock` (zero
        // live Catalog callbacks under `trust_op_lock`!), then participate in `trust_op_lock` +
        // `trust_generation` validation across `manager.apply` and `sync_mcp()` so a stale
        // pre-revocation reconnect can NEVER re-enable revoked project `.mcp.json` servers!
        let restarted = loop {
            let trust_gen_before = self
                .trust_generation
                .load(std::sync::atomic::Ordering::Acquire);
            let paths_before = self.resource_paths();
            self.ensure_trusted_project_root_not_drifted(&paths_before, "reconnect MCP servers")?;
            let loaded = self.load_mcp_config();
            let _trust_guard = TrustOpLockGuard::lock(&self.trust_op_lock);
            if self
                .trust_generation
                .load(std::sync::atomic::Ordering::Acquire)
                != trust_gen_before
            {
                drop(_trust_guard);
                continue;
            }
            let paths_now = self.resource_paths();
            self.ensure_trusted_project_root_not_drifted(&paths_now, "reconnect MCP servers")?;
            let res = manager.apply(loaded, name.map_or(mcp::Restart::All, mcp::Restart::Named));
            self.sync_mcp();
            break res;
        };
        restarted?;
        let said = if !manager.is_started() {
            "The configuration was read again. Nothing is started here while a coding agent does the work.".to_owned()
        } else if let Some(name) = name {
            format!("Starting {name} again.")
        } else if manager.has_servers() {
            "Starting the servers again.".to_owned()
        } else {
            "The configuration was read again.".to_owned()
        };
        Ok(format!("{said}\n\n{}", self.mcp_overview()))
    }
}

impl PreparedSession {
    /// Adds tools discovered after startup and re-applies every extension
    /// layer. With a planner attached the tools join its ordinary set so a
    /// phase change cannot unregister them; otherwise they are merged into
    /// the live agent directly.
    pub fn register_tools(&self, tools: Vec<agent::Tool>) {
        (self.tool_registrar())(tools);
    }

    /// The registration callback used from background threads.
    #[must_use]
    pub fn tool_registrar(&self) -> ToolRegistrar {
        tool_sink(self.runtime.agent(), self.planner.as_ref()).add
    }

    /// The session_start work of both Aperture extensions: notify pending
    /// onboarding, refresh the dedicated catalog and gateway snapshot in the
    /// background, surface sync warnings, and register the connector tools
    /// once the gateway answers.
    ///
    /// The networked refresh must not block startup: the cached catalog keeps
    /// models loading instantly (even offline), and this revalidates it.
    /// Mirrors the OmniRoute extension's session-start check: a configured
    /// gateway is probed off the UI thread and an unreachable one is reported
    /// once, with the remedy. Nothing is said when OmniRoute is not set up.
    fn omni_session_start(&self) {
        let paths = self.catalog.dynamic_paths().clone();
        let loaded = match (paths.omniroute.as_deref(), paths.omniroute_url.as_deref()) {
            (Some(path), url) => omniroute::Config::load_effective(path, url),
            (None, Some(url)) => omniroute::Config::new(url),
            (None, None) => return,
        };
        let notices = self.runtime.notice_sender();
        let configuration = match loaded {
            Ok(configuration) => configuration,
            Err(error) if error.is_not_found() => return,
            Err(error) => {
                notices.push("omni", error.to_string());
                return;
            }
        };
        let api_key = self
            .catalog
            .resolve_auth(omniroute::OMNI_PROVIDER_ID)
            .ok()
            .flatten()
            .and_then(|auth| auth.api_key().map(str::to_owned))
            .unwrap_or_default();
        thread::Builder::new()
            .name("omni-session-start".to_owned())
            .spawn(move || {
                // A refused key is an auth problem at a reachable gateway,
                // not an outage (upstream c891f90).
                let notice = match omni_cli::probe_health(&configuration, &api_key) {
                    Ok(omniroute::Access::Granted) => return,
                    Ok(omniroute::Access::Rejected(status)) => format!(
                        "OmniRoute at {} rejected the API key (HTTP {status}). Run /omni setup or set OMNIROUTE_API_KEY.",
                        configuration.server_url
                    ),
                    Err(error) => format!(
                        "OmniRoute unreachable at {}: {error}. Run /omni sync after reconnecting.",
                        configuration.server_url
                    ),
                };
                notices.push("omni", notice);
            })
            .ok();
    }

    fn aperture_session_start(&self) {
        let paths = self.catalog.dynamic_paths().clone();
        let (Some(config_path), Some(cache_path)) = (paths.aperture, paths.aperture_cache) else {
            return;
        };
        let notices = self.runtime.notice_sender();
        let mut configuration = match aperture::load_config(&config_path) {
            Ok(configuration) => configuration,
            Err(aperture::ApertureError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return;
            }
            Err(error) => {
                notices.push("aperture", error.to_string());
                return;
            }
        };
        // The same override the catalog applies, so the refresh revalidates
        // the gateway the picker is reading.
        configuration.apply_base_url_override(
            self.catalog
                .environment_value(aperture::BASE_URL_ENV)
                .as_deref(),
        );
        let resolved = configuration.resolve();
        if resolved.onboarding_enabled && !resolved.onboarding_done {
            notices.push(
                "aperture",
                "extension installed. Run /aperture onboarding to configure.",
            );
        }
        if resolved.base_url.is_empty() {
            return;
        }

        let catalog = self.catalog.clone();
        let tools_enabled = self.config.enable_tools;
        let reserved = self
            .runtime
            .agent()
            .state()
            .tools
            .into_iter()
            .map(|tool| tool.name)
            .collect::<BTreeSet<_>>();
        let registrar = self.tool_registrar();
        thread::Builder::new()
            .name("aperture-session-start".to_owned())
            .spawn(move || {
                aperture_session_refresh(
                    &catalog,
                    &configuration,
                    &cache_path,
                    tools_enabled,
                    &reserved,
                    registrar,
                    &notices,
                );
            })
            .ok();
    }
}

fn aperture_session_refresh(
    catalog: &Catalog,
    configuration: &aperture::Config,
    cache_path: &Path,
    tools_enabled: bool,
    reserved: &BTreeSet<String>,
    registrar: ToolRegistrar,
    notices: &SessionNoticeSender,
) {
    let resolved = configuration.resolve();
    let local_models = available_models(catalog);
    match aperture_cli::sync_configuration_with_models(configuration, cache_path, &local_models) {
        Ok(result) => {
            for warning in result.warnings {
                notices.push("aperture", warning);
            }
        }
        Err(error) => notices.push("aperture", format!("model refresh failed: {error}")),
    }
    // The picker reads the cache through the catalog; make sure this
    // process's own write is seen even where mtimes are coarse.
    catalog.refresh_dynamic();

    if !resolved.connectors_enabled || !tools_enabled {
        return;
    }
    let gateway = aperture::gateway_url(&resolved.base_url);
    let session = match aperture_mcp::McpSession::connect(&gateway) {
        Ok(session) => session,
        Err(error) => {
            notices.push(
                "aperture",
                format!("[connectors] connector session failed: {error}"),
            );
            return;
        }
    };
    let gateway_tools = match session.list_tools() {
        Ok(tools) => tools,
        Err(error) => {
            notices.push(
                "aperture",
                format!("[connectors] connector tools/list failed: {error}"),
            );
            return;
        }
    };
    // Connector metadata improves grouping but is deliberately non-fatal:
    // the list tool degrades to grouping everything under "other".
    let connectors = aperture::GatewayClient::new(&gateway)
        .ok()
        .and_then(|client| client.connectors().ok())
        .unwrap_or_default();
    let set = aperture_tools::build_connector_agent_tools(
        &resolved,
        &connectors,
        &gateway_tools,
        reserved,
        session,
    );
    if !set.missing_pins.is_empty() {
        notices.push(
            "aperture",
            format!(
                "[connectors] pinned tool(s) not found on gateway: {}",
                set.missing_pins.join(", ")
            ),
        );
    }
    if !set.rejected.is_empty() {
        notices.push(
            "aperture",
            format!(
                "[connectors] skipped tool(s) with names a provider would reject or that collide with a session tool: {}",
                set.rejected.join(", ")
            ),
        );
    }
    if !set.tools.is_empty() {
        registrar(set.tools);
    }
}

/// Registers the native computer-use-linux `mcp` proxy tool.
///
/// The package targets Linux desktops only (its npm manifest declares
/// `os: linux`); elsewhere nothing registers, like the extension never
/// installing. The server is spawned lazily on the first call. A catalog
/// with no agent directory (tests, embedders) registers nothing, so such
/// sessions never reach a desktop server installed on the host.
fn desktop_mcp_tool(
    catalog: &Catalog,
    quiet: bool,
    notices: &mut Vec<(&'static str, String)>,
) -> Option<(agent::Tool, computeruse::McpSession)> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let agent_dir = catalog.dynamic_paths().agent_dir.clone()?;
    let Some(binary) = computeruse::find_binary() else {
        // The extension warns on every session_start when the binary is
        // missing. Desktop control is an optional add-on most people never
        // install, and the warning landed on the first screen a new user
        // sees, so its absence stays quiet; the README covers installing it.
        return None;
    };
    // Upstream stopped registering the server in mcp.json when its pi
    // integration became native (0.5.0) and only points at a leftover entry.
    // The file is where the user's own MCP servers are set up now
    // (`mcp_config`), but an entry by this server's name is never started
    // from it (`mcp_config::BUILT_IN_NAME`): the tool registered here is the
    // one copy that runs. The entry earlier releases wrote is therefore
    // still unused, and is reported, never rewritten (handbook F-49).
    let mcp_config = agent_dir.join("mcp.json");
    if !quiet && computeruse::has_legacy_registration(&mcp_config) {
        notices.push((
            computeruse::PACKAGE_NAME,
            format!(
                "GoshCoder no longer uses the {} entry in {}; remove it if no other MCP host needs it.",
                computeruse::SERVER_NAME,
                mcp_config.display()
            ),
        ));
    }
    let session = computeruse::McpSession::new(binary);
    Some((computeruse::agent_tool(session.clone()), session))
}

/// Joins the side-thread runtime to the session log. Threads are restored from
/// the `goshcoder.btw` entries on the current path, and every durable change
/// is recorded back while the session is writable; a no-session or read-only
/// session keeps them in memory only.
fn btw_options(runtime: &SessionRuntime) -> btw_runtime::Options {
    let notices = runtime.notice_sender();
    let restored = restored_btw_threads(runtime);
    let recorder = runtime.custom_recorder();
    let persist: btw_runtime::PersistHook = Arc::new(move |event: btw_runtime::PersistEvent| {
        if !recorder.recording() {
            return;
        }
        let (custom_type, payload) = match event.encode() {
            Ok(entry) => entry,
            Err(error) => {
                notices.push(
                    "BTW",
                    format!("could not save a side thread to the session: {error}"),
                );
                return;
            }
        };
        if let Err(error) = recorder.record(custom_type, payload) {
            notices.push(
                "BTW",
                format!("could not save side threads to the session: {error}"),
            );
        }
    });
    btw_runtime::Options {
        persist: Some(persist),
        restored,
        ..btw_runtime::Options::default()
    }
}

/// The side threads the open session saved, reporting unreadable entries.
fn restored_btw_threads(runtime: &SessionRuntime) -> btw_runtime::RestoredThreads {
    let restored = btw_runtime::restore_session_threads(runtime.restored().custom.iter());
    let notices = runtime.notice_sender();
    for warning in &restored.warnings {
        notices.push("BTW", warning.clone());
    }
    restored
}

/// Builds the native cited web-search tool with a fresh OpenAI API key
/// lookup for every call. The closure owns a clone of the catalog rather than
/// a session-construction borrow, so the tool can remain live for the whole
/// agent session and observe credentials added after startup.
fn native_web_search_tool(catalog: &Catalog) -> Result<agent::Tool> {
    let catalog = Arc::new(catalog.clone());
    let resolve_openai: webaccess::ResolveOpenAIAuth =
        Arc::new(move |cancellation| resolve_web_search_auth(&catalog, cancellation));
    let service = webaccess::Service::new(Some(resolve_openai))
        .map_err(|error| RuntimeError::Resource(format!("initialize web search: {error}")))?;
    Ok(service.tool())
}

/// Resolves the `openai` provider's API key for hosted web search.
fn resolve_web_search_auth(
    catalog: &Catalog,
    cancellation: &agent::CancellationToken,
) -> std::result::Result<Option<webaccess::OpenAIAuth>, String> {
    const PROVIDER_ID: &str = "openai";
    if cancellation.is_cancelled() {
        return Err("web search was cancelled".to_owned());
    }

    // Catalog errors originate in credential/config lookup. Keep the
    // model-visible result generic so this boundary cannot accidentally
    // expose a secret-bearing error string.
    let auth = catalog
        .resolve_auth(PROVIDER_ID)
        .map_err(|_| "resolve OpenAI web-search credentials failed".to_owned())?;
    let Some(auth) = auth.filter(|auth| !auth.is_ambient()) else {
        return Ok(None);
    };
    // Web search sends this credential to the official endpoint. A provider
    // routed elsewhere (a gateway or proxy route, whose key may be a
    // placeholder or the gateway's own) must not be paired with it
    // (pi-web-access #370).
    let base_url = catalog
        .provider(PROVIDER_ID)
        .map(|provider| provider.base_url)
        .unwrap_or_default();
    if !webaccess::is_official_openai_base_url(&base_url) {
        return Ok(None);
    }
    let Some(api_key) = auth
        .api_key()
        .map(str::trim)
        .filter(|api_key| !api_key.is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(webaccess::OpenAIAuth {
        api_key: api_key.to_owned(),
        model: web_search_model(catalog, PROVIDER_ID),
        headers: auth.headers().clone(),
    }))
}

/// The hosted-search model for a provider: its newest Luna model by
/// pi-web-access's preference order, never a price tier such as `-pro`.
fn web_search_model(catalog: &Catalog, provider_id: &str) -> String {
    catalog
        .provider(provider_id)
        .and_then(|provider| {
            let models = provider.models();
            webaccess::pick_search_model(models.iter().map(|model| model.id.as_str()))
        })
        .unwrap_or_else(|| webaccess::DEFAULT_SEARCH_MODEL.to_owned())
}

/// Applies a model change after resolving the exact catalog reference.
///
/// The caller normally persists this through `SessionRuntime`'s agent event
/// subscription, so direct state changes still round-trip in session logs.
pub fn set_model(
    runtime: &SessionRuntime,
    catalog: &Catalog,
    reference: &str,
) -> Result<llm::Model> {
    let resolved = catalog
        .resolve_model(reference)
        .map_err(|error| RuntimeError::Catalog(error.to_string()))?;
    let (model, _) = resolved.into_parts();
    let cur_thinking = runtime.agent().state().thinking_level;
    runtime.agent().set_model(model.clone());
    if !cur_thinking.is_empty() {
        let clamped = stream::clamp_thinking_level(&model, &cur_thinking);
        if clamped != cur_thinking {
            runtime.agent().set_thinking_level(clamped.clone());
            let supported = stream::supported_thinking_levels(&model).join(", ");
            runtime.notice_sender().push(
                "Model",
                format!(
                    "Requested thinking effort {cur_thinking:?} is not supported by {}/{}; using effective level {clamped:?} (supported: {supported}).",
                    model.provider, model.id
                ),
            );
        }
    }
    let _ = config::write_default_model(&format!("{}/{}", model.provider, model.id));
    Ok(model)
}

/// Resolves a resource invocation before it reaches the agent.
pub fn expand_resource_input(resources: &ResourceSet, input: &str) -> Result<Option<String>> {
    match resources
        .expand_input(input)
        .map_err(|error| RuntimeError::Resource(error.to_string()))?
    {
        resources::Expansion::NotResource => Ok(None),
        resources::Expansion::Template { text, .. } | resources::Expansion::Skill { text, .. } => {
            Ok(Some(text))
        }
    }
}

fn lock_resources(resources: &Mutex<ResourceSet>) -> std::sync::MutexGuard<'_, ResourceSet> {
    resources
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_value<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Builds the short status text shown after opening a session.
pub fn session_banner(runtime: &SessionRuntime) -> Option<String> {
    runtime.handle().map(|handle| {
        let action = if runtime.resumed() {
            "resumed"
        } else {
            "recording"
        };
        format!("{action} session {}", short_id(&handle.id))
    })
}

/// Drains non-fatal lifecycle notices into display strings.
pub fn drain_session_notices(runtime: &SessionRuntime) -> Vec<String> {
    runtime
        .drain_notices()
        .into_iter()
        .map(|notice| format!("{}: {}", notice.kind, notice.text))
        .collect()
}

fn parse_session_flags(arguments: &[String], config: &mut SessionConfig) -> Result<Vec<String>> {
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--" {
            return Ok(arguments[index + 1..].to_vec());
        }
        if argument == "-" || !argument.starts_with('-') {
            return Ok(arguments[index..].to_vec());
        }

        let raw = argument.trim_start_matches('-');
        if raw.is_empty() {
            return Ok(arguments[index..].to_vec());
        }
        let (name, inline_value) = raw
            .split_once('=')
            .map_or((raw, None), |(name, value)| (name, Some(value)));

        let mut next_value = || {
            if let Some(value) = inline_value {
                return Ok(value.to_owned());
            }
            index += 1;
            arguments
                .get(index)
                .cloned()
                .ok_or_else(|| RuntimeError::Usage(format!("-{name} needs a value")))
        };

        match name {
            "m" | "model" => {
                config.model_ref = next_value()?;
                config.model_from_flag = true;
            }
            "s" | "system" => config.system_prompt = next_value()?,
            "thinking" => config.thinking = next_value()?,
            "C" => config.workdir = PathBuf::from(next_value()?),
            "session" => config.session_ref = Some(next_value()?),
            "name" => config.session_name = Some(next_value()?),
            "sessions-dir" => config.sessions_dir = Some(PathBuf::from(next_value()?)),
            "tools" => {
                config.enable_tools = bool_value(name, inline_value)?;
                config.tools_from_flag = true;
            }
            "ralph" => {
                config.enable_ralph = bool_value(name, inline_value)?;
                config.ralph_from_flag = true;
            }
            "planner" | "plan" => config.enable_planner = bool_value(name, inline_value)?,
            // pi-claude-code-tui's line-mode look was never implemented;
            // the flag is still accepted so existing scripts keep working.
            "claude-tui" => {
                bool_value(name, inline_value)?;
            }
            "fullscreen" => config.fullscreen = bool_value(name, inline_value)?,
            "continue" => config.continue_session = bool_value(name, inline_value)?,
            "resume" => config.resume = bool_value(name, inline_value)?,
            "no-session" => config.no_session = bool_value(name, inline_value)?,
            "read-only" => config.read_only = bool_value(name, inline_value)?,
            "quiet" => config.quiet = bool_value(name, inline_value)?,
            "advisor" => {
                config.advisor = if bool_value(name, inline_value)? {
                    AdvisorUse::On
                } else {
                    AdvisorUse::Off
                };
            }
            "auto" => {
                config.auto_mode = Some(match inline_value {
                    None => crate::auto_config::OperatingMode::Assisted,
                    Some("false" | "0" | "off" | "manual") => {
                        crate::auto_config::OperatingMode::Manual
                    }
                    Some("true" | "1" | "on" | "assisted") => {
                        crate::auto_config::OperatingMode::Assisted
                    }
                    Some("full") => crate::auto_config::OperatingMode::Full,
                    Some(other) => {
                        return Err(RuntimeError::Usage(format!(
                            "-auto takes manual, assisted, or full (got {other:?})"
                        )));
                    }
                });
            }
            "agent-permissions" => {
                let value = next_value()?;
                config.agent_permissions =
                    crate::agents::Permissions::parse(&value).ok_or_else(|| {
                        RuntimeError::Usage(format!(
                            "-agent-permissions takes ask or full, not {value:?}"
                        ))
                    })?;
                config.permissions_from_flag = true;
            }
            // The name two of the agents give it themselves.
            "yolo" => {
                config.agent_permissions = if bool_value(name, inline_value)? {
                    crate::agents::Permissions::Full
                } else {
                    crate::agents::Permissions::Ask
                };
                config.permissions_from_flag = true;
            }
            unknown => {
                return Err(RuntimeError::Usage(format!("unknown flag -{unknown}")));
            }
        }
        index += 1;
    }
    Ok(Vec::new())
}

fn bool_value(name: &str, inline: Option<&str>) -> Result<bool> {
    let Some(value) = inline else {
        return Ok(true);
    };
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
        _ => Err(RuntimeError::Usage(format!(
            "invalid boolean value {value:?} for -{name}"
        ))),
    }
}

fn thinking_level_names() -> [&'static str; 7] {
    [
        llm::THINKING_OFF,
        llm::THINKING_MINIMAL,
        llm::THINKING_LOW,
        llm::THINKING_MEDIUM,
        llm::THINKING_HIGH,
        llm::THINKING_XHIGH,
        llm::THINKING_MAX,
    ]
}

/// Resolves the configured working directory exactly as session construction
/// does, without canonicalizing it away from the persisted session shard.
/// Sharing the session store's normalisation is what keeps `-workdir ./x/`
/// and `-workdir x` on one shard.
pub fn absolute_workdir(workdir: &Path) -> Result<PathBuf> {
    Ok(crate::sessionlog::try_absolute_path(workdir)?)
}

fn short_id(id: &str) -> &str {
    crate::sessionlog::short_id(id)
}

/// Removes the old standalone-model file only when it is blank. This helper
/// makes startup cleanup safe to call without ever destroying a remembered
/// model selected by another process.
pub fn remove_empty_default_model_file() -> Result<bool> {
    let path = config::default_model_path();
    let Ok(contents) = fs::read(&path) else {
        return Ok(false);
    };
    if !contents.iter().all(u8::is_ascii_whitespace) {
        return Ok(false);
    }
    fs::remove_file(path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn run_parses_shared_flags_and_keeps_positional_prompt() {
        let invocation = parse_run(&arguments(&[
            "-m",
            "openai/gpt-5.6-terra",
            "-s",
            "be brief",
            "-thinking",
            "high",
            "-tools",
            "-ralph",
            "-planner",
            "-claude-tui",
            "-C",
            "/tmp/work",
            "trailing",
            "prompt",
        ]))
        .expect("parse");

        assert_eq!(invocation.kind, InvocationKind::Run);
        assert_eq!(invocation.config.model_ref, "openai/gpt-5.6-terra");
        assert!(invocation.config.model_from_flag);
        assert_eq!(invocation.config.system_prompt, "be brief");
        assert_eq!(invocation.config.thinking, "high");
        assert!(invocation.config.enable_tools);
        assert!(invocation.config.enable_ralph);
        assert!(invocation.config.enable_planner);
        assert_eq!(invocation.config.workdir, PathBuf::from("/tmp/work"));
        assert_eq!(invocation.prompt.as_deref(), Some("trailing prompt"));
        assert!(invocation.config.no_session);
    }

    #[test]
    fn chat_defaults_enable_tools_ralph_and_fullscreen_with_opt_out() {
        let invocation = parse_chat(&arguments(&[
            "-tools=false",
            "-ralph=false",
            "-fullscreen=false",
        ]))
        .expect("parse");

        assert!(!invocation.config.enable_tools);
        assert!(!invocation.config.enable_ralph);
        assert!(!invocation.config.fullscreen);
        assert!(invocation.config.load_planner);
    }

    #[test]
    fn chat_without_tools_leaves_ralph_off_unless_asked_for() {
        let invocation = parse_chat(&arguments(&["-tools=false"])).expect("parse");
        assert!(!invocation.config.enable_tools);
        assert!(!invocation.config.enable_ralph);

        let invocation = parse_chat(&arguments(&["-tools=false", "-ralph"])).expect("parse");
        assert!(invocation.config.enable_ralph);

        let invocation = parse_chat(&arguments(&[])).expect("parse");
        assert!(invocation.config.enable_ralph);
    }

    #[test]
    fn the_advisor_follows_the_settings_unless_a_flag_decides() {
        // Interactive sessions use it as saved; `run` only where the saved
        // settings allow unattended use.
        let chat = parse_chat(&arguments(&[])).expect("parse");
        assert_eq!(chat.config.advisor, AdvisorUse::Settings);
        let run = parse_run(&arguments(&["do it"])).expect("parse");
        assert_eq!(run.config.advisor, AdvisorUse::NonInteractive);

        for (flag, expected) in [
            ("-advisor", AdvisorUse::On),
            ("-advisor=true", AdvisorUse::On),
            ("-advisor=false", AdvisorUse::Off),
        ] {
            let chat = parse_chat(&arguments(&[flag])).expect("parse");
            assert_eq!(chat.config.advisor, expected, "{flag}");
            let run = parse_run(&arguments(&[flag, "do it"])).expect("parse");
            assert_eq!(run.config.advisor, expected, "{flag}");
        }
        // A session built without the command line never has one.
        assert_eq!(SessionConfig::default().advisor, AdvisorUse::Off);
    }

    #[test]
    fn run_does_not_disable_requested_session_recording() {
        let invocation =
            parse_run(&arguments(&["-continue", "-name", "nightly", "build this"])).expect("parse");

        assert!(invocation.config.continue_session);
        assert_eq!(invocation.config.session_name.as_deref(), Some("nightly"));
        assert!(!invocation.config.no_session);
        assert_eq!(
            session_selection(&invocation.config).expect("selection"),
            SessionSelection::Continue
        );
    }

    #[test]
    fn contradictions_and_unknown_thinking_levels_are_rejected() {
        for arguments in [
            arguments(&["-no-session", "-continue", "prompt"]),
            arguments(&["-no-session", "-session", "abc", "prompt"]),
            arguments(&["-continue", "-session", "abc", "prompt"]),
            arguments(&["-resume", "-continue", "prompt"]),
            arguments(&["-thinking", "hihg", "prompt"]),
        ] {
            assert!(parse_run(&arguments).is_err(), "{arguments:?}");
        }
    }

    /// Full permissions are a flag, for the session it starts. They are for
    /// an agent that acts, so they do not go with tools switched off.
    #[test]
    fn full_permissions_are_a_flag_and_do_not_go_with_tools_off() {
        use crate::agents::Permissions;
        let run = |flags: &[&str]| parse_run(&arguments(flags));
        let level = |flags: &[&str]| run(flags).expect("parse").config.agent_permissions;
        assert_eq!(level(&["prompt"]), Permissions::Ask);
        assert_eq!(level(&["-yolo", "prompt"]), Permissions::Full);
        assert_eq!(level(&["-yolo=false", "prompt"]), Permissions::Ask);
        assert_eq!(
            level(&["-agent-permissions", "full", "prompt"]),
            Permissions::Full
        );
        assert_eq!(
            level(&["-agent-permissions", "ask", "prompt"]),
            Permissions::Ask
        );
        assert!(run(&["-agent-permissions", "everything", "prompt"]).is_err());

        let error = run(&["-yolo", "-tools=false", "prompt"]).expect_err("opposites");
        assert!(error.to_string().contains("-tools=false"), "{error}");
        assert!(parse_chat(&arguments(&["-tools=false", "-agent-permissions", "full"])).is_err());
        // Tools switched off without full permissions is an ordinary wish.
        assert!(run(&["-tools=false", "prompt"]).is_ok());

        // Said, tools are as said; unsaid, it is for the session to settle
        // once it knows whether its model is an agent.
        assert!(
            run(&["-yolo", "-tools", "prompt"])
                .expect("parse")
                .config
                .enable_tools
        );
        let unsaid = run(&["-yolo", "prompt"]).expect("parse").config;
        assert!(!unsaid.enable_tools);
        assert!(!unsaid.tools_from_flag);
    }

    /// With a coding agent, full permissions bring tools with them: an
    /// agent given none is only consulted, read-only, which is the opposite
    /// of what was asked. No other model gets tools this way.
    #[test]
    fn full_permissions_give_an_agent_its_tools_and_no_other_model() {
        use crate::agents::Permissions;
        // "Installed": any program that exists stands in for the agent's.
        let program = std::env::current_exe()
            .expect("test binary")
            .to_string_lossy()
            .into_owned();
        let catalog = Catalog::with_environment(
            None,
            Arc::new(move |name| match name {
                "OPENAI_API_KEY" => Some("test-key".to_owned()),
                name if name == crate::agents_muse::BINARY_ENVIRONMENT => Some(program.clone()),
                _ => None,
            }),
        )
        .expect("catalog");
        let openai = format!(
            "openai/{}",
            catalog
                .provider("openai")
                .and_then(|provider| provider.models().last().map(|model| model.id.clone()))
                .expect("OpenAI model")
        );
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-runtime-yolo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("workspace");
        // Whether a session started like `goshcoder run` has tools.
        let tools = |model: &str, permissions: Permissions| {
            let mut prepared = prepare_session(
                &catalog,
                SessionConfig {
                    model_ref: model.to_owned(),
                    workdir: directory.clone(),
                    no_session: true,
                    agent_permissions: permissions,
                    // As `-yolo` or `-agent-permissions` on the command line.
                    permissions_from_flag: true,
                    ..SessionConfig::default()
                },
                None,
                Vec::new(),
            )
            .expect("a session");
            let has = !prepared.runtime.agent().state().tools.is_empty();
            assert_eq!(has, prepared.config.enable_tools);
            prepared.runtime.close().expect("close session");
            has
        };
        assert!(tools("muse-code/default", Permissions::Full));
        assert!(!tools("muse-code/default", Permissions::Ask));
        assert!(!tools(&openai, Permissions::Full));
        std::fs::remove_dir_all(directory).expect("remove workspace");
    }

    #[test]
    fn run_refuses_an_interactive_resume_picker() {
        let error = parse_run(&arguments(&["-resume", "prompt"])).expect_err("must fail");
        assert!(error.to_string().contains("interactive"));
    }

    #[test]
    fn double_dash_keeps_dash_prefixed_prompt_text() {
        let invocation = parse_run(&arguments(&["--", "--not-a-flag", "text"])).expect("parse");
        assert_eq!(invocation.prompt.as_deref(), Some("--not-a-flag text"));
    }

    #[test]
    fn bool_parser_matches_go_flag_spellings() {
        assert!(bool_value("tools", Some("TRUE")).expect("true"));
        assert!(!bool_value("tools", Some("0")).expect("false"));
        assert!(bool_value("tools", None).expect("implicit"));
        assert!(bool_value("tools", Some("perhaps")).is_err());
    }

    #[test]
    fn session_selection_favors_no_session_before_other_defaulting() {
        assert_eq!(
            session_selection(&SessionConfig {
                no_session: true,
                ..SessionConfig::default()
            })
            .expect("selection"),
            SessionSelection::NoSession
        );
        assert_eq!(
            session_selection(&SessionConfig {
                session_ref: Some("abc".to_owned()),
                ..SessionConfig::default()
            })
            .expect("selection"),
            SessionSelection::Session("abc".to_owned())
        );
    }

    #[test]
    fn short_ids_do_not_split_utf8() {
        assert_eq!(short_id("你好世界你好"), "你好世界");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn absolute_workdir_normalizes_exactly_like_the_session_store() {
        let temp = std::env::temp_dir();
        let spelled = temp.join("work").join("..").join("project").join(".");
        let cleaned = absolute_workdir(&spelled).expect("absolute");
        assert_eq!(
            cleaned,
            crate::sessionlog::clean_path(&temp.join("project"))
        );
        assert_eq!(
            crate::sessionlog::Store::dir_name(&spelled),
            crate::sessionlog::Store::dir_name(&cleaned)
        );

        let relative = absolute_workdir(Path::new("./src/..")).expect("relative");
        assert!(relative.is_absolute());
        assert_eq!(relative, crate::sessionlog::absolute_path(Path::new(".")));
    }

    fn catalog_with_keys(keys: &'static [&'static str]) -> Catalog {
        Catalog::with_environment(
            None,
            Arc::new(move |name| keys.contains(&name).then(|| "test-key".to_owned())),
        )
        .expect("catalog")
    }

    #[test]
    fn unconfigured_setup_is_reported_as_no_default_model_rather_than_an_error() {
        let catalog = catalog_with_keys(&[]);
        assert_eq!(
            optional_default_chat_model_reference(&catalog, None, "").expect("lookup"),
            None
        );
        let error = default_chat_model_reference(&catalog, None, "")
            .expect_err("nothing is authenticated")
            .to_string();
        assert!(error.contains("no authenticated model"), "{error}");
        assert!(!model_is_selected(&unselected_model()));
    }

    #[test]
    fn a_stale_environment_model_is_skipped_and_reported() {
        let catalog = catalog_with_keys(&["OPENAI_API_KEY"]);
        let fallback = optional_default_chat_model_reference(&catalog, None, "").expect("lookup");
        assert!(fallback.is_some());
        assert_eq!(
            optional_default_chat_model_reference(&catalog, Some("nope/missing"), "")
                .expect("a stale value must not fail startup"),
            fallback
        );
        let config = SessionConfig::default();
        assert_eq!(
            ignored_environment_model(&catalog, &config, Some(" nope/missing ")).as_deref(),
            Some("nope/missing")
        );
        // A valid value is used and not reported; `-m` makes it irrelevant.
        let valid = fallback.as_deref().expect("fallback model");
        assert_eq!(
            optional_default_chat_model_reference(&catalog, Some(valid), "").expect("lookup"),
            Some(valid.to_owned())
        );
        assert_eq!(
            ignored_environment_model(&catalog, &config, Some(valid)),
            None
        );
        let explicit = SessionConfig {
            model_ref: valid.to_owned(),
            ..SessionConfig::default()
        };
        assert_eq!(
            ignored_environment_model(&catalog, &explicit, Some("nope/missing")),
            None
        );
    }

    /// A catalog in which Claude was signed in by an earlier version: the
    /// login is still stored, and API keys for Anthropic and OpenAI are in
    /// the environment.
    fn catalog_with_a_retired_claude_login(openai: bool) -> Catalog {
        let store = Arc::new(crate::catalog::CredentialStore::in_memory());
        store
            .put(
                "anthropic",
                crate::catalog::Credential::oauth("sk-ant-oat01-access", "refresh", i64::MAX),
            )
            .expect("store");
        Catalog::with_environment(
            Some(store),
            Arc::new(move |name| match name {
                "ANTHROPIC_API_KEY" => Some("sk-ant-api03-key".to_owned()),
                "OPENAI_API_KEY" if openai => Some("test-key".to_owned()),
                _ => None,
            }),
        )
        .expect("catalog")
    }

    fn first_model_reference(catalog: &Catalog, provider: &str) -> String {
        let model = catalog
            .provider(provider)
            .and_then(|provider| provider.models().into_iter().next())
            .expect("a model");
        format!("{provider}/{}", model.id)
    }

    /// A default model on a provider whose credential is a sign-in
    /// GoshCoder no longer performs is passed over, as any model without
    /// credentials is, but never without saying so: the session would
    /// otherwise start on another provider, or on the API key behind the
    /// login, with nobody having chosen that.
    #[test]
    fn a_default_model_behind_a_retired_login_is_passed_over_out_loud() {
        let catalog = catalog_with_a_retired_claude_login(true);
        let claude = first_model_reference(&catalog, "anthropic");
        let retired = catalog.retired_login("anthropic").expect("explained");

        // The session starts on OpenAI's model, not on the Anthropic key.
        let started = optional_default_chat_model_reference(&catalog, None, &claude)
            .expect("lookup")
            .expect("a model");
        assert!(started.starts_with("openai/"), "{started}");
        assert_eq!(
            passed_over_default_model(&catalog, None, &claude),
            Some((claude.clone(), retired.clone()))
        );
        // `GOSHCODER_MODEL` is read first, and reported the same way.
        assert_eq!(
            passed_over_default_model(&catalog, Some(&format!(" {claude} ")), &started),
            Some((claude.clone(), retired.clone()))
        );
        // A default that resolves is the model used: nothing to report.
        assert_eq!(passed_over_default_model(&catalog, None, &started), None);
        assert_eq!(
            passed_over_default_model(&catalog, Some(&started), &claude),
            None
        );
        assert_eq!(passed_over_default_model(&catalog, None, ""), None);
        assert_eq!(
            passed_over_default_model(&catalog, None, "nope/missing"),
            None
        );

        // A run that must have a model, and that nobody watches start, is
        // refused rather than moved to OpenAI's key.
        let error = default_chat_model_reference(&catalog, None, &claude)
            .expect_err("refused")
            .to_string();
        assert!(error.contains(&retired), "{error}");
        assert!(error.ends_with("pass -m provider/model."), "{error}");
        assert_eq!(
            default_chat_model_reference(&catalog, None, &started).expect("a working default"),
            started
        );

        // With nothing else to start on, the refusal gives the reason too.
        let alone = catalog_with_a_retired_claude_login(false);
        assert_eq!(
            optional_default_chat_model_reference(&alone, None, &claude).expect("lookup"),
            None,
            "the API key behind the login is not used"
        );
        let error = default_chat_model_reference(&alone, None, &claude)
            .expect_err("refused")
            .to_string();
        assert!(error.contains(&retired), "{error}");
        assert!(error.contains(&claude), "{error}");
        assert!(!error.contains("sk-ant"), "{error}");
        // Naming the model outright is refused with the same reason.
        let error = session_options(
            &alone,
            &SessionConfig {
                model_ref: claude.clone(),
                no_session: true,
                ..SessionConfig::default()
            },
            std::env::temp_dir(),
            String::new(),
            Vec::new(),
            None,
        )
        .err()
        .expect("refused")
        .to_string();
        assert!(error.contains(&retired), "{error}");
    }

    /// The same holds for the two providers whose sign-in went in 2.0.0 and
    /// that still take a key: a Grok or Kimi Code login left in `auth.json`
    /// is why the default model is passed over, said with where the plan is
    /// used now, and a run nobody watches is refused rather than moved to the
    /// key in the environment or to another provider.
    #[test]
    fn a_default_model_behind_a_retired_grok_or_kimi_login_is_passed_over_out_loud() {
        for (provider, variable, agent) in [
            ("xai", "XAI_API_KEY", "grok-build/default"),
            ("kimi-coding", "KIMI_API_KEY", "kimi-cli/default"),
        ] {
            let store = Arc::new(crate::catalog::CredentialStore::in_memory());
            store
                .put(
                    provider,
                    crate::catalog::Credential::oauth("access", "refresh", i64::MAX),
                )
                .expect("store");
            let catalog = Catalog::with_environment(
                Some(store),
                Arc::new(move |name| {
                    (name == variable || name == "OPENAI_API_KEY").then(|| "test-key".to_owned())
                }),
            )
            .expect("catalog");
            let reference = first_model_reference(&catalog, provider);
            let retired = catalog.retired_login(provider).expect("explained");
            assert!(retired.contains(&format!("`-m {agent}`")), "{retired}");

            let started = optional_default_chat_model_reference(&catalog, None, &reference)
                .expect("lookup")
                .expect("a model");
            assert!(started.starts_with("openai/"), "{started}");
            // The notice names it, and that it spends from a key.
            assert_eq!(
                started_instead(&catalog, Some(&started)),
                format!(
                    "This session starts on {started} instead, which uses: API key from OPENAI_API_KEY (metered API usage). `/model` chooses another."
                )
            );
            assert_eq!(
                passed_over_default_model(&catalog, None, &reference),
                Some((reference.clone(), retired.clone()))
            );
            assert_eq!(
                default_chat_model_reference(&catalog, None, &reference)
                    .expect_err("refused")
                    .to_string(),
                format!(
                    "{reference}, the default model, cannot be used. {retired} To run on another model, pass -m provider/model."
                )
            );
        }
    }

    /// A default model on a provider this version no longer has is an
    /// unknown model, and is passed over like one, but never without saying
    /// so: the provider signed in to a plan, and the session would otherwise
    /// start on an API key with nobody having chosen that.
    #[test]
    fn a_default_model_on_a_removed_provider_is_passed_over_out_loud() {
        let catalog = catalog_with_keys(&["OPENAI_API_KEY"]);
        let openai = first_model_reference(&catalog, "openai");
        for (reference, agent) in [
            ("openai-codex/gpt-6.2-sol", "codex-cli/default"),
            ("github-copilot/claude-sonnet-5", "copilot-cli/default"),
            ("grok-cli/grok-4.3", "grok-build/default"),
            ("meta-muse/muse-spark-1.3", "muse-code/default"),
        ] {
            let provider = reference.split_once('/').expect("qualified").0;
            let removed = crate::catalog::removed_provider(provider).expect("removed");
            assert!(removed.ends_with(&format!("`-m {agent}`.")), "{removed}");

            // An interactive session starts on what is configured.
            let started = optional_default_chat_model_reference(&catalog, None, reference)
                .expect("lookup")
                .expect("a model");
            assert!(started.starts_with("openai/"), "{started}");
            // The notice says so, and how that model is paid for: the plan
            // is not what this session spends from.
            assert_eq!(
                started_instead(&catalog, Some(&started)),
                format!(
                    "This session starts on {started} instead, which uses: API key from OPENAI_API_KEY (metered API usage). `/model` chooses another."
                )
            );
            assert_eq!(
                started_instead(&catalog_with_keys(&[]), None),
                "This session starts with no model selected."
            );
            // And is told why, whether the model was remembered or named in
            // `GOSHCODER_MODEL`.
            let said = Some((reference.to_owned(), removed.clone()));
            assert_eq!(passed_over_default_model(&catalog, None, reference), said);
            assert_eq!(
                passed_over_default_model(&catalog, Some(reference), &openai),
                said
            );
            // A default that resolves ahead of it is the model used.
            assert_eq!(
                passed_over_default_model(&catalog, Some(&openai), reference),
                None
            );

            // `goshcoder run` without -m is refused, not moved to OpenAI.
            for (environment, remembered) in [(None, reference), (Some(reference), openai.as_str())]
            {
                assert_eq!(
                    default_chat_model_reference(&catalog, environment, remembered)
                        .expect_err("refused")
                        .to_string(),
                    format!(
                        "{reference}, the default model, cannot be used. {removed} To run on another model, pass -m provider/model."
                    )
                );
            }
            // Naming the model outright is an unknown model, with the same
            // pointer.
            let error = session_options(
                &catalog,
                &SessionConfig {
                    model_ref: reference.to_owned(),
                    no_session: true,
                    ..SessionConfig::default()
                },
                std::env::temp_dir(),
                String::new(),
                Vec::new(),
                None,
            )
            .err()
            .expect("refused")
            .to_string();
            assert_eq!(error, format!("unknown model {reference:?}. {removed}"));
        }
        // An unknown model of a provider that exists, or of one that never
        // did, is passed over as before.
        for reference in ["openai/no-such-model", "acme/model"] {
            assert_eq!(passed_over_default_model(&catalog, None, reference), None);
            assert_eq!(
                default_chat_model_reference(&catalog, None, reference).expect("the default"),
                optional_default_chat_model_reference(&catalog, None, "")
                    .expect("lookup")
                    .expect("a model")
            );
        }
    }

    /// A saved session opens whatever model it was held on. One on a model
    /// of a provider this version no longer has falls back to the session's
    /// model and says so, with where that provider's plan is used now; one
    /// on a provider whose sign-in is gone opens on its model and says why
    /// that cannot answer.
    #[test]
    fn a_session_saved_on_a_removed_provider_or_a_retired_login_still_opens() {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-runtime-saved-model-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let catalog = catalog_with_a_retired_claude_login(true);
        let openai = first_model_reference(&catalog, "openai");
        let claude = first_model_reference(&catalog, "anthropic");
        let responder: agent::AssistantResponder = Arc::new(|model, _, _| {
            Ok(llm::AssistantMessage {
                content: vec![llm::ContentBlock::text("answer")],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                stop_reason: "stop".to_owned(),
                timestamp: 1,
                ..llm::AssistantMessage::default()
            })
        });

        // What is said about the session's model and its credential; other
        // notices depend on the machine the test runs on.
        let said_about_the_model = |runtime: &SessionRuntime| {
            drain_session_notices(runtime)
                .into_iter()
                .filter(|notice| notice.starts_with("Session:") || notice.starts_with("Login:"))
                .collect::<Vec<_>>()
        };

        let moved = |held_on: &str| {
            let provider = held_on.split_once('/').expect("qualified").0;
            format!(
                "Session: this session was held on {held_on}, which is not available here; using {openai}. {}",
                crate::catalog::removed_provider(provider).expect("removed")
            )
        };
        assert_eq!(
            moved("openai-codex/gpt-6.2-sol"),
            format!(
                "Session: this session was held on openai-codex/gpt-6.2-sol, which is not available here; using {openai}. The openai-codex provider was removed in 2.0.0: GoshCoder no longer signs in to a ChatGPT plan. To use the plan, install Codex and run GoshCoder with `-m codex-cli/default`."
            )
        );
        for (held_on, expected, said) in [
            (
                "grok-cli/grok-4.3",
                openai.as_str(),
                moved("grok-cli/grok-4.3"),
            ),
            (
                "openai-codex/gpt-6.2-sol",
                openai.as_str(),
                moved("openai-codex/gpt-6.2-sol"),
            ),
            (
                "github-copilot/claude-sonnet-5",
                openai.as_str(),
                moved("github-copilot/claude-sonnet-5"),
            ),
            (
                claude.as_str(),
                claude.as_str(),
                format!(
                    "Login: {claude}, the model of this session, cannot be used. {}",
                    catalog.retired_login("anthropic").expect("explained")
                ),
            ),
        ] {
            let workdir = directory.join(held_on.replace('/', "-"));
            std::fs::create_dir_all(&workdir).expect("workspace");
            let config = SessionConfig {
                model_ref: openai.clone(),
                workdir: workdir.clone(),
                sessions_dir: Some(workdir.join("sessions")),
                ..SessionConfig::default()
            };
            let mut prepared = prepare_session(
                &catalog,
                config.clone(),
                Some(Arc::clone(&responder)),
                Vec::new(),
            )
            .expect("prepare recording session");
            assert!(said_about_the_model(&prepared.runtime).is_empty());
            // The model an earlier version recorded for this session.
            let (provider, id) = held_on.split_once('/').expect("qualified");
            let held = llm::Model {
                provider: provider.to_owned(),
                id: id.to_owned(),
                ..prepared.runtime.agent().state().model
            };
            prepared.runtime.agent().set_model(held);
            prepared.runtime.agent().prompt("question").expect("turn");
            prepared.runtime.close().expect("close session");
            drop(prepared);

            let mut continued = prepare_session(
                &catalog,
                SessionConfig {
                    continue_session: true,
                    ..config
                },
                Some(Arc::clone(&responder)),
                Vec::new(),
            )
            .expect("a saved session opens whatever it was held on");
            assert!(continued.runtime.resumed());
            let model = continued.runtime.agent().state().model;
            assert_eq!(format!("{}/{}", model.provider, model.id), expected);
            assert_eq!(said_about_the_model(&continued.runtime), [said]);
            continued.runtime.close().expect("close session");
        }
        std::fs::remove_dir_all(directory).expect("remove workspace");
    }

    #[test]
    fn a_freshly_authenticated_provider_gets_its_preferred_model() {
        let catalog = catalog_with_keys(&["OPENAI_API_KEY"]);
        assert_eq!(
            preferred_model_reference(&catalog, &["openai".to_owned()]).as_deref(),
            Some("openai/gpt-6.2-sol")
        );
        assert_eq!(
            optional_default_chat_model_reference(&catalog, None, "").expect("lookup"),
            Some("openai/gpt-6.2-sol".to_owned())
        );
        assert_eq!(preferred_model_reference(&catalog, &[]), None);
        // An uncurated provider still gets a startup default, but nothing to
        // auto-select after a login.
        let groq = ["groq".to_owned()];
        assert_eq!(curated_model_reference(&catalog, &groq), None);
        assert!(preferred_model_reference(&catalog, &groq).is_some());
    }

    /// Guards the onboarding path for every provider: a curated default must
    /// exist in the catalog and speak a supported protocol, and a key alone
    /// must configure every provider except the ones that need more.
    #[test]
    fn an_omniroute_gateway_starts_on_its_router() {
        let agent_dir =
            std::env::temp_dir().join(format!("goshcoder-omni-default-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        crate::omniroute::Config {
            server_url: "http://127.0.0.1:20999".to_owned(),
            models: ["alpha", "zeta"]
                .into_iter()
                .map(|id| crate::omniroute::Model {
                    id: id.to_owned(),
                    ..crate::omniroute::Model::default()
                })
                .collect(),
            ..crate::omniroute::Config::default()
        }
        .save(config::omni_route_path_in(&agent_dir))
        .expect("write omniroute.json");
        let catalog = Catalog::with_environment(None, Arc::new(|_| None))
            .expect("catalog")
            .with_dynamic_paths(crate::catalog::DynamicPaths::for_agent_dir(&agent_dir));
        assert_eq!(
            preferred_model_reference(&catalog, &["omni".to_owned()]).as_deref(),
            Some("omni/auto"),
            "not whichever synced model sorts last"
        );
        std::fs::remove_dir_all(agent_dir).ok();
    }

    #[test]
    fn curated_defaults_exist_and_a_key_configures_every_plain_provider() {
        let store = Arc::new(crate::catalog::CredentialStore::in_memory());
        let bare = Catalog::with_environment(None, Arc::new(|_| None)).expect("catalog");
        for provider_id in bare.provider_ids() {
            store
                .put(
                    &provider_id,
                    crate::catalog::Credential::api_key("test-key"),
                )
                .expect("store key");
        }
        let catalog = Catalog::with_environment(Some(store), Arc::new(|_| None)).expect("catalog");

        for (provider_id, model_id) in CURATED_MODELS {
            let model = catalog.model(provider_id, model_id).unwrap_or_else(|| {
                panic!("curated {provider_id}/{model_id} is not in the catalog")
            });
            assert!(
                crate::providers::supports_api(&model.api),
                "curated {provider_id}/{model_id} speaks unsupported protocol {}",
                model.api
            );
        }

        let mut unconfigured = Vec::new();
        for provider_id in catalog.provider_ids() {
            if !catalog.is_configured(&provider_id).expect("configured") {
                unconfigured.push(provider_id);
                continue;
            }
            if let Some(reference) =
                curated_model_reference(&catalog, std::slice::from_ref(&provider_id))
            {
                catalog
                    .resolve_model(&reference)
                    .unwrap_or_else(|error| panic!("{reference}: {error}"));
            }
        }
        // Cloudflare needs an account (and gateway) id, which `auth set`
        // prompts for; Aperture is configured by its gateway; the rest are
        // coding agents, which have to be installed.
        assert_eq!(
            unconfigured,
            [
                "antigravity",
                "aperture",
                "claude-code",
                "cloudflare-ai-gateway",
                "cloudflare-workers-ai",
                "codex-cli",
                "copilot-cli",
                "devin-cli",
                "grok-build",
                "kimi-cli",
                "kiro-cli",
                "mistral-vibe",
                "muse-code",
                "opencode-cli"
            ]
        );
    }

    #[test]
    fn chat_opens_on_the_unselected_model_only_when_allowed() {
        let catalog = catalog_with_keys(&[]);
        let cwd = std::env::temp_dir();
        let refused = SessionConfig {
            no_session: true,
            ..SessionConfig::default()
        };
        assert!(
            session_options(
                &catalog,
                &refused,
                cwd.clone(),
                String::new(),
                Vec::new(),
                None
            )
            .is_err()
        );
        let allowed = SessionConfig {
            no_session: true,
            allow_unselected_model: true,
            ..SessionConfig::default()
        };
        let options = session_options(&catalog, &allowed, cwd, String::new(), Vec::new(), None)
            .expect("chat opens without a model");
        assert!(!model_is_selected(&options.model));
        assert_eq!(options.thinking_level, llm::THINKING_OFF);
    }

    #[test]
    fn coding_sessions_register_native_web_search_in_the_prompt_and_tool_set() {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|name| (name == "OPENAI_API_KEY").then(|| "test-key".to_owned())),
        )
        .expect("catalog");
        let model_id = catalog
            .provider("openai")
            .and_then(|provider| provider.models().last().map(|model| model.id.clone()))
            .expect("OpenAI model");
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-runtime-web-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("workspace");

        let mut prepared = prepare_session(
            &catalog,
            SessionConfig {
                model_ref: format!("openai/{model_id}"),
                workdir: directory.clone(),
                enable_tools: true,
                no_session: true,
                ..SessionConfig::default()
            },
            None,
            Vec::new(),
        )
        .expect("prepare coding session");
        let state = prepared.runtime.agent().state();

        assert!(state.tools.iter().any(|tool| tool.name == "web_search"));
        assert!(state.system_prompt.contains("web_search"));

        prepared.runtime.close().expect("close session");
        std::fs::remove_dir_all(directory).expect("remove workspace");
    }

    #[test]
    fn web_search_auth_uses_the_official_key_and_a_luna_search_model() {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|name| (name == "OPENAI_API_KEY").then(|| "test-key".to_owned())),
        )
        .expect("catalog");
        let auth = resolve_web_search_auth(&catalog, &agent::CancellationToken::default())
            .expect("resolve")
            .expect("OpenAI key resolves");
        assert_eq!(auth.api_key, "test-key");
        assert!(
            auth.model.contains("luna"),
            "search model should be the low-cost Luna tier, got {}",
            auth.model
        );
        // Lexical order would end on gpt-realtime-*; the old fallback took it.
        let openai_ids = catalog
            .provider("openai")
            .expect("openai provider")
            .models()
            .into_iter()
            .map(|model| model.id)
            .collect::<Vec<_>>();
        let chosen = web_search_model(&catalog, "openai");
        assert!(openai_ids.contains(&chosen));
        assert!(!chosen.contains("realtime") && !chosen.ends_with("-pro"));

        let cancelled = agent::CancellationToken::default();
        cancelled.cancel();
        assert!(resolve_web_search_auth(&catalog, &cancelled).is_err());

        let keyless = Catalog::with_environment(None, Arc::new(|_| None)).expect("catalog");
        assert!(
            resolve_web_search_auth(&keyless, &agent::CancellationToken::default())
                .expect("resolve")
                .is_none()
        );
    }

    #[test]
    fn web_search_auth_skips_an_openai_provider_routed_through_a_gateway() {
        let agent_dir = std::env::temp_dir().join(format!(
            "goshcoder-runtime-web-search-route-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        aperture::save_config(
            config::aperture_path_in(&agent_dir),
            &aperture::Config {
                base_url: "http://127.0.0.1:20998".to_owned(),
                onboarding_done: Some(true),
                proxy: Some(aperture::ProxyConfig {
                    enabled: Some(true),
                    upstream_providers: Some(vec![aperture::ProxiedProviderConfig {
                        id: "openai".to_owned(),
                        ..aperture::ProxiedProviderConfig::default()
                    }]),
                }),
                ..aperture::Config::default()
            },
        )
        .expect("write aperture.json");
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|name| (name == "OPENAI_API_KEY").then(|| "real-key".to_owned())),
        )
        .expect("catalog")
        .with_dynamic_paths(crate::catalog::DynamicPaths::for_agent_dir(&agent_dir));
        assert_ne!(
            catalog.provider("openai").expect("openai").base_url,
            "https://api.openai.com/v1",
            "the route must be active for this test to mean anything"
        );

        let resolved = resolve_web_search_auth(&catalog, &agent::CancellationToken::default())
            .expect("resolve");
        let _ = std::fs::remove_dir_all(&agent_dir);
        assert!(
            resolved.is_none(),
            "a gateway-routed credential must not be sent to api.openai.com"
        );
    }

    /// A catalog with one API key, whose agent directory is `agent_dir`.
    fn catalog_in(agent_dir: &Path) -> (Catalog, String) {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|name| match name {
                "OPENAI_API_KEY" => Some("test-key".to_owned()),
                "MCP_TEST_TOKEN" => Some("s3cret-token".to_owned()),
                _ => None,
            }),
        )
        .expect("catalog")
        .with_dynamic_paths(crate::catalog::DynamicPaths::for_agent_dir(agent_dir));
        let model = catalog
            .provider("openai")
            .and_then(|provider| provider.models().last().map(|model| model.id.clone()))
            .expect("OpenAI model");
        (catalog, format!("openai/{model}"))
    }

    /// A model that calls `tool` once and then says it is done, and what
    /// each of its requests was offered: the tools and the system prompt.
    #[allow(clippy::type_complexity)]
    fn model_calling(
        tool: &str,
        arguments: serde_json::Value,
    ) -> (
        agent::AssistantResponder,
        Arc<Mutex<Vec<(Vec<llm::Tool>, String)>>>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let tool = tool.to_owned();
        let responder: agent::AssistantResponder = Arc::new(move |_, context, _| {
            let mut seen = lock_value(&seen);
            seen.push((context.tools.clone(), context.system_prompt.clone()));
            Ok(if seen.len() == 1 {
                llm::AssistantMessage {
                    content: vec![llm::ContentBlock::ToolCall(llm::ToolCall {
                        id: "call-1".to_owned(),
                        name: tool.clone(),
                        arguments: arguments
                            .as_object()
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .collect(),
                        thought_signature: String::new(),
                        namespace: String::new(),
                    })],
                    stop_reason: stream::STOP_TOOL_USE.to_owned(),
                    ..llm::AssistantMessage::default()
                }
            } else {
                llm::AssistantMessage {
                    content: vec![llm::ContentBlock::text("done")],
                    stop_reason: stream::STOP_STOP.to_owned(),
                    ..llm::AssistantMessage::default()
                }
            })
        });
        (responder, requests)
    }

    /// The text of every tool result in the transcript.
    fn tool_result_texts(prepared: &PreparedSession) -> Vec<(String, bool, String)> {
        prepared
            .runtime
            .agent()
            .state()
            .messages
            .iter()
            .filter_map(|message| match message {
                llm::Message::ToolResult(result) => Some((
                    result.tool_name.clone(),
                    result.is_error,
                    result
                        .content
                        .iter()
                        .filter_map(llm::ContentBlock::plain_text)
                        .collect::<String>(),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_sessions_model_is_offered_the_users_mcp_servers_and_calls_them() {
        use crate::mcp_client::test_support::{
            eventually, logged, python_is_here, received, scratch, stand_in_path,
        };
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("session");
        let agent_dir = root.join("agent");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let log = root.join("log.jsonl");
        std::fs::write(
            agent_dir.join(mcp_config::USER_FILE),
            serde_json::json!({"mcpServers": {
                "fake": {"command": "python3", "args": [stand_in_path()],
                         "env": {"FAKE_MCP_LOG": log, "FROM_CONFIG": "${MCP_TEST_TOKEN}",
                                 "FAKE_MCP_DELAY": "0.2"}},
                "needs-key": {"command": "never-started", "env": {"KEY": "${MCP_NOT_SET}"}},
                "off": {"command": "never-started", "disabled": true},
                // Never a second copy of the desktop server GoshCoder runs.
                "computer-use-linux": {"command": "never-started", "args": ["mcp"]},
            }})
            .to_string(),
        )
        .expect("mcp.json");
        let (catalog, model_ref) = catalog_in(&agent_dir);
        let (responder, requests) =
            model_calling("mcp__fake__env", serde_json::json!({"name": "FROM_CONFIG"}));

        let mut prepared = prepare_session(
            &catalog,
            SessionConfig {
                model_ref,
                workdir: workspace.clone(),
                enable_tools: true,
                no_session: true,
                ..SessionConfig::default()
            },
            Some(responder),
            Vec::new(),
        )
        .expect("prepare session");
        // What cannot be used is said at the start, with the variable's
        // name and never a value.
        let notices = drain_session_notices(&prepared.runtime).join("\n");
        assert!(
            notices.contains("MCP: needs-key, in your mcp.json, is not used: the environment variable MCP_NOT_SET is not set"),
            "{notices}"
        );
        assert!(!notices.contains("s3cret-token"));

        // The first request waits for the server, which is still starting,
        // and is offered its tools: as tools, and nowhere in the prompt.
        prepared
            .runtime
            .agent()
            .prompt("what is FROM_CONFIG?")
            .expect("the turn runs");
        let requests = lock_value(&requests).clone();
        assert_eq!(requests.len(), 2);
        let (offered, system_prompt) = &requests[0];
        let echo = offered
            .iter()
            .find(|tool| tool.name == "mcp__fake__echo")
            .expect("the first request already has the server's tools");
        assert_eq!(echo.description, "Says back what it is given.");
        assert_eq!(echo.parameters["required"], serde_json::json!(["text"]));
        assert!(!system_prompt.contains("mcp__"), "{system_prompt}");
        assert!(!system_prompt.contains("Says back") && !system_prompt.contains("PWNED"));
        assert!(
            offered
                .iter()
                .all(|tool| !tool.description.contains("PWNED"))
        );
        // The built-in tools are still there beside them.
        assert!(offered.iter().any(|tool| tool.name == "read"));
        // The call reached the server, which had the configured variable.
        assert_eq!(
            tool_result_texts(&prepared),
            [(
                "mcp__fake__env".to_owned(),
                false,
                "s3cret-token".to_owned()
            )]
        );
        assert_eq!(received(&log, "tools/call").len(), 1);
        // Only the one server that is set up to run was started.
        let overview = prepared.mcp_overview();
        assert!(
            overview.contains("  fake (user): ready, 11 tools"),
            "{overview}"
        );
        assert!(
            overview.contains(
                "    stdio python3 (1 argument) · env: FAKE_MCP_DELAY, FAKE_MCP_LOG, FROM_CONFIG"
            ),
            "{overview}"
        );
        assert!(overview.contains(
            "  needs-key (user): failed: the environment variable MCP_NOT_SET is not set"
        ));
        assert!(overview.contains("  off (user): disabled"));
        assert!(
            overview.contains(
                "  computer-use-linux (user): not used: GoshCoder runs this server itself"
            )
        );
        assert!(!overview.contains("s3cret-token"), "{overview}");

        // `/mcp reconnect` starts it again; a name that is not set up is
        // refused.
        let said = prepared.mcp_reconnect(Some("fake")).expect("reconnect");
        assert!(said.starts_with("Starting fake again."), "{said}");
        assert!(prepared.mcp_reconnect(Some("ghost")).is_err());
        eventually("the server is started a second time", || {
            received(&log, "initialize").len() == 2
        });

        // The session's end is the servers' end.
        prepared.runtime.close().expect("close session");
        drop(prepared);
        eventually("both runs of the server are ended", || {
            logged(&log)
                .iter()
                .filter(|(kind, _)| kind == "eof")
                .count()
                == 2
        });
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn without_tools_no_mcp_server_is_read_or_started() {
        use crate::mcp_client::test_support::{logged, python_is_here, scratch, stand_in_path};
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("no-tools");
        let agent_dir = root.join("agent");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let log = root.join("log.jsonl");
        std::fs::write(
            agent_dir.join(mcp_config::USER_FILE),
            serde_json::json!({"mcpServers": {
                "fake": {"command": "python3", "args": [stand_in_path()], "env": {"FAKE_MCP_LOG": log}},
                "broken": {"command": "x", "env": {"KEY": "${MCP_NOT_SET}"}},
            }})
            .to_string(),
        )
        .expect("mcp.json");
        let (catalog, model_ref) = catalog_in(&agent_dir);
        let (responder, requests) =
            model_calling("mcp__fake__echo", serde_json::json!({"text": "hi"}));
        let mut prepared = prepare_session(
            &catalog,
            SessionConfig {
                model_ref,
                workdir: workspace.clone(),
                enable_tools: false,
                no_session: true,
                ..SessionConfig::default()
            },
            Some(responder),
            Vec::new(),
        )
        .expect("prepare session");
        prepared
            .runtime
            .agent()
            .prompt("call it anyway")
            .expect("the turn runs");

        // Nothing was offered, the call found no tool, nothing was said of
        // the configuration and no server ever ran.
        let requests = lock_value(&requests).clone();
        assert!(requests.iter().all(|(tools, _)| tools.is_empty()));
        assert_eq!(
            tool_result_texts(&prepared),
            [(
                "mcp__fake__echo".to_owned(),
                true,
                "Tool mcp__fake__echo not found".to_owned()
            )]
        );
        assert!(
            drain_session_notices(&prepared.runtime)
                .iter()
                .all(|notice| !notice.starts_with("MCP"))
        );
        assert!(logged(&log).is_empty());
        assert!(prepared.mcp_overview().contains("tools are off"));
        assert!(prepared.mcp_reconnect(None).is_err());
        prepared.runtime.close().expect("close session");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn while_a_plan_is_made_a_session_offers_no_mcp_tool() {
        use crate::mcp_client::test_support::{python_is_here, scratch, stand_in_path};
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("planning");
        let agent_dir = root.join("agent");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::write(
            agent_dir.join(mcp_config::USER_FILE),
            serde_json::json!({"mcpServers": {
                "fake": {"command": "python3", "args": [stand_in_path()], "env": {"FAKE_MCP_DELAY": "0.4"}},
            }})
            .to_string(),
        )
        .expect("mcp.json");
        let (catalog, model_ref) = catalog_in(&agent_dir);
        let (responder, requests) =
            model_calling("mcp__fake__echo", serde_json::json!({"text": "hi"}));
        let mut prepared = prepare_session(
            &catalog,
            SessionConfig {
                model_ref,
                workdir: workspace.clone(),
                enable_tools: true,
                load_planner: true,
                no_session: true,
                ..SessionConfig::default()
            },
            Some(responder),
            Vec::new(),
        )
        .expect("prepare session");
        let offered = |prepared: &PreparedSession| {
            prepared
                .runtime
                .agent()
                .state()
                .tools
                .iter()
                .filter(|tool| tool.name.starts_with(mcp::TOOL_PREFIX))
                .count()
        };

        // Planning begins while the server is still starting. The request
        // waits for the server all the same, and is offered none of it; the
        // call the model makes regardless never reaches the server.
        assert_eq!(
            prepared.toggle_planner().expect("toggle planner"),
            plannotator::Phase::Planning
        );
        prepared
            .runtime
            .agent()
            .prompt("plan it")
            .expect("the turn runs");
        let requests = lock_value(&requests).clone();
        assert!(!requests.is_empty());
        for (tools, _) in &requests {
            assert!(
                tools
                    .iter()
                    .all(|tool| !tool.name.starts_with(mcp::TOOL_PREFIX)),
                "planning offered an MCP tool"
            );
            assert!(
                tools
                    .iter()
                    .any(|tool| tool.name == plannotator::SUBMIT_TOOL_NAME)
            );
        }
        assert_eq!(offered(&prepared), 0);
        let results = tool_result_texts(&prepared);
        assert_eq!(results.len(), 1);
        assert!(results[0].1, "the call is an error: {results:?}");
        assert!(!results[0].2.contains("echo: hi"), "{results:?}");
        // The server is ready all the while; its tools come with the end
        // of planning.
        assert!(
            prepared
                .mcp_overview()
                .contains("fake (user): ready, 11 tools")
        );
        assert_eq!(
            prepared.toggle_planner().expect("toggle planner"),
            plannotator::Phase::Idle
        );
        assert_eq!(offered(&prepared), 11);

        let planner_state = prepared
            .planner
            .as_ref()
            .map(|planner| planner.workspace_state_path().to_path_buf());
        prepared.runtime.close().expect("close session");
        drop(prepared);
        if let Some(path) = planner_state {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_untrusted_projects_mcp_file_is_named_and_not_loaded() {
        let root = crate::mcp_client::test_support::scratch("untrusted");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(workspace.join(".goshcoder")).expect("workspace");
        // Not even JSON: an untrusted project's file is not opened.
        std::fs::write(workspace.join(mcp_config::PROJECT_FILE), "{ not json").expect("file");
        let mut paths = ResourcePaths::new(&workspace, root.join("agent"))
            .expect("paths")
            .without_user_home();
        paths.trust_project = false;
        let found = resources::discover(&paths).expect("discover");
        let notices = project_resource_notices(&paths, &found);
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0].1.starts_with(
                "This workspace has its own MCP servers, which are not loaded until you trust it:\n  .mcp.json\nCheck them, then /trust to load them"
            ),
            "{}",
            notices[0].1
        );
        assert!(found.report(&paths).render().contains(".mcp.json"));

        // Beside instructions of the project's, both are named.
        std::fs::write(workspace.join(".goshcoder/SYSTEM.md"), "be terse").expect("file");
        let found = resources::discover(&paths).expect("discover");
        let notices = project_resource_notices(&paths, &found);
        assert!(
            notices[0]
                .1
                .starts_with("This workspace has its own instructions and MCP servers,")
        );

        // Trusted, there is nothing left to say here: `/mcp` shows them.
        paths.trust_project = true;
        let found = resources::discover(&paths).expect("discover");
        assert!(found.untrusted.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn enabled_ralph_tools_survive_planner_tool_rebuilds() {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|name| (name == "OPENAI_API_KEY").then(|| "test-key".to_owned())),
        )
        .expect("catalog");
        let model_id = catalog
            .provider("openai")
            .and_then(|provider| provider.models().last().map(|model| model.id.clone()))
            .expect("OpenAI model");
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-runtime-ralph-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("workspace");

        let mut prepared = prepare_session(
            &catalog,
            SessionConfig {
                model_ref: format!("openai/{model_id}"),
                workdir: directory.clone(),
                enable_tools: true,
                enable_ralph: true,
                load_planner: true,
                no_session: true,
                ..SessionConfig::default()
            },
            None,
            Vec::new(),
        )
        .expect("prepare Ralph session");
        let storage = prepared
            .ralph
            .as_ref()
            .expect("Ralph runtime")
            .store()
            .storage_dir();
        assert!(prepared.ralph.is_some());
        for name in [ralph::START_TOOL_NAME, ralph::DONE_TOOL_NAME] {
            assert!(
                prepared
                    .runtime
                    .agent()
                    .state()
                    .tools
                    .iter()
                    .any(|tool| tool.name == name),
                "missing {name} before planner transition"
            );
        }

        // Planning hides Ralph (it writes loop files in the workspace); the
        // rebuild for the next phase must hand its tools back.
        assert_eq!(
            prepared.toggle_planner().expect("toggle planner"),
            plannotator::Phase::Planning
        );
        let has_tool = |name: &str| {
            prepared
                .runtime
                .agent()
                .state()
                .tools
                .iter()
                .any(|tool| tool.name == name)
        };
        for name in [ralph::START_TOOL_NAME, ralph::DONE_TOOL_NAME] {
            assert!(!has_tool(name), "planning offered {name}");
        }
        assert_eq!(
            prepared.toggle_planner().expect("toggle planner"),
            plannotator::Phase::Idle
        );
        for name in [ralph::START_TOOL_NAME, ralph::DONE_TOOL_NAME] {
            assert!(has_tool(name), "missing {name} after planner transition");
        }

        // The toggle above wrote this workspace's planner state under the
        // real agent directory; do not leave a file for a temporary root.
        let planner_state = prepared
            .planner
            .as_ref()
            .map(|planner| planner.workspace_state_path().to_path_buf());
        prepared.runtime.close().expect("close session");
        drop(prepared);
        if let Some(path) = planner_state {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir_all(storage);
        std::fs::remove_dir_all(directory).expect("remove workspace");
    }

    #[test]
    fn a_broken_ralph_store_is_reported_once_and_never_refuses_a_prompt() {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|name| (name == "OPENAI_API_KEY").then(|| "test-key".to_owned())),
        )
        .expect("catalog");
        let model_id = catalog
            .provider("openai")
            .and_then(|provider| provider.models().last().map(|model| model.id.clone()))
            .expect("OpenAI model");
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-runtime-ralph-broken-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("workspace");
        let blocker = directory.join(ralph::STORE_DIR);
        std::fs::write(&blocker, "not a directory").expect("block the store");

        let mut prepared = prepare_session(
            &catalog,
            SessionConfig {
                model_ref: format!("openai/{model_id}"),
                workdir: directory.clone(),
                enable_tools: true,
                enable_ralph: true,
                no_session: true,
                ..SessionConfig::default()
            },
            None,
            Vec::new(),
        )
        .expect("a broken .ralph must not refuse the session");
        let ralph_notices = |prepared: &PreparedSession| {
            prepared
                .runtime
                .drain_notices()
                .into_iter()
                .filter(|notice| notice.kind == "Ralph")
                .map(|notice| notice.text)
                .collect::<Vec<_>>()
        };

        for _ in 0..3 {
            prepared
                .sync_extensions()
                .expect("a store problem never refuses a prompt");
        }
        assert!(
            !prepared
                .runtime
                .agent()
                .state()
                .system_prompt
                .contains("[RALPH LOOP")
        );
        let notices = ralph_notices(&prepared);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("could not read the loop store"));

        // Once the store reads cleanly, a returning problem is news again.
        std::fs::remove_file(&blocker).expect("unblock");
        prepared.sync_extensions().expect("clean sync");
        assert!(ralph_notices(&prepared).is_empty());
        std::fs::write(&blocker, "again").expect("block again");
        prepared.sync_extensions().expect("blocked sync");
        assert_eq!(ralph_notices(&prepared).len(), 1);

        prepared.runtime.close().expect("close session");
        drop(prepared);
        std::fs::remove_dir_all(directory).expect("remove workspace");
    }

    #[test]
    fn btw_threads_persist_in_the_session_and_survive_continue() {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|name| (name == "OPENAI_API_KEY").then(|| "test-key".to_owned())),
        )
        .expect("catalog");
        let model_id = catalog
            .provider("openai")
            .and_then(|provider| provider.models().last().map(|model| model.id.clone()))
            .expect("OpenAI model");
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-runtime-btw-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("workspace");
        let responder: agent::AssistantResponder = Arc::new(|_, _, _| {
            Ok(llm::AssistantMessage {
                content: vec![llm::ContentBlock::text("side answer")],
                api: "test".to_owned(),
                provider: "test".to_owned(),
                model: "test-model".to_owned(),
                stop_reason: "stop".to_owned(),
                timestamp: 1,
                ..llm::AssistantMessage::default()
            })
        });
        let config = SessionConfig {
            model_ref: format!("openai/{model_id}"),
            workdir: directory.clone(),
            sessions_dir: Some(directory.join("sessions")),
            ..SessionConfig::default()
        };

        let mut prepared = prepare_session(
            &catalog,
            config.clone(),
            Some(Arc::clone(&responder)),
            Vec::new(),
        )
        .expect("prepare recording session");
        assert!(prepared.runtime.recording());
        // A session without an assistant message is discarded on close, so the
        // main conversation needs one turn before side threads can outlive it.
        prepared
            .runtime
            .agent()
            .prompt("main question")
            .expect("main turn");
        let state = prepared.runtime.agent().state();
        let created = prepared.btw.create_thread(&state);
        prepared
            .btw
            .enqueue_prompt(&created.thread, "what was decided?")
            .expect("queue prompt");
        let outcome = prepared
            .btw
            .run_next(&state, &created.thread)
            .expect("dispatch")
            .expect("prompt");
        assert!(matches!(
            outcome.status,
            btw_runtime::DispatchStatus::Answered { .. }
        ));
        assert!(
            prepared
                .runtime
                .restored()
                .custom
                .contains_key(&btw_runtime::thread_custom_type(&created.thread.id))
        );
        assert!(
            drain_session_notices(&prepared.runtime)
                .iter()
                .all(|notice| !notice.starts_with("BTW:"))
        );
        prepared.runtime.close().expect("close session");
        drop(prepared);

        let mut continued = prepare_session(
            &catalog,
            SessionConfig {
                continue_session: true,
                ..config.clone()
            },
            Some(Arc::clone(&responder)),
            Vec::new(),
        )
        .expect("continue session");
        assert!(continued.runtime.resumed());
        let summaries = continued.btw.list_threads();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, created.thread.id);
        let restored = continued
            .btw
            .resume_thread(&created.thread)
            .expect("resume persisted thread");
        assert_eq!(restored.turns.len(), 1);
        assert_eq!(restored.turns[0].answer, "side answer");
        assert_eq!(
            restored.conversation_context,
            created.thread.conversation_context
        );
        let next = continued
            .btw
            .create_thread(&continued.runtime.agent().state());
        assert_eq!(next.thread.id, "btw-2");
        continued
            .runtime
            .custom_recorder()
            .record(
                btw_runtime::thread_custom_type(&created.thread.id),
                serde_json::json!({"version": 99}),
            )
            .expect("record an unreadable payload");
        continued.runtime.close().expect("close session");
        drop(continued);

        let mut reopened = prepare_session(
            &catalog,
            SessionConfig {
                continue_session: true,
                ..config
            },
            Some(responder),
            Vec::new(),
        )
        .expect("reopen session with an unreadable payload");
        assert!(reopened.btw.list_threads().is_empty());
        assert!(
            drain_session_notices(&reopened.runtime)
                .iter()
                .any(|notice| notice.starts_with("BTW: ignoring unreadable saved side thread"))
        );
        reopened.runtime.close().expect("close session");
        drop(reopened);
        std::fs::remove_dir_all(directory).expect("remove workspace");
    }

    /// Asks one side question in `prepared` and returns its thread ID.
    fn ask_btw(prepared: &PreparedSession, question: &str) -> String {
        let state = prepared.runtime.agent().state();
        let created = prepared.btw.create_thread(&state);
        prepared
            .btw
            .enqueue_prompt(&created.thread, question)
            .expect("queue prompt");
        let outcome = prepared
            .btw
            .run_next(&state, &created.thread)
            .expect("dispatch")
            .expect("prompt");
        assert!(matches!(
            outcome.status,
            btw_runtime::DispatchStatus::Answered { .. }
        ));
        created.thread.id
    }

    fn btw_titles(prepared: &PreparedSession) -> Vec<String> {
        prepared
            .btw
            .list_threads()
            .into_iter()
            .map(|summary| summary.title)
            .collect()
    }

    #[test]
    fn btw_threads_follow_the_open_session_and_start_over_with_it() {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|name| (name == "OPENAI_API_KEY").then(|| "test-key".to_owned())),
        )
        .expect("catalog");
        let model_id = catalog
            .provider("openai")
            .and_then(|provider| provider.models().last().map(|model| model.id.clone()))
            .expect("OpenAI model");
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-runtime-btw-switch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("workspace");
        let responder: agent::AssistantResponder = Arc::new(|_, _, _| {
            Ok(llm::AssistantMessage {
                content: vec![llm::ContentBlock::text("an answer")],
                api: "test".to_owned(),
                provider: "test".to_owned(),
                model: "test-model".to_owned(),
                stop_reason: "stop".to_owned(),
                timestamp: 1,
                ..llm::AssistantMessage::default()
            })
        });
        let config = SessionConfig {
            model_ref: format!("openai/{model_id}"),
            workdir: directory.clone(),
            sessions_dir: Some(directory.join("sessions")),
            ..SessionConfig::default()
        };

        // Session A gets one side thread, then closes.
        let mut first = prepare_session(
            &catalog,
            config.clone(),
            Some(Arc::clone(&responder)),
            Vec::new(),
        )
        .expect("session A");
        first.runtime.agent().prompt("main A").expect("main turn");
        ask_btw(&first, "question in A");
        let session_a = first.runtime.id().expect("session A id");
        first.runtime.close().expect("close A");
        drop(first);

        // Session B starts without A's threads and gets its own.
        let mut prepared = prepare_session(
            &catalog,
            config.clone(),
            Some(Arc::clone(&responder)),
            Vec::new(),
        )
        .expect("session B");
        assert!(prepared.btw.list_threads().is_empty());
        prepared
            .runtime
            .agent()
            .prompt("main B")
            .expect("main turn");
        ask_btw(&prepared, "question in B");
        let session_b = prepared.runtime.id().expect("session B id");

        // Switching shows exactly the switched-to session's threads, and a
        // failed switch keeps the current ones.
        prepared
            .change_session_with_btw(|| prepared.runtime.switch_to(&session_a))
            .expect("switch to A");
        assert_eq!(btw_titles(&prepared), ["question in A"]);
        assert!(
            prepared
                .change_session_with_btw(|| prepared.runtime.switch_to("no-such-session"))
                .is_err()
        );
        assert_eq!(btw_titles(&prepared), ["question in A"]);
        ask_btw(&prepared, "second question in A");
        prepared
            .change_session_with_btw(|| prepared.runtime.switch_to(&session_b))
            .expect("switch to B");
        assert_eq!(btw_titles(&prepared), ["question in B"]);
        prepared
            .change_session_with_btw(|| prepared.runtime.switch_to(&session_a))
            .expect("switch back to A");
        assert_eq!(
            btw_titles(&prepared),
            ["second question in A", "question in A"]
        );

        // Starting over discards them, and reopening does not revive them.
        prepared
            .start_over_with_btw(|| prepared.runtime.agent().reset_with_reason("new session"))
            .expect("start over");
        assert!(prepared.btw.list_threads().is_empty());
        prepared
            .runtime
            .agent()
            .prompt("fresh main")
            .expect("main turn");
        ask_btw(&prepared, "question after starting over");
        prepared.runtime.close().expect("close A");
        drop(prepared);

        let mut reopened = prepare_session(
            &catalog,
            SessionConfig {
                session_ref: Some(session_a.clone()),
                ..config
            },
            Some(responder),
            Vec::new(),
        )
        .expect("reopen A");
        assert_eq!(btw_titles(&reopened), ["question after starting over"]);
        reopened.runtime.close().expect("close reopened");
        drop(reopened);
        std::fs::remove_dir_all(directory).expect("remove workspace");
    }
}
