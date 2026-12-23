//! The 3.0 engine in a live session.
//!
//! [`crate::orchestrator`] decides; this module does. It owns the mission
//! record for the session, feeds the controller its inputs (Coder turns,
//! Advisor and Engineering Lead replies, verification results, background
//! jobs, operator commands, restarts) and carries out its actions:
//!
//! - Coder dispatches become a user message with a dispatch id that the
//!   interface sends through the ordinary turn path (`take_coder_dispatch`).
//! - Advisor and Lead dispatches run on a worker thread through
//!   [`advisor::Service::ask`]; their replies come back through `pump`.
//! - Verification runs as GoshCoder-monitored background jobs; their exit
//!   status arrives through `background_event`.
//! - Checkpoints go through `git_auto`; session rotation through the session
//!   runtime; human requests become notices and sidebar state.
//!
//! Every input and every full Advisor or Lead text is appended to the
//! mission journal before the record is saved, so a restart finds the same
//! evidence the running process had.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity::{ActivityState, ActivityTracker, RoleId},
    advisor::{self, AdvisorRef, AskRole, BillingKind},
    advisor_runtime::AdvisorRuntime,
    agent::{self, CancellationToken},
    background::{BackgroundJobEvent, BackgroundJobManager, BackgroundJobStatus},
    briefs::{self, CoderContext, ReviewEvidence},
    catalog::Catalog,
    git_auto, llm,
    mission::{
        AdvisorVerdict, Dispatch, DispatchKind, DocumentText, GitMode, HumanRequestKind,
        LeadVerdict, Mission, Phase, Roadmap, RoadmapDocument, RoadmapPhase, RoadmapPhaseStatus,
        Role, ScopePolicy, SessionRecord, VerificationOutcome, clip,
    },
    mission_store::MissionStore,
    orchestrator::{
        self, Action, AdvisorResult, CoderTurn, FailureClass, Input, LeadResult, OperatorCommand,
        Policy, TurnEvidence, TurnFailure, UsageDelta, VerificationResult,
    },
    session::{SessionNoticeSender, SessionRuntime},
    team::{self, RoleModel, TeamSettings},
};

/// Notice kind for the interface.
pub const NOTICE_KIND: &str = "mission";
/// Reflection checkpoint every this many Coder turns on one assignment.
const REFLECT_EVERY_TURNS: u32 = 5;
/// Git inspection timeout.
const GIT_TIMEOUT_SECS: u64 = 60;
/// Response budget for a review or a decision.
const ADVISOR_RESPONSE_TOKENS: u32 = 4_000;
const LEAD_RESPONSE_TOKENS: u32 = 3_000;
const DEFAULT_ASK_TIMEOUT_SECS: u64 = 900;
/// Journal lines carried into a fresh session's handover.
const HANDOVER_EVENTS: u64 = 12;

/// A Coder dispatch waiting for the interface to send it.
#[derive(Clone, Debug)]
pub struct PendingCoder {
    pub dispatch: Dispatch,
    pub message: llm::Message,
    pub activity: String,
}

/// What a worker thread hands back. A handful of these exist at a time, so
/// the size difference between variants does not matter.
#[allow(clippy::large_enum_variant)]
enum Worker {
    Result {
        input: Input,
        /// Full text to journal before the input is applied, as (kind, text).
        text: Option<(String, String)>,
    },
    Redispatch(Dispatch),
}

/// A managed verification in progress: one command at a time.
struct Verifying {
    verification_id: u64,
    assignment_id: u64,
    job_id: String,
    remaining: Vec<String>,
    exit_codes: Vec<i32>,
    detail: String,
    /// The files when the first command started.
    digest_before: String,
}

/// What a session gives the runtime when it has one.
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    pub session: Option<&'a SessionRuntime>,
    pub advisor: Option<&'a AdvisorRuntime>,
}

impl Ctx<'_> {
    pub const NONE: Ctx<'static> = Ctx {
        session: None,
        advisor: None,
    };
}

/// Everything needed to start a mission.
#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    pub objective: String,
    pub title: Option<String>,
    pub roadmap_paths: Vec<String>,
    pub scope_policy: Option<ScopePolicy>,
    pub exclusions: Vec<String>,
    pub workspace_boundaries: Vec<String>,
    pub git_mode: Option<GitMode>,
    pub max_spend_usd: Option<f64>,
    pub progress_file: Option<String>,
}

struct Inner {
    agent_dir: PathBuf,
    workspace_root: PathBuf,
    catalog: Catalog,
    store: MissionStore,
    team: Mutex<TeamSettings>,
    team_sources: Vec<PathBuf>,
    project_trusted: Mutex<bool>,
    policy: Mutex<Policy>,
    mission: Mutex<Option<Mission>>,
    service: advisor::Service,
    activity: ActivityTracker,
    background: BackgroundJobManager,
    notices: SessionNoticeSender,
    results_tx: Sender<Worker>,
    results_rx: Mutex<Receiver<Worker>>,
    pending_coder: Mutex<Option<PendingCoder>>,
    /// The dispatch the Coder's session is working on right now. A turn that
    /// did not come from the engine is not the engine's business.
    active_turn: Mutex<Option<String>>,
    /// Held while this session is the one that runs the mission.
    driver: Mutex<Option<fs::File>>,
    /// One-shot commands change the record and leave the work to a session.
    record_only: AtomicBool,
    last_poll: Mutex<Option<Instant>>,
    seen_record: Mutex<Option<std::time::SystemTime>>,
    worker_cancel: Mutex<Option<CancellationToken>>,
    verifying: Mutex<Option<Verifying>>,
    turn_baseline: Mutex<Option<BTreeMap<String, String>>>,
    coder_session_fresh: AtomicBool,
    shown_notices: Mutex<Vec<String>>,
    load_error: Mutex<Option<String>>,
    read_only: bool,
}

/// Where an operator command went.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Applied {
    /// This session runs the mission and carried it out.
    Here,
    /// Another process runs the mission and was given the command.
    Forwarded,
}

const DRIVEN_ELSEWHERE: &str = "another GoshCoder session is running the mission in this workspace";

/// How `target` is paid for, or `None` when its credential cannot be
/// resolved. A server on this computer or the local network is nobody's bill.
pub fn billing_of(catalog: &Catalog, target: &RoleModel) -> Option<advisor::Billing> {
    let free = |label: &str| advisor::Billing {
        kind: BillingKind::Subscription,
        label: label.to_owned(),
    };
    if crate::agents::is_agent_provider(&target.provider) {
        return Some(advisor::Billing {
            kind: BillingKind::AgentSignIn,
            label: "coding agent sign-in".to_owned(),
        });
    }
    let resolved = catalog.resolve_model(&target.reference()).ok()?;
    let environment = catalog.auth_overview(&target.provider).environment;
    let mechanism = target.auth.unwrap_or_else(|| resolved.auth().mechanism());
    let billing = advisor::billing(&target.provider, mechanism, &environment);
    if billing.kind == BillingKind::ApiUsage && is_local_address(&resolved.model.base_url) {
        return Some(free("a server on this computer or network"));
    }
    Some(billing)
}

/// Whether using it is charged by the request.
pub fn is_metered(billing: &advisor::Billing) -> bool {
    matches!(
        billing.kind,
        BillingKind::ApiUsage | BillingKind::Gateway | BillingKind::CloudAccount
    )
}

fn is_local_address(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit('@').next().unwrap_or_default();
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".local") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// Why `role` may not use `target` whatever the budget: it is charged by the
/// request and the human did not allow that for the role.
fn billing_refusal(catalog: &Catalog, role: Role, target: &RoleModel) -> Option<String> {
    if target.metered_allowed {
        return None;
    }
    let billing = billing_of(catalog, target).filter(is_metered)?;
    Some(format!(
        "{} is paid by use ({}) and metered charges are not allowed for the {}. Allow them for this role in `goshcoder setup`, or choose a subscription or a coding agent",
        target.reference(),
        billing.label,
        role.title()
    ))
}

/// Follows a change of the configured budget into a running mission. Returns
/// whether the record changed.
fn adopt_budget(mission: &mut Mission, configured: &crate::mission::BudgetLimits) -> bool {
    let authorization = &mut mission.authorization;
    let Some(seen) = authorization.team_budget.as_ref() else {
        authorization.team_budget = Some(configured.clone());
        return true;
    };
    if seen == configured {
        return false;
    }
    if seen.max_spend_usd != configured.max_spend_usd {
        authorization.budget.max_spend_usd = configured.max_spend_usd;
    }
    if seen.roles != configured.roles {
        authorization.budget.roles = configured.roles.clone();
    }
    authorization.team_budget = Some(configured.clone());
    authorization.revision += 1;
    mission.note("The mission now follows the changed team budget.");
    true
}

/// The 3.0 engine bound to one workspace, shared by the interface thread and
/// the worker threads.
#[derive(Clone)]
pub struct MissionRuntime {
    inner: Arc<Inner>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

impl MissionRuntime {
    /// Opens the runtime for a workspace: loads `team.json` (global plus a
    /// trusted project's overrides) and the workspace's mission, if any.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        agent_dir: &Path,
        workspace_root: &Path,
        project_trusted: bool,
        catalog: Catalog,
        responder: agent::AssistantResponder,
        activity: ActivityTracker,
        background: BackgroundJobManager,
        notices: SessionNoticeSender,
        read_only: bool,
    ) -> Self {
        let mut load_error = None;
        let (team, team_sources) =
            match team::load_effective(agent_dir, Some(workspace_root), project_trusted) {
                Ok(loaded) => loaded,
                Err(error) => {
                    load_error = Some(error.to_string());
                    (TeamSettings::default(), Vec::new())
                }
            };
        let store = MissionStore::new(agent_dir, workspace_root);
        let mission = match store.view() {
            Ok(Some(mission)) => {
                background.restore_records(&mission.jobs);
                Some(mission)
            }
            Ok(None) => None,
            Err(error) => {
                load_error = Some(format!("mission record unreadable: {error}"));
                None
            }
        };
        let policy = team.policy();
        let (results_tx, results_rx) = mpsc::channel();
        Self {
            inner: Arc::new(Inner {
                agent_dir: agent_dir.to_path_buf(),
                workspace_root: workspace_root.to_path_buf(),
                catalog: catalog.clone(),
                store,
                team: Mutex::new(team),
                team_sources,
                project_trusted: Mutex::new(project_trusted),
                policy: Mutex::new(policy),
                mission: Mutex::new(mission),
                service: advisor::Service::new(catalog, responder),
                activity,
                background,
                notices,
                results_tx,
                results_rx: Mutex::new(results_rx),
                pending_coder: Mutex::new(None),
                active_turn: Mutex::new(None),
                driver: Mutex::new(None),
                record_only: AtomicBool::new(false),
                last_poll: Mutex::new(None),
                seen_record: Mutex::new(None),
                worker_cancel: Mutex::new(None),
                verifying: Mutex::new(None),
                turn_baseline: Mutex::new(None),
                coder_session_fresh: AtomicBool::new(true),
                shown_notices: Mutex::new(Vec::new()),
                load_error: Mutex::new(load_error),
                read_only,
            }),
        }
    }

    // -----------------------------------------------------------------------
    // Reading

    pub fn has_mission(&self) -> bool {
        lock(&self.inner.mission).is_some()
    }

    /// A mission exists and has not ended (it may be paused or awaiting the
    /// human).
    pub fn is_active(&self) -> bool {
        lock(&self.inner.mission)
            .as_ref()
            .is_some_and(|m| !m.phase.is_terminal())
    }

    /// The engine wants the Coder running: active, not paused, not awaiting
    /// the human.
    pub fn is_running(&self) -> bool {
        lock(&self.inner.mission)
            .as_ref()
            .is_some_and(|m| m.is_active() && m.phase != Phase::AwaitingHuman)
    }

    pub fn snapshot(&self) -> Option<Mission> {
        lock(&self.inner.mission).clone()
    }

    pub fn team(&self) -> TeamSettings {
        lock(&self.inner.team).clone()
    }

    pub fn policy(&self) -> Policy {
        lock(&self.inner.policy).clone()
    }

    pub fn team_sources(&self) -> &[PathBuf] {
        &self.inner.team_sources
    }

    pub fn load_error(&self) -> Option<String> {
        lock(&self.inner.load_error).clone()
    }

    pub fn workspace_root(&self) -> &Path {
        &self.inner.workspace_root
    }

    pub fn store(&self) -> &MissionStore {
        &self.inner.store
    }

    /// Replaces the team configuration (after the wizard or a CLI edit).
    pub fn set_team(&self, team: TeamSettings) {
        let team = team.sanitized();
        let budget = team.budget.clone();
        *lock(&self.inner.policy) = team.policy();
        *lock(&self.inner.team) = team;
        if self.is_driving()
            && let Some(mission) = lock(&self.inner.mission).as_mut()
            && !mission.phase.is_terminal()
            && adopt_budget(mission, &budget)
        {
            let _ = self.inner.store.save(mission);
        }
    }

    // -----------------------------------------------------------------------
    // Which session runs the mission

    pub fn is_driving(&self) -> bool {
        lock(&self.inner.driver).is_some()
    }

    /// Makes this a one-shot command: it changes the record, and the session
    /// that runs the mission does the work.
    pub fn set_record_only(&self) {
        self.inner.record_only.store(true, Ordering::Release);
    }

    /// Becomes the session that runs the mission, reading what another one
    /// may have done since this one opened. Returns whether it just became so.
    fn drive(&self) -> Result<bool, String> {
        if self.is_driving() {
            return Ok(false);
        }
        if self.inner.read_only {
            return Err("this session is read-only".to_owned());
        }
        let file = self
            .inner
            .store
            .try_drive()
            .map_err(|e| format!("cannot take over the mission record: {e}"))?
            .ok_or_else(|| DRIVEN_ELSEWHERE.to_owned())?;
        *lock(&self.inner.driver) = Some(file);
        match self.inner.store.load() {
            Ok(Some(loaded)) => {
                let mut mission = loaded.mission;
                if loaded.recovered_from_previous {
                    self.inner.notices.push(
                        NOTICE_KIND,
                        "The mission record was torn; the previous version was restored.",
                    );
                }
                if loaded.quarantined_journal_lines > 0 {
                    self.inner
                        .notices
                        .push(NOTICE_KIND, "A torn journal line was set aside.");
                }
                self.inner.store.sync_journal_seq(&mut mission);
                let mut guard = lock(&self.inner.mission);
                let same = guard.as_ref().is_some_and(|m| {
                    m.id == mission.id && m.updated_at_ms == mission.updated_at_ms
                });
                if same {
                    if let Some(current) = guard.as_mut() {
                        current.journal_seq = mission.journal_seq;
                    }
                } else {
                    self.inner.background.restore_records(&mission.jobs);
                    *guard = Some(mission);
                }
            }
            Ok(None) => *lock(&self.inner.mission) = None,
            Err(error) => {
                *lock(&self.inner.driver) = None;
                return Err(format!("mission record unreadable: {error}"));
            }
        }
        Ok(true)
    }

    /// Lets another session run the mission.
    fn stop_driving(&self) {
        *lock(&self.inner.driver) = None;
    }

    fn stop_driving_if_idle(&self) {
        if !self.is_active() {
            self.stop_driving();
        }
    }

    /// What reading the record from disk shows, for a session that does not
    /// run the mission. Returns whether anything changed.
    fn refresh_view(&self) -> bool {
        let modified = self.inner.store.record_modified();
        {
            let mut seen = lock(&self.inner.seen_record);
            if *seen == modified {
                return false;
            }
            *seen = modified;
        }
        match self.inner.store.view() {
            Ok(Some(mission)) => {
                *lock(&self.inner.mission) = Some(mission);
                true
            }
            _ => false,
        }
    }

    /// Whether this is the first call in a while; the disk is not asked on
    /// every frame.
    fn poll_due(&self) -> bool {
        let mut last = lock(&self.inner.last_poll);
        if last.is_some_and(|at| at.elapsed() < Duration::from_millis(500)) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    /// Why `target` must not be dispatched now: it is charged by the request
    /// and either the human did not allow that for the role, or the
    /// authorized budget leaves nothing to spend. A `$0` budget therefore
    /// refuses metered models while unmetered ones run.
    fn metered_refusal(&self, mission: &Mission, role: Role, target: &RoleModel) -> Option<String> {
        if let Some(refusal) = billing_refusal(&self.inner.catalog, role, target) {
            return Some(refusal);
        }
        let max = mission.authorization.budget.max_spend_usd?;
        let total = mission.accounting.total_metered_usd();
        if total < max {
            return None;
        }
        // The flag alone does not make a model metered, but one whose
        // billing cannot be told is not assumed to be free.
        let metered = billing_of(&self.inner.catalog, target)
            .map_or(target.metered_allowed, |billing| is_metered(&billing));
        metered.then(|| {
            format!(
                "{} may incur metered charges, but the authorized metered budget of ${max:.2} leaves nothing to spend (${total:.4} recorded)",
                target.reference()
            )
        })
    }

    /// The model a role is currently on, honoring fallbacks.
    pub fn current_model(&self, role: Role) -> Option<RoleModel> {
        // The mission before the team, as everywhere else: the other order
        // could wait on a thread that waits on this one.
        let index = lock(&self.inner.mission)
            .as_ref()
            .and_then(|m| m.roles.fallback_index.get(&role).copied())
            .unwrap_or(0);
        let team = lock(&self.inner.team);
        team.role(role)
            .at(index)
            .or_else(|| team.role(role).at(0))
            .cloned()
    }

    /// Notices the engine produced since the last drain, for the transcript.
    pub fn drain_notices(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.inner.shown_notices))
    }

    /// The full text behind a journal sequence number.
    pub fn journal_text(&self, seq: u64) -> Option<String> {
        self.inner
            .store
            .read_event(seq)
            .ok()
            .flatten()
            .and_then(|event| {
                event
                    .payload
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
    }

    // -----------------------------------------------------------------------
    // Starting and operating

    /// Creates and starts a mission. Refuses while another is active.
    pub fn start(&self, options: StartOptions, ctx: Ctx<'_>) -> Result<String, String> {
        if self.inner.read_only {
            return Err("this session is read-only; missions cannot be started from it".into());
        }
        let team = self.team();
        if !team.is_complete() {
            return Err(
                "the team is not configured: set a Coder, an Advisor and an Engineering Lead with `goshcoder setup` first"
                    .into(),
            );
        }
        let errors: Vec<String> = team::validate(&team, Some(&self.inner.catalog))
            .into_iter()
            .filter(|issue| issue.severity == team::Severity::Error)
            .map(|issue| format!("{}: {}", issue.path, issue.message))
            .collect();
        if !errors.is_empty() {
            return Err(format!(
                "the team configuration has errors: {}",
                errors.join("; ")
            ));
        }
        let objective = options.objective.trim().to_owned();
        if objective.is_empty() {
            return Err("an objective is required".into());
        }
        for role in Role::ALL {
            if let Some(refusal) =
                billing_refusal(&self.inner.catalog, role, &team.role(role).primary)
            {
                return Err(refusal);
            }
        }
        self.drive()?;
        let started = self.start_driving(options, objective, &team, ctx);
        if started.is_err() {
            self.stop_driving_if_idle();
        }
        started
    }

    fn start_driving(
        &self,
        options: StartOptions,
        objective: String,
        team: &TeamSettings,
        ctx: Ctx<'_>,
    ) -> Result<String, String> {
        let _lock = self.inner.store.lock().map_err(|e| e.to_string())?;
        let now = now_ms();
        let defaults = &team.authorization;
        let scope_policy = options.scope_policy.unwrap_or(defaults.scope_policy);
        let explicit_roadmap = !options.roadmap_paths.is_empty();
        let roadmap = if explicit_roadmap {
            load_roadmap(
                &self.inner.workspace_root,
                &options.roadmap_paths,
                true,
                now,
            )?
        } else if scope_policy == ScopePolicy::StrictTaskScope {
            // Strictly the task: a roadmap that happens to be in the
            // workspace was not asked for.
            None
        } else {
            load_roadmap(
                &self.inner.workspace_root,
                &defaults.roadmap_paths,
                false,
                now,
            )?
        }
        // A roadmap with nothing left to do is no plan for this objective.
        .filter(|roadmap| !roadmap.all_settled());
        {
            let guard = lock(&self.inner.mission);
            if let Some(existing) = guard.as_ref() {
                if !existing.phase.is_terminal() {
                    return Err(format!(
                        "mission {} is still {}; pause, resume or abandon it before starting another",
                        existing.id,
                        existing.phase.as_str()
                    ));
                }
                self.inner
                    .store
                    .archive(existing)
                    .map_err(|e| format!("could not archive the finished mission: {e}"))?;
            }
        }
        let mut mission = Mission::new(self.inner.workspace_root.to_string_lossy(), objective, now);
        if let Some(title) = options.title.filter(|t| !t.trim().is_empty()) {
            mission.title = clip(title.trim(), 96);
        }
        mission.authorization.scope_policy = scope_policy;
        mission.authorization.exclusions = defaults
            .exclusions
            .iter()
            .chain(options.exclusions.iter())
            .map(|e| e.trim().to_owned())
            .filter(|e| !e.is_empty())
            .collect();
        mission.authorization.workspace_boundaries = if options.workspace_boundaries.is_empty() {
            defaults.workspace_boundaries.clone()
        } else {
            options.workspace_boundaries.clone()
        };
        mission.authorization.git_mode = options.git_mode.unwrap_or(team.git.mode);
        mission.authorization.git_publication_repo_ids = team
            .git
            .authorized_repositories
            .iter()
            .map(|r| r.repo_id.clone())
            .collect();
        mission.authorization.budget = team.budget.clone();
        mission.authorization.team_budget = Some(team.budget.clone());
        if let Some(max) = options.max_spend_usd {
            mission.authorization.budget.max_spend_usd = Some(max);
        }
        mission.authorization.revision = 1;
        mission.roadmap = roadmap;
        if explicit_roadmap && mission.roadmap.is_none() {
            mission.note(
                "The roadmap has no open phase, so the mission works on the objective alone.",
            );
        }
        mission.progress_file = Some(
            options
                .progress_file
                .filter(|f| !f.trim().is_empty())
                .unwrap_or_else(|| {
                    format!(
                        ".ralph/mission-{}.md",
                        &mission.id[mission.id.len().saturating_sub(8)..]
                    )
                }),
        );
        write_progress_file_header(&self.inner.workspace_root, &mission);
        let id = mission.id.clone();
        self.inner.store.save(&mission).map_err(|e| e.to_string())?;
        *lock(&self.inner.mission) = Some(mission);
        self.inner
            .coder_session_fresh
            .store(true, Ordering::Release);
        self.apply(Input::Start, ctx);
        Ok(id)
    }

    /// The process restarted (or the session just opened) with a mission on
    /// disk.
    pub fn restart(&self, ctx: Ctx<'_>) -> Result<(), String> {
        if !self.is_active() {
            return Ok(());
        }
        self.drive()?;
        self.stop_driving_if_idle();
        self.go_on(ctx);
        Ok(())
    }

    /// Picks the mission up where the record says, as the session that runs
    /// it.
    fn go_on(&self, ctx: Ctx<'_>) {
        if !self.is_active() {
            return;
        }
        self.reload_team();
        self.reconcile_jobs_after_restart();
        self.inner
            .coder_session_fresh
            .store(true, Ordering::Release);
        self.apply(Input::Restart, ctx);
    }

    pub fn operator(&self, command: OperatorCommand, ctx: Ctx<'_>) -> Result<Applied, String> {
        if self.inner.read_only {
            return Err("this session is read-only".into());
        }
        let took_over = match self.drive() {
            Ok(took_over) => took_over,
            Err(reason) if reason == DRIVEN_ELSEWHERE => {
                *lock(&self.inner.seen_record) = None;
                self.refresh_view();
                self.check_command(&command)?;
                let command = serde_json::to_value(&command).map_err(|e| e.to_string())?;
                self.inner
                    .store
                    .send_command(&command)
                    .map_err(|e| format!("the command could not be handed over: {e}"))?;
                return Ok(Applied::Forwarded);
            }
            Err(reason) => return Err(reason),
        };
        let paused = lock(&self.inner.mission)
            .as_ref()
            .is_some_and(|m| m.paused_by_operator);
        if took_over && matches!(command, OperatorCommand::Resume) && !paused && self.is_active() {
            // The session that ran it is gone; this one goes on from there.
            if self.inner.record_only.load(Ordering::Acquire) {
                self.stop_driving();
                return Err(
                    "the mission is not paused; open `goshcoder` here, or use `goshcoder mission run`, to go on with it"
                        .to_owned(),
                );
            }
            self.go_on(ctx);
            return Ok(Applied::Here);
        }
        if let Err(reason) = self.check_command(&command) {
            if took_over {
                self.stop_driving();
            }
            return Err(reason);
        }
        match command {
            OperatorCommand::Pause { .. } | OperatorCommand::Abandon { .. } => {
                self.stop_work(ctx);
            }
            OperatorCommand::Resume | OperatorCommand::Decide { .. } => {
                // The human may have just raised a budget or changed a model.
                self.reload_team();
                if took_over {
                    self.reconcile_jobs_after_restart();
                }
                // Whatever was said in the session since is not the mission's;
                // the next brief stands on its own.
                self.inner
                    .coder_session_fresh
                    .store(true, Ordering::Release);
            }
        }
        self.apply(Input::Operator(command), ctx);
        Ok(Applied::Here)
    }

    /// Whether the command makes sense for the mission as it stands.
    fn check_command(&self, command: &OperatorCommand) -> Result<(), String> {
        let guard = lock(&self.inner.mission);
        let Some(mission) = guard.as_ref() else {
            return Err("no mission in this workspace".into());
        };
        if mission.phase.is_terminal() {
            return Err(format!(
                "the mission has already ended ({})",
                mission.phase.title()
            ));
        }
        match command {
            OperatorCommand::Decide { request_id, .. } => match mission.human_request.as_ref() {
                None => Err("the mission is not waiting for a decision".into()),
                Some(request) if request.id != *request_id => Err(format!(
                    "there is no request #{request_id}; the one waiting for a decision is #{}",
                    request.id
                )),
                Some(_) => Ok(()),
            },
            OperatorCommand::Resume if !mission.paused_by_operator => {
                Err(match mission.human_request.as_ref() {
                    Some(request) if mission.phase == Phase::AwaitingHuman => format!(
                        "the mission is waiting for your decision, not paused; answer with `mission decide {} approve|deny`",
                        request.id
                    ),
                    _ => "the mission is not paused".to_owned(),
                })
            }
            OperatorCommand::Pause { .. } if mission.paused_by_operator => {
                Err("the mission is already paused".into())
            }
            _ => Ok(()),
        }
    }

    /// Stops everything in progress: the Coder's turn, an Advisor or Lead
    /// call, and a managed verification. The record keeps where they were.
    fn stop_work(&self, ctx: Ctx<'_>) {
        self.cancel_inflight_work();
        *lock(&self.inner.pending_coder) = None;
        let verifying = lock(&self.inner.verifying).take();
        if let Some(verifying) = verifying {
            let _ = self.inner.background.cancel_job(&verifying.job_id);
            self.inner
                .activity
                .clear_role(RoleId::BackgroundJobs, ActivityState::Idle, "stopped");
        }
        if self.coder_turn_running()
            && let Some(session) = ctx.session
        {
            session.agent().abort();
        }
    }

    /// Whether the session is in a turn the engine sent.
    pub fn coder_turn_running(&self) -> bool {
        lock(&self.inner.active_turn).is_some()
    }

    /// Cancels an Advisor or Lead call in progress.
    pub fn cancel_inflight_work(&self) {
        if let Some(token) = lock(&self.inner.worker_cancel).take() {
            token.cancel();
        }
    }

    /// Archives a finished mission so a new one can start.
    pub fn archive_finished(&self) -> Result<Option<PathBuf>, String> {
        let took_over = self.drive()?;
        let archived = self.archive_driving();
        if took_over || archived.is_ok() {
            self.stop_driving();
        }
        archived
    }

    fn archive_driving(&self) -> Result<Option<PathBuf>, String> {
        let _lock = self.inner.store.lock().map_err(|e| e.to_string())?;
        let mut guard = lock(&self.inner.mission);
        let Some(mission) = guard.as_ref() else {
            return Ok(None);
        };
        if !mission.phase.is_terminal() {
            return Err("the mission has not ended; abandon it first".into());
        }
        let path = self
            .inner
            .store
            .archive(mission)
            .map_err(|e| e.to_string())?;
        *guard = None;
        Ok(Some(path))
    }

    // -----------------------------------------------------------------------
    // Inputs from the session

    /// The Coder dispatch waiting to be sent, if any.
    ///
    /// The session is put on the model the team gives the Coder first, so a
    /// fallback, or a model picked for chatting in between, is never what
    /// decides who does the work.
    pub fn take_coder_dispatch(&self, ctx: Ctx<'_>) -> Option<PendingCoder> {
        if !self.is_running() {
            return None;
        }
        let pending = lock(&self.inner.pending_coder).take()?;
        let wanted = lock(&self.inner.mission)
            .as_ref()
            .and_then(|m| m.inflight.as_ref())
            .is_some_and(|d| d.id == pending.dispatch.id);
        if !wanted {
            return None;
        }
        if let Some(session) = ctx.session
            && let Err(detail) = self.put_session_on_coder_model(session)
        {
            self.apply(
                Input::RoleFailed {
                    dispatch_id: pending.dispatch.id,
                    role: Role::Coder,
                    class: FailureClass::Unavailable,
                    detail,
                    retry_after_ms: None,
                },
                ctx,
            );
            return None;
        }
        if let Some(advisor) = ctx.advisor {
            if matches!(
                pending.dispatch.kind,
                DispatchKind::CoderWork { resumed: false, .. }
            ) {
                advisor.begin_assignment();
            } else if let Some(mission) = lock(&self.inner.mission).as_ref()
                && let Some(assignment) = pending
                    .dispatch
                    .kind
                    .assignment_id()
                    .and_then(|id| mission.assignment(id))
            {
                advisor.square_checks_with_record(
                    &mission.standing_failures(assignment.id),
                    &assignment.settled_failures,
                );
            }
        }
        *lock(&self.inner.active_turn) = Some(pending.dispatch.id.clone());
        Some(pending)
    }

    fn put_session_on_coder_model(&self, session: &SessionRuntime) -> Result<(), String> {
        let target = self
            .current_model(Role::Coder)
            .filter(RoleModel::is_configured)
            .ok_or("no Coder is configured")?;
        let (model, _) = self
            .inner
            .catalog
            .resolve_model(&target.reference())
            .map_err(|e| format!("{} cannot be used: {e}", target.reference()))?
            .into_parts();
        let agent = session.agent();
        let thinking = if target.reasoning.is_empty() {
            String::new()
        } else {
            crate::stream::clamp_thinking_level(&model, &target.reasoning)
        };
        let (current, level, auth) = agent.model_thinking_and_auth();
        if current.provider != model.provider || current.id != model.id || auth != target.auth {
            agent.set_model_and_auth(model, target.auth);
            agent.set_thinking_level(thinking);
        } else if !target.reasoning.is_empty() && level != thinking {
            agent.set_thinking_level(thinking);
        }
        Ok(())
    }

    /// Called when the Coder's turn ends.
    pub fn coder_turn_ended(&self, ctx: Ctx<'_>, turn_failed: bool, error: Option<&str>) {
        let Some(session) = ctx.session else {
            return;
        };
        // Only a turn the engine sent: what the human asks for while the
        // mission is paused is not work on the assignment.
        let Some(turn_id) = lock(&self.inner.active_turn).take() else {
            return;
        };
        let dispatch = {
            let guard = lock(&self.inner.mission);
            match guard.as_ref().and_then(|m| m.inflight.clone()) {
                Some(d) if d.kind.role() == Role::Coder && d.id == turn_id => d,
                _ => return,
            }
        };
        // Queued while this turn ran, by a pause and a resume; the outcome
        // of the turn decides what comes next.
        *lock(&self.inner.pending_coder) = None;
        let agent = session.agent();
        let state = agent.state();
        let start = state
            .messages
            .iter()
            .rposition(|m| {
                matches!(m, llm::Message::User(u) if u.dispatch_id.as_deref() == Some(dispatch.id.as_str()))
            })
            .map(|i| i + 1)
            .or_else(|| {
                state
                    .messages
                    .iter()
                    .rposition(|m| matches!(m, llm::Message::User(_)))
                    .map(|i| i + 1)
            })
            .unwrap_or(0);
        let slice = &state.messages[start.min(state.messages.len())..];
        let acted = slice.iter().any(|m| match m {
            llm::Message::ToolResult(_) => true,
            llm::Message::Assistant(a) => a
                .content
                .iter()
                .any(|b| matches!(b, llm::ContentBlock::ToolCall(_))),
            llm::Message::User(_) => false,
        });
        // Only the reply that ends the turn: what the Coder said on the way
        // about how it will finish is not finishing.
        let closing_text = slice
            .iter()
            .rev()
            .filter_map(|m| match m {
                llm::Message::Assistant(a) => Some(
                    a.content
                        .iter()
                        .filter_map(llm::ContentBlock::plain_text)
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .find(|text| !text.trim().is_empty())
            .unwrap_or_default();
        let markers = briefs::parse_coder_markers(&closing_text);
        let (input_tokens, output_tokens, cost, assistant_failed, last_text, _, model) =
            agent.assistant_usage_since(start);
        // The files first, the evidence about them after: a change in between
        // then shows as one.
        let digest = git_auto::compute_workspace_implementation_digest(
            &self.inner.workspace_root,
            GIT_TIMEOUT_SECS,
        )
        .unwrap_or_default();
        let evidence = ctx
            .advisor
            .map(|advisor| {
                advisor.note_unseen_changes();
                let (passing, blockers, report) = advisor.verification_report();
                TurnEvidence {
                    fresh_passing: blockers.is_empty(),
                    detail: clip(&report.join("\n"), 3_000),
                    passing,
                    blockers,
                }
            })
            .unwrap_or_default();
        // The count is of the whole assignment; a turn that ran nothing
        // changed nothing, whatever the ones before it did.
        let files_changed = if acted {
            ctx.advisor
                .map(|advisor| advisor.overview().snapshot.changes)
                .unwrap_or(1)
        } else {
            0
        };
        let reworded = lock(&self.inner.mission)
            .as_ref()
            .map(|mission| {
                let recorded = |path: &str| {
                    mission
                        .roadmap
                        .iter()
                        .flat_map(|roadmap| &roadmap.documents)
                        .find(|document| document.path == path)
                        .and_then(|document| document.requirements.clone())
                };
                roadmap_requirements(&self.inner.workspace_root, mission)
                    .into_iter()
                    .filter(|now| recorded(&now.path).as_ref() != Some(&now.requirements))
                    .collect()
            })
            .unwrap_or_default();
        let jobs = self.inner.background.waitable_running_jobs();
        let running_jobs: Vec<String> = jobs.iter().map(|job| job.id.clone()).collect();
        // Recorded, so a restart can tell what became of them.
        if let Some(mission) = lock(&self.inner.mission).as_mut() {
            for job in jobs {
                match mission.jobs.iter_mut().find(|known| known.id == job.id) {
                    Some(known) => *known = job,
                    None => mission.jobs.push(job),
                }
            }
        }
        let failed = turn_failed || assistant_failed;
        let failure = failed.then(|| {
            let detail = error
                .map(str::to_owned)
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| clip(&last_text, 400));
            TurnFailure {
                class: classify_text(&model.provider, &model.id, &detail),
                context_exhausted: looks_like_context_exhaustion(&detail),
                detail,
            }
        });
        let subscription = crate::agents::is_agent_provider(&model.provider)
            || billing_of(
                &self.inner.catalog,
                &RoleModel {
                    auth: agent.model_thinking_and_auth().2,
                    ..RoleModel::new(model.provider.clone(), model.id.clone())
                },
            )
            .is_some_and(|billing| !is_metered(&billing));
        let usage = UsageDelta {
            calls: 1,
            input_tokens,
            output_tokens,
            metered_cost_usd: cost,
            subscription,
        };
        // Git provenance: what this turn changed is the team's.
        if let Some(before) = lock(&self.inner.turn_baseline).take() {
            let after = git_auto::inspect_repository(&self.inner.workspace_root, GIT_TIMEOUT_SECS);
            if after.is_git_repo
                && let Some(mission) = lock(&self.inner.mission).as_mut()
            {
                mission.git.provenance.attribute_turn_changes(
                    &self.inner.workspace_root,
                    &before,
                    &after,
                );
                // Unattended, nobody but the team edits during a turn: a path
                // that appeared or changed while the Coder worked is the
                // team's. Files dirty before the turn and untouched by it stay
                // the human's.
                if let Some(repo_root) = after.repo_root.as_deref() {
                    let now_fps = git_auto::snapshot_worktree_fingerprints(
                        &self.inner.workspace_root,
                        &after,
                    );
                    for (path, fingerprint) in &now_fps {
                        if before.get(path) != Some(fingerprint) {
                            mission
                                .git
                                .provenance
                                .record_agent_path(repo_root, &repo_root.join(path));
                        }
                    }
                }
            }
        }
        self.inner.activity.clear_role(
            RoleId::Executor,
            if failed {
                ActivityState::Failed
            } else {
                ActivityState::Ready
            },
            "",
        );
        let turn = CoderTurn {
            dispatch_id: dispatch.id.clone(),
            summary: clip(last_text.trim(), 2_000),
            claim: markers.claim,
            acted,
            files_changed,
            evidence,
            failure,
            disagreement: markers.disagreement,
            phase_completions: markers.phase_completions,
            digest,
            reworded,
            running_jobs,
            usage,
        };
        self.apply(Input::CoderTurnEnded(turn), ctx);
    }

    /// A background job changed state.
    pub fn background_event(&self, event: &BackgroundJobEvent, ctx: Ctx<'_>) {
        if !self.has_mission() || !self.is_driving() {
            return;
        }
        // Keep the mission's copy of the job records current.
        if let Some(record) = self.inner.background.get(&event.job_id)
            && let Some(mission) = lock(&self.inner.mission).as_mut()
        {
            match mission.jobs.iter_mut().find(|j| j.id == record.id) {
                Some(existing) => *existing = record.clone(),
                None => mission.jobs.push(record.clone()),
            }
        }
        if !event.status.is_terminal() {
            return;
        }
        let verifying = {
            let mut guard = lock(&self.inner.verifying);
            match guard.as_ref() {
                Some(v) if v.job_id == event.job_id => guard.take(),
                _ => None,
            }
        };
        if let Some(mut verifying) = verifying {
            let record = self.inner.background.get(&event.job_id);
            let exit_code = event
                .exit_code
                .or(record.as_ref().and_then(|r| r.exit_code));
            let tail = record
                .as_ref()
                .and_then(|r| r.log_path.as_deref())
                .and_then(|p| crate::background::read_file_tail_bounded(Path::new(p), 4_000))
                .unwrap_or_default();
            let passed = event.status == BackgroundJobStatus::Completed && exit_code == Some(0);
            if let Some(code) = exit_code {
                verifying.exit_codes.push(code);
            }
            if !verifying.detail.is_empty() {
                verifying.detail.push('\n');
            }
            verifying.detail.push_str(&format!(
                "`{}` {}{}{}",
                record
                    .as_ref()
                    .map(|r| r.command.clone())
                    .unwrap_or_default(),
                match event.status {
                    BackgroundJobStatus::Completed => "exited",
                    BackgroundJobStatus::Failed => "failed",
                    BackgroundJobStatus::TimedOut => "timed out",
                    BackgroundJobStatus::Cancelled => "was cancelled",
                    BackgroundJobStatus::Unverifiable => "ended with no trustworthy exit status",
                    BackgroundJobStatus::Running | BackgroundJobStatus::UnmonitoredExternal =>
                        "ended",
                },
                exit_code
                    .map(|c| format!(" with code {c}"))
                    .unwrap_or_default(),
                if tail.trim().is_empty() {
                    String::new()
                } else {
                    format!(":\n{}", clip(tail.trim(), 3_000))
                }
            ));
            if passed && !verifying.remaining.is_empty() {
                // Next command of the same verification.
                let next = verifying.remaining.remove(0);
                match self.spawn_verification_job(&next, verifying.verification_id) {
                    Ok(job_id) => {
                        verifying.job_id = job_id;
                        *lock(&self.inner.verifying) = Some(verifying);
                        return;
                    }
                    Err(reason) => {
                        verifying
                            .detail
                            .push_str(&format!("\n`{next}` could not be started: {reason}"));
                        self.finish_verification(verifying, VerificationOutcome::Unverifiable, ctx);
                        return;
                    }
                }
            }
            let outcome = if passed {
                VerificationOutcome::Passed
            } else if matches!(
                event.status,
                BackgroundJobStatus::Failed
                    | BackgroundJobStatus::TimedOut
                    | BackgroundJobStatus::Completed
            ) && exit_code.is_some()
            {
                VerificationOutcome::Failed
            } else {
                VerificationOutcome::Unverifiable
            };
            self.finish_verification(verifying, outcome, ctx);
            return;
        }
        let waiting = lock(&self.inner.mission)
            .as_ref()
            .is_some_and(|m| m.waiting_for_jobs.iter().any(|id| id == &event.job_id));
        if waiting {
            self.apply(
                Input::JobFinished {
                    job_id: event.job_id.clone(),
                    succeeded: event.status == BackgroundJobStatus::Completed
                        && event.exit_code.unwrap_or(0) == 0,
                    detail: event.summary.clone(),
                },
                ctx,
            );
        }
    }

    fn finish_verification(
        &self,
        verifying: Verifying,
        outcome: VerificationOutcome,
        ctx: Ctx<'_>,
    ) {
        let digest = git_auto::compute_workspace_implementation_digest(
            &self.inner.workspace_root,
            GIT_TIMEOUT_SECS,
        )
        .unwrap_or_default();
        self.inner.activity.clear_role(
            RoleId::BackgroundJobs,
            if outcome == VerificationOutcome::Passed {
                ActivityState::Completed
            } else {
                ActivityState::Failed
            },
            "",
        );
        self.apply(
            Input::VerificationFinished(VerificationResult {
                verification_id: verifying.verification_id,
                outcome,
                exit_codes: verifying.exit_codes,
                detail: verifying.detail,
                digest_before: Some(verifying.digest_before),
                digest,
                source: Some(crate::mission::EvidenceSource::MonitoredJob {
                    job_id: verifying.job_id,
                }),
            }),
            ctx,
        );
        let _ = verifying.assignment_id;
    }

    /// Applies results from worker threads. Returns whether anything changed.
    pub fn pump(&self, ctx: Ctx<'_>) -> bool {
        if self.poll_due() {
            if !self.is_driving() {
                return self.refresh_view();
            }
            for command in self.inner.store.take_commands() {
                let Ok(command) = serde_json::from_value::<OperatorCommand>(command) else {
                    continue;
                };
                if let Err(reason) = self.operator(command, ctx) {
                    lock(&self.inner.shown_notices).push(format!(
                        "A command from another terminal was not carried out: {reason}."
                    ));
                }
            }
        }
        let mut changed = false;
        loop {
            let next = lock(&self.inner.results_rx).try_recv();
            let Ok(worker) = next else {
                break;
            };
            changed = true;
            match worker {
                Worker::Result { mut input, text } => {
                    if let Some((kind, text)) = text {
                        let seq = {
                            let mut guard = lock(&self.inner.mission);
                            guard.as_mut().and_then(|mission| {
                                self.inner
                                    .store
                                    .append_event(mission, &kind, json!({ "text": text }), now_ms())
                                    .ok()
                            })
                        };
                        match &mut input {
                            Input::AdvisorReturned(r) => r.journal_seq = seq,
                            Input::LeadReturned(r) => r.journal_seq = seq,
                            _ => {}
                        }
                    }
                    *lock(&self.inner.worker_cancel) = None;
                    self.apply(input, ctx);
                }
                Worker::Redispatch(dispatch) => {
                    let policy = self.policy();
                    let mut guard = lock(&self.inner.mission);
                    if let Some(mission) = guard.as_mut()
                        // The very attempt that was waiting: a pause and a
                        // resume in between have sent it already.
                        && mission.inflight.as_ref() == Some(&dispatch)
                        && mission.is_active()
                    {
                        self.execute(mission, Action::Dispatch(dispatch), &policy, ctx);
                        let _ = self.inner.store.save(mission);
                    }
                }
            }
        }
        changed
    }

    // -----------------------------------------------------------------------
    // The step

    fn apply(&self, input: Input, ctx: Ctx<'_>) {
        let policy = self.policy();
        let now = now_ms();
        let mut guard = lock(&self.inner.mission);
        let Some(mission) = guard.as_mut() else {
            return;
        };
        let kind = input_kind(&input);
        let payload = serde_json::to_value(&input).unwrap_or(Value::Null);
        if !self.inner.read_only {
            let _ = self
                .inner
                .store
                .append_event(mission, &format!("input:{kind}"), payload, now);
        }
        let actions = orchestrator::step(mission, input, &policy, now);
        for action in actions {
            if !self.inner.read_only {
                let _ = self.inner.store.append_event(
                    mission,
                    "action",
                    serde_json::to_value(&action).unwrap_or(Value::Null),
                    now,
                );
            }
            self.execute(mission, action, &policy, ctx);
        }
        if !self.inner.read_only
            && let Err(error) = self.inner.store.save(mission)
        {
            mission.note(format!("Mission record not saved: {error}"));
            *lock(&self.inner.load_error) = Some(error.to_string());
        }
        let notices: Vec<String> = std::mem::take(&mut mission.pending_notices);
        let ended = mission.phase.is_terminal();
        drop(guard);
        if ended {
            // Nothing left to run: another session may start the next one.
            self.stop_driving();
        }
        for notice in notices {
            self.inner.notices.push(NOTICE_KIND, notice.clone());
            lock(&self.inner.shown_notices).push(notice);
        }
    }

    fn execute(&self, mission: &mut Mission, action: Action, policy: &Policy, ctx: Ctx<'_>) {
        if self.inner.record_only.load(Ordering::Acquire)
            && matches!(
                action,
                Action::Dispatch(_)
                    | Action::RetryDispatch { .. }
                    | Action::RunVerification { .. }
                    | Action::Checkpoint { .. }
                    | Action::RotateSession { .. }
            )
        {
            // The record says what is next; this process ends before it could
            // be done, and a paid call would be cut off half way.
            return;
        }
        match action {
            Action::Dispatch(dispatch) => match dispatch.kind.role() {
                Role::Coder => self.prepare_coder(mission, dispatch, policy, ctx),
                Role::Advisor | Role::Lead => self.spawn_role_call(mission, dispatch, policy),
            },
            Action::RetryDispatch { dispatch, after_ms } => {
                let tx = self.inner.results_tx.clone();
                let role = dispatch.kind.role();
                self.inner.activity.set_role(
                    role_id(role),
                    ActivityState::RetryingProvider,
                    role.as_str(),
                    format!("retrying in {} s", after_ms / 1000),
                    None,
                    Some(after_ms / 1000),
                );
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(after_ms.min(3_600_000)));
                    let _ = tx.send(Worker::Redispatch(dispatch));
                });
            }
            Action::UseFallback { role, index } => {
                let model = self
                    .team()
                    .role(role)
                    .at(index)
                    .map(|m| m.reference())
                    .unwrap_or_default();
                mission.note(format!(
                    "{} now runs on fallback {index}: {model}.",
                    role.title()
                ));
                if role == Role::Coder {
                    // The Coder's model changes with the session, not inside it.
                    self.inner
                        .coder_session_fresh
                        .store(true, Ordering::Release);
                }
            }
            Action::RunVerification {
                verification_id,
                assignment_id,
                commands,
            } => {
                let mut remaining = commands;
                if remaining.is_empty()
                    || lock(&self.inner.verifying)
                        .as_ref()
                        .is_some_and(|v| v.verification_id == verification_id)
                {
                    return;
                }
                let first = remaining.remove(0);
                let digest_before = git_auto::compute_workspace_implementation_digest(
                    &self.inner.workspace_root,
                    GIT_TIMEOUT_SECS,
                )
                .unwrap_or_default();
                match self.spawn_verification_job(&first, verification_id) {
                    Ok(job_id) => {
                        if let Some(record) = self.inner.background.get(&job_id) {
                            mission.jobs.push(record);
                        }
                        *lock(&self.inner.verifying) = Some(Verifying {
                            verification_id,
                            assignment_id,
                            job_id,
                            remaining,
                            exit_codes: Vec::new(),
                            detail: String::new(),
                            digest_before,
                        });
                        self.inner.activity.set_role(
                            RoleId::BackgroundJobs,
                            ActivityState::WaitingForBackgroundProcess,
                            "verification",
                            first,
                            None,
                            None,
                        );
                    }
                    Err(reason) => {
                        // Not runnable under monitoring: the engine must not
                        // guess. Report it as unverifiable right away.
                        let tx = self.inner.results_tx.clone();
                        let _ = tx.send(Worker::Result {
                            input: Input::VerificationFinished(VerificationResult {
                                verification_id,
                                outcome: VerificationOutcome::Unverifiable,
                                exit_codes: Vec::new(),
                                detail: format!(
                                    "`{first}` cannot be run under GoshCoder monitoring: {reason}. Configure a plain command (no pipes, redirections or shell operators) in team.json verification.commands."
                                ),
                                digest_before: None,
                                digest: String::new(),
                                source: None,
                            }),
                            text: None,
                        });
                    }
                }
            }
            Action::Checkpoint {
                assignment_id,
                verification_id,
                message,
            } => self.checkpoint(
                mission,
                assignment_id,
                verification_id,
                &message,
                policy,
                ctx,
            ),
            Action::RotateSession { role, reason } => {
                if role != Role::Coder {
                    return;
                }
                match ctx.session {
                    Some(session) => {
                        let count = mission.metrics.session_rotations;
                        let name = format!("mission-{}-{count}", short_id(&mission.id));
                        let old = session.agent().session_id();
                        match session.rotate_to_fresh_session(None, None, Some(name)) {
                            Ok(_) => {
                                let now = now_ms();
                                for record in mission
                                    .sessions
                                    .iter_mut()
                                    .filter(|s| s.session_id == old && s.ended_at_ms.is_none())
                                {
                                    record.ended_at_ms = Some(now);
                                    record.end_reason = reason.clone();
                                }
                                let model = session.agent().state().model;
                                mission.sessions.push(SessionRecord {
                                    role: Some(Role::Coder),
                                    provider: model.provider.clone(),
                                    model: model.id.clone(),
                                    session_id: session.agent().session_id(),
                                    started_at_ms: now,
                                    ended_at_ms: None,
                                    end_reason: String::new(),
                                });
                                self.inner
                                    .coder_session_fresh
                                    .store(true, Ordering::Release);
                                mission.note(format!("Fresh Coder session started ({reason}); the mission record is the handover."));
                            }
                            Err(error) => {
                                mission.note(format!("Could not rotate the Coder session ({error}); continuing in the current one."));
                            }
                        }
                    }
                    None => {
                        self.inner
                            .coder_session_fresh
                            .store(true, Ordering::Release);
                    }
                }
            }
            Action::RequestHuman(request) => {
                self.inner.activity.set_role(
                    RoleId::Lifecycle,
                    ActivityState::WaitingForUserApproval,
                    "mission",
                    request.kind.title(),
                    None,
                    None,
                );
                *lock(&self.inner.pending_coder) = None;
            }
            Action::Wait => {}
            Action::Completed => {
                self.inner.activity.set_role(
                    RoleId::Lifecycle,
                    ActivityState::Completed,
                    "mission",
                    "Mission completed",
                    None,
                    None,
                );
                *lock(&self.inner.pending_coder) = None;
            }
            Action::Ended(phase) => {
                self.inner.activity.set_role(
                    RoleId::Lifecycle,
                    ActivityState::Idle,
                    "mission",
                    phase.title(),
                    None,
                    None,
                );
                *lock(&self.inner.pending_coder) = None;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Coder

    fn prepare_coder(
        &self,
        mission: &mut Mission,
        dispatch: Dispatch,
        policy: &Policy,
        ctx: Ctx<'_>,
    ) {
        {
            let team = self.team();
            let index = mission
                .roles
                .fallback_index
                .get(&Role::Coder)
                .copied()
                .unwrap_or(0);
            if let Some(target) = team.coder.at(index)
                && let Some(detail) = self.metered_refusal(mission, Role::Coder, target)
            {
                let _ = self.inner.results_tx.send(Worker::Result {
                    input: Input::RoleFailed {
                        dispatch_id: dispatch.id,
                        role: Role::Coder,
                        class: FailureClass::Exhausted,
                        detail,
                        retry_after_ms: None,
                    },
                    text: None,
                });
                return;
            }
        }
        let documents = roadmap_requirements(&self.inner.workspace_root, mission);
        orchestrator::requirements_before_turn(mission, &dispatch.id, &documents);
        let fresh = self.inner.coder_session_fresh.swap(false, Ordering::AcqRel);
        let (reflect, assignment_title) = dispatch
            .kind
            .assignment_id()
            .and_then(|id| mission.assignment(id))
            .map(|a| {
                (
                    a.coder_turns > 0 && a.coder_turns % REFLECT_EVERY_TURNS == 0,
                    a.title.clone(),
                )
            })
            .unwrap_or_default();
        let recent_events = if fresh {
            self.inner
                .store
                .read_events(mission.journal_seq.saturating_sub(HANDOVER_EVENTS))
                .unwrap_or_default()
                .into_iter()
                .filter(|e| !e.kind.starts_with("action"))
                .map(|e| format!("{}: {}", e.kind, clip(&summarize_payload(&e.payload), 200)))
                .collect()
        } else {
            Vec::new()
        };
        let mut notices = Vec::new();
        if let Some(index) = mission
            .roles
            .fallback_index
            .get(&Role::Coder)
            .copied()
            .filter(|i| *i > 0)
        {
            notices.push(format!("You are the configured fallback {index} for the Coder role; the primary model was unavailable."));
        }
        let context = CoderContext {
            fresh_session: fresh,
            reflect,
            recent_events,
            advisor_tool_available: ctx.advisor.is_some_and(AdvisorRuntime::wants_tool),
            managed_verification: policy.verification_commands.clone(),
            notices,
        };
        let store = self.inner.store.clone();
        let texts = move |seq: u64| -> Option<String> {
            store.read_event(seq).ok().flatten().and_then(|e| {
                e.payload
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        };
        let brief = briefs::coder_brief(mission, &dispatch.kind, policy, &context, &texts);
        if !self.inner.read_only {
            let digest = Sha256::digest(brief.as_bytes());
            let _ = self.inner.store.append_event(
                mission,
                "coder-brief",
                json!({
                    "dispatch": dispatch.id,
                    "sha256": digest.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                    "bytes": brief.len(),
                    "head": clip(&brief, 1_500),
                }),
                now_ms(),
            );
        }
        // Git baseline for provenance.
        if mission.authorization.git_mode.commits_locally() {
            let snapshot =
                git_auto::inspect_repository(&self.inner.workspace_root, GIT_TIMEOUT_SECS);
            if snapshot.is_git_repo {
                // A file the human had changed and has since committed is no
                // longer theirs to protect from being committed.
                mission.git.provenance.baseline_dirty.retain(|path, _| {
                    snapshot
                        .worktree_entries
                        .iter()
                        .any(|entry| &entry.path == path)
                });
                if !mission.git.provenance.baseline_captured {
                    mission
                        .git
                        .provenance
                        .capture_baseline(&self.inner.workspace_root, &snapshot);
                }
                *lock(&self.inner.turn_baseline) = Some(git_auto::snapshot_worktree_fingerprints(
                    &self.inner.workspace_root,
                    &snapshot,
                ));
            }
        }
        let activity = match &dispatch.kind {
            DispatchKind::CoderWork { resumed: false, .. } => "Coder: starting the assignment",
            DispatchKind::CoderWork { .. } => "Coder: working",
            DispatchKind::CoderRevise { .. } => "Coder: addressing the Advisor's findings",
            DispatchKind::CoderDecision { .. } => "Coder: carrying out the Lead's decision",
            DispatchKind::CoderFixVerification { .. } => "Coder: fixing verification",
            DispatchKind::CoderHumanDirection { .. } => {
                "Coder: acting on the project owner's decision"
            }
            _ => "Coder: working",
        };
        self.inner.activity.set_role(
            RoleId::Executor,
            ActivityState::WaitingForModel,
            "coder",
            assignment_title,
            None,
            None,
        );
        let message = llm::Message::User(
            llm::UserMessage::text(brief, now_ms()).with_dispatch_id(dispatch.id.clone()),
        );
        *lock(&self.inner.pending_coder) = Some(PendingCoder {
            dispatch,
            message,
            activity: activity.to_owned(),
        });
    }

    // -----------------------------------------------------------------------
    // Advisor and Lead

    fn spawn_role_call(&self, mission: &mut Mission, dispatch: Dispatch, policy: &Policy) {
        let role = dispatch.kind.role();
        let team = self.team();
        let index = mission
            .roles
            .fallback_index
            .get(&role)
            .copied()
            .unwrap_or(0);
        let Some(target) = team.role(role).at(index).cloned() else {
            let _ = self.inner.results_tx.send(Worker::Result {
                input: Input::RoleFailed {
                    dispatch_id: dispatch.id,
                    role,
                    class: FailureClass::Unavailable,
                    detail: format!(
                        "no model configured for the {} at fallback {index}",
                        role.title()
                    ),
                    retry_after_ms: None,
                },
                text: None,
            });
            return;
        };
        // Independence: a reviewer or lead that is the Coder's own model
        // cannot be either.
        let coder_index = mission
            .roles
            .fallback_index
            .get(&Role::Coder)
            .copied()
            .unwrap_or(0);
        if let Some(coder) = team.coder.at(coder_index)
            && coder.same_model_as(&target)
        {
            let _ = self.inner.results_tx.send(Worker::Result {
                input: Input::RoleFailed {
                    dispatch_id: dispatch.id,
                    role,
                    class: FailureClass::Unavailable,
                    detail: format!(
                        "{} would be the Coder's own model ({}); independence requires a different one",
                        target.reference(),
                        coder.reference()
                    ),
                    retry_after_ms: None,
                },
                text: None,
            });
            return;
        }
        if let Some(detail) = self.metered_refusal(mission, role, &target) {
            let _ = self.inner.results_tx.send(Worker::Result {
                input: Input::RoleFailed {
                    dispatch_id: dispatch.id,
                    role,
                    class: FailureClass::Exhausted,
                    detail,
                    retry_after_ms: None,
                },
                text: None,
            });
            return;
        }
        let cancel = CancellationToken::new();
        *lock(&self.inner.worker_cancel) = Some(cancel.clone());
        let snapshot = mission.clone();
        let policy = policy.clone();
        let service = self.inner.service.clone();
        let store = self.inner.store.clone();
        let tx = self.inner.results_tx.clone();
        let workspace = self.inner.workspace_root.clone();
        let activity = self.inner.activity.clone();
        let catalog = self.inner.catalog.clone();
        let reminder = dispatch.attempts > 0;
        self.inner.activity.set_role(
            role_id(role),
            match role {
                Role::Advisor => ActivityState::WaitingForAdvisor,
                _ => ActivityState::WaitingForArbitration,
            },
            role.as_str(),
            match &dispatch.kind {
                DispatchKind::AdvisorAudit => "independent audit".to_owned(),
                DispatchKind::AdvisorReview {
                    purpose: crate::mission::ReviewPurpose::Diagnostic,
                    ..
                } => "diagnostic review".to_owned(),
                DispatchKind::AdvisorReview { round, .. } => format!("review round {round}"),
                DispatchKind::LeadDecide { trigger } => format!("{trigger:?}").to_ascii_lowercase(),
                _ => String::new(),
            },
            None,
            Some(
                target
                    .timeout_seconds
                    .map(u64::from)
                    .unwrap_or(DEFAULT_ASK_TIMEOUT_SECS),
            ),
        );
        thread::spawn(move || {
            let texts = |seq: u64| -> Option<String> {
                store.read_event(seq).ok().flatten().and_then(|e| {
                    e.payload
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
            };
            // What the reviewer is about to read; files changed while it reads
            // are not what it approves.
            let digest = match role {
                Role::Advisor => {
                    git_auto::compute_workspace_implementation_digest(&workspace, GIT_TIMEOUT_SECS)
                        .unwrap_or_default()
                }
                _ => String::new(),
            };
            let reviewer_can_inspect = crate::agents::is_agent_provider(&target.provider);
            let (system, mut brief, tokens) = match &dispatch.kind {
                DispatchKind::LeadDecide { trigger } => (
                    briefs::LEAD_SYSTEM,
                    briefs::lead_brief(&snapshot, trigger, &policy, &texts),
                    LEAD_RESPONSE_TOKENS,
                ),
                kind => {
                    let evidence =
                        gather_review_evidence(&workspace, &snapshot, kind, reviewer_can_inspect);
                    (
                        briefs::ADVISOR_SYSTEM,
                        briefs::advisor_brief(&snapshot, kind, &policy, &evidence, &texts),
                        ADVISOR_RESPONSE_TOKENS,
                    )
                }
            };
            if reminder {
                brief.push_str("\n\nYour previous reply could not be read as a decision. Answer with exactly the sections in the reply format, starting each with its `##` heading, and put only the keyword on the first line of the Verdict or Decision section.");
            }
            let ask_role = match role {
                Role::Lead => AskRole::Lead,
                _ => AskRole::Advisor,
            };
            let advisor_ref = AdvisorRef {
                provider: target.provider.clone(),
                model: target.model.clone(),
                auth: target.auth,
                thinking: target.reasoning.clone(),
            };
            let timeout = Duration::from_secs(
                target
                    .timeout_seconds
                    .map(u64::from)
                    .unwrap_or(DEFAULT_ASK_TIMEOUT_SECS),
            );
            let session_id = format!("mission-{}", snapshot.id);
            let progress_activity = activity.clone();
            let progress = move |text: String| {
                progress_activity.touch_event(role_id(role), Some(&text));
            };
            let result = service.ask(
                &advisor_ref,
                ask_role,
                system,
                &brief,
                tokens,
                timeout,
                &session_id,
                &cancel,
                &progress,
            );
            let _ = catalog;
            // What it says is acted on only for the files as they are now.
            let current_digest =
                git_auto::compute_workspace_implementation_digest(&workspace, GIT_TIMEOUT_SECS)
                    .unwrap_or_default();
            let worker = match result {
                Ok(reply) => {
                    let usage = UsageDelta {
                        calls: u64::from(reply.attempts.max(1)),
                        input_tokens: reply.usage.input
                            + reply.usage.cache_read
                            + reply.usage.cache_write,
                        output_tokens: reply.usage.output,
                        metered_cost_usd: reply.usage.cost.total,
                        subscription: matches!(
                            reply.billing.kind,
                            BillingKind::Subscription | BillingKind::AgentSignIn
                        ),
                    };
                    match role {
                        Role::Lead => {
                            let parsed = briefs::parse_lead_reply(&reply.text);
                            let text = reply.text.clone();
                            let verdict = parsed.verdict;
                            Worker::Result {
                                input: Input::LeadReturned(LeadResult {
                                    dispatch_id: dispatch.id.clone(),
                                    verdict,
                                    rationale: if parsed.rationale.is_empty()
                                        && verdict != LeadVerdict::Unavailable
                                    {
                                        clip(reply.text.trim(), 2_000)
                                    } else {
                                        parsed.rationale
                                    },
                                    directives: parsed.directives,
                                    advisor_verifies: parsed.advisor_verifies,
                                    human_kind: parsed
                                        .human_kind
                                        .or(Some(HumanRequestKind::SafetyOrAuthorizationConcern)),
                                    provider: target.provider.clone(),
                                    model: reply.model_name.clone(),
                                    current_digest,
                                    journal_seq: None,
                                    usage,
                                }),
                                text: Some(("lead-reply".to_owned(), text)),
                            }
                        }
                        _ => {
                            let parsed = briefs::parse_advisor_reply(&reply.text);
                            let text = reply.text.clone();
                            Worker::Result {
                                input: Input::AdvisorReturned(AdvisorResult {
                                    dispatch_id: dispatch.id.clone(),
                                    verdict: parsed.verdict,
                                    summary: if parsed.summary.is_empty() {
                                        clip(reply.text.trim(), 1_200)
                                    } else {
                                        parsed.summary
                                    },
                                    findings: parsed.findings,
                                    superseded: parsed.superseded,
                                    provider: target.provider.clone(),
                                    model: reply.model_name.clone(),
                                    digest,
                                    current_digest,
                                    journal_seq: None,
                                    usage,
                                }),
                                text: Some(("advisor-reply".to_owned(), text)),
                            }
                        }
                    }
                }
                Err(failure) => {
                    if failure.kind == advisor::FailureKind::Cancelled {
                        activity.clear_role(role_id(role), ActivityState::Idle, "cancelled");
                        return;
                    }
                    Worker::Result {
                        input: Input::RoleFailed {
                            dispatch_id: dispatch.id.clone(),
                            role,
                            class: classify_advisor_failure(failure.kind),
                            detail: failure.message.clone(),
                            retry_after_ms: failure.retry_after_secs.map(|s| s * 1000),
                        },
                        text: None,
                    }
                }
            };
            activity.clear_role(role_id(role), ActivityState::Ready, "");
            let _ = tx.send(worker);
        });
        let _ = AdvisorVerdict::Unavailable;
    }

    // -----------------------------------------------------------------------
    // Verification jobs and checkpoints

    fn spawn_verification_job(
        &self,
        command: &str,
        verification_id: u64,
    ) -> Result<String, String> {
        let team = self.team();
        // The operator configured these commands explicitly; they need no
        // allowlist, only monitoring.
        let record = self.inner.background.spawn_monitored_command(
            &self.inner.workspace_root,
            &self.inner.agent_dir,
            command,
            Some(format!("verification #{verification_id}")),
            format!("mission-verification-{verification_id}"),
            "verifying",
            "goshcoder",
            team.verification.timeout_seconds,
            false,
        )?;
        Ok(record.id)
    }

    /// Squares the record with what became of the jobs it names while no
    /// session was running the mission. Their ends were never reported, and
    /// waiting for a report would be waiting forever.
    fn reconcile_jobs_after_restart(&self) {
        let mut guard = lock(&self.inner.mission);
        let Some(mission) = guard.as_mut() else {
            return;
        };
        let background = &self.inner.background;
        let (still, gone): (Vec<String>, Vec<String>) =
            std::mem::take(&mut mission.waiting_for_jobs)
                .into_iter()
                .partition(|id| {
                    background
                        .get(id)
                        .is_some_and(|job| !job.status.is_terminal())
                });
        mission.waiting_for_jobs = still;
        for id in gone {
            mission.note(format!(
                "Background job {id} ended while no session was watching it; its result is not known and the Coder goes on without it."
            ));
        }
        for job in &mut mission.jobs {
            if let Some(known) = background.get(&job.id) {
                *job = known;
            }
        }
        if mission.phase == Phase::Verifying {
            mission.note("Verification was interrupted; it runs again from the start.");
        }
    }

    fn checkpoint(
        &self,
        mission: &mut Mission,
        assignment_id: u64,
        verification_id: Option<u64>,
        message: &str,
        policy: &Policy,
        ctx: Ctx<'_>,
    ) {
        // A pause, a restart or a slow review can lie between the end of the
        // assignment and this commit. What was not verified is not committed.
        let current = git_auto::compute_workspace_implementation_digest(
            &self.inner.workspace_root,
            GIT_TIMEOUT_SECS,
        )
        .unwrap_or_default();
        if mission
            .assignment(assignment_id)
            .and_then(crate::mission::Assignment::finished_digest)
            .is_some_and(|finished| finished != current)
        {
            self.checkpoint_result(
                mission,
                Input::CheckpointFinished {
                    assignment_id,
                    ok: false,
                    commit_sha: String::new(),
                    short_sha: String::new(),
                    message: message.to_owned(),
                    detail: "the files changed after they were verified".to_owned(),
                    needs_remediation: false,
                    changed_to: Some(current),
                },
                policy,
                ctx,
            );
            return;
        }
        let team = self.team();
        let settings = git_auto::GitAutomationSettings {
            mode: automation_mode(mission.authorization.git_mode),
            triggers: git_auto::GitCheckpointTriggers::default(),
            allow_intermediate_local_checkpoints: true,
            secret_scanning: team.git.secret_scanning,
            command_timeout_seconds: GIT_TIMEOUT_SECS,
            authorized_repositories: team.git.authorized_repositories.clone(),
        };
        let digest = mission
            .assignment(assignment_id)
            .and_then(|a| a.verified_digest.clone());
        let is_temporary = mission
            .assignment(assignment_id)
            .is_some_and(|a| a.is_temporary());
        let gate = git_auto::GitGateContext {
            in_read_only_audit: false,
            verification_passed: verification_id.is_some() || !policy.verification_required,
            failed_verification_checks: 0,
            advisor_required: policy.review_each_assignment,
            advisor_approval_valid: true,
            open_blocking_findings: 0,
            pending_background_jobs: 0,
            is_hardening_release: false,
            task_id: 1,
            phase: "working".to_owned(),
            verification_fingerprint: verification_id.map(|id| format!("verification-{id}")),
            advisor_approval_id: None,
            verified_implementation_digest: digest.clone(),
            approved_implementation_digest: digest,
        };
        let trigger = if is_temporary {
            git_auto::GitCheckpointTrigger::CorrectiveWork
        } else {
            git_auto::GitCheckpointTrigger::VerifiedMilestone
        };
        let outcome = git_auto::create_checkpoint(
            &self.inner.workspace_root,
            &settings,
            &mut mission.git,
            trigger,
            &format!("assignment-{assignment_id}"),
            Some(message),
            &gate,
            false,
            true,
        );
        let (ok, sha, short, detail, needs_remediation) = match &outcome {
            git_auto::GitOperationOutcome::Committed { record, .. } => (
                true,
                record.commit_sha.clone(),
                record.short_sha.clone(),
                String::new(),
                false,
            ),
            git_auto::GitOperationOutcome::SkippedDuplicateCheckpoint { existing_sha } => (
                true,
                existing_sha.clone(),
                existing_sha.chars().take(7).collect(),
                "already checkpointed".to_owned(),
                false,
            ),
            git_auto::GitOperationOutcome::SkippedNoChanges => {
                (true, String::new(), String::new(), String::new(), false)
            }
            git_auto::GitOperationOutcome::PausedSecretsDetected { .. }
            | git_auto::GitOperationOutcome::PausedAmbiguousOwnership { .. } => {
                (false, String::new(), String::new(), outcome.summary(), true)
            }
            other => (false, String::new(), String::new(), other.summary(), false),
        };
        self.checkpoint_result(
            mission,
            Input::CheckpointFinished {
                assignment_id,
                ok,
                commit_sha: sha,
                short_sha: short,
                message: message.to_owned(),
                detail,
                needs_remediation,
                changed_to: None,
            },
            policy,
            ctx,
        );
    }

    /// The result is an input like any other; applied inline since the record
    /// is already locked by the caller.
    fn checkpoint_result(
        &self,
        mission: &mut Mission,
        input: Input,
        policy: &Policy,
        ctx: Ctx<'_>,
    ) {
        let now = now_ms();
        if !self.inner.read_only {
            let _ = self.inner.store.append_event(
                mission,
                "input:checkpoint-finished",
                serde_json::to_value(&input).unwrap_or(Value::Null),
                now,
            );
        }
        let actions = orchestrator::step(mission, input, policy, now);
        for action in actions {
            self.execute(mission, action, policy, ctx);
        }
    }

    // -----------------------------------------------------------------------
    // Status

    // -----------------------------------------------------------------------
    // Team and labels

    /// Reloads `team.json` after the wizard or a CLI edit saved it.
    pub fn reload_team(&self) {
        let trusted = *lock(&self.inner.project_trusted);
        match team::load_effective(
            &self.inner.agent_dir,
            Some(&self.inner.workspace_root),
            trusted,
        ) {
            Ok((team, _)) => {
                self.set_team(team);
                *lock(&self.inner.load_error) = None;
            }
            Err(error) => *lock(&self.inner.load_error) = Some(error.to_string()),
        }
    }

    /// Follows a change of the project's trust: a trusted project's
    /// `team.json` overrides apply, an untrusted one's never do.
    pub fn set_project_trusted(&self, trusted: bool) {
        *lock(&self.inner.project_trusted) = trusted;
        self.reload_team();
    }

    /// The phase as a short label for job records.
    pub fn phase_label(&self) -> String {
        lock(&self.inner.mission)
            .as_ref()
            .map(|m| m.phase.as_str().to_owned())
            .unwrap_or_else(|| "interactive".to_owned())
    }

    /// Changes whenever the session title should be rebuilt.
    pub fn label_key(&self) -> String {
        lock(&self.inner.mission)
            .as_ref()
            .map(|m| {
                format!(
                    "{}:{}:{}:{}",
                    m.id,
                    m.phase.as_str(),
                    m.paused_by_operator,
                    m.current_assignment.unwrap_or(0)
                )
            })
            .unwrap_or_default()
    }

    /// The session title while a mission is active.
    pub fn session_label(&self) -> Option<String> {
        let guard = lock(&self.inner.mission);
        let mission = guard.as_ref().filter(|m| !m.phase.is_terminal())?;
        Some(format!(
            "Mission: {} · {}",
            mission.title,
            mission.phase.title()
        ))
    }

    /// What the status line says while nothing is running.
    pub fn idle_status_label(&self) -> Option<String> {
        let guard = lock(&self.inner.mission);
        let mission = guard.as_ref().filter(|m| !m.phase.is_terminal())?;
        if mission.paused_by_operator {
            return Some(match mission.pause_note.as_deref() {
                Some(note) => format!("Mission paused · {note}"),
                None => "Mission paused · /mission resume".to_owned(),
            });
        }
        if mission.phase == Phase::AwaitingHuman {
            return Some("Mission awaiting your decision · /mission decide".to_owned());
        }
        if !mission.waiting_for_jobs.is_empty() {
            return Some(format!(
                "Mission waiting for {} verification job(s)",
                mission.waiting_for_jobs.len()
            ));
        }
        None
    }

    /// One line for `/status`.
    pub fn status_line(&self) -> Option<String> {
        let guard = lock(&self.inner.mission);
        let mission = guard.as_ref()?;
        let mut line = format!("{} · {}", mission.title, mission.phase.title());
        if let Some(current) = mission.current() {
            line.push_str(&format!(" · #{} {}", current.id, current.title));
        }
        if mission.paused_by_operator {
            line.push_str(" · paused");
        }
        Some(line)
    }

    // -----------------------------------------------------------------------
    // Git, on the human's request

    fn git_settings(&self, mode: GitMode) -> git_auto::GitAutomationSettings {
        let team = self.team();
        git_auto::GitAutomationSettings {
            mode: automation_mode(mode),
            triggers: git_auto::GitCheckpointTriggers::default(),
            allow_intermediate_local_checkpoints: true,
            secret_scanning: team.git.secret_scanning,
            command_timeout_seconds: GIT_TIMEOUT_SECS,
            authorized_repositories: team.git.authorized_repositories.clone(),
        }
    }

    fn manual_gate(mission: &Mission, verified_required: bool) -> git_auto::GitGateContext {
        let digest = mission
            .assignments
            .iter()
            .rev()
            .find_map(|a| a.verified_digest.clone());
        git_auto::GitGateContext {
            in_read_only_audit: false,
            verification_passed: !verified_required || digest.is_some(),
            failed_verification_checks: 0,
            advisor_required: false,
            advisor_approval_valid: true,
            open_blocking_findings: 0,
            pending_background_jobs: mission.waiting_for_jobs.len(),
            is_hardening_release: false,
            task_id: 1,
            phase: mission.phase.as_str().to_owned(),
            verification_fingerprint: None,
            advisor_approval_id: None,
            verified_implementation_digest: digest.clone(),
            approved_implementation_digest: digest,
        }
    }

    /// `goshcoder git status`.
    pub fn git_status_report(&self, cancel: Option<&CancellationToken>) -> String {
        let (mode, state, has_mission) = {
            let guard = lock(&self.inner.mission);
            match guard.as_ref() {
                Some(m) => (m.authorization.git_mode, m.git.clone(), true),
                None => (
                    self.team().git.mode,
                    git_auto::GitAutomationState::default(),
                    false,
                ),
            }
        };
        let settings = self.git_settings(mode);
        let mut report = git_auto::format_git_status_report_cancellable(
            &self.inner.workspace_root,
            &settings,
            &state,
            cancel,
        );
        if !has_mission {
            report.push_str("\nNo mission in this workspace; the mode shown is the team default.");
        }
        report
    }

    /// `goshcoder git checkpoint`: a local commit of the team's changes made
    /// on the human's request.
    pub fn manual_checkpoint(
        &self,
        message: Option<&str>,
        allow_unverified: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, String> {
        self.with_record(|| self.manual_checkpoint_driving(message, allow_unverified, cancel))
    }

    /// Runs `work`, which changes the record, as the only process that may;
    /// gives that up again if this session was not running the mission.
    fn with_record<T>(&self, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let took_over = self.drive().map_err(|reason| {
            if reason == DRIVEN_ELSEWHERE {
                format!("{reason}; use /git there, or end that session first")
            } else {
                reason
            }
        })?;
        let result = work();
        if took_over {
            self.stop_driving();
        }
        result
    }

    fn manual_checkpoint_driving(
        &self,
        message: Option<&str>,
        allow_unverified: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, String> {
        // Read before the mission is locked; see `current_model`.
        let team_settings = self.git_settings(GitMode::Manual);
        let mut guard = lock(&self.inner.mission);
        let Some(mission) = guard.as_mut() else {
            return Err(
                "No mission in this workspace; checkpoints record the team's work. Commit by hand instead."
                    .to_owned(),
            );
        };
        let settings = git_auto::GitAutomationSettings {
            mode: automation_mode(mission.authorization.git_mode),
            ..team_settings
        };
        let mut gate = Self::manual_gate(mission, !allow_unverified);
        // A pass counts for the files it was about. Others can be committed on
        // the human's word, as what they are: unverified.
        let current = git_auto::compute_workspace_implementation_digest(
            &self.inner.workspace_root,
            GIT_TIMEOUT_SECS,
        );
        if gate.verified_implementation_digest != current {
            gate.verification_passed = false;
            gate.verified_implementation_digest = None;
            gate.approved_implementation_digest = None;
        }
        let key = format!("manual-{}", now_ms());
        let outcome = git_auto::create_checkpoint_cancellable(
            &self.inner.workspace_root,
            &settings,
            &mut mission.git,
            git_auto::GitCheckpointTrigger::Manual,
            &key,
            message,
            &gate,
            true,
            true,
            cancel,
        );
        let text = outcome.summary();
        let ok = match &outcome {
            git_auto::GitOperationOutcome::Committed { record, .. } => {
                mission.checkpoints.push(crate::mission::Checkpoint {
                    commit_sha: record.commit_sha.clone(),
                    short_sha: record.short_sha.clone(),
                    message: message.unwrap_or("manual checkpoint").to_owned(),
                    assignment_id: mission.current_assignment,
                    verification_id: None,
                    published: false,
                    created_at_ms: now_ms(),
                });
                mission.metrics.checkpoints += 1;
                true
            }
            git_auto::GitOperationOutcome::SkippedNoChanges
            | git_auto::GitOperationOutcome::SkippedDuplicateCheckpoint { .. } => true,
            _ => false,
        };
        mission.touch(now_ms());
        self.inner.store.save(mission).map_err(|e| e.to_string())?;
        if ok { Ok(text) } else { Err(text) }
    }

    /// `goshcoder git publish`: pushes verified checkpoints to the remote the
    /// human authorized. Never a force push.
    pub fn publish(
        &self,
        dry_run: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, String> {
        self.with_record(|| self.publish_driving(dry_run, cancel))
    }

    fn publish_driving(
        &self,
        dry_run: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, String> {
        // A push takes as long as the network does. It works on a copy, so
        // the mission and the screen are not held up by it.
        let snapshot = self.snapshot().ok_or(
            "No mission in this workspace; publication covers the checkpoints a mission made.",
        )?;
        if snapshot.authorization.git_mode != GitMode::VerifiedPublish {
            return Err(format!(
                "Publication is not authorized for this mission (Git mode `{}`). Authorize the remote with `goshcoder git authorize` and start the mission with Git mode `verified-publish`.",
                snapshot.authorization.git_mode.as_str()
            ));
        }
        let settings = self.git_settings(snapshot.authorization.git_mode);
        let mut gate = Self::manual_gate(&snapshot, true);
        // Where the team's work is reviewed, what is published has been.
        gate.advisor_required = self.team().review.review_each_assignment;
        gate.advisor_approval_valid = snapshot
            .git
            .last_checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.implementation_tree_digest.as_deref())
            .is_some_and(|published| {
                snapshot
                    .assignments
                    .iter()
                    .any(|a| a.approved_digest.as_deref() == Some(published))
            });
        let mut git_state = snapshot.git.clone();
        let outcome = git_auto::publish_verified_changes_cancellable(
            &self.inner.workspace_root,
            &settings,
            &mut git_state,
            &gate,
            true,
            dry_run,
            cancel,
            |state| {
                let mut guard = lock(&self.inner.mission);
                let mission = guard.as_mut().ok_or("the mission is gone")?;
                merge_publication(&mut mission.git, state);
                self.inner.store.save(mission).map_err(|e| e.to_string())
            },
        );
        let published: Vec<String> = snapshot
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.commit_sha.clone())
            .collect();
        let mut guard = lock(&self.inner.mission);
        let Some(mission) = guard.as_mut() else {
            return Err("the mission is gone".to_owned());
        };
        merge_publication(&mut mission.git, &git_state);
        let text = outcome.summary();
        let ok = matches!(
            outcome,
            git_auto::GitOperationOutcome::Published { .. }
                | git_auto::GitOperationOutcome::ReconciledAlreadyPublished { .. }
                | git_auto::GitOperationOutcome::AlreadyPublished { .. }
        );
        if ok && !dry_run {
            for checkpoint in &mut mission.checkpoints {
                checkpoint.published |= published.contains(&checkpoint.commit_sha);
            }
        }
        mission.touch(now_ms());
        self.inner.store.save(mission).map_err(|e| e.to_string())?;
        if ok { Ok(text) } else { Err(text) }
    }

    /// `goshcoder git authorize`: records in the global `team.json` that this
    /// repository may be published to `remote`/`branch`.
    pub fn authorize_repository(
        &self,
        project_scope: bool,
        remote: &str,
        branch: &str,
        allow_publish: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, String> {
        if project_scope {
            return Err(
                "Repository authorization lives in the global team.json so a project cannot widen its own permissions; omit --project."
                    .to_owned(),
            );
        }
        let repo = git_auto::inspect_repository_cancellable(
            &self.inner.workspace_root,
            GIT_TIMEOUT_SECS,
            cancel,
        );
        if !repo.is_git_repo {
            return Err("the workspace is not a Git repository".to_owned());
        }
        if let Some(error) = repo.inspection_error.as_deref() {
            return Err(format!("cannot inspect the repository: {error}"));
        }
        let Some(url) = repo.effective_push_url(remote) else {
            return Err(format!(
                "remote `{remote}` is not configured, or has several push URLs; see `git remote -v`"
            ));
        };
        let auth = git_auto::AuthorizedGitRepository {
            repo_id: repo.repo_identity(),
            repo_root: repo.repo_root.as_ref().map(|p| p.display().to_string()),
            remote_name: remote.to_owned(),
            remote_url: url.to_owned(),
            destination_branch: branch.to_owned(),
            allow_publish,
            allow_hardening_fast_forward: false,
            require_verification: true,
            require_advisor_approval: true,
            authorized_at_ms: now_ms(),
        };
        let path = team::global_path(&self.inner.agent_dir);
        let guard = crate::file_lock::lock_edit(&path)?;
        let mut file = team::load_file(&path)
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let mut settings = git_auto::GitAutomationSettings {
            authorized_repositories: std::mem::take(&mut file.git.authorized_repositories),
            ..git_auto::GitAutomationSettings::default()
        };
        settings.authorize_repository(auth);
        file.git.authorized_repositories = settings.authorized_repositories;
        team::save_file(&path, &file).map_err(|e| e.to_string())?;
        drop(guard);
        self.reload_team();
        Ok(format!(
            "Authorized {remote}/{branch} ({url}) for {} in {}.",
            if allow_publish {
                "verified publication"
            } else {
                "local checkpoints only"
            },
            path.display()
        ))
    }

    /// `goshcoder git revoke`: removes this repository's publication
    /// authorization from the global `team.json`.
    pub fn revoke_repository(
        &self,
        project_scope: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, String> {
        if project_scope {
            return Err(
                "Repository authorization lives in the global team.json; omit --project."
                    .to_owned(),
            );
        }
        let repo = git_auto::inspect_repository_cancellable(
            &self.inner.workspace_root,
            GIT_TIMEOUT_SECS,
            cancel,
        );
        if !repo.is_git_repo {
            return Err("the workspace is not a Git repository".to_owned());
        }
        let repo_id = repo.repo_identity();
        let path = team::global_path(&self.inner.agent_dir);
        let guard = crate::file_lock::lock_edit(&path)?;
        let mut file = team::load_file(&path)
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let before = file.git.authorized_repositories.len();
        file.git
            .authorized_repositories
            .retain(|auth| auth.repo_id != repo_id);
        if file.git.authorized_repositories.len() == before {
            return Ok("Nothing to revoke: this repository had no authorization.".to_owned());
        }
        team::save_file(&path, &file).map_err(|e| e.to_string())?;
        drop(guard);
        self.reload_team();
        Ok(format!(
            "Revoked remote publication for this repository in {}.",
            path.display()
        ))
    }

    /// A multi-line status for the CLI and the `/mission` command.
    pub fn status_text(&self) -> String {
        let team = self.team();
        let mut out = String::new();
        if let Some(error) = self.load_error() {
            out.push_str(&format!("Warning: {error}\n"));
        }
        out.push_str("Team\n");
        for role in Role::ALL {
            let config = team.role(role);
            let current = self.current_model(role);
            out.push_str(&format!(
                "  {:<17} {}{}\n",
                format!("{}:", role.title()),
                current
                    .as_ref()
                    .filter(|m| m.is_configured())
                    .map(|m| {
                        let mut s = m.reference();
                        if !m.reasoning.is_empty() {
                            s.push_str(&format!(" ({})", m.reasoning));
                        }
                        s
                    })
                    .unwrap_or_else(|| "not configured".to_owned()),
                if config.fallbacks.is_empty() {
                    String::new()
                } else {
                    format!(", {} fallback(s)", config.fallbacks.len())
                }
            ));
        }
        let Some(mission) = self.snapshot() else {
            out.push_str(
                "\nNo mission in this workspace. Start one with `goshcoder mission start`.\n",
            );
            return out;
        };
        out.push_str(&format!("\nMission {} ({})\n", mission.id, mission.title));
        out.push_str(&format!(
            "  Phase: {}{}\n",
            mission.phase.title(),
            if mission.paused_by_operator {
                format!(
                    " (paused by operator{})",
                    mission
                        .pause_note
                        .as_deref()
                        .map(|n| format!(": {n}"))
                        .unwrap_or_default()
                )
            } else {
                String::new()
            }
        ));
        if let Some(parent) = mission.parent_assignment() {
            out.push_str(&format!(
                "  Parent assignment: #{} {} [{}]\n",
                parent.id,
                parent.title,
                parent.status.as_str()
            ));
        }
        if let Some(current) = mission.current() {
            out.push_str(&format!(
                "  Current assignment: #{} {} [{}]{}\n",
                current.id,
                current.title,
                current.status.as_str(),
                if current.is_temporary() {
                    " (temporary)"
                } else {
                    ""
                }
            ));
            out.push_str(&format!(
                "  Coder turns on it: {}; review rounds: {}; verification failures: {}\n",
                current.coder_turns, current.review_rounds, current.verification_failures
            ));
            if let Some(record) = mission
                .last_verification(current.id)
                .filter(|v| v.finished_at_ms.is_some())
            {
                out.push_str(&format!(
                    "  Last verification: #{} {}\n",
                    record.id,
                    match record.outcome {
                        VerificationOutcome::Passed => "passed",
                        VerificationOutcome::Failed => "failed",
                        VerificationOutcome::Unverifiable => "unverifiable",
                    }
                ));
                for blocker in mission.blockers_of(record) {
                    out.push_str(&format!("    held up by {}\n", blocker.describe()));
                }
            }
            for settled in &current.settled_failures {
                out.push_str(&format!(
                    "    set aside by review #{}: `{}`: {}\n",
                    settled.review_id, settled.check, settled.reason
                ));
            }
        }
        if let Some(roadmap) = &mission.roadmap {
            out.push_str(&format!(
                "  Roadmap: {} of {} phases complete\n",
                roadmap.completed_count(),
                roadmap.phases.len()
            ));
        }
        out.push_str(&format!(
            "  Progress: {} iterations, {} assignments done ({} temporary), {} audits, {} checkpoints\n",
            mission.iterations(),
            mission.metrics.assignments_completed,
            mission.metrics.temporary_assignments_completed,
            mission.metrics.audits,
            mission.metrics.checkpoints
        ));
        out.push_str(&format!(
            "  Reviews: {} ({} objections, {} resolved); disputes: {} ({} resolved autonomously); Lead decisions: {}\n",
            mission.metrics.advisor_reviews,
            mission.metrics.advisor_objections,
            mission.metrics.advisor_objections_resolved,
            mission.metrics.disputes,
            mission.metrics.disputes_resolved_autonomously,
            mission.metrics.lead_decisions
        ));
        if let Some(dispute) = mission.open_dispute() {
            out.push_str(&format!(
                "  Open dispute #{}: {}\n",
                dispute.id,
                dispute.reason.title()
            ));
        }
        if let Some(inflight) = &mission.inflight {
            out.push_str(&format!(
                "  In flight: {} ({})\n",
                inflight.kind.role().title(),
                inflight.id
            ));
        }
        let blocking = mission.open_blocking_count();
        let non_blocking = mission.open_non_blocking_findings().count();
        out.push_str(&format!(
            "  Findings open: {blocking} blocking, {non_blocking} non-blocking or optional\n"
        ));
        out.push_str(&format!(
            "  Accounting: {} calls, ${:.4} metered{}\n",
            mission.accounting.total_calls(),
            mission.accounting.total_metered_usd(),
            mission
                .authorization
                .budget
                .max_spend_usd
                .map(|max| format!(" of ${max:.2}"))
                .unwrap_or_default()
        ));
        out.push_str(&format!(
            "  Recovery: {} attempts, {} session rotations, {} fallback switches\n",
            mission.metrics.recovery_attempts,
            mission.metrics.session_rotations,
            mission.metrics.fallback_switches
        ));
        out.push_str(&format!(
            "  Human: {} requests, {} decisions\n",
            mission.metrics.human_requests, mission.metrics.human_decisions
        ));
        if let Some(request) = &mission.human_request {
            out.push_str(&format!(
                "\nHUMAN DECISION REQUIRED (#{}, {}):\n  {}\n",
                request.id,
                request.kind.title(),
                request.summary
            ));
            for attempted in &request.attempted {
                out.push_str(&format!("  tried: {attempted}\n"));
            }
            for option in &request.options {
                out.push_str(&format!("  option: {option}\n"));
            }
            out.push_str(&format!(
                "  Decide with: goshcoder mission decide {} approve|deny [--note <text>]\n",
                request.id
            ));
        } else if mission.phase == Phase::Recovering {
            out.push_str(&format!(
                "\nRecovering autonomously: {}\n",
                mission
                    .recovery_note
                    .as_deref()
                    .unwrap_or("operational failure")
            ));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Helpers

/// Takes over what a publication changes, leaving what the mission's own work
/// may have changed meanwhile.
fn merge_publication(
    git: &mut git_auto::GitAutomationState,
    published: &git_auto::GitAutomationState,
) {
    git.last_published = published.last_published.clone();
    git.pending_publication = published.pending_publication.clone();
    git.last_failure = published.last_failure.clone();
    git.publications_in_task = published.publications_in_task;
}

fn automation_mode(mode: GitMode) -> git_auto::GitAutomationMode {
    match mode {
        GitMode::Manual => git_auto::GitAutomationMode::Manual,
        GitMode::LocalCheckpoints => git_auto::GitAutomationMode::LocalCheckpoints,
        GitMode::VerifiedPublish => git_auto::GitAutomationMode::VerifiedPublish,
    }
}

fn role_id(role: Role) -> RoleId {
    match role {
        Role::Coder => RoleId::Executor,
        Role::Advisor => RoleId::Advisor,
        Role::Lead => RoleId::Arbitrator,
    }
}

fn short_id(id: &str) -> &str {
    &id[id.len().saturating_sub(8)..]
}

fn input_kind(input: &Input) -> &'static str {
    match input {
        Input::Start => "start",
        Input::Restart => "restart",
        Input::CoderTurnEnded(_) => "coder-turn",
        Input::AdvisorReturned(_) => "advisor-result",
        Input::LeadReturned(_) => "lead-result",
        Input::RoleFailed { .. } => "role-failed",
        Input::VerificationFinished(_) => "verification",
        Input::JobFinished { .. } => "job-finished",
        Input::CheckpointFinished { .. } => "checkpoint-finished",
        Input::Operator(_) => "operator",
    }
}

fn summarize_payload(payload: &Value) -> String {
    match payload {
        Value::Object(map) => {
            let mut parts = Vec::new();
            for key in [
                "input", "action", "claim", "verdict", "summary", "role", "class", "detail",
                "work", "command",
            ] {
                if let Some(v) = map.get(key) {
                    let text = match v {
                        Value::String(s) => s.clone(),
                        Value::Object(o) => o
                            .get("claim")
                            .or_else(|| o.get("work"))
                            .or_else(|| o.get("verdict"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| v.to_string()),
                        other => other.to_string(),
                    };
                    parts.push(format!("{key}={}", clip(&text, 80)));
                }
            }
            if parts.is_empty() {
                clip(&payload.to_string(), 160)
            } else {
                parts.join(" ")
            }
        }
        other => clip(&other.to_string(), 160),
    }
}

fn classify_advisor_failure(kind: advisor::FailureKind) -> FailureClass {
    use advisor::FailureKind as K;
    match kind {
        K::RateLimited | K::Network | K::Timeout | K::Provider | K::NotReady => {
            FailureClass::Transient
        }
        K::NotAuthenticated | K::AuthExpired | K::AuthMismatch => FailureClass::Authentication,
        K::LimitReached => FailureClass::Exhausted,
        K::NotConfigured | K::UnknownModel | K::Unsupported => FailureClass::Unavailable,
        K::InvalidResponse | K::ContextTooLarge | K::Cancelled => FailureClass::Unknown,
    }
}

fn classify_text(provider: &str, model: &str, detail: &str) -> FailureClass {
    use crate::provider_failure::ProviderFailureClass as P;
    let report = crate::provider_failure::classify_provider_failure(
        provider, model, None, None, detail, None, None, None,
    );
    match report.class {
        P::TemporaryRateLimit | P::ProviderServiceOutage | P::NetworkFailure => {
            FailureClass::Transient
        }
        P::ConfirmedSubscriptionExhaustion
        | P::MeteredApiBudgetExhaustion
        | P::ProviderModelLimit => FailureClass::Exhausted,
        P::ExpiredAuthentication | P::RevokedAuthorization => FailureClass::Authentication,
        P::UnsupportedModel => FailureClass::Unavailable,
        P::UnknownAvailability => FailureClass::Unknown,
    }
}

fn looks_like_context_exhaustion(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("context")
        && (lower.contains("too long")
            || lower.contains("too large")
            || lower.contains("exceed")
            || lower.contains("overflow")
            || lower.contains("maximum")
            || lower.contains("limit"))
        || lower.contains("prompt is too long")
        || lower.contains("input length")
}

/// What the mission's roadmap documents require as they are now, progress
/// marks left out. One that cannot be read is left out; one that is gone
/// requires nothing any more, which is a change like any other.
fn roadmap_requirements(workspace: &Path, mission: &Mission) -> Vec<DocumentText> {
    mission
        .roadmap
        .iter()
        .flat_map(|roadmap| &roadmap.documents)
        .filter_map(|document| {
            let text = match fs::read_to_string(workspace.join(&document.path)) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(_) => return None,
            };
            Some(DocumentText {
                path: document.path.clone(),
                requirements: crate::roadmap::canonicalize_roadmap_for_progress_only(&text),
            })
        })
        .collect()
}

/// Reads and parses the roadmap documents. Ones the human named must be
/// there; the default places are only looked in.
fn load_roadmap(
    workspace: &Path,
    paths: &[String],
    required: bool,
    now_ms: i64,
) -> Result<Option<Roadmap>, String> {
    let mut roadmap = Roadmap::default();
    for rel in paths {
        let path = workspace.join(rel);
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if required => {
                return Err(format!(
                    "cannot read the roadmap {}: {error}",
                    path.display()
                ));
            }
            Err(_) => continue,
        };
        let parsed = crate::roadmap::parse_roadmap_markdown(&content, Some(rel));
        if parsed.phases.is_empty() {
            continue;
        }
        let requirements = crate::roadmap::canonicalize_roadmap_for_progress_only(&content);
        roadmap.documents.push(RoadmapDocument {
            path: rel.clone(),
            sha256: crate::mission::fingerprint_exact(&content),
            authorized_at_ms: now_ms,
            authorized_requirements: crate::mission::fingerprint_exact(&requirements),
            requirements: Some(requirements),
            ..RoadmapDocument::default()
        });
        for phase in parsed.phases {
            if roadmap.phases.iter().any(|p| p.id == phase.phase_id) {
                continue;
            }
            roadmap.phases.push(RoadmapPhase {
                id: phase.phase_id,
                title: phase.title,
                objectives: phase.objectives,
                status: match phase.status {
                    crate::roadmap::RoadmapPhaseStatus::Completed => RoadmapPhaseStatus::Completed,
                    crate::roadmap::RoadmapPhaseStatus::Deferred => RoadmapPhaseStatus::Deferred,
                    crate::roadmap::RoadmapPhaseStatus::InProgress => {
                        RoadmapPhaseStatus::InProgress
                    }
                    crate::roadmap::RoadmapPhaseStatus::AuthorizedPending => {
                        RoadmapPhaseStatus::Pending
                    }
                },
                completed_by_assignment: None,
            });
        }
    }
    Ok((!roadmap.phases.is_empty()).then_some(roadmap))
}

/// Creates the Coder's notes file with a header if it does not exist.
fn write_progress_file_header(workspace: &Path, mission: &Mission) {
    let Some(rel) = mission.progress_file.as_deref() else {
        return;
    };
    let path = workspace.join(rel);
    if path.exists() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let header = format!(
        "# Mission notes: {}\n\nMission id `{}`. This file is the engineering team's running notebook. GoshCoder keeps the authoritative mission record; the Coder appends one record per iteration here: what was done, how it was verified, what is next.\n\n## Objective\n\n{}\n\n## Iteration records\n",
        mission.title,
        mission.id,
        mission.objective.trim()
    );
    let _ = fs::write(path, header);
}

/// Git evidence for a review: changed files, diff stat and, for a reviewer
/// without reading tools, a bounded diff.
fn gather_review_evidence(
    workspace: &Path,
    mission: &Mission,
    kind: &DispatchKind,
    reviewer_can_inspect: bool,
) -> ReviewEvidence {
    let mut evidence = ReviewEvidence {
        reviewer_can_inspect,
        ..ReviewEvidence::default()
    };
    if let Some(assignment) = kind.assignment_id().and_then(|id| mission.assignment(id)) {
        evidence.coder_summary = assignment.last_summary.clone();
        if let Some(record) = assignment
            .verified_by
            .and_then(|id| mission.verification(id))
            .or_else(|| {
                mission
                    .verifications
                    .iter()
                    .rev()
                    .find(|v| v.assignment_id == assignment.id)
            })
        {
            evidence.verification_detail = briefs::verification_summary(mission, record, 2_000);
        }
    }
    let snapshot = git_auto::inspect_repository(workspace, GIT_TIMEOUT_SECS);
    if !snapshot.is_git_repo {
        return evidence;
    }
    evidence.changed_files = snapshot
        .worktree_entries
        .iter()
        .map(|e| e.path.clone())
        .collect();
    // Changes since the last checkpoint, or the whole worktree diff.
    let base = mission
        .checkpoints
        .last()
        .map(|c| c.commit_sha.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "HEAD".to_owned());
    evidence.diff_stat = git_output(workspace, &["diff", "--stat", &base]).unwrap_or_default();
    if !reviewer_can_inspect {
        let mut diff = git_output(workspace, &["diff", &base]).unwrap_or_default();
        if diff.trim().is_empty() {
            // Untracked files are not in `git diff`; show their heads.
            for entry in snapshot
                .worktree_entries
                .iter()
                .filter(|e| e.untracked)
                .take(10)
            {
                if let Ok(text) = fs::read_to_string(workspace.join(&entry.path)) {
                    diff.push_str(&format!(
                        "+++ {} (new)\n{}\n",
                        entry.path,
                        clip(&text, 2_000)
                    ));
                }
            }
        }
        evidence.diff_excerpt = clip(&diff, 24_000);
    }
    evidence
}

fn git_output(workspace: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(workspace)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_servers_are_nobodys_bill() {
        for url in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:1234",
            "http://[::1]:8080/v1",
            "http://192.168.1.20:8000/v1",
            "http://10.0.0.5/v1",
        ] {
            assert!(is_local_address(url), "{url}");
        }
        for url in [
            "https://api.openai.com/v1",
            "https://localhost.example.com/v1",
            "https://8.8.8.8/v1",
            "https://user:pass@api.example.com/v1",
            "",
        ] {
            assert!(!is_local_address(url), "{url}");
        }
    }

    #[test]
    fn a_changed_team_budget_is_adopted_and_an_explicit_one_kept() {
        use crate::mission::BudgetLimits;
        let budget = |max| BudgetLimits {
            max_spend_usd: max,
            ..BudgetLimits::default()
        };
        let mut mission = Mission::new("/w", "x", 1);
        mission.authorization.team_budget = Some(budget(Some(5.0)));
        mission.authorization.budget = budget(Some(2.0));
        assert!(!adopt_budget(&mut mission, &budget(Some(5.0))));
        assert_eq!(mission.authorization.budget.max_spend_usd, Some(2.0));
        assert!(adopt_budget(&mut mission, &budget(Some(50.0))));
        assert_eq!(mission.authorization.budget.max_spend_usd, Some(50.0));
    }

    #[test]
    fn context_exhaustion_is_recognized_from_provider_text() {
        assert!(looks_like_context_exhaustion(
            "prompt is too long: 210000 tokens > 200000 maximum"
        ));
        assert!(looks_like_context_exhaustion("context window exceeded"));
        assert!(!looks_like_context_exhaustion(
            "rate limit exceeded, retry after 30s"
        ));
    }

    #[test]
    fn advisor_failures_map_to_controller_classes() {
        assert_eq!(
            classify_advisor_failure(advisor::FailureKind::RateLimited),
            FailureClass::Transient
        );
        assert_eq!(
            classify_advisor_failure(advisor::FailureKind::AuthExpired),
            FailureClass::Authentication
        );
        assert_eq!(
            classify_advisor_failure(advisor::FailureKind::LimitReached),
            FailureClass::Exhausted
        );
        assert_eq!(
            classify_advisor_failure(advisor::FailureKind::UnknownModel),
            FailureClass::Unavailable
        );
        assert_eq!(
            classify_advisor_failure(advisor::FailureKind::InvalidResponse),
            FailureClass::Unknown
        );
    }

    #[test]
    fn roadmap_loads_from_markdown_with_statuses() {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-mission-runtime-roadmap-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("ROADMAP.md"),
            "# Roadmap\n\n## Phase 1: Parser (complete)\n- [x] tokens\n\n## Phase 2: Evaluator\n- [ ] arithmetic\n- [ ] variables\n",
        )
        .unwrap();
        let roadmap = load_roadmap(&dir, &["ROADMAP.md".into(), "missing.md".into()], false, 1)
            .unwrap()
            .unwrap();
        assert!(
            load_roadmap(&dir, &["missing.md".into()], true, 1).is_err(),
            "a roadmap the human named must be there"
        );
        assert_eq!(roadmap.documents.len(), 1);
        assert_eq!(roadmap.phases.len(), 2);
        assert_eq!(roadmap.phases[0].status, RoadmapPhaseStatus::Completed);
        assert_eq!(roadmap.phases[1].status, RoadmapPhaseStatus::Pending);
        assert_eq!(roadmap.phases[1].objectives.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn payload_summaries_are_short_and_informative() {
        let summary = summarize_payload(
            &json!({"input": "coder-turn", "claim": {"claim": "complete"}, "summary": "did things"}),
        );
        assert!(summary.contains("input=coder-turn"));
        assert!(summary.contains("claim=complete"));
        assert!(summary.len() < 300);
    }
}
