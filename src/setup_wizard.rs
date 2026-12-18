//! Interactive 10-stage keyboard-driven Ratatui configuration wizard for
//! GoshCoder 2.4.0.
//!
//! Shared seamlessly between standalone CLI invocations:
//! - `goshcoder setup`
//! - `goshcoder setup --advanced`
//! - `goshcoder setup --project`
//! - `goshcoder setup --edit`
//!
//! And in-session TUI commands:
//! - `/setup`
//! - `/settings`
//!
//! Design guarantees:
//! - Uses [`crate::auto_config::AutoSettings`] as the single authoritative
//!   schema so CLI, wizard, and runtime can never drift.
//! - Runs all host provider discovery and connection tests asynchronously on
//!   worker threads with instant `Esc` cancellation so the TUI never freezes.
//! - Adapts cleanly across terminal sizes from `80×24` through `200×60` using
//!   GoshCoder's visual tokens and `NO_COLOR` policy.
//! - Protects unsaved changes, validates before save/activation, creates
//!   recoverable atomic backups, and schedules deferred activation when an
//!   active turn/transaction is running without resetting Ralph, audits,
//!   approvals, budgets, usage history, background jobs, or Git state.

use std::{
    cell::Cell,
    collections::BTreeSet,
    error::Error,
    fs,
    io::{self, BufWriter, IsTerminal},
    path::{Path, PathBuf},
    sync::{Arc, mpsc::Receiver},
    time::Duration,
};

use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode,
    },
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

use crate::{
    advisor::{self, Scope},
    agent::CancellationToken,
    auto_config::{
        AutoSettings, AutoStore, BudgetExhaustedAction, ContextStrategy, DecisionFailurePolicy,
        EngineeringProfile, OperatingMode, RoleTarget, SummarizerFailurePolicy, ValidationIssue,
        ValidationSeverity, validate_settings,
    },
    catalog::Catalog,
    decision::{DecisionProvider, OpenRouterSurface},
    discovery::{
        AuthDiscoveryStatus, BillingFilter, ConnectionTestEvent, ConnectionTestStatus,
        DiscoveryEvent, ModelSearchQuery, ModelSearchRole, ProviderDiscoveryReport,
        SelectableModel, search_models, spawn_connection_test_tracked,
        spawn_provider_discovery_tracked,
    },
    failover::{
        CapabilityTier, FailoverBillingPolicy, FailoverRestorationPolicy, FailoverStrategy,
        JevFailoverFallback,
    },
    git_auto::{
        AuthorizedGitRepository, GitAutomationMode, GitRepoSnapshot, inspect_repository,
        inspect_repository_cancellable,
    },
    presets::{
        ConfigDiff, ImportPreview, PortableConfigBundle, PortableScope, TeamPresetId,
        build_preset_settings, diff_settings, list_config_backups_for_scope,
        preview_config_backup_restore, preview_import, resolve_example_multi_subscription_team,
        restore_config_backup,
    },
    stream,
};

// Visual palette matching `src/ui.rs`
const BACKGROUND: Color = Color::Rgb(10, 10, 10);
const PANEL_BG: Color = Color::Rgb(20, 20, 20);
const SELECTED_BG: Color = Color::Rgb(27, 67, 76);
const SELECTED_TEXT: Color = Color::Rgb(239, 248, 246);
const ACCENT: Color = Color::Rgb(255, 172, 92);
const VIOLET: Color = Color::Rgb(73, 166, 191);
const CYAN: Color = Color::Rgb(86, 182, 194);
const GREEN: Color = Color::Rgb(127, 216, 143);
const AMBER: Color = Color::Rgb(242, 201, 108);
const RED: Color = Color::Rgb(246, 116, 116);
const TEXT: Color = Color::Rgb(220, 230, 232);
const MUTED: Color = Color::Rgb(119, 143, 150);
const FAINT: Color = Color::Rgb(62, 87, 96);

const SPINNER: [&str; 4] = ["⠋", "⠙", "⠸", "⠴"];
const CANONICAL_PROFILES: [&str; 6] = [
    "simple",
    "architecture",
    "sustained",
    "specialist",
    "audit",
    "hardening",
];

// ---------------------------------------------------------------------------
// Public Options, Stages & Actions

/// Launch options for the interactive configuration wizard.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WizardOptions {
    pub advanced: bool,
    pub project_scope: bool,
    pub edit_existing: bool,
}

/// The 10 ordered stages of the GoshCoder 2.4.0 configuration wizard.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum WizardStage {
    #[default]
    WelcomePreset = 0,
    ProviderDiscovery = 1,
    EngineeringTeam = 2,
    AutoModeMission = 3,
    ContextAndAudits = 4,
    GitAutomation = 5,
    ProviderFailover = 6,
    BudgetsAndLimits = 7,
    ValidationReview = 8,
    SaveAndActivate = 9,
}

impl WizardStage {
    pub const ALL: [Self; 10] = [
        Self::WelcomePreset,
        Self::ProviderDiscovery,
        Self::EngineeringTeam,
        Self::AutoModeMission,
        Self::ContextAndAudits,
        Self::GitAutomation,
        Self::ProviderFailover,
        Self::BudgetsAndLimits,
        Self::ValidationReview,
        Self::SaveAndActivate,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn number(self) -> usize {
        self as usize + 1
    }

    pub const fn short_title(self) -> &'static str {
        match self {
            Self::WelcomePreset => "Welcome & Preset",
            Self::ProviderDiscovery => "Providers & Auth",
            Self::EngineeringTeam => "Engineering Team",
            Self::AutoModeMission => "Auto Mode & Mission",
            Self::ContextAndAudits => "Context & Audits",
            Self::GitAutomation => "Git Automation",
            Self::ProviderFailover => "Provider Failover",
            Self::BudgetsAndLimits => "Budgets & Limits",
            Self::ValidationReview => "Validation & Review",
            Self::SaveAndActivate => "Save & Activate",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::WelcomePreset => {
                "Choose Basic or Advanced mode, configuration scope (Global/Project), and a capability-driven engineering preset."
            }
            Self::ProviderDiscovery => {
                "Inspect installed coding-agent CLIs, authentication, models, subscription status, and test connections asynchronously."
            }
            Self::EngineeringTeam => {
                "Assign Executor, independent Advisor, and optional Arbitrator across all six engineering profiles with searchable model & reasoning pickers."
            }
            Self::AutoModeMission => {
                "Configure Operating Mode (Manual/Assisted/Full), TypeSafe Jev decision engine, Ralph limits, and escalation thresholds."
            }
            Self::ContextAndAudits => {
                "Configure the tool-less context summarizer, context rotation thresholds, and two-stage independent audit cadence."
            }
            Self::GitAutomation => {
                "Configure deterministic local checkpoints, secret scanning, and explicit per-repository remote publication authorization."
            }
            Self::ProviderFailover => {
                "Configure intelligent subscription exhaustion failover, billing boundaries, restoration anti-flapping, and rate-limit recovery."
            }
            Self::BudgetsAndLimits => {
                "Configure metered USD spend limits and call/token budgets independently across roles (never applied to subscriptions)."
            }
            Self::ValidationReview => {
                "Review validation diagnostics, inspect exact configuration diffs, export/import secret-free bundles, or roll back from backups."
            }
            Self::SaveAndActivate => {
                "Atomically write settings with a recoverable backup and activate immediately (or at the next safe checkpoint)."
            }
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::WelcomePreset => Self::ProviderDiscovery,
            Self::ProviderDiscovery => Self::EngineeringTeam,
            Self::EngineeringTeam => Self::AutoModeMission,
            Self::AutoModeMission => Self::ContextAndAudits,
            Self::ContextAndAudits => Self::GitAutomation,
            Self::GitAutomation => Self::ProviderFailover,
            Self::ProviderFailover => Self::BudgetsAndLimits,
            Self::BudgetsAndLimits => Self::ValidationReview,
            Self::ValidationReview => Self::SaveAndActivate,
            Self::SaveAndActivate => Self::SaveAndActivate,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::WelcomePreset => Self::WelcomePreset,
            Self::ProviderDiscovery => Self::WelcomePreset,
            Self::EngineeringTeam => Self::ProviderDiscovery,
            Self::AutoModeMission => Self::EngineeringTeam,
            Self::ContextAndAudits => Self::AutoModeMission,
            Self::GitAutomation => Self::ContextAndAudits,
            Self::ProviderFailover => Self::GitAutomation,
            Self::BudgetsAndLimits => Self::ProviderFailover,
            Self::ValidationReview => Self::BudgetsAndLimits,
            Self::SaveAndActivate => Self::ValidationReview,
        }
    }
}

/// Action returned from [`SetupWizard::handle_key`] to the host TUI or CLI loop.
#[derive(Clone, Debug, PartialEq)]
pub enum WizardAction {
    Continue,
    Close,
    SaveRequested {
        scope: Scope,
        settings: Box<AutoSettings>,
        diff: ConfigDiff,
        unknown_fields: std::collections::BTreeMap<String, serde_json::Value>,
        /// R43A-04: Exact on-disk raw bytes of `scope` captured when the wizard opened (or after
        /// its last successful save/rollback) so saving a stale draft after another workspace
        /// modified the file fails closed instead of silently overwriting concurrent changes!
        expected_prior_raw: Option<String>,
        /// R45A-04: For `Scope::Project` saves, carries the exact companion global `auto.json` raw
        /// bytes observed when the wizard snapshot was captured so a sibling workspace changing
        /// global defaults (e.g. Full -> Manual) prevents stale inherited values from being written
        /// as explicit project overrides!
        expected_companion_raw: Option<Option<String>>,
    },
    RollbackRequested {
        scope: Scope,
        backup_path: PathBuf,
    },
}

// ---------------------------------------------------------------------------
// Internal Row & Overlay Models

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RowTone {
    Normal,
    Good,
    Warn,
    Bad,
    Accent,
    Muted,
}

#[derive(Clone, Debug)]
enum RowAction {
    None,
    ToggleAdvanced,
    ToggleScope,
    SelectPreset(TeamPresetId),
    ApplyExampleTeam,
    RescanProviders,
    TestProvider(String),
    SelectProfile(String),
    PickRoleModel {
        profile: String,
        role: ModelSearchRole,
    },
    ToggleProfileAdvisor(String),
    CycleProfileAdvisorPolicy(String),
    ToggleProfileArbitrator(String),
    ToggleProfileSubstituteAdvisor(String),
    ToggleProfileRalph(String),
    CycleProfileContext(String),
    EditProfileNumber {
        profile: String,
        field: ProfileNumField,
    },
    CycleOperatingMode,
    CycleDefaultProfile,
    CycleMissionScopePolicy,
    ToggleMissionScopeExpansion,
    InspectWorkspaceMissionScope,
    CycleDecisionProvider,
    CycleOpenRouterSurface,
    EditDecisionModel,
    CycleDecisionFailurePolicy,
    EditFloatSetting(FloatField),
    EditIntSetting(IntField),
    ToggleBoolSetting(BoolField),
    PickSummarizerModel,
    CycleSummarizerFailurePolicy,
    CycleGitMode,
    AuthorizeCurrentRepo,
    EditGitDestinationBranch,
    EditGitRemoteName,
    ToggleGitHardeningFf,
    CycleFailoverStrategy,
    CycleFailoverBillingPolicy,
    CycleFailoverRestorationPolicy,
    CycleFailoverAuditTier,
    CycleJevUnavailablePolicy,
    AddApprovedFallbackModel,
    ClearApprovedFallbackModels,
    ToggleAuthorizedMeteredProvider(String),
    CycleBudgetExhaustedAction,
    EditBudgetUsd(BudgetField),
    ExportPortableBundle,
    ImportPortableBundle,
    InspectDiffEntry(usize),
    RollbackLatestBackup,
    JumpToStage(WizardStage),
    CommitSave,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProfileNumField {
    AdvisorTimeout,
    AdvisorRetries,
    RalphMaxIter,
    RalphReflectEvery,
    RalphItemsPerIter,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FloatField {
    Confidence,
    HighImpact,
    NoulYes,
    NoulNo,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IntField {
    DecisionTimeout,
    DecisionMaxPerTask,
    DecisionMinInterval,
    EscalationFailures,
    EscalationUnproductive,
    EscalationMaxPerTask,
    BackgroundMaxWait,
    HardeningMaxTurns,
    CompactAtPercent,
    FreshSessionAtPercent,
    HysteresisPercent,
    CooldownTurns,
    MaxRotationsPerTask,
    SummarizerTargetTokens,
    SummarizerTimeout,
    AuditEveryNRalph,
    AuditEveryNMinutes,
    AuditMinChangedFiles,
    AuditMinDevTurns,
    AuditMinDevMinutes,
    AuditMaxPerTask,
    AuditMaxHardeningCycles,
    FailoverMaxAttempts,
    FailoverAntiFlapSecs,
    FailoverProbeSecs,
    RateLimitMaxRetries,
    RateLimitInitialBackoff,
    RateLimitMaxBackoff,
    RateLimitMaxTotalWait,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BoolField {
    NonInteractive,
    SummarizerEnabled,
    SummarizerAllowAgent,
    RotationEnabled,
    RotateOnPhaseChange,
    RotateOnProfileChange,
    AuditEnabled,
    AuditTwoStage,
    AuditOnMilestone,
    AuditOnRelease,
    EscalationEnabled,
    GitTriggerRalph,
    GitTriggerMilestone,
    GitTriggerCorrective,
    GitTriggerHardening,
    GitTriggerRotation,
    GitAllowIntermediate,
    GitSecretScanning,
    FailoverFamilyDiversity,
    RateLimitEnabled,
    RateLimitRespectRetryAfter,
    RateLimitNeverMetered,
    MissionScopeCorrectiveWork,
    MissionScopeBoundedImprovements,
    MissionScopeUseJev,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BudgetField {
    TotalTask,
    Executor,
    Advisor,
    Arbitrator,
    DecisionEngine,
    Summarizer,
    Specialist,
    Audits,
}

#[derive(Clone, Debug)]
struct StageRow {
    section: Option<String>,
    label: String,
    value: String,
    badge: Option<String>,
    help: String,
    tone: RowTone,
    adjustable: bool,
    action: RowAction,
}

impl StageRow {
    fn section(title: impl Into<String>) -> Self {
        Self {
            section: Some(title.into()),
            label: String::new(),
            value: String::new(),
            badge: None,
            help: String::new(),
            tone: RowTone::Muted,
            adjustable: false,
            action: RowAction::None,
        }
    }

    fn item(
        label: impl Into<String>,
        value: impl Into<String>,
        help: impl Into<String>,
        tone: RowTone,
        adjustable: bool,
        action: RowAction,
    ) -> Self {
        Self {
            section: None,
            label: label.into(),
            value: value.into(),
            badge: None,
            help: help.into(),
            tone,
            adjustable,
            action,
        }
    }

    fn with_badge(mut self, badge: impl Into<String>) -> Self {
        self.badge = Some(badge.into());
        self
    }

    fn is_selectable(&self) -> bool {
        self.section.is_none()
    }
}

#[derive(Clone, Debug)]
struct ModelPickerTarget {
    profile: Option<String>,
    role: ModelSearchRole,
    add_to_failover_fallbacks: bool,
}

#[derive(Clone, Debug)]
struct ModelPickerState {
    target: ModelPickerTarget,
    query: String,
    provider_filter_idx: usize,
    provider_filters: Vec<Option<String>>,
    billing_filter: BillingFilter,
    items: Vec<SelectableModel>,
    selected: usize,
    first_visible: Cell<usize>,
    thinking_idx: usize,
    supported_thinking: Vec<String>,
    error_banner: Option<String>,
}

#[derive(Clone, Debug)]
enum TextEditTarget {
    DecisionModel,
    GitRemoteName,
    GitDestinationBranch,
    FloatSetting(FloatField),
    IntSetting(IntField),
    ProfileNumber(String, ProfileNumField),
    BudgetUsd(BudgetField),
    ExportPath,
    ImportPath,
}

#[derive(Clone, Debug)]
struct TextEditState {
    title: String,
    prompt: String,
    buffer: String,
    target: TextEditTarget,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct ImportPreviewState {
    source_path: String,
    preview: ImportPreview,
    scroll: usize,
}

#[derive(Clone, Debug)]
enum WizardOverlay {
    None,
    Help,
    ModelPicker(Box<ModelPickerState>),
    TextEdit(TextEditState),
    ImportPreview(Box<ImportPreviewState>),
    DiffDetail {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
    ConfirmRollback {
        scope: Scope,
        backup_path: PathBuf,
        backup_name: String,
        diff_lines: Vec<String>,
        scroll: usize,
    },
    ConfirmDiscard,
}

// ---------------------------------------------------------------------------
// SetupWizard State Machine

/// Complete interactive state of the 10-stage GoshCoder configuration wizard.
pub struct SetupWizard {
    pub stage: WizardStage,
    pub advanced: bool,
    pub scope: Scope,
    pub project_trusted: bool,
    pub workspace: Option<PathBuf>,
    pub agent_dir: PathBuf,
    pub catalog: Arc<Catalog>,
    pub original: AutoSettings,
    pub draft: AutoSettings,
    /// Per-scope isolation (S02): toggling Global <-> Project swaps into the
    /// alternate scope's independent baseline and draft rather than copying
    /// global billing or Git publication authorizations into project scope.
    alt_scope: Scope,
    alt_original: AutoSettings,
    alt_draft: AutoSettings,
    alt_unknown_fields: std::collections::BTreeMap<String, serde_json::Value>,
    /// R43A-04: Exact on-disk raw bytes captured at wizard open / post-save for CAS validation.
    initial_global_raw: Option<String>,
    initial_project_raw: Option<String>,
    pub selected_preset: TeamPresetId,
    pub selected_profile: String,
    pub repo_snapshot: GitRepoSnapshot,
    pub git_remote_draft: String,
    pub git_branch_draft: String,
    pub git_hardening_ff_draft: bool,
    pub active_operation_in_flight: bool,

    // Async repository inspection, discovery & connection testing (zero UI thread blocking)
    repo_rx: Option<Receiver<GitRepoSnapshot>>,
    repo_cancel: CancellationToken,
    repo_worker_done: Arc<std::sync::atomic::AtomicBool>,
    repo_worker: Option<std::thread::JoinHandle<()>>,
    pub repo_inspect_in_progress: bool,

    discovery_rx: Option<Receiver<DiscoveryEvent>>,
    discovery_cancel: CancellationToken,
    discovery_worker: Option<std::thread::JoinHandle<()>>,
    pub discovery_in_progress: bool,
    pub discovery_progress: Option<(usize, usize, String)>,
    pub discovery_report: Option<ProviderDiscoveryReport>,
    /// W02: Cached pure in-memory catalog snapshot built at most once so opening/typing
    /// in the model picker before async discovery finishes never rebuilds `catalog.providers()`.
    static_catalog_report: Option<ProviderDiscoveryReport>,

    conn_test_rx: Option<Receiver<ConnectionTestEvent>>,
    conn_test_cancel: CancellationToken,
    conn_test_worker: Option<std::thread::JoinHandle<()>>,
    /// R7-22: Superseded/cancelled worker handles retained until confirmed completion (never detached).
    retiring_workers: Vec<std::thread::JoinHandle<()>>,
    pub conn_test_provider: Option<String>,
    /// Connection test outcomes stored independently so discovery events never clobber them.
    connection_statuses: std::collections::BTreeMap<String, ConnectionTestStatus>,
    /// Preserved forward-compatible unknown fields from an applied portable import (S03).
    imported_unknown_fields: std::collections::BTreeMap<String, serde_json::Value>,
    /// Read-only snapshot of the current workspace's authoritative mission scope authorization
    /// (loaded once at wizard creation so 30 FPS redraws perform zero disk I/O; Section 7).
    workspace_mission_scope: Option<crate::mission_scope::MissionAuthorizationRecord>,

    // Navigation & feedback
    selected_row: usize,
    first_visible: Cell<usize>,
    visited_stages: BTreeSet<WizardStage>,
    overlay: WizardOverlay,
    status_notice: Option<(RowTone, String)>,
    saved_summary: Option<String>,
    spinner_tick: usize,
}

impl std::fmt::Debug for SetupWizard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupWizard")
            .field("stage", &self.stage)
            .field("advanced", &self.advanced)
            .field("scope", &self.scope)
            .field("discovery_in_progress", &self.discovery_in_progress)
            .field("selected_row", &self.selected_row)
            .finish()
    }
}

impl Drop for SetupWizard {
    fn drop(&mut self) {
        self.cancel_background_tasks();
        // R6-19 + R7-22: Supervise ALL active and retiring worker handles to confirmed
        // completion on wizard teardown rather than detaching superseded handles.
        let mut handles: Vec<std::thread::JoinHandle<()>> =
            std::mem::take(&mut self.retiring_workers);
        for slot in [
            &mut self.repo_worker,
            &mut self.discovery_worker,
            &mut self.conn_test_worker,
        ] {
            if let Some(h) = slot.take() {
                handles.push(h);
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        for handle in handles {
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                crate::process::park_retiring_worker(handle);
            }
        }
        let _ = crate::process::drain_retiring_workers(std::time::Duration::from_millis(200));
    }
}

impl SetupWizard {
    /// Creates a new interactive wizard pre-populated from the authoritative
    /// [`AutoStore`] and starts asynchronous non-blocking provider discovery.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        catalog: Arc<Catalog>,
        agent_dir: PathBuf,
        workspace: Option<PathBuf>,
        project_trusted: bool,
        existing_settings: AutoSettings,
        options: WizardOptions,
        active_operation_in_flight: bool,
        start_async_discovery: bool,
    ) -> Self {
        let scope = if options.project_scope && workspace.is_some() {
            Scope::Project
        } else {
            Scope::Global
        };
        let alt_scope = match scope {
            Scope::Global => Scope::Project,
            Scope::Project => Scope::Global,
        };
        let initial_store = AutoStore::load(&agent_dir, workspace.as_deref(), project_trusted);
        let initial_global_raw = initial_store
            .loaded_layer_raw(Scope::Global)
            .map(str::to_owned);
        let initial_project_raw = initial_store
            .loaded_layer_raw(Scope::Project)
            .map(str::to_owned);
        let alt_original = if alt_scope == Scope::Project && workspace.is_none() {
            AutoSettings::default()
        } else {
            initial_store.layer_settings(alt_scope)
        };
        let alt_draft = alt_original.clone();
        // W01: When running interactively (`start_async_discovery`), run Git
        // repository inspection on a background worker thread with cooperative
        // cancellation so opening or cancelling the wizard NEVER stalls or
        // leaves orphan Git subprocesses running!
        let repo_cancel = CancellationToken::default();
        let repo_worker_done = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (repo_snapshot, repo_rx, repo_worker, repo_inspect_in_progress) =
            if start_async_discovery {
                if let Some(w) = workspace.clone() {
                    let timeout = existing_settings.git.command_timeout_seconds;
                    let cancel_worker = repo_cancel.clone();
                    let done_flag = Arc::clone(&repo_worker_done);
                    done_flag.store(false, std::sync::atomic::Ordering::Release);
                    let (tx, rx) = std::sync::mpsc::channel();
                    let handle = std::thread::spawn(move || {
                        let snap =
                            inspect_repository_cancellable(&w, timeout, Some(&cancel_worker));
                        if !cancel_worker.is_cancelled() {
                            let _ = tx.send(snap);
                        }
                        done_flag.store(true, std::sync::atomic::Ordering::Release);
                    });
                    (GitRepoSnapshot::default(), Some(rx), Some(handle), true)
                } else {
                    (GitRepoSnapshot::default(), None, None, false)
                }
            } else {
                let snap = workspace
                    .as_deref()
                    .map(|w| inspect_repository(w, existing_settings.git.command_timeout_seconds))
                    .unwrap_or_default();
                (snap, None, None, false)
            };

        let existing_auth = existing_settings.git.find_authorization(&repo_snapshot);
        let git_remote_draft = existing_auth
            .map(|a| a.remote_name.clone())
            .or_else(|| {
                if repo_snapshot.remotes.contains_key("origin") {
                    Some("origin".to_owned())
                } else {
                    repo_snapshot.remotes.keys().next().cloned()
                }
            })
            .unwrap_or_else(|| "origin".to_owned());
        let git_branch_draft = existing_auth
            .map(|a| a.destination_branch.clone())
            .or_else(|| repo_snapshot.current_branch.clone())
            .unwrap_or_default();
        let git_hardening_ff_draft = existing_auth.is_some_and(|a| a.allow_hardening_fast_forward);

        let selected_preset = existing_settings
            .preset
            .as_deref()
            .and_then(TeamPresetId::parse)
            .unwrap_or(
                if options.edit_existing && !existing_settings.profiles.is_empty() {
                    TeamPresetId::Custom
                } else {
                    TeamPresetId::TieredAiEngineering
                },
            );

        let selected_profile = if existing_settings.profiles.contains_key("sustained") {
            "sustained".to_owned()
        } else {
            existing_settings
                .profiles
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "sustained".to_owned())
        };

        let start_stage = if options.edit_existing {
            WizardStage::EngineeringTeam
        } else {
            WizardStage::WelcomePreset
        };

        let mut visited_stages = BTreeSet::new();
        visited_stages.insert(start_stage);

        let workspace_mission_scope = workspace.as_deref().and_then(|ws| {
            crate::auto_lifecycle::load_workspace_state(&agent_dir, ws)
                .0
                .mission_scope
        });

        let mut wizard = Self {
            stage: start_stage,
            advanced: options.advanced,
            scope,
            project_trusted,
            workspace,
            agent_dir,
            catalog,
            original: existing_settings.clone(),
            draft: existing_settings,
            alt_scope,
            alt_original,
            alt_draft,
            alt_unknown_fields: std::collections::BTreeMap::new(),
            initial_global_raw,
            initial_project_raw,
            selected_preset,
            selected_profile,
            repo_snapshot,
            git_remote_draft,
            git_branch_draft,
            git_hardening_ff_draft,
            active_operation_in_flight,
            repo_rx,
            repo_cancel,
            repo_worker_done,
            repo_worker,
            repo_inspect_in_progress,
            discovery_rx: None,
            discovery_cancel: CancellationToken::default(),
            discovery_worker: None,
            discovery_in_progress: false,
            discovery_progress: None,
            discovery_report: None,
            static_catalog_report: None,
            conn_test_rx: None,
            conn_test_cancel: CancellationToken::default(),
            conn_test_worker: None,
            retiring_workers: Vec::new(),
            conn_test_provider: None,
            connection_statuses: std::collections::BTreeMap::new(),
            imported_unknown_fields: std::collections::BTreeMap::new(),
            workspace_mission_scope,
            selected_row: 0,
            first_visible: Cell::new(0),
            visited_stages,
            overlay: WizardOverlay::None,
            status_notice: if options.project_scope && !project_trusted {
                Some((
                    RowTone::Warn,
                    "Project is not trusted yet; run `/trust` or `goshcoder trust on` before saving project scope.".to_owned(),
                ))
            } else {
                None
            },
            saved_summary: None,
            spinner_tick: 0,
        };

        // Ensure draft has profiles ready when editing from an empty fresh install
        if wizard.draft.profiles.is_empty() && options.edit_existing {
            let built = build_preset_settings(
                TeamPresetId::TieredAiEngineering,
                &wizard.catalog,
                None,
                Some(&wizard.draft),
            );
            wizard.draft = built.settings;
        }

        if start_async_discovery {
            wizard.start_discovery(true);
        } else {
            // Fast synchronous non-probing snapshot for deterministic unit tests.
            let rep = crate::discovery::discover_providers_sync(
                &wizard.catalog,
                wizard.workspace.as_deref(),
                false,
                &CancellationToken::default(),
            );
            wizard.discovery_report = Some(rep);
        }
        wizard.snap_selection_to_first_row();
        wizard
    }

    /// R44A-03: Binds the wizard's expected baseline raw bytes AND alternate-scope draft directly
    /// from the EXACT same [`AutoStore`] snapshot that produced `existing_settings`, eliminating
    /// split-brain stale overwrites when another workspace modifies global `auto.json` before
    /// `/settings` or `goshcoder setup` opens!
    pub fn with_baseline_from_store(mut self, store: &AutoStore) -> Self {
        self.initial_global_raw = store.loaded_layer_raw(Scope::Global).map(str::to_owned);
        self.initial_project_raw = store.loaded_layer_raw(Scope::Project).map(str::to_owned);
        let alt = if self.alt_scope == Scope::Project && self.workspace.is_none() {
            AutoSettings::default()
        } else {
            store.layer_settings(self.alt_scope)
        };
        self.alt_original = alt.clone();
        self.alt_draft = alt;
        self
    }

    pub fn is_dirty(&self) -> bool {
        self.draft != self.original || self.alt_draft != self.alt_original
    }

    /// Exposes the cooperative Git inspection cancellation token for tests (W01/TV07).
    pub fn repo_cancel_token(&self) -> CancellationToken {
        self.repo_cancel.clone()
    }

    /// Waits up to `timeout` for the background Git inspection worker thread to
    /// terminate cleanly after cancellation (W01/TV07).
    pub fn wait_repo_worker_stopped(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while !self
            .repo_worker_done
            .load(std::sync::atomic::Ordering::Acquire)
        {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Exposes the current connection-test status map for deterministic tests (TV07).
    pub fn connection_status_for(&self, provider_id: &str) -> Option<&ConnectionTestStatus> {
        self.connection_statuses.get(provider_id)
    }

    /// Test-only helper exposing `(total_items, auth_ready_items)` of the currently
    /// open `ModelPicker` overlay so TV07 can verify real incremental discovery refresh.
    #[cfg(test)]
    pub fn open_model_picker_ready_count(&self) -> Option<(usize, usize)> {
        match &self.overlay {
            WizardOverlay::ModelPicker(picker) => Some((
                picker.items.len(),
                picker.items.iter().filter(|m| m.auth_ready).count(),
            )),
            _ => None,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.discovery_in_progress
            || self.conn_test_provider.is_some()
            || self.repo_inspect_in_progress
    }

    /// Rebases the cached alternate scope baseline & draft after a save or rollback so revoking a
    /// global authorization can NEVER be silently reinstated by saving a stale cached project draft
    /// later (S02). When `committed_layers` is supplied (R45A-05), reconstructs strictly from the
    /// exact committed snapshot captured inside `_cfg_tx_lock` without re-reading live disk.
    fn rebase_alt_scope_from_snapshot(
        &mut self,
        committed_layers: Option<(Option<&str>, Option<&str>)>,
    ) {
        if self.alt_scope == Scope::Project && self.workspace.is_none() {
            return;
        }
        let fresh = match committed_layers {
            Some((g_raw, p_raw)) => AutoStore::load_from_verified_layers(
                &self.agent_dir,
                self.workspace.as_deref(),
                self.project_trusted,
                g_raw.map(str::as_bytes),
                p_raw.map(str::as_bytes),
            )
            .layer_settings(self.alt_scope),
            None => AutoStore::load(
                &self.agent_dir,
                self.workspace.as_deref(),
                self.project_trusted,
            )
            .layer_settings(self.alt_scope),
        };
        let alt_was_clean = self.alt_draft == self.alt_original;
        if alt_was_clean {
            self.alt_original = fresh.clone();
            self.alt_draft = fresh;
        } else {
            // S02: True three-way merge between `(old_base, alt_draft, fresh)`!
            // - Preserves unsaved additions (`in alt_draft`, NOT in `old_base`).
            // - Preserves unsaved removals (`in old_base`, NOT in `alt_draft`), NEVER
            //   reinstating an authorization the user deleted in the alternate draft!
            // - Preserves unsaved same-identity modifications ONLY when that identity
            //   was NOT revoked from `fresh` (so a Global revocation always wins and can
            //   NEVER be silently reinstated by a stale dirty Project draft!).
            let old_base = std::mem::replace(&mut self.alt_original, fresh.clone());

            // 1. Three-way merge `failover.authorized_metered_providers`
            let removed_metered: Vec<String> = old_base
                .failover
                .authorized_metered_providers
                .iter()
                .filter(|old| {
                    !self
                        .alt_draft
                        .failover
                        .authorized_metered_providers
                        .iter()
                        .any(|cur| cur.eq_ignore_ascii_case(old))
                })
                .cloned()
                .collect();
            let mut next_metered: Vec<String> = fresh
                .failover
                .authorized_metered_providers
                .iter()
                .filter(|f| !removed_metered.iter().any(|rm| rm.eq_ignore_ascii_case(f)))
                .cloned()
                .collect();
            for p in &self.alt_draft.failover.authorized_metered_providers {
                let was_in_old = old_base
                    .failover
                    .authorized_metered_providers
                    .iter()
                    .any(|old| old.eq_ignore_ascii_case(p));
                if !was_in_old && !next_metered.iter().any(|cur| cur.eq_ignore_ascii_case(p)) {
                    next_metered.push(p.clone());
                }
            }
            self.alt_draft.failover.authorized_metered_providers = next_metered;

            // 2. Three-way merge `git.authorized_repositories` by composite identity
            //    `(repo_id, remote_name, destination_branch)`.
            let same_repo_id =
                |a: &crate::git_auto::AuthorizedGitRepository,
                 b: &crate::git_auto::AuthorizedGitRepository| {
                    a.repo_id == b.repo_id
                        && a.remote_name == b.remote_name
                        && a.destination_branch == b.destination_branch
                };
            let removed_repos: Vec<&crate::git_auto::AuthorizedGitRepository> = old_base
                .git
                .authorized_repositories
                .iter()
                .filter(|old| {
                    !self
                        .alt_draft
                        .git
                        .authorized_repositories
                        .iter()
                        .any(|cur| same_repo_id(cur, old))
                })
                .collect();
            let mut next_repos: Vec<crate::git_auto::AuthorizedGitRepository> = fresh
                .git
                .authorized_repositories
                .iter()
                .filter(|f| !removed_repos.iter().any(|rm| same_repo_id(f, rm)))
                .map(|f| {
                    // S02: True FIELD-LEVEL 3-way merge within each composite repository
                    // identity `(repo_id, remote_name, destination_branch)`!
                    // - Untouched fields in `alt_draft` ALWAYS take `fresh` (preserving
                    //   global revocations like `allow_publish: true -> false`!).
                    // - Independently modified fields in `alt_draft` keep the user's edit.
                    // - Conflicting permission booleans FAIL CLOSED (revocation `false` wins
                    //   for `allow_*`; stricter `true` wins for `require_*`!).
                    let Some(d) = self
                        .alt_draft
                        .git
                        .authorized_repositories
                        .iter()
                        .find(|d| same_repo_id(d, f))
                    else {
                        return f.clone();
                    };
                    let Some(o) = old_base
                        .git
                        .authorized_repositories
                        .iter()
                        .find(|o| same_repo_id(o, f))
                    else {
                        return f.clone();
                    };
                    let merge_perm = |old_v: bool, fresh_v: bool, draft_v: bool| -> bool {
                        if fresh_v == draft_v || draft_v == old_v {
                            fresh_v
                        } else if fresh_v == old_v {
                            draft_v
                        } else {
                            // Conflict: preserve revocation (fail-closed).
                            false
                        }
                    };
                    let merge_req = |old_v: bool, fresh_v: bool, draft_v: bool| -> bool {
                        if fresh_v == draft_v || draft_v == old_v {
                            fresh_v
                        } else if fresh_v == old_v {
                            draft_v
                        } else {
                            // Conflict: preserve stricter safety requirement.
                            true
                        }
                    };
                    let mut merged = f.clone();
                    if d.repo_root != o.repo_root && f.repo_root == o.repo_root {
                        merged.repo_root = d.repo_root.clone();
                    }
                    if d.remote_url != o.remote_url && f.remote_url == o.remote_url {
                        merged.remote_url = d.remote_url.clone();
                    }
                    merged.allow_publish =
                        merge_perm(o.allow_publish, f.allow_publish, d.allow_publish);
                    merged.allow_hardening_fast_forward = merge_perm(
                        o.allow_hardening_fast_forward,
                        f.allow_hardening_fast_forward,
                        d.allow_hardening_fast_forward,
                    );
                    merged.require_verification = merge_req(
                        o.require_verification,
                        f.require_verification,
                        d.require_verification,
                    );
                    merged.require_advisor_approval = merge_req(
                        o.require_advisor_approval,
                        f.require_advisor_approval,
                        d.require_advisor_approval,
                    );
                    merged.authorized_at_ms = f.authorized_at_ms.max(d.authorized_at_ms);
                    merged
                })
                .collect();
            for r in &self.alt_draft.git.authorized_repositories {
                let was_in_old = old_base
                    .git
                    .authorized_repositories
                    .iter()
                    .any(|old| same_repo_id(old, r));
                if !was_in_old && !next_repos.iter().any(|cur| same_repo_id(cur, r)) {
                    next_repos.push(r.clone());
                }
            }
            self.alt_draft.git.authorized_repositories = next_repos;
        }
    }

    pub fn set_save_result(&mut self, result: Result<String, String>) {
        self.set_save_result_with_committed_raws(result, None, None);
    }

    /// R45A-05: Refreshes wizard baseline raw bytes strictly from the EXACT committed snapshot
    /// captured inside `_cfg_tx_lock` (when provided) instead of re-reading live disk after
    /// releasing locks, so a peer edit arriving between unlock and UI refresh can NEVER be
    /// silently adopted as the wizard's baseline and overwritten on a subsequent save!
    pub fn set_save_result_with_committed_raws(
        &mut self,
        result: Result<String, String>,
        committed_global_raw: Option<Option<String>>,
        committed_project_raw: Option<Option<String>>,
    ) {
        match result {
            Ok(msg) => {
                self.original = self.draft.clone();
                self.imported_unknown_fields.clear();
                let used_committed = if let (Some(g_raw), Some(p_raw)) =
                    (committed_global_raw, committed_project_raw)
                {
                    self.initial_global_raw = g_raw;
                    self.initial_project_raw = p_raw;
                    true
                } else {
                    let refreshed = AutoStore::load(
                        &self.agent_dir,
                        self.workspace.as_deref(),
                        self.project_trusted,
                    );
                    self.initial_global_raw =
                        refreshed.loaded_layer_raw(Scope::Global).map(str::to_owned);
                    self.initial_project_raw = refreshed
                        .loaded_layer_raw(Scope::Project)
                        .map(str::to_owned);
                    false
                };
                if used_committed {
                    let g_clone = self.initial_global_raw.clone();
                    let p_clone = self.initial_project_raw.clone();
                    self.rebase_alt_scope_from_snapshot(Some((
                        g_clone.as_deref(),
                        p_clone.as_deref(),
                    )));
                } else {
                    self.rebase_alt_scope_from_snapshot(None);
                }
                self.saved_summary = Some(msg.clone());
                self.status_notice = Some((RowTone::Good, msg));
            }
            Err(err) => {
                self.status_notice = Some((RowTone::Bad, err));
            }
        }
    }

    pub fn set_rollback_result(&mut self, result: Result<(AutoSettings, String), String>) {
        self.set_rollback_result_with_committed_raws(result, None, None);
    }

    /// R45A-05: Refreshes wizard baseline raw bytes after rollback strictly from the exact
    /// committed snapshot captured inside `_cfg_tx_lock` (never adopting a peer's post-unlock edit).
    pub fn set_rollback_result_with_committed_raws(
        &mut self,
        result: Result<(AutoSettings, String), String>,
        committed_global_raw: Option<Option<String>>,
        committed_project_raw: Option<Option<String>>,
    ) {
        match result {
            Ok((restored, msg)) => {
                self.draft = restored.clone();
                self.original = restored;
                self.imported_unknown_fields.clear();
                let used_committed = if let (Some(g_raw), Some(p_raw)) =
                    (committed_global_raw, committed_project_raw)
                {
                    self.initial_global_raw = g_raw;
                    self.initial_project_raw = p_raw;
                    true
                } else {
                    let refreshed = AutoStore::load(
                        &self.agent_dir,
                        self.workspace.as_deref(),
                        self.project_trusted,
                    );
                    self.initial_global_raw =
                        refreshed.loaded_layer_raw(Scope::Global).map(str::to_owned);
                    self.initial_project_raw = refreshed
                        .loaded_layer_raw(Scope::Project)
                        .map(str::to_owned);
                    false
                };
                if used_committed {
                    let g_clone = self.initial_global_raw.clone();
                    let p_clone = self.initial_project_raw.clone();
                    self.rebase_alt_scope_from_snapshot(Some((
                        g_clone.as_deref(),
                        p_clone.as_deref(),
                    )));
                } else {
                    self.rebase_alt_scope_from_snapshot(None);
                }
                self.status_notice = Some((RowTone::Good, msg));
            }
            Err(err) => {
                self.status_notice = Some((RowTone::Bad, err));
            }
        }
    }

    /// Routes bracketed terminal paste events into the active wizard modal input
    /// so pasted paths/queries never leak into the hidden chat composer (Wizard #5).
    pub fn handle_paste(&mut self, text: &str) -> bool {
        let cleaned: String = text
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
            .collect();
        if cleaned.is_empty() {
            return true;
        }
        match &mut self.overlay {
            WizardOverlay::TextEdit(edit) => {
                edit.buffer.push_str(&cleaned);
                edit.error = None;
                true
            }
            WizardOverlay::ModelPicker(_) => {
                let mut picker = match std::mem::replace(&mut self.overlay, WizardOverlay::None) {
                    WizardOverlay::ModelPicker(p) => p,
                    _ => return true,
                };
                picker.query.push_str(&cleaned);
                self.refresh_model_picker(&mut picker);
                self.overlay = WizardOverlay::ModelPicker(picker);
                true
            }
            _ => true,
        }
    }

    /// Starts (or restarts) asynchronous provider discovery off the UI thread.
    pub fn start_discovery(&mut self, probe_versions: bool) {
        self.discovery_cancel.cancel();
        if let Some(prev) = self.discovery_worker.take() {
            if prev.is_finished() {
                let _ = prev.join();
            } else {
                self.retiring_workers.push(prev);
            }
        }
        let cancel = CancellationToken::default();
        self.discovery_cancel = cancel.clone();
        let (rx, handle) = spawn_provider_discovery_tracked(
            Arc::clone(&self.catalog),
            self.workspace.clone(),
            probe_versions,
            cancel,
        );
        self.discovery_rx = Some(rx);
        self.discovery_worker = Some(handle);
        self.discovery_in_progress = true;
        self.discovery_progress = Some((0, 0, "scanning…".to_owned()));
    }

    /// Attaches a controlled discovery event receiver so deterministic tests can verify
    /// incremental live `ModelPicker` rendering while another provider remains pending (P1-04).
    #[cfg(test)]
    pub(crate) fn attach_discovery_channel_for_test(&mut self, rx: Receiver<DiscoveryEvent>) {
        self.discovery_cancel.cancel();
        self.discovery_rx = Some(rx);
        self.discovery_in_progress = true;
        self.discovery_report = None;
        self.discovery_progress = Some((0, 2, "pending".to_owned()));
    }

    /// Starts an asynchronous, cancellable connection test for one provider.
    /// Explicitly transitions any superseded in-flight test to `Cancelled` (Wizard #3).
    pub fn start_connection_test(&mut self, provider_id: String) {
        if let Some(prev_pid) = self.conn_test_provider.take() {
            self.conn_test_cancel.cancel();
            if prev_pid != provider_id {
                self.connection_statuses
                    .insert(prev_pid.clone(), ConnectionTestStatus::Cancelled);
                if let Some(rep) = self.discovery_report.as_mut()
                    && let Some(p) = rep.provider_mut(&prev_pid)
                {
                    p.connection_status = ConnectionTestStatus::Cancelled;
                }
            }
        } else {
            self.conn_test_cancel.cancel();
        }
        if let Some(prev) = self.conn_test_worker.take() {
            if prev.is_finished() {
                let _ = prev.join();
            } else {
                self.retiring_workers.push(prev);
            }
        }
        let cancel = CancellationToken::default();
        self.conn_test_cancel = cancel.clone();
        self.connection_statuses
            .insert(provider_id.clone(), ConnectionTestStatus::Testing);
        if let Some(rep) = self.discovery_report.as_mut()
            && let Some(p) = rep.provider_mut(&provider_id)
        {
            p.connection_status = ConnectionTestStatus::Testing;
        }
        self.conn_test_provider = Some(provider_id.clone());
        let (rx, handle) = spawn_connection_test_tracked(
            Arc::clone(&self.catalog),
            provider_id,
            self.workspace.clone(),
            cancel,
        );
        self.conn_test_rx = Some(rx);
        self.conn_test_worker = Some(handle);
    }

    /// Cancels any active async Git inspection, discovery, or connection test cleanly (W01).
    pub fn cancel_background_tasks(&mut self) {
        self.repo_cancel.cancel();
        if self.repo_inspect_in_progress {
            self.repo_inspect_in_progress = false;
            self.repo_rx = None;
        }
        if self.discovery_in_progress {
            self.discovery_cancel.cancel();
            self.discovery_in_progress = false;
            self.discovery_rx = None;
            self.status_notice = Some((RowTone::Warn, "Provider discovery cancelled.".to_owned()));
        }
        if let Some(pid) = self.conn_test_provider.take() {
            self.conn_test_cancel.cancel();
            self.conn_test_rx = None;
            self.connection_statuses
                .insert(pid.clone(), ConnectionTestStatus::Cancelled);
            if let Some(rep) = self.discovery_report.as_mut()
                && let Some(p) = rep.provider_mut(&pid)
            {
                p.connection_status = ConnectionTestStatus::Cancelled;
            }
            self.status_notice = Some((
                RowTone::Warn,
                format!("Cancelled connection test for {pid}."),
            ));
        }
    }

    /// Polls off-thread Git inspection, discovery & connection test channels without blocking.
    /// Returns `true` if UI state changed and should be redrawn.
    pub fn poll_background(&mut self) -> bool {
        let mut changed = false;
        // R7-22: Drain any completed retiring worker handles cleanly.
        let mut still_running = Vec::new();
        for h in self.retiring_workers.drain(..) {
            if h.is_finished() {
                let _ = h.join();
            } else {
                still_running.push(h);
            }
        }
        self.retiring_workers = still_running;
        if self.is_busy() {
            self.spinner_tick = self.spinner_tick.wrapping_add(1);
            changed = true;
        }

        // Poll async Git repository inspection (Wizard #1).
        if let Some(rx) = &self.repo_rx
            && let Ok(snap) = rx.try_recv()
        {
            changed = true;
            let existing_auth = self.draft.git.find_authorization(&snap);
            if self.git_remote_draft.is_empty() || self.git_remote_draft == "origin" {
                self.git_remote_draft = existing_auth
                    .map(|a| a.remote_name.clone())
                    .or_else(|| {
                        if snap.remotes.contains_key("origin") {
                            Some("origin".to_owned())
                        } else {
                            snap.remotes.keys().next().cloned()
                        }
                    })
                    .unwrap_or_else(|| "origin".to_owned());
            }
            if self.git_branch_draft.is_empty() {
                self.git_branch_draft = existing_auth
                    .map(|a| a.destination_branch.clone())
                    .or_else(|| snap.current_branch.clone())
                    .unwrap_or_default();
            }
            if let Some(a) = existing_auth {
                self.git_hardening_ff_draft = a.allow_hardening_fast_forward;
            }
            self.repo_snapshot = snap;
            self.repo_inspect_in_progress = false;
            self.repo_rx = None;
        }

        let mut finish_disc = false;
        let mut discovery_updated = false;
        if let Some(rx) = &self.discovery_rx {
            while let Ok(evt) = rx.try_recv() {
                changed = true;
                match evt {
                    DiscoveryEvent::Progress {
                        completed,
                        total,
                        provider_id,
                    } => {
                        self.discovery_progress = Some((completed, total, provider_id));
                    }
                    DiscoveryEvent::ProviderUpdated(mut card) => {
                        // Wizard #4: Preserve independently tracked connection-test status!
                        if let Some(saved_conn) = self.connection_statuses.get(&card.provider_id) {
                            card.connection_status = saved_conn.clone();
                        }
                        let rep = self.discovery_report.get_or_insert_with(Default::default);
                        if let Some(existing) = rep.provider_mut(&card.provider_id) {
                            *existing = *card;
                        } else {
                            rep.providers.push(*card);
                        }
                        discovery_updated = true;
                    }
                    DiscoveryEvent::Finished(mut report) => {
                        for p in &mut report.providers {
                            if let Some(saved_conn) = self.connection_statuses.get(&p.provider_id) {
                                p.connection_status = saved_conn.clone();
                            }
                        }
                        self.discovery_report = Some(report);
                        self.discovery_in_progress = false;
                        self.discovery_progress = None;
                        finish_disc = true;
                        discovery_updated = true;
                    }
                }
            }
        }
        if finish_disc {
            self.discovery_rx = None;
            if let Some(h) = self.discovery_worker.take() {
                let _ = h.join();
            }
        }
        // W02: Refresh an open searchable model picker whenever incremental
        // provider discovery cards arrive so live auth/readiness badges update!
        if discovery_updated && matches!(self.overlay, WizardOverlay::ModelPicker(_)) {
            let mut picker = match std::mem::replace(&mut self.overlay, WizardOverlay::None) {
                WizardOverlay::ModelPicker(p) => p,
                other => {
                    self.overlay = other;
                    return changed;
                }
            };
            let prev_filter = picker
                .provider_filters
                .get(picker.provider_filter_idx)
                .cloned()
                .flatten();
            let mut filters: Vec<Option<String>> = vec![None];
            if let Some(rep) = &self.discovery_report {
                for p in &rep.providers {
                    if !p.available_models.is_empty() {
                        filters.push(Some(p.provider_id.clone()));
                    }
                }
            }
            picker.provider_filter_idx = prev_filter
                .as_deref()
                .and_then(|pf| filters.iter().position(|f| f.as_deref() == Some(pf)))
                .unwrap_or(0);
            picker.provider_filters = filters;
            self.refresh_model_picker(&mut picker);
            self.overlay = WizardOverlay::ModelPicker(picker);
        }

        let mut finish_conn = false;
        if let Some(rx) = &self.conn_test_rx {
            while let Ok(evt) = rx.try_recv() {
                changed = true;
                match evt {
                    ConnectionTestEvent::Started { provider_id } => {
                        self.conn_test_provider = Some(provider_id.clone());
                        self.connection_statuses
                            .insert(provider_id, ConnectionTestStatus::Testing);
                    }
                    ConnectionTestEvent::Finished {
                        provider_id,
                        status,
                    } => {
                        let summary = format!("{provider_id}: {}", status.summary());
                        let tone = match &status {
                            ConnectionTestStatus::Ok { .. } => RowTone::Good,
                            ConnectionTestStatus::BinaryReachableUnverified { .. } => RowTone::Warn,
                            ConnectionTestStatus::Failed { .. } => RowTone::Bad,
                            _ => RowTone::Warn,
                        };
                        self.connection_statuses
                            .insert(provider_id.clone(), status.clone());
                        if let Some(rep) = self.discovery_report.as_mut()
                            && let Some(p) = rep.provider_mut(&provider_id)
                        {
                            p.connection_status = status;
                        }
                        self.status_notice = Some((tone, summary));
                        if self.conn_test_provider.as_deref() == Some(provider_id.as_str()) {
                            self.conn_test_provider = None;
                            finish_conn = true;
                        }
                    }
                }
            }
        }
        if finish_conn {
            self.conn_test_rx = None;
            if let Some(h) = self.conn_test_worker.take() {
                let _ = h.join();
            }
        }
        changed
    }

    pub fn goto_stage(&mut self, stage: WizardStage) {
        self.stage = stage;
        self.visited_stages.insert(stage);
        self.first_visible.set(0);
        self.snap_selection_to_first_row();
    }

    fn snap_selection_to_first_row(&mut self) {
        let rows = self.build_stage_rows();
        if self.stage == WizardStage::SaveAndActivate
            && let Some(save_idx) = rows
                .iter()
                .position(|r| matches!(r.action, RowAction::CommitSave))
        {
            self.selected_row = save_idx;
            return;
        }
        self.selected_row = rows.iter().position(StageRow::is_selectable).unwrap_or(0);
    }

    /// Handles one keyboard event and returns the resulting [`WizardAction`].
    pub fn handle_key(&mut self, key: KeyEvent) -> WizardAction {
        if key.kind == KeyEventKind::Release {
            return WizardAction::Continue;
        }

        // Dispatch active modal overlay first.
        match &self.overlay {
            WizardOverlay::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc
                        | KeyCode::Enter
                        | KeyCode::Char('?')
                        | KeyCode::Char('q')
                        | KeyCode::F(1)
                ) {
                    self.overlay = WizardOverlay::None;
                }
                return WizardAction::Continue;
            }
            WizardOverlay::ConfirmDiscard => {
                match key.code {
                    KeyCode::Char('d' | 'D' | 'y' | 'Y') => {
                        self.cancel_background_tasks();
                        self.overlay = WizardOverlay::None;
                        return WizardAction::Close;
                    }
                    KeyCode::Char('s' | 'S') => {
                        self.overlay = WizardOverlay::None;
                        self.goto_stage(WizardStage::ValidationReview);
                    }
                    KeyCode::Esc | KeyCode::Char('c' | 'C' | 'n' | 'N') => {
                        self.overlay = WizardOverlay::None;
                    }
                    _ => {}
                }
                return WizardAction::Continue;
            }
            WizardOverlay::ModelPicker(_) => {
                self.handle_model_picker_key(key);
                return WizardAction::Continue;
            }
            WizardOverlay::TextEdit(_) => {
                self.handle_text_edit_key(key);
                return WizardAction::Continue;
            }
            WizardOverlay::ImportPreview(_) => {
                self.handle_import_preview_key(key);
                return WizardAction::Continue;
            }
            WizardOverlay::DiffDetail { .. } => {
                if let WizardOverlay::DiffDetail { lines, scroll, .. } = &mut self.overlay {
                    match key.code {
                        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                            self.overlay = WizardOverlay::None;
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if *scroll + 1 < lines.len() {
                                *scroll += 1;
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            *scroll = scroll.saturating_sub(1);
                        }
                        KeyCode::PageDown => {
                            *scroll = (*scroll + 10).min(lines.len().saturating_sub(1));
                        }
                        KeyCode::PageUp => {
                            *scroll = scroll.saturating_sub(10);
                        }
                        _ => {}
                    }
                }
                return WizardAction::Continue;
            }
            WizardOverlay::ConfirmRollback { .. } => {
                let mut confirmed: Option<(Scope, PathBuf)> = None;
                let mut close = false;
                if let WizardOverlay::ConfirmRollback {
                    scope,
                    backup_path,
                    diff_lines,
                    scroll,
                    ..
                } = &mut self.overlay
                {
                    match key.code {
                        KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                            confirmed = Some((*scope, backup_path.clone()));
                            close = true;
                        }
                        KeyCode::Esc | KeyCode::Char('n' | 'N' | 'q') => {
                            close = true;
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if *scroll + 1 < diff_lines.len() {
                                *scroll += 1;
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            *scroll = scroll.saturating_sub(1);
                        }
                        KeyCode::PageDown => {
                            *scroll = (*scroll + 10).min(diff_lines.len().saturating_sub(1));
                        }
                        KeyCode::PageUp => {
                            *scroll = scroll.saturating_sub(10);
                        }
                        _ => {}
                    }
                }
                if close {
                    self.overlay = WizardOverlay::None;
                }
                if let Some((scope, backup_path)) = confirmed {
                    return WizardAction::RollbackRequested { scope, backup_path };
                }
                return WizardAction::Continue;
            }
            WizardOverlay::None => {}
        }

        // Global wizard navigation & shortcuts
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'd'))
        {
            return self.request_close();
        }
        match key.code {
            KeyCode::Esc => {
                if self.is_busy() {
                    self.cancel_background_tasks();
                    return WizardAction::Continue;
                }
                return self.request_close();
            }
            KeyCode::Char('q') => return self.request_close(),
            KeyCode::Char('?') | KeyCode::F(1) => {
                self.overlay = WizardOverlay::Help;
                return WizardAction::Continue;
            }
            KeyCode::Char('a') => {
                self.advanced = !self.advanced;
                self.status_notice = Some((
                    RowTone::Accent,
                    format!(
                        "Switched to {} configuration mode.",
                        if self.advanced { "Advanced" } else { "Basic" }
                    ),
                ));
                self.clamp_selected_row();
                return WizardAction::Continue;
            }
            KeyCode::Char(']') | KeyCode::Tab => {
                let next = self.stage.next();
                self.goto_stage(next);
                return WizardAction::Continue;
            }
            KeyCode::Char('[') | KeyCode::BackTab => {
                let prev = self.stage.prev();
                self.goto_stage(prev);
                return WizardAction::Continue;
            }
            KeyCode::Char(d @ '1'..='9') if key.modifiers.contains(KeyModifiers::ALT) => {
                let idx = (d as u8 - b'1') as usize;
                if let Some(&st) = WizardStage::ALL.get(idx) {
                    self.goto_stage(st);
                }
                return WizardAction::Continue;
            }
            KeyCode::Char('0') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.goto_stage(WizardStage::SaveAndActivate);
                return WizardAction::Continue;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                return WizardAction::Continue;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                return WizardAction::Continue;
            }
            KeyCode::PageUp => {
                self.move_selection(-8);
                return WizardAction::Continue;
            }
            KeyCode::PageDown => {
                self.move_selection(8);
                return WizardAction::Continue;
            }
            KeyCode::Home => {
                self.snap_selection_to_first_row();
                return WizardAction::Continue;
            }
            KeyCode::End => {
                let rows = self.build_stage_rows();
                if let Some(pos) = rows.iter().rposition(StageRow::is_selectable) {
                    self.selected_row = pos;
                }
                return WizardAction::Continue;
            }
            KeyCode::Left | KeyCode::Char('h') => {
                let rows = self.build_stage_rows();
                if let Some(row) = rows.get(self.selected_row)
                    && row.adjustable
                {
                    return self.execute_row_action(row.action.clone(), -1);
                }
                let prev = self.stage.prev();
                self.goto_stage(prev);
                return WizardAction::Continue;
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let rows = self.build_stage_rows();
                if let Some(row) = rows.get(self.selected_row)
                    && row.adjustable
                {
                    return self.execute_row_action(row.action.clone(), 1);
                }
                let next = self.stage.next();
                self.goto_stage(next);
                return WizardAction::Continue;
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let rows = self.build_stage_rows();
                if let Some(row) = rows.get(self.selected_row) {
                    return self.execute_row_action(row.action.clone(), 1);
                }
                return WizardAction::Continue;
            }
            KeyCode::Char('r') if self.stage == WizardStage::ProviderDiscovery => {
                self.start_discovery(true);
                return WizardAction::Continue;
            }
            KeyCode::Char('e') if self.stage == WizardStage::ValidationReview => {
                return self.execute_row_action(RowAction::ExportPortableBundle, 1);
            }
            KeyCode::Char('i') if self.stage == WizardStage::ValidationReview => {
                return self.execute_row_action(RowAction::ImportPortableBundle, 1);
            }
            KeyCode::Char('b') if self.stage == WizardStage::ValidationReview => {
                return self.execute_row_action(RowAction::RollbackLatestBackup, 1);
            }
            _ => {}
        }
        WizardAction::Continue
    }

    fn request_close(&mut self) -> WizardAction {
        if self.is_dirty() {
            self.overlay = WizardOverlay::ConfirmDiscard;
            WizardAction::Continue
        } else {
            self.cancel_background_tasks();
            WizardAction::Close
        }
    }

    fn clamp_selected_row(&mut self) {
        let rows = self.build_stage_rows();
        if rows.is_empty() {
            self.selected_row = 0;
            return;
        }
        if self.selected_row >= rows.len() || !rows[self.selected_row].is_selectable() {
            self.selected_row = rows.iter().position(StageRow::is_selectable).unwrap_or(0);
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let rows = self.build_stage_rows();
        let selectable: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.is_selectable().then_some(i))
            .collect();
        if selectable.is_empty() {
            self.selected_row = 0;
            return;
        }
        let cur_pos = selectable
            .iter()
            .position(|&i| i == self.selected_row)
            .unwrap_or(0);
        let next_pos =
            (cur_pos as isize + delta).clamp(0, (selectable.len() - 1) as isize) as usize;
        self.selected_row = selectable[next_pos];
    }

    // -----------------------------------------------------------------------
    // Stage Row Builders (All 10 Stages, Basic & Advanced)

    fn build_stage_rows(&self) -> Vec<StageRow> {
        match self.stage {
            WizardStage::WelcomePreset => self.rows_welcome_preset(),
            WizardStage::ProviderDiscovery => self.rows_provider_discovery(),
            WizardStage::EngineeringTeam => self.rows_engineering_team(),
            WizardStage::AutoModeMission => self.rows_auto_mode_mission(),
            WizardStage::ContextAndAudits => self.rows_context_and_audits(),
            WizardStage::GitAutomation => self.rows_git_automation(),
            WizardStage::ProviderFailover => self.rows_provider_failover(),
            WizardStage::BudgetsAndLimits => self.rows_budgets_and_limits(),
            WizardStage::ValidationReview => self.rows_validation_review(),
            WizardStage::SaveAndActivate => self.rows_save_and_activate(),
        }
    }

    fn rows_welcome_preset(&self) -> Vec<StageRow> {
        let mut rows = vec![
            StageRow::section("Configuration Mode & Scope"),
            StageRow::item(
                "Wizard complexity mode",
                if self.advanced {
                    "Advanced (all TAIE settings)"
                } else {
                    "Basic (guided defaults)"
                },
                "Press Space/←/→ or 'a' to switch between guided Basic mode and full Advanced TAIE configuration.",
                RowTone::Accent,
                true,
                RowAction::ToggleAdvanced,
            ),
            StageRow::item(
                "Configuration scope",
                match self.scope {
                    Scope::Global => {
                        format!("Global ({})", self.agent_dir.join("auto.json").display())
                    }
                    Scope::Project => match self.workspace.as_deref() {
                        Some(w) => format!(
                            "Project ({}){}",
                            w.join(".goshcoder/auto.json").display(),
                            if self.project_trusted {
                                ""
                            } else {
                                " [untrusted]"
                            }
                        ),
                        None => "Project (no workspace open)".to_owned(),
                    },
                },
                "Global applies across workspaces; Project saves overrides in .goshcoder/auto.json (requires /trust).",
                if self.scope == Scope::Project && !self.project_trusted {
                    RowTone::Warn
                } else {
                    RowTone::Normal
                },
                true,
                RowAction::ToggleScope,
            ),
            StageRow::section("Engineering Team Presets (capability-driven, editable)"),
        ];

        for preset in TeamPresetId::ALL {
            let active = self.selected_preset == preset;
            let mut row = StageRow::item(
                preset.title(),
                if active {
                    "● Selected"
                } else {
                    "Select preset"
                },
                preset.description(),
                if active {
                    RowTone::Good
                } else {
                    RowTone::Normal
                },
                false,
                RowAction::SelectPreset(preset),
            );
            if active {
                row = row.with_badge("active");
            }
            rows.push(row);
        }

        // Offer the multi-subscription TAIE example team when the host has those bridges installed
        if resolve_example_multi_subscription_team(&self.catalog, self.discovery_report.as_ref())
            .is_some()
        {
            rows.push(StageRow::section("Host Multi-Subscription Example Team"));
            rows.push(StageRow::item(
                "Apply resolved TAIE example team",
                "Ember / Astra / Opus / Wonder Full",
                "Populates all 6 profiles using your installed Muse Code, Codex CLI, and Claude Code subscriptions (editable in Stage 3).",
                RowTone::Accent,
                false,
                RowAction::ApplyExampleTeam,
            ));
        }

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 2: Providers & Auth",
            "Next →",
            "Inspect installed coding-agent CLIs, API providers, and test connections.",
            RowTone::Good,
            false,
            RowAction::JumpToStage(WizardStage::ProviderDiscovery),
        ));
        rows
    }

    fn rows_provider_discovery(&self) -> Vec<StageRow> {
        let mut rows = vec![StageRow::section("Host Provider Discovery (Asynchronous)")];
        let scan_val = if self.discovery_in_progress {
            let spin = SPINNER[self.spinner_tick % SPINNER.len()];
            match &self.discovery_progress {
                Some((done, total, pid)) if *total > 0 => {
                    format!("{spin} scanning {done}/{total} ({pid}) · Esc cancels")
                }
                _ => format!("{spin} scanning host providers… · Esc cancels"),
            }
        } else if let Some(rep) = &self.discovery_report {
            let ready = rep.ready_providers().count();
            let agents_n = rep.installed_agents().count();
            format!(
                "{ready} ready ({agents_n} coding CLIs) · {} ms [Enter/r rescan]",
                rep.duration_ms
            )
        } else {
            "Press Enter to scan providers".to_owned()
        };
        rows.push(StageRow::item(
            "Provider discovery scan",
            scan_val,
            "Discovers installed official coding-agent bridges, CLI versions, auth status, models, reasoning levels, and subscription availability.",
            if self.discovery_in_progress {
                RowTone::Accent
            } else {
                RowTone::Good
            },
            false,
            RowAction::RescanProviders,
        ));

        if let Some(rep) = &self.discovery_report {
            rows.push(StageRow::section(
                "Ready Providers & Installed Coding Agents",
            ));
            let mut ready_any = false;
            for p in rep.providers.iter().filter(|p| p.is_selectable()) {
                ready_any = true;
                let ver = p
                    .version
                    .as_deref()
                    .map(|v| format!(" · {v}"))
                    .unwrap_or_default();
                let sub = if p.is_agent_bridge {
                    format!(" · quota: {}", p.subscription_availability.summary())
                } else {
                    String::new()
                };
                let conn = match &p.connection_status {
                    ConnectionTestStatus::Untested => String::new(),
                    other => format!(" · test: {}", other.summary()),
                };
                let unverified_sign_in = matches!(
                    p.auth_status,
                    AuthDiscoveryStatus::InstalledUnverified { .. }
                );
                let val = format!(
                    "{}{} · {} models{}{}",
                    p.billing_label,
                    ver,
                    p.available_models.len(),
                    sub,
                    conn
                );
                let mut help = format!(
                    "{} ({}) — Auth: {}. Press Enter to run non-blocking connection test.",
                    p.name,
                    p.provider_id,
                    p.auth_status.summary()
                );
                if !p.known_limitations.is_empty() {
                    help.push_str(" | ");
                    help.push_str(&p.known_limitations.join("; "));
                }
                let tone = match &p.connection_status {
                    ConnectionTestStatus::Failed { .. } => RowTone::Bad,
                    ConnectionTestStatus::Testing => RowTone::Accent,
                    ConnectionTestStatus::BinaryReachableUnverified { .. } => RowTone::Warn,
                    _ if unverified_sign_in => RowTone::Warn,
                    _ => RowTone::Good,
                };
                let marker = if unverified_sign_in { "◐" } else { "✓" };
                rows.push(
                    StageRow::item(
                        format!("{marker} {}", p.name),
                        val,
                        help,
                        tone,
                        false,
                        RowAction::TestProvider(p.provider_id.clone()),
                    )
                    .with_badge(if p.is_agent_bridge { "CLI" } else { "API" }),
                );
            }
            if !ready_any {
                rows.push(StageRow::item(
                    "No ready providers detected yet",
                    "Configure at least one CLI or API key",
                    "Install/sign in to a coding CLI (claude, codex, muse) or run `goshcoder auth login openrouter` / `goshcoder auth set <provider>`.",
                    RowTone::Warn,
                    false,
                    RowAction::None,
                ));
            }

            rows.push(StageRow::section("Unconfigured / Optional Providers"));
            for p in rep
                .providers
                .iter()
                .filter(|p| !p.is_selectable())
                .take(if self.advanced { 40 } else { 10 })
            {
                rows.push(StageRow::item(
                    format!("○ {}", p.name),
                    p.auth_status.summary(),
                    format!("Optional ({}). Setup: {}", p.provider_id, p.setup_hint),
                    RowTone::Muted,
                    false,
                    RowAction::TestProvider(p.provider_id.clone()),
                ));
            }
        }

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 3: Engineering Team",
            "Next →",
            "Configure Executor, Advisor, and Arbitrator assignments across engineering profiles.",
            RowTone::Good,
            false,
            RowAction::JumpToStage(WizardStage::EngineeringTeam),
        ));
        rows
    }

    fn rows_engineering_team(&self) -> Vec<StageRow> {
        let mut rows = vec![StageRow::section("Select Engineering Profile to Edit")];
        let mut names: Vec<String> = CANONICAL_PROFILES.iter().map(|s| (*s).to_owned()).collect();
        for k in self.draft.profiles.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }

        for name in &names {
            let active = self.selected_profile == *name;
            let summary = match self.draft.profiles.get(name) {
                Some(p) => {
                    let exec = format_target_compact(&p.executor);
                    let adv = if p.advisor_enabled {
                        p.advisor
                            .as_ref()
                            .map(format_target_compact)
                            .unwrap_or_else(|| "unset".to_owned())
                    } else {
                        "none".to_owned()
                    };
                    let arb = if p.arbitrator_enabled {
                        p.arbitrator
                            .as_ref()
                            .map(format_target_compact)
                            .unwrap_or_else(|| "unset".to_owned())
                    } else {
                        "none".to_owned()
                    };
                    format!("exec={exec} · adv={adv} · arb={arb}")
                }
                None => "(unconfigured — Enter to create)".to_owned(),
            };
            let mut row = StageRow::item(
                format!("{}{}", if active { "▸ " } else { "  " }, name),
                summary,
                format!(
                    "Select profile `{name}` to customize its Executor, Advisor, Arbitrator, and policies below."
                ),
                if active {
                    RowTone::Accent
                } else {
                    RowTone::Normal
                },
                false,
                RowAction::SelectProfile(name.clone()),
            );
            if active {
                row = row.with_badge("editing");
            }
            rows.push(row);
        }

        if let Some(prof) = self.draft.profiles.get(&self.selected_profile) {
            let pname = self.selected_profile.clone();
            let exec_role = match prof.role {
                crate::auto_config::ProfileRole::Audit => ModelSearchRole::AuditExecutor,
                crate::auto_config::ProfileRole::Hardening => ModelSearchRole::HardeningExecutor,
                _ => ModelSearchRole::Executor,
            };
            rows.push(StageRow::section(format!(
                "Profile `{pname}` Role Assignments"
            )));
            rows.push(StageRow::item(
                "Executor model & reasoning",
                format_target_detailed(&self.catalog, &prof.executor),
                "Press Enter to open searchable model & reasoning effort picker (preserves rolling aliases).",
                if prof.executor.is_configured() {
                    RowTone::Good
                } else {
                    RowTone::Bad
                },
                false,
                RowAction::PickRoleModel {
                    profile: pname.clone(),
                    role: exec_role,
                },
            ));
            rows.push(StageRow::item(
                "Advisor enabled",
                bool_badge(prof.advisor_enabled),
                "Independent advisor challenges assumptions, plans, implementation, and audit evidence.",
                if prof.advisor_enabled {
                    RowTone::Good
                } else {
                    RowTone::Muted
                },
                true,
                RowAction::ToggleProfileAdvisor(pname.clone()),
            ));
            if prof.advisor_enabled {
                let adv_val = prof
                    .advisor
                    .as_ref()
                    .map(|t| format_target_detailed(&self.catalog, t))
                    .unwrap_or_else(|| "unset — Enter to select".to_owned());
                let self_review = prof.advisor.as_ref().is_some_and(|a| {
                    a.reference()
                        .eq_ignore_ascii_case(&prof.executor.reference())
                });
                rows.push(StageRow::item(
                    "Advisor model & reasoning",
                    adv_val,
                    "Must be independent from the Executor (self-review is rejected).",
                    if self_review {
                        RowTone::Bad
                    } else if prof.advisor.is_some() {
                        RowTone::Good
                    } else {
                        RowTone::Warn
                    },
                    false,
                    RowAction::PickRoleModel {
                        profile: pname.clone(),
                        role: ModelSearchRole::Advisor,
                    },
                ));
                rows.push(StageRow::item(
                    "Advisor policy",
                    prof.advisor_policy.as_str(),
                    "Controls how proactively the Advisor gates plans, edits, and final verification.",
                    RowTone::Normal,
                    true,
                    RowAction::CycleProfileAdvisorPolicy(pname.clone()),
                ));
            }
            rows.push(StageRow::item(
                "Optional Arbitrator enabled",
                bool_badge(prof.arbitrator_enabled),
                "Dormant read-only tie-breaker invoked ONLY on genuine engineering deadlocks (distinct from substitute advisor).",
                if prof.arbitrator_enabled {
                    RowTone::Good
                } else {
                    RowTone::Muted
                },
                true,
                RowAction::ToggleProfileArbitrator(pname.clone()),
            ));
            if prof.arbitrator_enabled {
                let arb_val = prof
                    .arbitrator
                    .as_ref()
                    .map(|t| format_target_detailed(&self.catalog, t))
                    .unwrap_or_else(|| "unset — Enter to select".to_owned());
                rows.push(StageRow::item(
                    "Arbitrator model & reasoning",
                    arb_val,
                    "Must be read-only safe and independent from both Executor and Advisor.",
                    if prof.arbitrator.is_some() {
                        RowTone::Good
                    } else {
                        RowTone::Warn
                    },
                    false,
                    RowAction::PickRoleModel {
                        profile: pname.clone(),
                        role: ModelSearchRole::Arbitrator,
                    },
                ));
            }

            if self.advanced {
                rows.push(StageRow::section(format!(
                    "Profile `{pname}` Advanced Policies"
                )));
                rows.push(StageRow::item(
                    "Allow Arbitrator as substitute advisor",
                    bool_badge(prof.allow_arbitrator_as_substitute_advisor),
                    "Explicit opt-in allowing the Arbitrator to substitute when primary Advisor is unavailable (barred from self-arbitrating).",
                    RowTone::Normal,
                    true,
                    RowAction::ToggleProfileSubstituteAdvisor(pname.clone()),
                ));
                rows.push(StageRow::item(
                    "Advisor timeout (seconds)",
                    prof.advisor_timeout_seconds
                        .map_or_else(|| "inherit (180s)".to_owned(), |s| format!("{s}s")),
                    "Per-profile advisor timeout isolated from other profiles (10..=1800s).",
                    RowTone::Normal,
                    false,
                    RowAction::EditProfileNumber {
                        profile: pname.clone(),
                        field: ProfileNumField::AdvisorTimeout,
                    },
                ));
                rows.push(StageRow::item(
                    "Advisor bounded retries",
                    prof.advisor_retries
                        .map_or_else(|| "inherit (2)".to_owned(), |r| r.to_string()),
                    "Per-profile bounded retries on retryable advisor failures (0..=5).",
                    RowTone::Normal,
                    false,
                    RowAction::EditProfileNumber {
                        profile: pname.clone(),
                        field: ProfileNumField::AdvisorRetries,
                    },
                ));
                rows.push(StageRow::item(
                    "Ralph persistent mission loop",
                    bool_badge(prof.ralph_enabled),
                    "Enable persistent Ralph loop execution when this profile runs sustained development.",
                    RowTone::Normal,
                    true,
                    RowAction::ToggleProfileRalph(pname.clone()),
                ));
                if prof.ralph_enabled {
                    rows.push(StageRow::item(
                        "Ralph max iterations",
                        prof.ralph_max_iterations.to_string(),
                        "Maximum Ralph loop iterations before pausing (0..=10000).",
                        RowTone::Normal,
                        false,
                        RowAction::EditProfileNumber {
                            profile: pname.clone(),
                            field: ProfileNumField::RalphMaxIter,
                        },
                    ));
                    rows.push(StageRow::item(
                        "Ralph reflection interval",
                        format!("every {} iter(s)", prof.ralph_reflect_every),
                        "Reflection cadence across Ralph iterations (0..=500).",
                        RowTone::Normal,
                        false,
                        RowAction::EditProfileNumber {
                            profile: pname.clone(),
                            field: ProfileNumField::RalphReflectEvery,
                        },
                    ));
                    rows.push(StageRow::item(
                        "Ralph items per iteration",
                        prof.ralph_items_per_iteration.to_string(),
                        "Target work items addressed per Ralph iteration (0..=100).",
                        RowTone::Normal,
                        false,
                        RowAction::EditProfileNumber {
                            profile: pname.clone(),
                            field: ProfileNumField::RalphItemsPerIter,
                        },
                    ));
                }
                rows.push(StageRow::item(
                    "Context transition strategy",
                    prof.context_policy.title(),
                    "Whether entering this profile continues, compacts, or rotates to a fresh session.",
                    RowTone::Normal,
                    true,
                    RowAction::CycleProfileContext(pname),
                ));
            }
        }

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 4: Auto Mode & Mission",
            "Next →",
            "Configure Operating Mode, Jev decision engine, and mission limits.",
            RowTone::Good,
            false,
            RowAction::JumpToStage(WizardStage::AutoModeMission),
        ));
        rows
    }

    fn rows_auto_mode_mission(&self) -> Vec<StageRow> {
        let d = &self.draft.decision;
        let mut rows = vec![
            StageRow::section("Auto Mode & Decision Engine (TypeSafe Jev)"),
            StageRow::item(
                "Operating mode",
                self.draft.mode.title(),
                "Manual = zero Jev calls; Assisted = Jev recommends & user approves; Full = Jev recommends & Rust enforces deterministic guardrails.",
                match self.draft.mode {
                    OperatingMode::Full => RowTone::Good,
                    OperatingMode::Assisted => RowTone::Accent,
                    OperatingMode::Manual => RowTone::Muted,
                },
                true,
                RowAction::CycleOperatingMode,
            ),
            StageRow::item(
                "Default engineering profile",
                self.draft
                    .default_profile
                    .as_deref()
                    .unwrap_or("(auto-selected)"),
                "Starting engineering profile when no specific rubric rule matches.",
                RowTone::Normal,
                true,
                RowAction::CycleDefaultProfile,
            ),
            StageRow::item(
                "Jev decision provider",
                d.provider.title(),
                "Jev recommends discretionary decisions; Rust deterministically enforces mandatory lifecycle and safety transitions.",
                RowTone::Normal,
                true,
                RowAction::CycleDecisionProvider,
            ),
            StageRow::item(
                "Jev model identifier",
                d.model.clone(),
                "Structured Jev model (e.g. `jev-latest` or `~typesafe/jev-latest`). `jev-router` is rejected.",
                RowTone::Normal,
                false,
                RowAction::EditDecisionModel,
            ),
        ];

        if d.provider == DecisionProvider::OpenRouter {
            rows.push(StageRow::item(
                "OpenRouter decision surface",
                d.openrouter_surface.as_str(),
                "`decisions` = /api/alpha/decisions; `system-one` = /api/v1/systemone.",
                RowTone::Normal,
                true,
                RowAction::CycleOpenRouterSurface,
            ));
        }

        if self.advanced {
            rows.push(StageRow::section("Decision Confidence & Safety Thresholds"));
            rows.push(StageRow::item(
                "Standard confidence threshold",
                format!("{:.2}", d.confidence_threshold),
                "Minimum calibrated Jev confidence for routine discretionary recommendations (0.10..=0.99).",
                RowTone::Normal,
                false,
                RowAction::EditFloatSetting(FloatField::Confidence),
            ));
            rows.push(StageRow::item(
                "High-impact confidence threshold",
                format!("{:.2}", d.high_impact_confidence_threshold),
                "Minimum Jev confidence for escalations, audits, and fresh-session rotations.",
                RowTone::Normal,
                false,
                RowAction::EditFloatSetting(FloatField::HighImpact),
            ));
            rows.push(StageRow::item(
                "Noul YES threshold",
                format!("{:.2}", d.noul_yes_threshold),
                "Calibrated probability threshold required for binary Noul YES decisions.",
                RowTone::Normal,
                false,
                RowAction::EditFloatSetting(FloatField::NoulYes),
            ));
            rows.push(StageRow::item(
                "Noul NO threshold",
                format!("{:.2}", d.noul_no_threshold),
                "Calibrated probability ceiling for binary Noul NO decisions.",
                RowTone::Normal,
                false,
                RowAction::EditFloatSetting(FloatField::NoulNo),
            ));
            rows.push(StageRow::item(
                "Decision failure policy",
                d.on_failure.as_str(),
                "Action when Jev is unreachable or low-confidence on discretionary checkpoints (mandatory Rust rules still apply).",
                RowTone::Normal,
                true,
                RowAction::CycleDecisionFailurePolicy,
            ));
            rows.push(StageRow::item(
                "Decision HTTP timeout (seconds)",
                format!("{}s", d.timeout_seconds),
                "HTTP timeout (2..=120s) for structured Jev decision calls.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::DecisionTimeout),
            ));
            rows.push(StageRow::item(
                "Decision min interval (seconds)",
                format!("{}s", d.min_interval_seconds),
                "Cooldown between routine discretionary Jev evaluations.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::DecisionMinInterval),
            ));
            rows.push(StageRow::item(
                "Allow Auto Mode in non-interactive `run`",
                bool_badge(self.draft.non_interactive),
                "Enables Auto Mode orchestration inside `goshcoder run` when true.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::NonInteractive),
            ));

            rows.push(StageRow::section(
                "Escalation, Hardening & Background Verification Limits",
            ));
            rows.push(StageRow::item(
                "Specialist escalation enabled",
                bool_badge(self.draft.escalation.enabled),
                "Escalate stuck or complex debugging tasks to the specialist profile.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::EscalationEnabled),
            ));
            rows.push(StageRow::item(
                "Consecutive failures threshold",
                self.draft
                    .escalation
                    .consecutive_failures_threshold
                    .to_string(),
                "Consecutive failed turns before specialist escalation triggers (2..=20).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::EscalationFailures),
            ));
            rows.push(StageRow::item(
                "Unproductive turns threshold",
                self.draft
                    .escalation
                    .unproductive_turns_threshold
                    .to_string(),
                "Unproductive turns before specialist escalation triggers (2..=30).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::EscalationUnproductive),
            ));
            rows.push(StageRow::item(
                "Max escalations per task",
                self.draft.escalation.max_escalations_per_task.to_string(),
                "Upper bound on specialist escalations per task (0..=20).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::EscalationMaxPerTask),
            ));
            rows.push(StageRow::item(
                "Max hardening continuation turns",
                self.draft.max_hardening_continuation_turns.to_string(),
                "Bounded autonomous continuation turns inside a single hardening cycle (1..=200).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::HardeningMaxTurns),
            ));
            rows.push(StageRow::item(
                "Background verification max wait (seconds)",
                format!("{}s", self.draft.background_max_wait_seconds),
                "Ceiling for long-running background test/QEMU/sanitizer jobs (default 14400s = 4h).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::BackgroundMaxWait),
            ));
            rows.push(StageRow::item(
                "Classification rubric rules",
                format!(
                    "{} rule(s) across 15 categories",
                    self.draft.rubric.rules.len()
                ),
                "Deterministic task-category & complexity routing rules applied alongside Jev.",
                RowTone::Muted,
                false,
                RowAction::None,
            ));
        }

        let ms = &self.draft.mission_scope;
        rows.push(StageRow::section("Mission Scope & Roadmap Authorization"));
        rows.push(StageRow::item(
            "Mission scope autonomy policy",
            ms.policy.title(),
            ms.policy.description(),
            match ms.policy {
                crate::mission_scope::ScopeAutonomyPolicy::StrictTaskScope => RowTone::Warn,
                crate::mission_scope::ScopeAutonomyPolicy::ApprovedRoadmapProgression => {
                    RowTone::Good
                }
                crate::mission_scope::ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements => {
                    RowTone::Accent
                }
                crate::mission_scope::ScopeAutonomyPolicy::AskBeforeMaterialExpansion => {
                    RowTone::Normal
                }
            },
            true,
            RowAction::CycleMissionScopePolicy,
        ));
        rows.push(StageRow::item(
            "Allow related corrective work",
            bool_badge(ms.allow_related_corrective_work),
            "Permit verification fixes, hardening, and tests/docs directly required by approved objectives.",
            if ms.allow_related_corrective_work {
                RowTone::Good
            } else {
                RowTone::Muted
            },
            true,
            RowAction::ToggleBoolSetting(BoolField::MissionScopeCorrectiveWork),
        ));
        rows.push(StageRow::item(
            "Current workspace mission scope",
            match self.workspace_mission_scope.as_ref() {
                Some(rec) => rec.compact_sidebar_badge(),
                None => "None authorized yet (use /scope authorize)".to_owned(),
            },
            "Inspect the authoritative workspace mission authorization record, approved phases, roadmap integrity, and any pending scope decisions.",
            if self
                .workspace_mission_scope
                .as_ref()
                .is_some_and(|r| r.pending_clarification.is_some())
            {
                RowTone::Warn
            } else if self.workspace_mission_scope.is_some() {
                RowTone::Good
            } else {
                RowTone::Muted
            },
            false,
            RowAction::InspectWorkspaceMissionScope,
        ));
        if self.advanced {
            rows.push(StageRow::item(
                "On genuine scope expansion",
                ms.on_scope_expansion.title(),
                "Choose whether genuine scope expansion pauses with actionable options or blocks automatically.",
                RowTone::Normal,
                true,
                RowAction::ToggleMissionScopeExpansion,
            ));
            rows.push(StageRow::item(
                "Allow bounded related improvements",
                bool_badge(ms.allow_bounded_improvements),
                "Active only under 'Approved roadmap with bounded related improvements' policy.",
                if ms.allow_bounded_improvements {
                    RowTone::Accent
                } else {
                    RowTone::Muted
                },
                true,
                RowAction::ToggleBoolSetting(BoolField::MissionScopeBoundedImprovements),
            ));
            rows.push(StageRow::item(
                "Use Jev for ambiguous scope classification",
                bool_badge(ms.use_jev_for_ambiguous_scope),
                "Jev recommends a scope classification only for genuinely ambiguous work; Rust validates every recommendation.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::MissionScopeUseJev),
            ));
        }

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 5: Context & Audits",
            "Next →",
            "Configure context summarization, rotation, and independent audit cadence.",
            RowTone::Good,
            false,
            RowAction::JumpToStage(WizardStage::ContextAndAudits),
        ));
        rows
    }

    fn rows_context_and_audits(&self) -> Vec<StageRow> {
        let sum = &self.draft.summarizer;
        let rot = &self.draft.rotation;
        let aud = &self.draft.audit;
        let mut rows = vec![
            StageRow::section("Context Summarizer (Zero-Tool HandoverV1)"),
            StageRow::item(
                "Context summarizer enabled",
                bool_badge(sum.enabled),
                "Generates compact HandoverV1 narratives without replacing Rust's authoritative machine state.",
                if sum.enabled {
                    RowTone::Good
                } else {
                    RowTone::Muted
                },
                true,
                RowAction::ToggleBoolSetting(BoolField::SummarizerEnabled),
            ),
            StageRow::item(
                "Summarizer model",
                if sum.is_configured() {
                    format!("{}/{}", sum.provider, sum.model)
                } else {
                    "unset — Enter to pick inexpensive model".to_owned()
                },
                "Choose a cheap, fast native API model (Jev models are rejected; zero tools granted).",
                if sum.is_configured() {
                    RowTone::Good
                } else {
                    RowTone::Warn
                },
                false,
                RowAction::PickSummarizerModel,
            ),
            StageRow::section("Independent Audits"),
            StageRow::item(
                "Independent audits enabled",
                bool_badge(aud.enabled),
                "Schedules fresh-session read-only audits followed by mandatory feature-freeze hardening when blocking findings exist.",
                if aud.enabled {
                    RowTone::Good
                } else {
                    RowTone::Muted
                },
                true,
                RowAction::ToggleBoolSetting(BoolField::AuditEnabled),
            ),
            StageRow::item(
                "Two-stage independent audit",
                bool_badge(aud.two_stage_independent),
                "Stage 1 inspects freshly without prior bias; Stage 2 reconciles against prior findings before exiting.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::AuditTwoStage),
            ),
            StageRow::item(
                "Audit every N Ralph iterations",
                if aud.every_n_ralph_iterations == 0 {
                    "off".to_owned()
                } else {
                    format!("every {} iter(s)", aud.every_n_ralph_iterations)
                },
                "Periodic audit cadence tied to completed Ralph iterations (0 disables).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::AuditEveryNRalph),
            ),
        ];

        if self.advanced {
            rows.push(StageRow::section("Advanced Context Rotation & Summarizer"));
            rows.push(StageRow::item(
                "Automatic context rotation enabled",
                bool_badge(rot.enabled),
                "Monitors active context occupancy with hysteresis and cooldowns.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::RotationEnabled),
            ));
            rows.push(StageRow::item(
                "Compact / Fresh-session thresholds",
                format!(
                    "{}% / {}%",
                    rot.compact_at_percent, rot.fresh_session_at_percent
                ),
                "Active context occupancy percentage triggering Compact or FreshSession rotation.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::CompactAtPercent),
            ));
            rows.push(StageRow::item(
                "Fresh-session occupancy threshold",
                format!("{}%", rot.fresh_session_at_percent),
                "Occupancy percentage triggering a fresh session handover.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::FreshSessionAtPercent),
            ));
            rows.push(StageRow::item(
                "Rotation hysteresis (%)",
                format!("{}%", rot.hysteresis_percent),
                "Hysteresis margin preventing rapid rotation oscillation.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::HysteresisPercent),
            ));
            rows.push(StageRow::item(
                "Rotation cooldown (turns)",
                format!("{} turns", rot.cooldown_turns),
                "Minimum turns between automatic context rotations.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::CooldownTurns),
            ));
            rows.push(StageRow::item(
                "Max context rotations per task",
                rot.max_rotations_per_task.to_string(),
                "Upper bound on automatic context rotations within a single task.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::MaxRotationsPerTask),
            ));
            rows.push(StageRow::item(
                "Rotate context on phase change",
                bool_badge(rot.rotate_on_phase_change),
                "Controls whether context rotates when transitioning lifecycle phases.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::RotateOnPhaseChange),
            ));
            rows.push(StageRow::item(
                "Rotate context on profile change",
                bool_badge(rot.rotate_on_profile_change),
                "Controls whether context rotates when switching engineering profiles.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::RotateOnProfileChange),
            ));
            rows.push(StageRow::item(
                "Summarizer failure policy",
                sum.on_failure.as_str(),
                "Action if summarizer fails (pause, abort-transition, or authoritative-state-only).",
                RowTone::Normal,
                true,
                RowAction::CycleSummarizerFailurePolicy,
            ));
            rows.push(StageRow::item(
                "Summarizer target tokens",
                format!("{} tok", sum.target_summary_tokens),
                "Target HandoverV1 narrative token budget (300..=8000).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::SummarizerTargetTokens),
            ));
            rows.push(StageRow::item(
                "Summarizer HTTP timeout (seconds)",
                format!("{}s", sum.timeout_seconds),
                "Timeout for HandoverV1 summarization calls.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::SummarizerTimeout),
            ));
            rows.push(StageRow::item(
                "Allow agent bridge for summarizer",
                bool_badge(sum.allow_agent_bridge),
                "Off by default so summarization uses zero-tool native API models.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::SummarizerAllowAgent),
            ));

            rows.push(StageRow::section(
                "Advanced Audit Cadence & Hardening Limits",
            ));
            rows.push(StageRow::item(
                "Audit every N minutes",
                if aud.every_n_minutes == 0 {
                    "off".to_owned()
                } else {
                    format!("{}m", aud.every_n_minutes)
                },
                "Elapsed development minutes between periodic audits (0 disables).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::AuditEveryNMinutes),
            ));
            rows.push(StageRow::item(
                "Min verified changed code files",
                aud.min_verified_changed_files.to_string(),
                "Minimum substantive code files changed before periodic audit triggers.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::AuditMinChangedFiles),
            ));
            rows.push(StageRow::item(
                "Min dev turns between audits",
                format!("{} turns", aud.min_development_turns_between_audits),
                "Anti-audit-loop turn cooldown between routine audits (critical findings bypass).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::AuditMinDevTurns),
            ));
            rows.push(StageRow::item(
                "Min dev minutes between audits",
                format!("{}m", aud.min_development_minutes_between_audits),
                "Anti-audit-loop time cooldown between routine audits.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::AuditMinDevMinutes),
            ));
            rows.push(StageRow::item(
                "Max audits per task",
                aud.max_audits_per_task.to_string(),
                "Hard per-task ceiling on unique independent audit cycles.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::AuditMaxPerTask),
            ));
            rows.push(StageRow::item(
                "Max hardening cycles per task",
                aud.max_hardening_cycles.to_string(),
                "Hard per-task ceiling on feature-freeze hardening cycles.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::AuditMaxHardeningCycles),
            ));
            rows.push(StageRow::item(
                "Audit on major milestone",
                bool_badge(aud.on_major_milestone),
                "Deduplicated independent audit trigger when major milestones complete.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::AuditOnMilestone),
            ));
            rows.push(StageRow::item(
                "Audit on release readiness",
                bool_badge(aud.on_release_readiness),
                "Mandatory independent audit gate before release readiness.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::AuditOnRelease),
            ));
        }

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 6: Git Automation",
            "Next →",
            "Configure deterministic Git checkpointing and repository-authorized publication.",
            RowTone::Good,
            false,
            RowAction::JumpToStage(WizardStage::GitAutomation),
        ));
        rows
    }

    fn rows_git_automation(&self) -> Vec<StageRow> {
        let g = &self.draft.git;
        let cur_auth = g.find_authorization(&self.repo_snapshot);
        let mut rows = vec![
            StageRow::section("Deterministic Git Automation Mode"),
            StageRow::item(
                "Git automation mode",
                g.mode.title(),
                "Manual = GoshCoder never commits/pushes; Local checkpoints = verified local commits; Verified publish = local commits + explicitly authorized remote pushes.",
                match g.mode {
                    GitAutomationMode::Manual => RowTone::Muted,
                    GitAutomationMode::LocalCheckpoints => RowTone::Accent,
                    GitAutomationMode::VerifiedPublish => RowTone::Good,
                },
                true,
                RowAction::CycleGitMode,
            ),
            StageRow::item(
                "Secret scanning before commit/publish",
                bool_badge(g.secret_scanning),
                "Blocks accidental commits of API keys, tokens, PEM keys, or credential files (always enforced before remote publication).",
                if g.secret_scanning {
                    RowTone::Good
                } else {
                    RowTone::Warn
                },
                true,
                RowAction::ToggleBoolSetting(BoolField::GitSecretScanning),
            ),
            StageRow::section("Current Workspace Repository Authorization"),
        ];

        if self.repo_snapshot.is_git_repo {
            let repo_label = self
                .repo_snapshot
                .repo_root
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "git repository".to_owned());
            rows.push(StageRow::item(
                "Detected repository",
                format!(
                    "{} (branch: {})",
                    repo_label,
                    self.repo_snapshot
                        .current_branch
                        .as_deref()
                        .unwrap_or("detached")
                ),
                "Repository identity is verified against root commit and canonical path before every automated push.",
                RowTone::Muted,
                false,
                RowAction::None,
            ));
            // B04 + R7-08 + R8-08: Always display individually credential-stripped PUSH
            // destination URLs and explicitly flag ambiguous multi-push-URL remotes!
            let multi_push = self
                .repo_snapshot
                .has_multiple_push_urls(&self.git_remote_draft);
            let sanitized_pushes = self
                .repo_snapshot
                .sanitized_push_urls(&self.git_remote_draft);
            let fetch_url = self
                .repo_snapshot
                .remotes
                .get(&self.git_remote_draft)
                .map(|u| crate::git_auto::normalize_remote_identity(u));
            let remote_display = if multi_push {
                let count = self
                    .repo_snapshot
                    .push_remote_urls
                    .get(&self.git_remote_draft)
                    .map_or(2, Vec::len);
                // R9-06: Never emit multi-URL destination lists in blocked-remote diagnostics!
                format!(
                    "{} ({count} push URLs configured — blocked for single-destination auto-publish)",
                    self.git_remote_draft
                )
            } else {
                match (sanitized_pushes.first(), fetch_url.as_ref()) {
                    (Some(push), Some(fetch)) if push != fetch => {
                        format!(
                            "{} (push: {}; fetch: {})",
                            self.git_remote_draft, push, fetch
                        )
                    }
                    (Some(push), _) => format!("{} ({})", self.git_remote_draft, push),
                    (None, _) => format!("{} (not configured in repo)", self.git_remote_draft),
                }
            };
            rows.push(StageRow::item(
                "Authorized remote & push URL",
                remote_display,
                "Press Enter to edit remote name (effective push URL is verified against `git remote get-url --push`).",
                RowTone::Normal,
                false,
                RowAction::EditGitRemoteName,
            ));
            rows.push(StageRow::item(
                "Explicit destination branch",
                if self.git_branch_draft.is_empty() {
                    "(unset — Enter to specify)".to_owned()
                } else {
                    self.git_branch_draft.clone()
                },
                "Must be set explicitly; GoshCoder never assumes every repository publishes to `main`.",
                if self.git_branch_draft.is_empty() {
                    RowTone::Warn
                } else {
                    RowTone::Normal
                },
                false,
                RowAction::EditGitDestinationBranch,
            ));
            rows.push(StageRow::item(
                "Allow verified hardening fast-forward",
                bool_badge(self.git_hardening_ff_draft),
                "Explicit permission for verified hardening branches to fast-forward into the authorized destination branch (never force-pushes).",
                RowTone::Normal,
                true,
                RowAction::ToggleGitHardeningFf,
            ));
            rows.push(StageRow::item(
                if cur_auth.is_some() {
                    "Update repository publication authorization"
                } else {
                    "Authorize this repository for publication"
                },
                if let Some(a) = cur_auth {
                    format!("✓ Authorized -> {}/{}", a.remote_name, a.destination_branch)
                } else {
                    "Enter to grant explicit authorization".to_owned()
                },
                "Explicitly records repository identity, remote URL, and destination branch in local config (excluded from portable exports).",
                if cur_auth.is_some() {
                    RowTone::Good
                } else {
                    RowTone::Accent
                },
                false,
                RowAction::AuthorizeCurrentRepo,
            ));
        } else {
            rows.push(StageRow::item(
                "Workspace Git status",
                "No Git repository detected in current directory",
                "Open GoshCoder inside a Git repository to authorize remote publication.",
                RowTone::Muted,
                false,
                RowAction::None,
            ));
        }

        rows.push(StageRow::section("Checkpoint Triggers"));
        rows.push(StageRow::item(
            "Checkpoint on completed Ralph iterations",
            bool_badge(g.triggers.on_ralph_iteration),
            "Create deterministic verified checkpoint commits at Ralph iteration boundaries.",
            RowTone::Normal,
            true,
            RowAction::ToggleBoolSetting(BoolField::GitTriggerRalph),
        ));
        rows.push(StageRow::item(
            "Checkpoint on verified milestones",
            bool_badge(g.triggers.on_verified_milestone),
            "Create checkpoint commits when verified milestones finish.",
            RowTone::Normal,
            true,
            RowAction::ToggleBoolSetting(BoolField::GitTriggerMilestone),
        ));
        rows.push(StageRow::item(
            "Checkpoint on completed hardening",
            bool_badge(g.triggers.on_hardening_complete),
            "Commit verified hardening fixes before returning to sustained development.",
            RowTone::Normal,
            true,
            RowAction::ToggleBoolSetting(BoolField::GitTriggerHardening),
        ));
        if self.advanced {
            rows.push(StageRow::item(
                "Checkpoint on corrective work",
                bool_badge(g.triggers.on_corrective_work),
                "Commit verified corrective fixes during hardening.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::GitTriggerCorrective),
            ));
            rows.push(StageRow::item(
                "Checkpoint on context rotation boundaries",
                bool_badge(g.triggers.on_context_rotation),
                "Create safe local checkpoints before rotating sessions.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::GitTriggerRotation),
            ));
            rows.push(StageRow::item(
                "Allow intermediate unverified local checkpoints",
                bool_badge(g.allow_intermediate_local_checkpoints),
                "Permits recoverable local checkpoints marked intermediate (never remotely published until verified).",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::GitAllowIntermediate),
            ));
        }

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 7: Provider Failover",
            "Next →",
            "Configure subscription exhaustion failover, billing policy, and restoration.",
            RowTone::Good,
            false,
            RowAction::JumpToStage(WizardStage::ProviderFailover),
        ));
        rows
    }

    fn rows_provider_failover(&self) -> Vec<StageRow> {
        let f = &self.draft.failover;
        let rl = &self.draft.rate_limit_recovery;
        let mut rows = vec![
            StageRow::section("Subscription & Provider Failover"),
            StageRow::item(
                "Failover strategy",
                f.strategy.title(),
                "Respects provider limits instead of bypassing them. Preserves configured profiles untouched while activating temporary teams.",
                if f.strategy == FailoverStrategy::Disabled {
                    RowTone::Muted
                } else {
                    RowTone::Good
                },
                true,
                RowAction::CycleFailoverStrategy,
            ),
            StageRow::item(
                "Billing policy during failover",
                f.billing_policy.title(),
                "Subscription-only never switches to metered APIs; authorized-metered requires explicit metered provider approval + budget.",
                match f.billing_policy {
                    FailoverBillingPolicy::SubscriptionOnly => RowTone::Good,
                    _ => RowTone::Accent,
                },
                true,
                RowAction::CycleFailoverBillingPolicy,
            ),
            StageRow::item(
                "Original provider restoration policy",
                f.restoration_policy.title(),
                "Restores original configured team safely without interrupting active tools/consultations or flapping.",
                RowTone::Normal,
                true,
                RowAction::CycleFailoverRestorationPolicy,
            ),
        ];

        if self.advanced {
            rows.push(StageRow::section("Failover Independence, Safety & Bounds"));
            rows.push(StageRow::item(
                "Require provider-family diversity",
                bool_badge(f.require_provider_family_diversity),
                "Ensures temporary replacement Executor and Advisor come from different AI model families (self-review is always forbidden).",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::FailoverFamilyDiversity),
            ));
            rows.push(StageRow::item(
                "Minimum independent audit capability tier",
                f.min_audit_capability_tier.as_str(),
                "Prevents silently downgrading Independent Audits to an inadequate model during failover.",
                RowTone::Normal,
                true,
                RowAction::CycleFailoverAuditTier,
            ));
            rows.push(StageRow::item(
                "When Jev itself is unavailable",
                f.jev_unavailable_policy.title(),
                "Eliminates recursive self-recovery dependency when Jev is unreachable.",
                RowTone::Normal,
                true,
                RowAction::CycleJevUnavailablePolicy,
            ));
            rows.push(StageRow::item(
                "Add approved fallback model",
                format!("{} configured", f.approved_fallback_models.len()),
                "Press Enter to search and add an explicitly approved fallback model.",
                RowTone::Accent,
                false,
                RowAction::AddApprovedFallbackModel,
            ));
            if !f.approved_fallback_models.is_empty() {
                rows.push(StageRow::item(
                    "Clear approved fallback models",
                    f.approved_fallback_models
                        .iter()
                        .map(RoleTarget::reference)
                        .collect::<Vec<_>>()
                        .join(", "),
                    "Press Enter to clear the approved fallback model list.",
                    RowTone::Muted,
                    false,
                    RowAction::ClearApprovedFallbackModels,
                ));
            }
            if f.billing_policy != FailoverBillingPolicy::SubscriptionOnly {
                for provider_id in ["openrouter", "anthropic", "openai", "google"] {
                    let allowed = f
                        .authorized_metered_providers
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(provider_id));
                    rows.push(StageRow::item(
                        format!("Authorize metered fallback: {provider_id}"),
                        bool_badge(allowed),
                        format!(
                            "Explicitly permit metered fallback onto {provider_id} within budget."
                        ),
                        if allowed {
                            RowTone::Accent
                        } else {
                            RowTone::Muted
                        },
                        true,
                        RowAction::ToggleAuthorizedMeteredProvider(provider_id.to_owned()),
                    ));
                }
            }
            rows.push(StageRow::item(
                "Max failover attempts per task",
                f.max_failover_attempts_per_task.to_string(),
                "Bounded failover transitions per task (1..=50) preventing circular thrashing.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::FailoverMaxAttempts),
            ));
            rows.push(StageRow::item(
                "Anti-flapping minimum hold (seconds)",
                format!("{}s", f.anti_flapping_min_hold_seconds),
                "Minimum dwell time before restoring original provider after transient recovery.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::FailoverAntiFlapSecs),
            ));
            rows.push(StageRow::item(
                "Availability probe interval (seconds)",
                format!("{}s", f.availability_probe_interval_seconds),
                "Bounded interval between availability restoration checks.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::FailoverProbeSecs),
            ));

            rows.push(StageRow::section(
                "Temporary Rate-Limit Recovery (HTTP 429)",
            ));
            rows.push(StageRow::item(
                "Rate-limit recovery enabled",
                bool_badge(rl.enabled),
                "Single HTTP 429 responses retry on the same provider instead of triggering unnecessary team switches.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::RateLimitEnabled),
            ));
            rows.push(StageRow::item(
                "Rate-limit max retries",
                rl.max_retries.to_string(),
                "Maximum bounded retries on transient HTTP 429 before escalating.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::RateLimitMaxRetries),
            ));
            rows.push(StageRow::item(
                "Rate-limit initial backoff (seconds)",
                format!("{}s", rl.initial_backoff_seconds),
                "Initial wait duration before the first 429 retry.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::RateLimitInitialBackoff),
            ));
            rows.push(StageRow::item(
                "Rate-limit max backoff (seconds)",
                format!("{}s", rl.max_backoff_seconds),
                "Maximum cap per exponential backoff interval.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::RateLimitMaxBackoff),
            ));
            rows.push(StageRow::item(
                "Rate-limit max total wait (seconds)",
                format!("{}s", rl.max_total_wait_seconds),
                "Cumulative ceiling across retries for a single rate-limited call.",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::RateLimitMaxTotalWait),
            ));
            rows.push(StageRow::item(
                "Respect Retry-After headers",
                bool_badge(rl.respect_retry_after),
                "Honors official Retry-After / Retry-After-Ms headers clamped to max backoff.",
                RowTone::Normal,
                true,
                RowAction::ToggleBoolSetting(BoolField::RateLimitRespectRetryAfter),
            ));
            rows.push(StageRow::item(
                "Never silently fall back to metered on 429",
                bool_badge(rl.never_fallback_to_metered),
                "Preserves billing isolation during temporary rate limits.",
                RowTone::Good,
                true,
                RowAction::ToggleBoolSetting(BoolField::RateLimitNeverMetered),
            ));
        }

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 8: Budgets & Limits",
            "Next →",
            "Configure overall and per-role metered usage budgets.",
            RowTone::Good,
            false,
            RowAction::JumpToStage(WizardStage::BudgetsAndLimits),
        ));
        rows
    }

    fn rows_budgets_and_limits(&self) -> Vec<StageRow> {
        let b = &self.draft.budgets;
        let fmt_usd = |opt: Option<f64>| match opt {
            Some(v) => format!("${v:.2}"),
            None => "unlimited".to_owned(),
        };
        let mut rows = vec![
            StageRow::section("Metered Usage Budgets (Subscriptions Tracked Separately)"),
            StageRow::item(
                "Total task metered budget (USD)",
                fmt_usd(b.total_task.max_spend_usd),
                "Hard USD cap applied strictly to metered API spend across all roles (never applied to or fabricated for subscriptions).",
                RowTone::Accent,
                false,
                RowAction::EditBudgetUsd(BudgetField::TotalTask),
            ),
            StageRow::item(
                "On budget exhausted",
                b.on_exhausted.as_str(),
                "Pause cleanly or switch to an explicitly authorized fallback when metered budget hits its limit.",
                RowTone::Normal,
                true,
                RowAction::CycleBudgetExhaustedAction,
            ),
        ];

        if self.advanced {
            rows.push(StageRow::section("Per-Role Metered Spend Caps (USD)"));
            for (label, val, field) in [
                (
                    "Executor max spend (USD)",
                    b.executor.max_spend_usd,
                    BudgetField::Executor,
                ),
                (
                    "Advisor max spend (USD)",
                    b.advisor.max_spend_usd,
                    BudgetField::Advisor,
                ),
                (
                    "Arbitrator max spend (USD)",
                    b.arbitrator.max_spend_usd,
                    BudgetField::Arbitrator,
                ),
                (
                    "Decision engine (Jev) max spend (USD)",
                    b.decision_engine.max_spend_usd,
                    BudgetField::DecisionEngine,
                ),
                (
                    "Summarizer max spend (USD)",
                    b.summarizer.max_spend_usd,
                    BudgetField::Summarizer,
                ),
                (
                    "Specialist max spend (USD)",
                    b.specialist.max_spend_usd,
                    BudgetField::Specialist,
                ),
                (
                    "Audits max spend (USD)",
                    b.audits.max_spend_usd,
                    BudgetField::Audits,
                ),
            ] {
                rows.push(StageRow::item(
                    label,
                    fmt_usd(val),
                    "Press Enter to set a metered USD limit (enter empty or 0 to clear/enforce zero).",
                    RowTone::Normal,
                    false,
                    RowAction::EditBudgetUsd(field),
                ));
            }
            rows.push(StageRow::item(
                "Max Jev decisions per task",
                self.draft.decision.max_decisions_per_task.to_string(),
                "Hard call cap on Jev decisions per task (0 disables Jev calls).",
                RowTone::Normal,
                false,
                RowAction::EditIntSetting(IntField::DecisionMaxPerTask),
            ));
        }

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 9: Validation & Review",
            "Next →",
            "Inspect validation diagnostics, full diff, portable export/import, and backups.",
            RowTone::Good,
            false,
            RowAction::JumpToStage(WizardStage::ValidationReview),
        ));
        rows
    }

    fn rows_validation_review(&self) -> Vec<StageRow> {
        let issues = validate_settings(&self.draft, &self.catalog);
        let errors: Vec<&ValidationIssue> = issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Error)
            .collect();
        let warnings: Vec<&ValidationIssue> = issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Warning)
            .collect();
        let diff = diff_settings(&self.original, &self.draft);

        let mut rows = vec![StageRow::section("Validation Summary")];
        rows.push(StageRow::item(
            "Validation status",
            if errors.is_empty() && warnings.is_empty() {
                "✓ Valid — 0 errors, 0 warnings".to_owned()
            } else {
                format!("{} error(s), {} warning(s)", errors.len(), warnings.len())
            },
            "Errors must be resolved before saving and activating configuration.",
            if !errors.is_empty() {
                RowTone::Bad
            } else if !warnings.is_empty() {
                RowTone::Warn
            } else {
                RowTone::Good
            },
            false,
            RowAction::None,
        ));

        for issue in errors.iter().take(8) {
            rows.push(StageRow::item(
                format!("! {}", issue.path),
                issue.message.clone(),
                "Press Enter to jump to the relevant stage to resolve this validation error.",
                RowTone::Bad,
                false,
                RowAction::JumpToStage(stage_for_issue_path(&issue.path)),
            ));
        }
        for issue in warnings.iter().take(6) {
            rows.push(StageRow::item(
                format!("~ {}", issue.path),
                issue.message.clone(),
                "Advisory warning; review before activating.",
                RowTone::Warn,
                false,
                RowAction::JumpToStage(stage_for_issue_path(&issue.path)),
            ));
        }

        rows.push(StageRow::section(format!(
            "Configuration Diff ({} change(s) — Enter to inspect full value)",
            diff.entries.len()
        )));
        if diff.entries.is_empty() {
            rows.push(StageRow::item(
                "Δ",
                "(no configuration changes)",
                "Your staged wizard configuration matches the saved layer.",
                RowTone::Muted,
                false,
                RowAction::None,
            ));
        } else {
            // S05: Expose EVERY diff entry (uncapped!) so scrolling + Enter inspects
            // complete untruncated before/after JSON values for every changed setting.
            let formatted = diff.format_lines(diff.entries.len().max(1));
            for (idx, line) in formatted.into_iter().enumerate() {
                let is_entry = idx < diff.entries.len();
                let tone = if line.starts_with('+') {
                    RowTone::Good
                } else if line.starts_with('-') {
                    RowTone::Warn
                } else if line.starts_with('~') {
                    RowTone::Accent
                } else {
                    RowTone::Muted
                };
                rows.push(StageRow::item(
                    "Δ",
                    line,
                    if is_entry {
                        "Press Enter to inspect complete untruncated before/after JSON values for this setting."
                    } else {
                        "Additional settings changed; inspect or export diff for full review."
                    },
                    tone,
                    false,
                    if is_entry {
                        RowAction::InspectDiffEntry(idx)
                    } else {
                        RowAction::None
                    },
                ));
            }
        }

        rows.push(StageRow::section("Portable Bundles & Backups"));
        rows.push(StageRow::item(
            "Export portable configuration (no secrets) [e]",
            "Write secret-free JSON bundle",
            "Excludes API keys, tokens, auth pins, Git remote authorizations, and metered failover authorizations.",
            RowTone::Accent,
            false,
            RowAction::ExportPortableBundle,
        ));
        rows.push(StageRow::item(
            "Import portable configuration (with preview) [i]",
            "Validate & preview before applying",
            "Rejects embedded secrets, strips silent authorizations, preserves unknown fields, and shows a diff before applying.",
            RowTone::Accent,
            false,
            RowAction::ImportPortableBundle,
        ));
        let backups =
            list_config_backups_for_scope(&self.agent_dir, self.scope, self.workspace.as_deref());
        rows.push(StageRow::item(
            "Rollback from latest backup [b]",
            if let Some(latest) = backups.first() {
                format!("{} ({} available)", latest.filename, backups.len())
            } else {
                "No backups created yet".to_owned()
            },
            "Atomically restores the latest validated configuration backup.",
            if backups.is_empty() {
                RowTone::Muted
            } else {
                RowTone::Normal
            },
            false,
            RowAction::RollbackLatestBackup,
        ));

        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue to Stage 10: Save & Activate",
            "Next →",
            "Proceed to atomic save, backup creation, and safe activation.",
            if errors.is_empty() {
                RowTone::Good
            } else {
                RowTone::Warn
            },
            false,
            RowAction::JumpToStage(WizardStage::SaveAndActivate),
        ));
        rows
    }

    fn rows_save_and_activate(&self) -> Vec<StageRow> {
        let issues = validate_settings(&self.draft, &self.catalog);
        let error_count = issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Error)
            .count();
        let diff = diff_settings(&self.original, &self.draft);
        let target_path = match self.scope {
            Scope::Global => self.agent_dir.join("auto.json").display().to_string(),
            Scope::Project => self
                .workspace
                .as_deref()
                .map(|w| w.join(".goshcoder/auto.json").display().to_string())
                .unwrap_or_else(|| "no project workspace".to_owned()),
        };

        let mut rows = vec![
            StageRow::section("Save & Activate Summary"),
            StageRow::item(
                "Target configuration file",
                target_path,
                "Written atomically with a recoverable timestamped backup under <agent_dir>/backups/.",
                RowTone::Normal,
                false,
                RowAction::None,
            ),
            StageRow::item(
                "Changes to persist",
                format!(
                    "{} modified setting(s) (schema v{})",
                    diff.entries.len(),
                    crate::auto_config::SCHEMA_VERSION
                ),
                "Existing 2.3.x configurations migrate automatically without losing profiles, rubrics, or budgets.",
                RowTone::Accent,
                false,
                RowAction::None,
            ),
            StageRow::item(
                "Activation timing",
                if self.active_operation_in_flight {
                    "Deferred to next safe checkpoint (active turn/tx preserved)"
                } else {
                    "Immediate atomic activation (Ralph, audits, approvals & budgets preserved)"
                },
                "Saving configuration NEVER resets Ralph loops, audit records, advisor approvals, budgets, usage history, background jobs, or pending Git pushes.",
                if self.active_operation_in_flight {
                    RowTone::Warn
                } else {
                    RowTone::Good
                },
                false,
                RowAction::None,
            ),
        ];

        if let Some(summary) = &self.saved_summary {
            rows.push(StageRow::item(
                "✓ Saved",
                summary.clone(),
                "Press q or Esc to return to GoshCoder.",
                RowTone::Good,
                false,
                RowAction::None,
            ));
        }

        rows.push(StageRow::section("Action"));
        rows.push(StageRow::item(
            if error_count > 0 {
                "Resolve validation errors first (blocked)"
            } else {
                "Save backup & activate configuration now"
            },
            if error_count > 0 {
                format!("{error_count} error(s) — Enter to review")
            } else {
                "Enter to Save & Activate ✓".to_owned()
            },
            "Creates an atomic backup, writes validated JSON atomically, and activates safely.",
            if error_count > 0 {
                RowTone::Bad
            } else {
                RowTone::Good
            },
            false,
            if error_count > 0 {
                RowAction::JumpToStage(WizardStage::ValidationReview)
            } else {
                RowAction::CommitSave
            },
        ));
        rows
    }

    // -----------------------------------------------------------------------
    // Row Action Dispatch

    fn execute_row_action(&mut self, action: RowAction, dir: isize) -> WizardAction {
        match action {
            RowAction::None => {}
            RowAction::ToggleAdvanced => {
                self.advanced = !self.advanced;
                self.status_notice = Some((
                    RowTone::Accent,
                    format!(
                        "Mode set to {}.",
                        if self.advanced { "Advanced" } else { "Basic" }
                    ),
                ));
            }
            RowAction::ToggleScope => {
                // S02: Strictly isolate Global vs Project drafts and baselines!
                // Switching scope swaps to the alternate scope's own draft/original
                // rather than carrying Global billing or Git authorizations into Project.
                let next_scope = match self.scope {
                    Scope::Global if self.workspace.is_some() => Scope::Project,
                    Scope::Project => Scope::Global,
                    Scope::Global => {
                        self.status_notice = Some((
                            RowTone::Warn,
                            "No workspace open; only Global scope is available.".to_owned(),
                        ));
                        return WizardAction::Continue;
                    }
                };
                if next_scope != self.scope {
                    std::mem::swap(&mut self.scope, &mut self.alt_scope);
                    std::mem::swap(&mut self.original, &mut self.alt_original);
                    std::mem::swap(&mut self.draft, &mut self.alt_draft);
                    std::mem::swap(
                        &mut self.imported_unknown_fields,
                        &mut self.alt_unknown_fields,
                    );
                    let existing_auth = self.draft.git.find_authorization(&self.repo_snapshot);
                    self.git_remote_draft = existing_auth
                        .map(|a| a.remote_name.clone())
                        .or_else(|| {
                            if self.repo_snapshot.remotes.contains_key("origin") {
                                Some("origin".to_owned())
                            } else {
                                self.repo_snapshot.remotes.keys().next().cloned()
                            }
                        })
                        .unwrap_or_else(|| "origin".to_owned());
                    self.git_branch_draft = existing_auth
                        .map(|a| a.destination_branch.clone())
                        .or_else(|| self.repo_snapshot.current_branch.clone())
                        .unwrap_or_default();
                    self.git_hardening_ff_draft =
                        existing_auth.is_some_and(|a| a.allow_hardening_fast_forward);
                    if let Some(p) = self.draft.preset.as_deref().and_then(TeamPresetId::parse) {
                        self.selected_preset = p;
                    }
                    if !self.draft.profiles.contains_key(&self.selected_profile) {
                        self.selected_profile = if self.draft.profiles.contains_key("sustained") {
                            "sustained".to_owned()
                        } else {
                            self.draft
                                .profiles
                                .keys()
                                .next()
                                .cloned()
                                .unwrap_or_else(|| "sustained".to_owned())
                        };
                    }
                }
                if self.scope == Scope::Project && !self.project_trusted {
                    self.status_notice = Some((
                        RowTone::Warn,
                        "Project is untrusted; trust it (`/trust`) before saving project overrides."
                            .to_owned(),
                    ));
                } else {
                    self.status_notice = Some((
                        RowTone::Accent,
                        format!(
                            "Switched to {} scope (independent draft & baseline preserved).",
                            match self.scope {
                                Scope::Global => "Global",
                                Scope::Project => "Project",
                            }
                        ),
                    ));
                }
            }
            RowAction::SelectPreset(preset) => {
                self.selected_preset = preset;
                let built = build_preset_settings(
                    preset,
                    &self.catalog,
                    self.discovery_report.as_ref(),
                    Some(&self.draft),
                );
                self.draft = built.settings;
                let msg = if built.notes.is_empty() {
                    format!("Applied preset `{}`.", preset.title())
                } else {
                    format!("Applied `{}`: {}", preset.title(), built.notes.join(" "))
                };
                self.status_notice = Some((RowTone::Good, msg));
            }
            RowAction::ApplyExampleTeam => {
                if let Some(profiles) = resolve_example_multi_subscription_team(
                    &self.catalog,
                    self.discovery_report.as_ref(),
                ) {
                    self.draft.profiles = profiles;
                    self.draft.default_profile = Some("sustained".to_owned());
                    self.draft.audit.audit_profile = Some("audit".to_owned());
                    self.draft.audit.hardening_profile = Some("hardening".to_owned());
                    self.draft.audit.return_profile = Some("sustained".to_owned());
                    self.draft.escalation.specialist_profile = Some("specialist".to_owned());
                    self.status_notice = Some((
                        RowTone::Good,
                        "Applied resolved 6-profile multi-subscription example team (editable in Stage 3)."
                            .to_owned(),
                    ));
                }
            }
            RowAction::RescanProviders => {
                self.start_discovery(true);
            }
            RowAction::TestProvider(pid) => {
                self.start_connection_test(pid);
            }
            RowAction::SelectProfile(name) => {
                self.selected_profile = name.clone();
                self.draft.profiles.entry(name).or_insert_with(|| {
                    let role = match self.selected_profile.as_str() {
                        "simple" => crate::auto_config::ProfileRole::Simple,
                        "architecture" => crate::auto_config::ProfileRole::Architecture,
                        "sustained" => crate::auto_config::ProfileRole::Sustained,
                        "specialist" => crate::auto_config::ProfileRole::Specialist,
                        "audit" => crate::auto_config::ProfileRole::Audit,
                        "hardening" => crate::auto_config::ProfileRole::Hardening,
                        _ => crate::auto_config::ProfileRole::Custom,
                    };
                    EngineeringProfile {
                        name: self.selected_profile.clone(),
                        role,
                        ..Default::default()
                    }
                });
            }
            RowAction::PickRoleModel { profile, role } => {
                self.open_model_picker(ModelPickerTarget {
                    profile: Some(profile),
                    role,
                    add_to_failover_fallbacks: false,
                });
            }
            RowAction::ToggleProfileAdvisor(pname) => {
                if let Some(p) = self.draft.profiles.get_mut(&pname) {
                    p.advisor_enabled = !p.advisor_enabled;
                }
            }
            RowAction::CycleProfileAdvisorPolicy(pname) => {
                if let Some(p) = self.draft.profiles.get_mut(&pname) {
                    let all = [
                        advisor::Policy::Disabled,
                        advisor::Policy::OnDemand,
                        advisor::Policy::Balanced,
                        advisor::Policy::Strict,
                        advisor::Policy::Custom,
                    ];
                    p.advisor_policy = cycle_slice(&all, p.advisor_policy, dir);
                }
            }
            RowAction::ToggleProfileArbitrator(pname) => {
                if let Some(p) = self.draft.profiles.get_mut(&pname) {
                    p.arbitrator_enabled = !p.arbitrator_enabled;
                }
            }
            RowAction::ToggleProfileSubstituteAdvisor(pname) => {
                if let Some(p) = self.draft.profiles.get_mut(&pname) {
                    p.allow_arbitrator_as_substitute_advisor =
                        !p.allow_arbitrator_as_substitute_advisor;
                }
            }
            RowAction::ToggleProfileRalph(pname) => {
                if let Some(p) = self.draft.profiles.get_mut(&pname) {
                    p.ralph_enabled = !p.ralph_enabled;
                }
            }
            RowAction::CycleProfileContext(pname) => {
                if let Some(p) = self.draft.profiles.get_mut(&pname) {
                    p.context_policy = cycle_slice(&ContextStrategy::ALL, p.context_policy, dir);
                }
            }
            RowAction::EditProfileNumber { profile, field } => {
                let current = self
                    .draft
                    .profiles
                    .get(&profile)
                    .map(|p| match field {
                        ProfileNumField::AdvisorTimeout => p
                            .advisor_timeout_seconds
                            .map_or_else(String::new, |v| v.to_string()),
                        ProfileNumField::AdvisorRetries => p
                            .advisor_retries
                            .map_or_else(String::new, |v| v.to_string()),
                        ProfileNumField::RalphMaxIter => p.ralph_max_iterations.to_string(),
                        ProfileNumField::RalphReflectEvery => p.ralph_reflect_every.to_string(),
                        ProfileNumField::RalphItemsPerIter => {
                            p.ralph_items_per_iteration.to_string()
                        }
                    })
                    .unwrap_or_default();
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: format!("Edit {profile} setting"),
                    prompt: "Enter integer value (leave empty to inherit where optional):"
                        .to_owned(),
                    buffer: current,
                    target: TextEditTarget::ProfileNumber(profile, field),
                    error: None,
                });
            }
            RowAction::CycleOperatingMode => {
                self.draft.mode = cycle_slice(&OperatingMode::ALL, self.draft.mode, dir);
            }
            RowAction::CycleMissionScopePolicy => {
                self.draft.mission_scope.policy = if dir >= 0 {
                    self.draft.mission_scope.policy.next()
                } else {
                    self.draft.mission_scope.policy.prev()
                };
                self.draft.mission_scope.allow_bounded_improvements = self.draft.mission_scope.policy
                    == crate::mission_scope::ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements;
            }
            RowAction::ToggleMissionScopeExpansion => {
                self.draft.mission_scope.on_scope_expansion =
                    self.draft.mission_scope.on_scope_expansion.toggle();
            }
            RowAction::InspectWorkspaceMissionScope => {
                let lines: Vec<String> = match (self.workspace.as_deref(), self.workspace_mission_scope.as_ref()) {
                    (Some(ws), Some(rec)) => rec
                        .format_status_report(ws, &self.draft.mission_scope)
                        .lines()
                        .map(ToOwned::to_owned)
                        .collect(),
                    _ => vec![
                        "No explicit workspace mission roadmap is currently authorized.".to_owned(),
                        format!(
                            "Configured default policy: {} ({})",
                            self.draft.mission_scope.policy.title(),
                            self.draft.mission_scope.policy.as_str()
                        ),
                        "Run `/scope authorize ROADMAP.md` or `goshcoder scope authorize --roadmap ROADMAP.md` to pin and authorize an engineering roadmap.".to_owned(),
                    ],
                };
                self.overlay = WizardOverlay::DiffDetail {
                    title: "Authorized Mission Scope Inspector".to_owned(),
                    lines,
                    scroll: 0,
                };
            }
            RowAction::CycleDefaultProfile => {
                let mut names: Vec<Option<String>> = vec![None];
                names.extend(self.draft.profiles.keys().cloned().map(Some));
                let pos = names
                    .iter()
                    .position(|n| n == &self.draft.default_profile)
                    .unwrap_or(0);
                let next = wrap_idx(pos, names.len(), dir);
                self.draft.default_profile = names[next].clone();
            }
            RowAction::CycleDecisionProvider => {
                self.draft.decision.provider =
                    cycle_slice(&DecisionProvider::ALL, self.draft.decision.provider, dir);
                self.draft.decision.model = self.draft.decision.provider.default_model().to_owned();
            }
            RowAction::CycleOpenRouterSurface => {
                self.draft.decision.openrouter_surface = cycle_slice(
                    &OpenRouterSurface::ALL,
                    self.draft.decision.openrouter_surface,
                    dir,
                );
            }
            RowAction::EditDecisionModel => {
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: "Edit Jev Decision Model".to_owned(),
                    prompt:
                        "Enter structured Jev model ID (e.g. jev-latest or ~typesafe/jev-latest):"
                            .to_owned(),
                    buffer: self.draft.decision.model.clone(),
                    target: TextEditTarget::DecisionModel,
                    error: None,
                });
            }
            RowAction::CycleDecisionFailurePolicy => {
                self.draft.decision.on_failure = cycle_slice(
                    &DecisionFailurePolicy::ALL,
                    self.draft.decision.on_failure,
                    dir,
                );
            }
            RowAction::EditFloatSetting(field) => {
                let current = match field {
                    FloatField::Confidence => {
                        format!("{:.2}", self.draft.decision.confidence_threshold)
                    }
                    FloatField::HighImpact => format!(
                        "{:.2}",
                        self.draft.decision.high_impact_confidence_threshold
                    ),
                    FloatField::NoulYes => format!("{:.2}", self.draft.decision.noul_yes_threshold),
                    FloatField::NoulNo => format!("{:.2}", self.draft.decision.noul_no_threshold),
                };
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: "Edit Threshold".to_owned(),
                    prompt: "Enter decimal value between 0.01 and 0.99:".to_owned(),
                    buffer: current,
                    target: TextEditTarget::FloatSetting(field),
                    error: None,
                });
            }
            RowAction::EditIntSetting(field) => {
                let current = self.read_int_field(field).to_string();
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: "Edit Numeric Setting".to_owned(),
                    prompt: "Enter non-negative integer value:".to_owned(),
                    buffer: current,
                    target: TextEditTarget::IntSetting(field),
                    error: None,
                });
            }
            RowAction::ToggleBoolSetting(field) => {
                self.toggle_bool_field(field);
            }
            RowAction::PickSummarizerModel => {
                self.open_model_picker(ModelPickerTarget {
                    profile: None,
                    role: ModelSearchRole::Summarizer,
                    add_to_failover_fallbacks: false,
                });
            }
            RowAction::CycleSummarizerFailurePolicy => {
                self.draft.summarizer.on_failure = cycle_slice(
                    &SummarizerFailurePolicy::ALL,
                    self.draft.summarizer.on_failure,
                    dir,
                );
            }
            RowAction::CycleGitMode => {
                self.draft.git.mode =
                    cycle_slice(&GitAutomationMode::ALL, self.draft.git.mode, dir);
            }
            RowAction::EditGitRemoteName => {
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: "Git Remote Name".to_owned(),
                    prompt: "Enter remote name (e.g. origin):".to_owned(),
                    buffer: self.git_remote_draft.clone(),
                    target: TextEditTarget::GitRemoteName,
                    error: None,
                });
            }
            RowAction::EditGitDestinationBranch => {
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: "Authorized Destination Branch".to_owned(),
                    prompt: "Enter exact remote destination branch name (never assumed):"
                        .to_owned(),
                    buffer: self.git_branch_draft.clone(),
                    target: TextEditTarget::GitDestinationBranch,
                    error: None,
                });
            }
            RowAction::ToggleGitHardeningFf => {
                self.git_hardening_ff_draft = !self.git_hardening_ff_draft;
            }
            RowAction::AuthorizeCurrentRepo => {
                if !self.repo_snapshot.is_git_repo {
                    self.status_notice =
                        Some((RowTone::Bad, "Not inside a Git repository.".to_owned()));
                } else if self.git_branch_draft.trim().is_empty() {
                    self.status_notice = Some((
                        RowTone::Bad,
                        "Specify an explicit destination branch before authorizing.".to_owned(),
                    ));
                } else if self
                    .repo_snapshot
                    .has_multiple_push_urls(&self.git_remote_draft)
                {
                    let count = self
                        .repo_snapshot
                        .push_remote_urls
                        .get(&self.git_remote_draft)
                        .map_or(2, Vec::len);
                    // R9-06: Never emit multi-URL destination lists in rejection diagnostics!
                    self.status_notice = Some((
                        RowTone::Bad,
                        format!(
                            "Remote {:?} has {count} push URLs and cannot be authorized for single-destination publication; configure a single push URL first.",
                            self.git_remote_draft
                        ),
                    ));
                } else if let Some(url) = self
                    .repo_snapshot
                    .effective_push_url(&self.git_remote_draft)
                    .map(str::to_owned)
                {
                    let safe_url = crate::git_auto::normalize_remote_identity(&url);
                    let auth = AuthorizedGitRepository {
                        repo_id: self.repo_snapshot.repo_identity(),
                        repo_root: self
                            .repo_snapshot
                            .repo_root
                            .as_ref()
                            .map(|p| p.display().to_string()),
                        remote_name: self.git_remote_draft.clone(),
                        remote_url: safe_url.clone(),
                        destination_branch: self.git_branch_draft.trim().to_owned(),
                        allow_publish: true,
                        allow_hardening_fast_forward: self.git_hardening_ff_draft,
                        require_verification: true,
                        require_advisor_approval: true,
                        authorized_at_ms: now_epoch_ms(),
                    };
                    self.draft.git.authorize_repository(auth);
                    self.status_notice = Some((
                        RowTone::Good,
                        format!(
                            "Authorized {} ({}) -> branch `{}`.",
                            self.git_remote_draft, safe_url, self.git_branch_draft
                        ),
                    ));
                } else {
                    self.status_notice = Some((
                        RowTone::Bad,
                        format!(
                            "Remote {:?} not found in this repository.",
                            self.git_remote_draft
                        ),
                    ));
                }
            }
            RowAction::CycleFailoverStrategy => {
                self.draft.failover.strategy =
                    cycle_slice(&FailoverStrategy::ALL, self.draft.failover.strategy, dir);
            }
            RowAction::CycleFailoverBillingPolicy => {
                self.draft.failover.billing_policy = cycle_slice(
                    &FailoverBillingPolicy::ALL,
                    self.draft.failover.billing_policy,
                    dir,
                );
            }
            RowAction::CycleFailoverRestorationPolicy => {
                self.draft.failover.restoration_policy = cycle_slice(
                    &FailoverRestorationPolicy::ALL,
                    self.draft.failover.restoration_policy,
                    dir,
                );
            }
            RowAction::CycleFailoverAuditTier => {
                self.draft.failover.min_audit_capability_tier = cycle_slice(
                    &CapabilityTier::ALL,
                    self.draft.failover.min_audit_capability_tier,
                    dir,
                );
            }
            RowAction::CycleJevUnavailablePolicy => {
                self.draft.failover.jev_unavailable_policy = cycle_slice(
                    &JevFailoverFallback::ALL,
                    self.draft.failover.jev_unavailable_policy,
                    dir,
                );
            }
            RowAction::AddApprovedFallbackModel => {
                self.open_model_picker(ModelPickerTarget {
                    profile: None,
                    role: ModelSearchRole::Executor,
                    add_to_failover_fallbacks: true,
                });
            }
            RowAction::ClearApprovedFallbackModels => {
                self.draft.failover.approved_fallback_models.clear();
                self.status_notice = Some((
                    RowTone::Warn,
                    "Cleared approved fallback models list.".to_owned(),
                ));
            }
            RowAction::ToggleAuthorizedMeteredProvider(pid) => {
                if let Some(pos) = self
                    .draft
                    .failover
                    .authorized_metered_providers
                    .iter()
                    .position(|p| p.eq_ignore_ascii_case(&pid))
                {
                    self.draft.failover.authorized_metered_providers.remove(pos);
                } else {
                    self.draft.failover.authorized_metered_providers.push(pid);
                }
            }
            RowAction::CycleBudgetExhaustedAction => {
                let all = [
                    BudgetExhaustedAction::Pause,
                    BudgetExhaustedAction::ApplyAuthorizedFallback,
                ];
                self.draft.budgets.on_exhausted =
                    cycle_slice(&all, self.draft.budgets.on_exhausted, dir);
            }
            RowAction::EditBudgetUsd(field) => {
                let cur = self
                    .read_budget_usd(field)
                    .map_or_else(String::new, |v| format!("{v:.2}"));
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: "Edit Metered USD Budget".to_owned(),
                    prompt: "Enter USD limit (e.g. 25.00, or empty for unlimited):".to_owned(),
                    buffer: cur,
                    target: TextEditTarget::BudgetUsd(field),
                    error: None,
                });
            }
            RowAction::ExportPortableBundle => {
                let default_path = self
                    .workspace
                    .as_deref()
                    .unwrap_or(&self.agent_dir)
                    .join("goshcoder-team-export.json")
                    .display()
                    .to_string();
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: "Export Secret-Free Portable Configuration".to_owned(),
                    prompt: "Destination file path:".to_owned(),
                    buffer: default_path,
                    target: TextEditTarget::ExportPath,
                    error: None,
                });
            }
            RowAction::ImportPortableBundle => {
                self.overlay = WizardOverlay::TextEdit(TextEditState {
                    title: "Import Portable Configuration".to_owned(),
                    prompt: "Path to portable configuration JSON file:".to_owned(),
                    buffer: String::new(),
                    target: TextEditTarget::ImportPath,
                    error: None,
                });
            }
            RowAction::InspectDiffEntry(idx) => {
                // S05: Show complete untruncated before/after JSON values!
                let diff = diff_settings(&self.original, &self.draft);
                if let Some(entry) = diff.entries.get(idx) {
                    let mut lines = Vec::new();
                    lines.push(format!("Setting path: {}", entry.path));
                    lines.push(String::new());
                    lines.push("── Before (saved) ──".to_owned());
                    let before_text = entry
                        .full_before
                        .as_deref()
                        .or(entry.before.as_deref())
                        .unwrap_or("(unset)");
                    for l in before_text.lines() {
                        lines.push(format!("  - {l}"));
                    }
                    lines.push(String::new());
                    lines.push("── After (staged) ──".to_owned());
                    let after_text = entry
                        .full_after
                        .as_deref()
                        .or(entry.after.as_deref())
                        .unwrap_or("(unset)");
                    for l in after_text.lines() {
                        lines.push(format!("  + {l}"));
                    }
                    self.overlay = WizardOverlay::DiffDetail {
                        title: format!("Diff Detail — {}", entry.path),
                        lines,
                        scroll: 0,
                    };
                }
            }
            RowAction::RollbackLatestBackup => {
                // S06: Scope project backups to canonical workspace identity, validate
                // 100% IN MEMORY first, and present an explicit confirmation diff modal
                // before committing any disk write or activation!
                let backups = list_config_backups_for_scope(
                    &self.agent_dir,
                    self.scope,
                    self.workspace.as_deref(),
                );
                let Some(latest) = backups.into_iter().next() else {
                    self.status_notice = Some((
                        RowTone::Warn,
                        "No configuration backup available for this scope.".to_owned(),
                    ));
                    return WizardAction::Continue;
                };
                let probe_store = AutoStore::load(
                    &self.agent_dir,
                    self.workspace.as_deref(),
                    self.project_trusted,
                );
                match preview_config_backup_restore(
                    &probe_store,
                    self.workspace.as_deref(),
                    self.scope,
                    &latest.path,
                    &self.catalog,
                ) {
                    Ok((_obj, _merged, diff)) => {
                        let mut diff_lines = Vec::new();
                        diff_lines.push(format!("Backup file: {}", latest.filename));
                        diff_lines.push(format!(
                            "Target scope: {} ({} effective change(s))",
                            match self.scope {
                                Scope::Global => "Global",
                                Scope::Project => "Project",
                            },
                            diff.entries.len()
                        ));
                        diff_lines.push(String::new());
                        if diff.entries.is_empty() {
                            diff_lines.push(
                                "  (backup matches current effective configuration)".to_owned(),
                            );
                        } else {
                            for line in diff.format_lines(40) {
                                diff_lines.push(format!("  {line}"));
                            }
                        }
                        self.overlay = WizardOverlay::ConfirmRollback {
                            scope: self.scope,
                            backup_path: latest.path,
                            backup_name: latest.filename,
                            diff_lines,
                            scroll: 0,
                        };
                    }
                    Err(err) => {
                        self.status_notice = Some((
                            RowTone::Bad,
                            format!("Rollback preview blocked (no files changed): {err}"),
                        ));
                    }
                }
            }
            RowAction::JumpToStage(target) => {
                self.goto_stage(target);
            }
            RowAction::CommitSave => {
                let issues = validate_settings(&self.draft, &self.catalog);
                if issues
                    .iter()
                    .any(|i| i.severity == ValidationSeverity::Error)
                {
                    self.status_notice = Some((
                        RowTone::Bad,
                        "Resolve validation errors in Stage 9 before saving.".to_owned(),
                    ));
                    self.goto_stage(WizardStage::ValidationReview);
                    return WizardAction::Continue;
                }
                if self.scope == Scope::Project && !self.project_trusted {
                    self.status_notice = Some((
                        RowTone::Bad,
                        "Cannot save Project scope while workspace is untrusted; switch to Global or run `/trust`."
                            .to_owned(),
                    ));
                    return WizardAction::Continue;
                }
                let diff = diff_settings(&self.original, &self.draft);
                let expected_prior_raw = match self.scope {
                    Scope::Global => self.initial_global_raw.clone(),
                    Scope::Project => self.initial_project_raw.clone(),
                };
                let expected_companion_raw = match self.scope {
                    Scope::Project => Some(self.initial_global_raw.clone()),
                    Scope::Global => None,
                };
                return WizardAction::SaveRequested {
                    scope: self.scope,
                    settings: Box::new(self.draft.clone().sanitized()),
                    diff,
                    unknown_fields: self.imported_unknown_fields.clone(),
                    expected_prior_raw,
                    expected_companion_raw,
                };
            }
        }
        WizardAction::Continue
    }

    // -----------------------------------------------------------------------
    // Searchable Model & Reasoning Selector Overlay (Section 8)

    fn open_model_picker(&mut self, target: ModelPickerTarget) {
        if self.discovery_report.is_none() && self.static_catalog_report.is_none() {
            self.static_catalog_report =
                Some(crate::discovery::build_static_catalog_report(&self.catalog));
        }
        let mut provider_filters: Vec<Option<String>> = vec![None];
        if let Some(rep) = self
            .discovery_report
            .as_ref()
            .or(self.static_catalog_report.as_ref())
        {
            for p in &rep.providers {
                if !p.available_models.is_empty() {
                    provider_filters.push(Some(p.provider_id.clone()));
                }
            }
        }
        let mut picker = ModelPickerState {
            target,
            query: String::new(),
            provider_filter_idx: 0,
            provider_filters,
            billing_filter: BillingFilter::All,
            items: Vec::new(),
            selected: 0,
            first_visible: Cell::new(0),
            thinking_idx: 0,
            supported_thinking: vec!["off".to_owned()],
            error_banner: None,
        };
        self.refresh_model_picker(&mut picker);
        self.overlay = WizardOverlay::ModelPicker(Box::new(picker));
    }

    fn refresh_model_picker(&self, picker: &mut ModelPickerState) {
        let provider_filter = picker
            .provider_filters
            .get(picker.provider_filter_idx)
            .cloned()
            .flatten();
        let exclude_same_as = picker.target.profile.as_deref().and_then(|pname| {
            let prof = self.draft.profiles.get(pname)?;
            match picker.target.role {
                ModelSearchRole::Advisor => Some(prof.executor.reference()),
                ModelSearchRole::Arbitrator => Some(prof.executor.reference()),
                _ => None,
            }
        });
        picker.items = search_models(
            &self.catalog,
            self.discovery_report
                .as_ref()
                .or(self.static_catalog_report.as_ref()),
            &ModelSearchQuery {
                text: picker.query.clone(),
                provider_filter,
                billing_filter: picker.billing_filter,
                role: Some(picker.target.role),
                ready_only: false,
                allow_agent_summarizer: self.draft.summarizer.allow_agent_bridge,
                exclude_same_as,
            },
        );
        if picker.selected >= picker.items.len() {
            picker.selected = 0;
        }
        picker.first_visible.set(0);
        sync_picker_thinking(picker);
    }

    fn handle_model_picker_key(&mut self, key: KeyEvent) {
        let WizardOverlay::ModelPicker(mut picker) =
            std::mem::replace(&mut self.overlay, WizardOverlay::None)
        else {
            return;
        };

        let mut close_picker = false;
        let mut commit_target: Option<(ModelPickerTarget, RoleTarget)> = None;

        match key.code {
            KeyCode::Esc => close_picker = true,
            KeyCode::Up => {
                if picker.selected > 0 {
                    picker.selected -= 1;
                    sync_picker_thinking(&mut picker);
                }
            }
            KeyCode::Down => {
                if picker.selected + 1 < picker.items.len() {
                    picker.selected += 1;
                    sync_picker_thinking(&mut picker);
                }
            }
            KeyCode::PageUp => {
                picker.selected = picker.selected.saturating_sub(8);
                sync_picker_thinking(&mut picker);
            }
            KeyCode::PageDown => {
                if !picker.items.is_empty() {
                    picker.selected = (picker.selected + 8).min(picker.items.len() - 1);
                    sync_picker_thinking(&mut picker);
                }
            }
            KeyCode::Left => {
                if !picker.supported_thinking.is_empty() {
                    picker.thinking_idx =
                        wrap_idx(picker.thinking_idx, picker.supported_thinking.len(), -1);
                }
            }
            KeyCode::Right => {
                if !picker.supported_thinking.is_empty() {
                    picker.thinking_idx =
                        wrap_idx(picker.thinking_idx, picker.supported_thinking.len(), 1);
                }
            }
            KeyCode::Tab => {
                if !picker.provider_filters.is_empty() {
                    picker.provider_filter_idx =
                        wrap_idx(picker.provider_filter_idx, picker.provider_filters.len(), 1);
                    self.refresh_model_picker(&mut picker);
                }
            }
            KeyCode::BackTab => {
                if !picker.provider_filters.is_empty() {
                    picker.provider_filter_idx = wrap_idx(
                        picker.provider_filter_idx,
                        picker.provider_filters.len(),
                        -1,
                    );
                    self.refresh_model_picker(&mut picker);
                }
            }
            KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.billing_filter = picker.billing_filter.next();
                self.refresh_model_picker(&mut picker);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.query.clear();
                self.refresh_model_picker(&mut picker);
            }
            KeyCode::Backspace => {
                picker.query.pop();
                self.refresh_model_picker(&mut picker);
            }
            KeyCode::Enter => {
                if let Some(item) = picker.items.get(picker.selected) {
                    if !item.eligible {
                        picker.error_banner =
                            Some(item.ineligibility_reason.clone().unwrap_or_else(|| {
                                "Model is not eligible for this role".to_owned()
                            }));
                    } else {
                        let thinking = picker
                            .supported_thinking
                            .get(picker.thinking_idx)
                            .cloned()
                            .unwrap_or_default();
                        let chosen = RoleTarget::new(
                            item.provider.clone(),
                            item.model_id.clone(),
                            thinking,
                            None,
                        );
                        commit_target = Some((picker.target.clone(), chosen));
                        close_picker = true;
                    }
                }
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.query.push(ch);
                picker.error_banner = None;
                self.refresh_model_picker(&mut picker);
            }
            _ => {}
        }

        if let Some((target, chosen)) = commit_target {
            if target.add_to_failover_fallbacks {
                self.draft
                    .failover
                    .approved_fallback_models
                    .push(chosen.clone());
                self.status_notice = Some((
                    RowTone::Good,
                    format!("Added fallback model {}.", chosen.reference()),
                ));
            } else if target.role == ModelSearchRole::Summarizer {
                self.draft.summarizer.provider = chosen.provider.clone();
                self.draft.summarizer.model = chosen.model.clone();
                self.draft.summarizer.thinking = chosen.thinking.clone();
                self.draft.summarizer.enabled = true;
                self.status_notice = Some((
                    RowTone::Good,
                    format!("Set summarizer to {}.", chosen.reference()),
                ));
            } else if let Some(pname) = target.profile
                && let Some(prof) = self.draft.profiles.get_mut(&pname)
            {
                match target.role {
                    ModelSearchRole::Executor
                    | ModelSearchRole::AuditExecutor
                    | ModelSearchRole::HardeningExecutor => {
                        prof.executor = chosen.clone();
                    }
                    ModelSearchRole::Advisor => {
                        prof.advisor = Some(chosen.clone());
                        prof.advisor_enabled = true;
                    }
                    ModelSearchRole::Arbitrator => {
                        prof.arbitrator = Some(chosen.clone());
                        prof.arbitrator_enabled = true;
                    }
                    _ => {}
                }
                self.status_notice = Some((
                    RowTone::Good,
                    format!(
                        "Updated {pname} {} -> {} [{}].",
                        target.role.label(),
                        chosen.reference(),
                        if chosen.thinking.is_empty() {
                            "default"
                        } else {
                            &chosen.thinking
                        }
                    ),
                ));
            }
        }

        if !close_picker {
            self.overlay = WizardOverlay::ModelPicker(picker);
        }
    }

    // -----------------------------------------------------------------------
    // Text Edit & Import Preview Overlays

    fn handle_text_edit_key(&mut self, key: KeyEvent) {
        let WizardOverlay::TextEdit(mut edit) =
            std::mem::replace(&mut self.overlay, WizardOverlay::None)
        else {
            return;
        };

        let mut close = false;
        match key.code {
            KeyCode::Esc => close = true,
            KeyCode::Backspace => {
                edit.buffer.pop();
                edit.error = None;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                edit.buffer.clear();
                edit.error = None;
            }
            KeyCode::Enter => match self.apply_text_edit(&edit.target, &edit.buffer) {
                Ok(opened_next_overlay) => {
                    close = true;
                    if opened_next_overlay {
                        return;
                    }
                }
                Err(msg) => edit.error = Some(msg),
            },
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                edit.buffer.push(ch);
                edit.error = None;
            }
            _ => {}
        }

        if !close {
            self.overlay = WizardOverlay::TextEdit(edit);
        }
    }

    fn apply_text_edit(&mut self, target: &TextEditTarget, raw: &str) -> Result<bool, String> {
        let trimmed = raw.trim();
        match target {
            TextEditTarget::DecisionModel => {
                if trimmed.is_empty() {
                    return Err("model ID cannot be empty".to_owned());
                }
                if crate::decision::is_jev_router_model(trimmed) {
                    return Err(
                        "jev-router is not allowed as structured decision engine".to_owned()
                    );
                }
                self.draft.decision.model = trimmed.to_owned();
            }
            TextEditTarget::GitRemoteName => {
                if trimmed.is_empty() {
                    return Err("remote name cannot be empty".to_owned());
                }
                self.git_remote_draft = trimmed.to_owned();
            }
            TextEditTarget::GitDestinationBranch => {
                if trimmed.is_empty() {
                    return Err("destination branch cannot be empty".to_owned());
                }
                self.git_branch_draft = trimmed.trim_start_matches("refs/heads/").to_owned();
            }
            TextEditTarget::FloatSetting(field) => {
                let v: f64 = trimmed
                    .parse()
                    .map_err(|_| "enter a valid decimal number".to_owned())?;
                if !v.is_finite() || !(0.01..=0.99).contains(&v) {
                    return Err("value must be between 0.01 and 0.99".to_owned());
                }
                match field {
                    FloatField::Confidence => self.draft.decision.confidence_threshold = v,
                    FloatField::HighImpact => {
                        self.draft.decision.high_impact_confidence_threshold = v
                    }
                    FloatField::NoulYes => self.draft.decision.noul_yes_threshold = v,
                    FloatField::NoulNo => self.draft.decision.noul_no_threshold = v,
                }
            }
            TextEditTarget::IntSetting(field) => {
                let v: u64 = trimmed
                    .parse()
                    .map_err(|_| "enter a valid non-negative integer".to_owned())?;
                self.write_int_field(*field, v);
            }
            TextEditTarget::ProfileNumber(pname, field) => {
                let Some(p) = self.draft.profiles.get_mut(pname) else {
                    return Err("profile no longer exists".to_owned());
                };
                match field {
                    ProfileNumField::AdvisorTimeout => {
                        p.advisor_timeout_seconds = if trimmed.is_empty() {
                            None
                        } else {
                            Some(
                                trimmed
                                    .parse::<u32>()
                                    .map_err(|_| "invalid timeout seconds".to_owned())?
                                    .clamp(10, 1_800),
                            )
                        };
                    }
                    ProfileNumField::AdvisorRetries => {
                        p.advisor_retries = if trimmed.is_empty() {
                            None
                        } else {
                            Some(
                                trimmed
                                    .parse::<u32>()
                                    .map_err(|_| "invalid retry count".to_owned())?
                                    .min(5),
                            )
                        };
                    }
                    ProfileNumField::RalphMaxIter => {
                        p.ralph_max_iterations = trimmed
                            .parse::<i64>()
                            .map_err(|_| "invalid integer".to_owned())?
                            .clamp(0, 10_000);
                    }
                    ProfileNumField::RalphReflectEvery => {
                        p.ralph_reflect_every = trimmed
                            .parse::<i64>()
                            .map_err(|_| "invalid integer".to_owned())?
                            .clamp(0, 500);
                    }
                    ProfileNumField::RalphItemsPerIter => {
                        p.ralph_items_per_iteration = trimmed
                            .parse::<i64>()
                            .map_err(|_| "invalid integer".to_owned())?
                            .clamp(0, 100);
                    }
                }
            }
            TextEditTarget::BudgetUsd(field) => {
                let opt = if trimmed.is_empty() {
                    None
                } else {
                    let v: f64 = trimmed
                        .parse()
                        .map_err(|_| "enter a valid USD amount".to_owned())?;
                    if !v.is_finite() || v < 0.0 {
                        return Err("USD budget must be >= 0".to_owned());
                    }
                    Some(v)
                };
                self.write_budget_usd(*field, opt);
            }
            TextEditTarget::ExportPath => {
                if trimmed.is_empty() {
                    return Err("enter a destination file path".to_owned());
                }
                let pscope = match self.scope {
                    Scope::Global => PortableScope::Global,
                    Scope::Project => PortableScope::Project,
                };
                let bundle = PortableConfigBundle::export_from(&self.draft, pscope, None)?;
                let encoded = bundle.to_json_pretty()?;
                crate::config::atomic_write(Path::new(trimmed), encoded.as_bytes(), 0o644)
                    .map_err(|e| format!("write export: {e}"))?;
                self.status_notice = Some((
                    RowTone::Good,
                    format!("Exported secret-free configuration to {trimmed}."),
                ));
            }
            TextEditTarget::ImportPath => {
                if trimmed.is_empty() {
                    return Err("enter a configuration file path".to_owned());
                }
                let raw_file =
                    fs::read_to_string(trimmed).map_err(|e| format!("read {trimmed}: {e}"))?;
                let preview = preview_import(&raw_file, &self.draft, &self.catalog)?;
                self.overlay = WizardOverlay::ImportPreview(Box::new(ImportPreviewState {
                    source_path: trimmed.to_owned(),
                    preview,
                    scroll: 0,
                }));
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn handle_import_preview_key(&mut self, key: KeyEvent) {
        let WizardOverlay::ImportPreview(mut state) =
            std::mem::replace(&mut self.overlay, WizardOverlay::None)
        else {
            return;
        };
        let mut close = false;
        match key.code {
            KeyCode::Esc | KeyCode::Char('n' | 'N' | 'q') => close = true,
            KeyCode::Up | KeyCode::Char('k') => {
                state.scroll = state.scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                state.scroll = state.scroll.saturating_add(1);
            }
            KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                if state.preview.has_errors() {
                    self.status_notice = Some((
                        RowTone::Bad,
                        "Cannot apply imported bundle containing validation errors.".to_owned(),
                    ));
                } else {
                    self.draft = state.preview.candidate_settings.clone();
                    // S03: Preserve forward-compatible unknown fields across wizard import!
                    self.imported_unknown_fields = state.preview.bundle.unknown_fields.clone();
                    let stripped_n = state.preview.stripped_authorizations.len();
                    self.status_notice = Some((
                        RowTone::Good,
                        format!(
                            "Staged imported configuration from {} ({} change(s), {} authorization(s) safely stripped). Save in Stage 10 to activate.",
                            state.source_path,
                            state.preview.diff.entries.len(),
                            stripped_n
                        ),
                    ));
                    close = true;
                }
            }
            _ => {}
        }
        if !close {
            self.overlay = WizardOverlay::ImportPreview(state);
        }
    }

    fn read_int_field(&self, field: IntField) -> u64 {
        match field {
            IntField::DecisionTimeout => self.draft.decision.timeout_seconds,
            IntField::DecisionMaxPerTask => u64::from(self.draft.decision.max_decisions_per_task),
            IntField::DecisionMinInterval => self.draft.decision.min_interval_seconds,
            IntField::EscalationFailures => {
                u64::from(self.draft.escalation.consecutive_failures_threshold)
            }
            IntField::EscalationUnproductive => {
                u64::from(self.draft.escalation.unproductive_turns_threshold)
            }
            IntField::EscalationMaxPerTask => {
                u64::from(self.draft.escalation.max_escalations_per_task)
            }
            IntField::BackgroundMaxWait => self.draft.background_max_wait_seconds,
            IntField::HardeningMaxTurns => u64::from(self.draft.max_hardening_continuation_turns),
            IntField::CompactAtPercent => u64::from(self.draft.rotation.compact_at_percent),
            IntField::FreshSessionAtPercent => {
                u64::from(self.draft.rotation.fresh_session_at_percent)
            }
            IntField::HysteresisPercent => u64::from(self.draft.rotation.hysteresis_percent),
            IntField::CooldownTurns => u64::from(self.draft.rotation.cooldown_turns),
            IntField::MaxRotationsPerTask => u64::from(self.draft.rotation.max_rotations_per_task),
            IntField::SummarizerTargetTokens => {
                u64::from(self.draft.summarizer.target_summary_tokens)
            }
            IntField::SummarizerTimeout => self.draft.summarizer.timeout_seconds,
            IntField::AuditEveryNRalph => self.draft.audit.every_n_ralph_iterations,
            IntField::AuditEveryNMinutes => self.draft.audit.every_n_minutes,
            IntField::AuditMinChangedFiles => self.draft.audit.min_verified_changed_files as u64,
            IntField::AuditMinDevTurns => {
                u64::from(self.draft.audit.min_development_turns_between_audits)
            }
            IntField::AuditMinDevMinutes => self.draft.audit.min_development_minutes_between_audits,
            IntField::AuditMaxPerTask => u64::from(self.draft.audit.max_audits_per_task),
            IntField::AuditMaxHardeningCycles => u64::from(self.draft.audit.max_hardening_cycles),
            IntField::FailoverMaxAttempts => {
                u64::from(self.draft.failover.max_failover_attempts_per_task)
            }
            IntField::FailoverAntiFlapSecs => self.draft.failover.anti_flapping_min_hold_seconds,
            IntField::FailoverProbeSecs => self.draft.failover.availability_probe_interval_seconds,
            IntField::RateLimitMaxRetries => u64::from(self.draft.rate_limit_recovery.max_retries),
            IntField::RateLimitInitialBackoff => {
                self.draft.rate_limit_recovery.initial_backoff_seconds
            }
            IntField::RateLimitMaxBackoff => self.draft.rate_limit_recovery.max_backoff_seconds,
            IntField::RateLimitMaxTotalWait => {
                self.draft.rate_limit_recovery.max_total_wait_seconds
            }
        }
    }

    fn write_int_field(&mut self, field: IntField, val: u64) {
        match field {
            IntField::DecisionTimeout => self.draft.decision.timeout_seconds = val.clamp(2, 120),
            IntField::DecisionMaxPerTask => {
                self.draft.decision.max_decisions_per_task = (val.min(500)) as u32
            }
            IntField::DecisionMinInterval => {
                self.draft.decision.min_interval_seconds = val.min(3600)
            }
            IntField::EscalationFailures => {
                self.draft.escalation.consecutive_failures_threshold = val.clamp(2, 20) as u32
            }
            IntField::EscalationUnproductive => {
                self.draft.escalation.unproductive_turns_threshold = val.clamp(2, 30) as u32
            }
            IntField::EscalationMaxPerTask => {
                self.draft.escalation.max_escalations_per_task = val.min(20) as u32
            }
            IntField::BackgroundMaxWait => {
                self.draft.background_max_wait_seconds = val.clamp(10, 86_400)
            }
            IntField::HardeningMaxTurns => {
                self.draft.max_hardening_continuation_turns = val.clamp(1, 200) as u32
            }
            IntField::CompactAtPercent => {
                self.draft.rotation.compact_at_percent = val.clamp(30, 95) as u8
            }
            IntField::FreshSessionAtPercent => {
                self.draft.rotation.fresh_session_at_percent = val.clamp(35, 99) as u8
            }
            IntField::HysteresisPercent => {
                self.draft.rotation.hysteresis_percent = val.clamp(2, 30) as u8
            }
            IntField::CooldownTurns => {
                self.draft.rotation.cooldown_turns = val.clamp(1, 100) as u32
            }
            IntField::MaxRotationsPerTask => {
                self.draft.rotation.max_rotations_per_task = val.clamp(1, 200) as u32
            }
            IntField::SummarizerTargetTokens => {
                self.draft.summarizer.target_summary_tokens = val.clamp(300, 8_000) as u32
            }
            IntField::SummarizerTimeout => {
                self.draft.summarizer.timeout_seconds = val.clamp(10, 300)
            }
            IntField::AuditEveryNRalph => self.draft.audit.every_n_ralph_iterations = val.min(1000),
            IntField::AuditEveryNMinutes => self.draft.audit.every_n_minutes = val.min(10_080),
            IntField::AuditMinChangedFiles => {
                self.draft.audit.min_verified_changed_files = val.min(1000) as usize
            }
            IntField::AuditMinDevTurns => {
                self.draft.audit.min_development_turns_between_audits = val.min(500) as u32
            }
            IntField::AuditMinDevMinutes => {
                self.draft.audit.min_development_minutes_between_audits = val.min(1440)
            }
            IntField::AuditMaxPerTask => self.draft.audit.max_audits_per_task = val.min(50) as u32,
            IntField::AuditMaxHardeningCycles => {
                self.draft.audit.max_hardening_cycles = val.min(20) as u32
            }
            IntField::FailoverMaxAttempts => {
                self.draft.failover.max_failover_attempts_per_task = val.clamp(1, 50) as u32
            }
            IntField::FailoverAntiFlapSecs => {
                self.draft.failover.anti_flapping_min_hold_seconds = val.clamp(10, 86_400)
            }
            IntField::FailoverProbeSecs => {
                self.draft.failover.availability_probe_interval_seconds = val.clamp(10, 3_600)
            }
            IntField::RateLimitMaxRetries => {
                self.draft.rate_limit_recovery.max_retries = val.min(20) as u32
            }
            IntField::RateLimitInitialBackoff => {
                self.draft.rate_limit_recovery.initial_backoff_seconds = val.clamp(1, 300)
            }
            IntField::RateLimitMaxBackoff => {
                self.draft.rate_limit_recovery.max_backoff_seconds = val.clamp(1, 1800)
            }
            IntField::RateLimitMaxTotalWait => {
                self.draft.rate_limit_recovery.max_total_wait_seconds = val.clamp(1, 7200)
            }
        }
    }

    fn toggle_bool_field(&mut self, field: BoolField) {
        match field {
            BoolField::NonInteractive => self.draft.non_interactive = !self.draft.non_interactive,
            BoolField::SummarizerEnabled => {
                self.draft.summarizer.enabled = !self.draft.summarizer.enabled
            }
            BoolField::SummarizerAllowAgent => {
                self.draft.summarizer.allow_agent_bridge = !self.draft.summarizer.allow_agent_bridge
            }
            BoolField::RotationEnabled => {
                self.draft.rotation.enabled = !self.draft.rotation.enabled
            }
            BoolField::RotateOnPhaseChange => {
                self.draft.rotation.rotate_on_phase_change =
                    !self.draft.rotation.rotate_on_phase_change
            }
            BoolField::RotateOnProfileChange => {
                self.draft.rotation.rotate_on_profile_change =
                    !self.draft.rotation.rotate_on_profile_change
            }
            BoolField::AuditEnabled => self.draft.audit.enabled = !self.draft.audit.enabled,
            BoolField::AuditTwoStage => {
                self.draft.audit.two_stage_independent = !self.draft.audit.two_stage_independent
            }
            BoolField::AuditOnMilestone => {
                self.draft.audit.on_major_milestone = !self.draft.audit.on_major_milestone
            }
            BoolField::AuditOnRelease => {
                self.draft.audit.on_release_readiness = !self.draft.audit.on_release_readiness
            }
            BoolField::EscalationEnabled => {
                self.draft.escalation.enabled = !self.draft.escalation.enabled
            }
            BoolField::GitTriggerRalph => {
                self.draft.git.triggers.on_ralph_iteration =
                    !self.draft.git.triggers.on_ralph_iteration
            }
            BoolField::GitTriggerMilestone => {
                self.draft.git.triggers.on_verified_milestone =
                    !self.draft.git.triggers.on_verified_milestone
            }
            BoolField::GitTriggerCorrective => {
                self.draft.git.triggers.on_corrective_work =
                    !self.draft.git.triggers.on_corrective_work
            }
            BoolField::GitTriggerHardening => {
                self.draft.git.triggers.on_hardening_complete =
                    !self.draft.git.triggers.on_hardening_complete
            }
            BoolField::GitTriggerRotation => {
                self.draft.git.triggers.on_context_rotation =
                    !self.draft.git.triggers.on_context_rotation
            }
            BoolField::GitAllowIntermediate => {
                self.draft.git.allow_intermediate_local_checkpoints =
                    !self.draft.git.allow_intermediate_local_checkpoints
            }
            BoolField::GitSecretScanning => {
                self.draft.git.secret_scanning = !self.draft.git.secret_scanning
            }
            BoolField::FailoverFamilyDiversity => {
                self.draft.failover.require_provider_family_diversity =
                    !self.draft.failover.require_provider_family_diversity
            }
            BoolField::RateLimitEnabled => {
                self.draft.rate_limit_recovery.enabled = !self.draft.rate_limit_recovery.enabled
            }
            BoolField::RateLimitRespectRetryAfter => {
                self.draft.rate_limit_recovery.respect_retry_after =
                    !self.draft.rate_limit_recovery.respect_retry_after
            }
            BoolField::RateLimitNeverMetered => {
                self.draft.rate_limit_recovery.never_fallback_to_metered =
                    !self.draft.rate_limit_recovery.never_fallback_to_metered
            }
            BoolField::MissionScopeCorrectiveWork => {
                self.draft.mission_scope.allow_related_corrective_work =
                    !self.draft.mission_scope.allow_related_corrective_work
            }
            BoolField::MissionScopeBoundedImprovements => {
                self.draft.mission_scope.allow_bounded_improvements =
                    !self.draft.mission_scope.allow_bounded_improvements;
                if self.draft.mission_scope.allow_bounded_improvements {
                    self.draft.mission_scope.policy =
                        crate::mission_scope::ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements;
                }
            }
            BoolField::MissionScopeUseJev => {
                self.draft.mission_scope.use_jev_for_ambiguous_scope =
                    !self.draft.mission_scope.use_jev_for_ambiguous_scope
            }
        }
    }

    fn read_budget_usd(&self, field: BudgetField) -> Option<f64> {
        match field {
            BudgetField::TotalTask => self.draft.budgets.total_task.max_spend_usd,
            BudgetField::Executor => self.draft.budgets.executor.max_spend_usd,
            BudgetField::Advisor => self.draft.budgets.advisor.max_spend_usd,
            BudgetField::Arbitrator => self.draft.budgets.arbitrator.max_spend_usd,
            BudgetField::DecisionEngine => self.draft.budgets.decision_engine.max_spend_usd,
            BudgetField::Summarizer => self.draft.budgets.summarizer.max_spend_usd,
            BudgetField::Specialist => self.draft.budgets.specialist.max_spend_usd,
            BudgetField::Audits => self.draft.budgets.audits.max_spend_usd,
        }
    }

    fn write_budget_usd(&mut self, field: BudgetField, val: Option<f64>) {
        match field {
            BudgetField::TotalTask => self.draft.budgets.total_task.max_spend_usd = val,
            BudgetField::Executor => self.draft.budgets.executor.max_spend_usd = val,
            BudgetField::Advisor => self.draft.budgets.advisor.max_spend_usd = val,
            BudgetField::Arbitrator => self.draft.budgets.arbitrator.max_spend_usd = val,
            BudgetField::DecisionEngine => self.draft.budgets.decision_engine.max_spend_usd = val,
            BudgetField::Summarizer => self.draft.budgets.summarizer.max_spend_usd = val,
            BudgetField::Specialist => self.draft.budgets.specialist.max_spend_usd = val,
            BudgetField::Audits => self.draft.budgets.audits.max_spend_usd = val,
        }
    }

    // -----------------------------------------------------------------------
    // Ratatui Rendering (`80×24` through `200×60`)

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        let base_block = Block::default().style(Style::default().bg(BACKGROUND).fg(TEXT));
        frame.render_widget(base_block, area);

        if area.width < 40 || area.height < 12 {
            let msg = Paragraph::new("GoshCoder Setup\nResize terminal >= 40x12")
                .style(Style::default().fg(AMBER).bg(BACKGROUND))
                .wrap(Wrap { trim: true });
            frame.render_widget(msg, area);
            return;
        }

        let outer = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2), // Header
                Constraint::Min(8),    // Body (Stepper + Stage rows)
                Constraint::Length(1), // Footer key hints
            ])
            .split(area);

        self.render_header(frame, outer[0]);

        if outer[1].width >= 110 {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Length(28),
                    Constraint::Length(1),
                    Constraint::Min(40),
                ])
                .split(outer[1]);
            self.render_stage_rail(frame, cols[0]);
            self.render_stage_body(frame, cols[2]);
        } else {
            let rows_area = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Min(6)])
                .split(outer[1]);
            self.render_compact_progress(frame, rows_area[0]);
            self.render_stage_body(frame, rows_area[1]);
        }

        self.render_footer(frame, outer[2]);

        // Render active modal overlay cleanly on top.
        match &self.overlay {
            WizardOverlay::None => {}
            WizardOverlay::Help => self.render_help_modal(frame, area),
            WizardOverlay::ConfirmDiscard => self.render_confirm_discard_modal(frame, area),
            WizardOverlay::ModelPicker(picker) => {
                self.render_model_picker_modal(frame, area, picker)
            }
            WizardOverlay::TextEdit(edit) => self.render_text_edit_modal(frame, area, edit),
            WizardOverlay::ImportPreview(imp) => self.render_import_preview_modal(frame, area, imp),
            WizardOverlay::DiffDetail {
                title,
                lines,
                scroll,
            } => self.render_diff_detail_modal(frame, area, title, lines, *scroll),
            WizardOverlay::ConfirmRollback {
                backup_name,
                diff_lines,
                scroll,
                ..
            } => self.render_confirm_rollback_modal(frame, area, backup_name, diff_lines, *scroll),
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let mode_badge = if self.advanced { "ADVANCED" } else { "BASIC" };
        let scope_badge = match self.scope {
            Scope::Global => "GLOBAL",
            Scope::Project => "PROJECT",
        };
        let dirty_span = if self.is_dirty() {
            Span::styled(
                " ● unsaved",
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(" ✓ saved", Style::default().fg(GREEN))
        };
        let line0 = Line::from(vec![
            Span::styled(
                " GOSH",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "CODER",
                Style::default().fg(VIOLET).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  SETUP WIZARD  ",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("[{mode_badge}]"),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                format!("[{scope_badge}]"),
                Style::default().fg(VIOLET).add_modifier(Modifier::BOLD),
            ),
            dirty_span,
        ]);
        let stage_line = Line::from(vec![
            Span::styled(
                format!(
                    " Stage {}/10: {} ",
                    self.stage.number(),
                    self.stage.short_title()
                ),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("— {}", self.stage.description()),
                Style::default().fg(MUTED),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(vec![line0, stage_line]).style(Style::default().bg(PANEL_BG)),
            area,
        );
    }

    fn render_stage_rail(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(Span::styled(
                " Stages (1–10) ",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(VIOLET))
            .style(Style::default().bg(PANEL_BG));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let mut lines = Vec::new();
        for st in WizardStage::ALL {
            let current = st == self.stage;
            let visited = self.visited_stages.contains(&st);
            let marker = if current {
                "▌"
            } else if visited {
                "✓"
            } else {
                "○"
            };
            let style = if current {
                Style::default()
                    .bg(SELECTED_BG)
                    .fg(SELECTED_TEXT)
                    .add_modifier(Modifier::BOLD)
            } else if visited {
                Style::default().fg(GREEN)
            } else {
                Style::default().fg(MUTED)
            };
            let text = format!("{marker} {:>2}. {}", st.number(), st.short_title());
            lines.push(Line::from(Span::styled(
                pad_or_truncate(&text, inner.width as usize),
                style,
            )));
        }

        if let Some((tone, msg)) = &self.status_notice {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "Status:",
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                msg.clone(),
                Style::default().fg(tone_color(*tone)),
            )));
        }

        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    fn render_compact_progress(&self, frame: &mut Frame, area: Rect) {
        let filled = self.stage.number();
        let bar = format!(
            " [{}{}] Step {}/10 · {} ",
            "█".repeat(filled),
            "░".repeat(10 - filled),
            filled,
            self.stage.short_title()
        );
        let mut spans = vec![Span::styled(
            bar,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )];
        if let Some((tone, msg)) = &self.status_notice {
            spans.push(Span::styled(
                format!("| {msg}"),
                Style::default().fg(tone_color(*tone)),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(PANEL_BG)),
            area,
        );
    }

    fn render_stage_body(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(Span::styled(
                format!(
                    " {} ({}/10) ",
                    self.stage.short_title(),
                    self.stage.number()
                ),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(VIOLET))
            .style(Style::default().bg(BACKGROUND));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width < 16 || inner.height < 5 {
            return;
        }

        let help_rows = if inner.height >= 18 { 4 } else { 2 };
        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(3),
                Constraint::Length(1),
                Constraint::Length(help_rows),
            ])
            .split(inner);

        let rows = self.build_stage_rows();
        let visible_h = parts[0].height as usize;
        let selected = self.selected_row.min(rows.len().saturating_sub(1));

        let mut first = self.first_visible.get();
        if selected < first {
            first = selected;
        }
        if visible_h > 0 && selected >= first + visible_h {
            first = selected + 1 - visible_h;
        }
        if first > 0
            && rows
                .get(first.saturating_sub(1))
                .is_some_and(|r| r.section.is_some())
            && selected == first
        {
            first = first.saturating_sub(1);
        }
        self.first_visible.set(first);

        let mut lines = Vec::with_capacity(visible_h);
        let end = (first + visible_h).min(rows.len());
        let width = parts[0].width as usize;
        for (idx, row) in rows[first..end].iter().enumerate() {
            let abs_idx = first + idx;
            if let Some(sec) = &row.section {
                lines.push(Line::from(Span::styled(
                    format!(" {}", sec.to_ascii_uppercase()),
                    Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
                )));
                continue;
            }
            let is_sel = abs_idx == selected;
            let prefix = if is_sel { "▌ " } else { "  " };
            let val_text = if row.adjustable && is_sel {
                format!("‹ {} ›", row.value)
            } else {
                row.value.clone()
            };
            let badge_str = row
                .badge
                .as_deref()
                .map(|b| format!(" [{b}]"))
                .unwrap_or_default();
            let label_w = (width / 2).clamp(16, 40);
            let label_padded = pad_or_truncate(&format!("{prefix}{}", row.label), label_w);
            let rem_w = width.saturating_sub(label_w + badge_str.chars().count() + 1);
            let val_trimmed = pad_or_truncate(&val_text, rem_w);

            if is_sel {
                lines.push(Line::from(vec![
                    Span::styled(
                        label_padded,
                        Style::default()
                            .bg(SELECTED_BG)
                            .fg(SELECTED_TEXT)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" {val_trimmed}"),
                        Style::default()
                            .bg(SELECTED_BG)
                            .fg(ACCENT)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        badge_str,
                        Style::default()
                            .bg(SELECTED_BG)
                            .fg(GREEN)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(label_padded, Style::default().fg(TEXT)),
                    Span::styled(
                        format!(" {val_trimmed}"),
                        Style::default().fg(tone_color(row.tone)),
                    ),
                    Span::styled(badge_str, Style::default().fg(ACCENT)),
                ]));
            }
        }
        frame.render_widget(Paragraph::new(lines), parts[0]);

        // Horizontal divider
        let rule = "─".repeat(parts[1].width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(rule, Style::default().fg(FAINT)))),
            parts[1],
        );

        // Contextual help box for selected row
        let help_text = rows
            .get(selected)
            .map(|r| r.help.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.stage.description());
        let mut help_lines = vec![Line::from(Span::styled(
            help_text,
            Style::default().fg(TEXT),
        ))];
        if let Some((tone, notice)) = &self.status_notice
            && parts[2].height >= 3
        {
            help_lines.push(Line::from(Span::styled(
                notice.clone(),
                Style::default().fg(tone_color(*tone)),
            )));
        }
        frame.render_widget(
            Paragraph::new(help_lines).wrap(Wrap { trim: true }),
            parts[2],
        );
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let text = if area.width >= 100 {
            " ↑↓ Move · Enter Select/Edit · ←→ Adjust/Stage · Tab/] Next · [/Shift+Tab Prev · a Basic/Adv · ? Help · Esc/q Exit"
        } else {
            " ↑↓ Move · Enter Edit · Tab Next · [ Prev · a Adv · ? Help · Esc Exit"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, Style::default().fg(MUTED))))
                .style(Style::default().bg(PANEL_BG)),
            area,
        );
    }

    fn render_help_modal(&self, frame: &mut Frame, area: Rect) {
        let popup = centered_rect(area, 76, 16);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                format!(
                    " Help — Stage {}/10: {} ",
                    self.stage.number(),
                    self.stage.short_title()
                ),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(CYAN))
            .style(Style::default().bg(PANEL_BG).fg(TEXT));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let lines = vec![
            Line::from(Span::styled(
                self.stage.description(),
                Style::default().fg(TEXT),
            )),
            Line::raw(""),
            Line::from(Span::styled(
                "Navigation & Controls:",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::from("  ↑/↓ or j/k, PgUp/PgDn : Scroll items"),
            Line::from(
                "  Enter / Space         : Toggle, select preset, open model picker, or edit",
            ),
            Line::from("  ←/→ or h/l            : Cycle adjustable option or move stages"),
            Line::from("  Tab / ] and [         : Forward / backward between stages 1–10"),
            Line::from("  Alt+1..Alt+0          : Jump directly to stages 1–10"),
            Line::from("  a                     : Toggle Basic vs Advanced settings"),
            Line::from(
                "  Esc / q               : Cancel discovery/test or exit (with unsaved prompt)",
            ),
            Line::raw(""),
            Line::from(Span::styled(
                "Press Esc or Enter to close help.",
                Style::default().fg(MUTED),
            )),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
    }

    fn render_confirm_discard_modal(&self, frame: &mut Frame, area: Rect) {
        let popup = centered_rect(area, 64, 9);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                " Unsaved Configuration Changes ",
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(AMBER))
            .style(Style::default().bg(PANEL_BG).fg(TEXT));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        let diff = diff_settings(&self.original, &self.draft);
        let lines = vec![
            Line::from(format!(
                "You have {} unsaved configuration change(s).",
                diff.entries.len()
            )),
            Line::raw(""),
            Line::from(vec![
                Span::styled(
                    "[S]",
                    Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" Review & Save   "),
                Span::styled(
                    "[C]",
                    Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" Continue editing   "),
                Span::styled("[D]", Style::default().fg(RED).add_modifier(Modifier::BOLD)),
                Span::raw(" Discard & exit"),
            ]),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
    }

    fn render_model_picker_modal(&self, frame: &mut Frame, area: Rect, picker: &ModelPickerState) {
        let popup = centered_rect(
            area,
            area.width.saturating_sub(6).min(110),
            area.height.saturating_sub(4).min(30),
        );
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                format!(
                    " Select Model & Reasoning — {} ",
                    picker.target.role.label()
                ),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(CYAN))
            .style(Style::default().bg(BACKGROUND).fg(TEXT));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.height < 6 || inner.width < 24 {
            return;
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2), // Search + Filters
                Constraint::Min(3),    // Model list
                Constraint::Length(3), // Reasoning selector & status
            ])
            .split(inner);

        let prov_label = picker
            .provider_filters
            .get(picker.provider_filter_idx)
            .and_then(|o| o.as_deref())
            .unwrap_or("All providers");
        let search_lines = vec![
            Line::from(vec![
                Span::styled(
                    " Search: ",
                    Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
                ),
                Span::styled(picker.query.clone(), Style::default().fg(SELECTED_TEXT)),
                Span::styled("▏", Style::default().fg(ACCENT)),
                Span::styled(
                    format!("   ({} matches)", picker.items.len()),
                    Style::default().fg(MUTED),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Provider [Tab]: ", Style::default().fg(MUTED)),
                Span::styled(prov_label, Style::default().fg(ACCENT)),
                Span::styled("  · Billing [Ctrl+B]: ", Style::default().fg(MUTED)),
                Span::styled(picker.billing_filter.label(), Style::default().fg(CYAN)),
            ]),
        ];
        frame.render_widget(Paragraph::new(search_lines), chunks[0]);

        let vis_h = chunks[1].height as usize;
        let mut first = picker.first_visible.get();
        if picker.selected < first {
            first = picker.selected;
        }
        if vis_h > 0 && picker.selected >= first + vis_h {
            first = picker.selected + 1 - vis_h;
        }
        picker.first_visible.set(first);

        let end = (first + vis_h).min(picker.items.len());
        let mut rows = Vec::new();
        for (i, item) in picker.items[first..end].iter().enumerate() {
            let abs = first + i;
            let sel = abs == picker.selected;
            let alias_tag = if item.is_rolling_alias {
                " [alias]"
            } else {
                ""
            };
            let ready_tag = if item.auth_ready { "✓" } else { "○" };
            let text = format!(
                "{}{} {} ({}){} — {} [{}]",
                if sel { "▌ " } else { "  " },
                ready_tag,
                item.reference(),
                item.effective_label(),
                alias_tag,
                item.billing_label,
                item.cost_summary
            );
            let style = if sel {
                Style::default()
                    .bg(SELECTED_BG)
                    .fg(if item.eligible { SELECTED_TEXT } else { RED })
                    .add_modifier(Modifier::BOLD)
            } else if !item.eligible {
                Style::default().fg(FAINT)
            } else if item.auth_ready {
                Style::default().fg(TEXT)
            } else {
                Style::default().fg(MUTED)
            };
            rows.push(Line::from(Span::styled(
                pad_or_truncate(&text, chunks[1].width as usize),
                style,
            )));
        }
        if rows.is_empty() {
            rows.push(Line::from(Span::styled(
                "  No models match the current search/filter.",
                Style::default().fg(MUTED),
            )));
        }
        frame.render_widget(Paragraph::new(rows), chunks[1]);

        let cur_effort = picker
            .supported_thinking
            .get(picker.thinking_idx)
            .map(String::as_str)
            .unwrap_or("off");
        let effort_line = Line::from(vec![
            Span::styled(
                " Reasoning [←/→]: ",
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("‹ {cur_effort} ›"),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  (supported: {})", picker.supported_thinking.join(", ")),
                Style::default().fg(MUTED),
            ),
        ]);
        let second_line = if let Some(err) = &picker.error_banner {
            Line::from(Span::styled(format!(" ! {err}"), Style::default().fg(RED)))
        } else if let Some(item) = picker.items.get(picker.selected)
            && let Some(reason) = &item.ineligibility_reason
        {
            Line::from(Span::styled(
                format!(" ! Ineligible: {reason}"),
                Style::default().fg(AMBER),
            ))
        } else {
            Line::from(Span::styled(
                " Enter confirm · ←/→ reasoning · Tab provider · Ctrl+B billing · Esc cancel",
                Style::default().fg(MUTED),
            ))
        };
        frame.render_widget(Paragraph::new(vec![effort_line, second_line]), chunks[2]);
    }

    fn render_text_edit_modal(&self, frame: &mut Frame, area: Rect, edit: &TextEditState) {
        let popup = centered_rect(area, area.width.saturating_sub(8).min(74), 9);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                format!(" {} ", edit.title),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(CYAN))
            .style(Style::default().bg(PANEL_BG).fg(TEXT));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let mut lines = vec![
            Line::from(Span::styled(
                edit.prompt.clone(),
                Style::default().fg(MUTED),
            )),
            Line::raw(""),
            Line::from(vec![
                Span::styled(
                    "> ",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(edit.buffer.clone(), Style::default().fg(SELECTED_TEXT)),
                Span::styled("▏", Style::default().fg(ACCENT)),
            ]),
        ];
        if let Some(err) = &edit.error {
            lines.push(Line::from(Span::styled(
                format!("! {err}"),
                Style::default().fg(RED),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "Enter apply · Ctrl+U clear · Esc cancel",
                Style::default().fg(MUTED),
            )));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
    }

    fn render_import_preview_modal(&self, frame: &mut Frame, area: Rect, imp: &ImportPreviewState) {
        let popup = centered_rect(
            area,
            area.width.saturating_sub(6).min(96),
            area.height.saturating_sub(4).min(26),
        );
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                format!(" Import Preview — {} ", imp.source_path),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(CYAN))
            .style(Style::default().bg(PANEL_BG).fg(TEXT));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let mut lines = Vec::new();
        lines.push(Line::from(Span::styled(
            format!(
                "Changes: {} · Errors: {} · Stripped authorizations: {} · Preserved unknown fields: {}",
                imp.preview.diff.entries.len(),
                imp.preview
                    .validation_issues
                    .iter()
                    .filter(|i| i.severity == ValidationSeverity::Error)
                    .count(),
                imp.preview.stripped_authorizations.len(),
                imp.preview.preserved_unknown_fields.len()
            ),
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
        )));
        for s in &imp.preview.stripped_authorizations {
            lines.push(Line::from(Span::styled(
                format!("  [safety] {s}"),
                Style::default().fg(AMBER),
            )));
        }
        for issue in &imp.preview.validation_issues {
            let color = match issue.severity {
                ValidationSeverity::Error => RED,
                ValidationSeverity::Warning => AMBER,
            };
            lines.push(Line::from(Span::styled(
                format!("  {issue}"),
                Style::default().fg(color),
            )));
        }
        for dl in imp.preview.diff.format_lines(14) {
            lines.push(Line::from(Span::styled(
                format!("  {dl}"),
                Style::default().fg(TEXT),
            )));
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            if imp.preview.has_errors() {
                "Errors block import. Press Esc to close."
            } else {
                "Press [Y]/Enter to stage imported changes, or Esc/[N] to cancel."
            },
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        )));

        let start = imp.scroll.min(lines.len().saturating_sub(1));
        frame.render_widget(
            Paragraph::new(lines[start..].to_vec()).wrap(Wrap { trim: true }),
            inner,
        );
    }

    fn render_diff_detail_modal(
        &self,
        frame: &mut Frame,
        area: Rect,
        title: &str,
        raw_lines: &[String],
        scroll: usize,
    ) {
        let popup = centered_rect(
            area,
            area.width.saturating_sub(6).min(104),
            area.height.saturating_sub(4).min(28),
        );
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                format!(" {title} "),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(CYAN))
            .style(Style::default().bg(PANEL_BG).fg(TEXT));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let mut styled: Vec<Line<'static>> = raw_lines
            .iter()
            .map(|l| {
                let color = if l.starts_with("  + ") {
                    GREEN
                } else if l.starts_with("  - ") {
                    AMBER
                } else if l.starts_with("── ") {
                    CYAN
                } else {
                    TEXT
                };
                Line::from(Span::styled(l.clone(), Style::default().fg(color)))
            })
            .collect();
        styled.push(Line::raw(""));
        styled.push(Line::from(Span::styled(
            "↑/↓ Scroll · Esc / Enter close",
            Style::default().fg(MUTED),
        )));
        let start = scroll.min(styled.len().saturating_sub(1));
        frame.render_widget(
            Paragraph::new(styled[start..].to_vec()).wrap(Wrap { trim: false }),
            inner,
        );
    }

    fn render_confirm_rollback_modal(
        &self,
        frame: &mut Frame,
        area: Rect,
        backup_name: &str,
        diff_lines: &[String],
        scroll: usize,
    ) {
        let popup = centered_rect(
            area,
            area.width.saturating_sub(6).min(96),
            area.height.saturating_sub(4).min(24),
        );
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                format!(" Confirm Validated Rollback — {backup_name} "),
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(AMBER))
            .style(Style::default().bg(PANEL_BG).fg(TEXT));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let mut styled: Vec<Line<'static>> = diff_lines
            .iter()
            .map(|l| {
                let color = if l.trim_start().starts_with('+') {
                    GREEN
                } else if l.trim_start().starts_with('-') {
                    RED
                } else if l.trim_start().starts_with('~') {
                    ACCENT
                } else {
                    TEXT
                };
                Line::from(Span::styled(l.clone(), Style::default().fg(color)))
            })
            .collect();
        styled.push(Line::raw(""));
        styled.push(Line::from(Span::styled(
            "In-memory merged validation passed. Press [Y]/Enter to backup & restore, or Esc/[N] to cancel.",
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        )));
        let start = scroll.min(styled.len().saturating_sub(1));
        frame.render_widget(
            Paragraph::new(styled[start..].to_vec()).wrap(Wrap { trim: true }),
            inner,
        );
    }
}

// ---------------------------------------------------------------------------
// Standalone CLI Runner (`goshcoder setup [--advanced] [--project] [--edit]`)

/// RAII guard restoring raw mode, alternate screen, and cursor on every exit
/// path (including early `?` errors and panics; M03).
struct TerminalRestoreGuard {
    raw_enabled: bool,
    alt_screen: bool,
}

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        if self.alt_screen {
            let _ = execute!(io::stderr(), LeaveAlternateScreen, crossterm::cursor::Show);
        }
        if self.raw_enabled {
            let _ = disable_raw_mode();
        }
    }
}

/// Runs the interactive 10-stage Ratatui setup wizard as a standalone terminal command.
pub fn run_standalone_wizard(
    catalog: Arc<Catalog>,
    agent_dir: PathBuf,
    workspace: Option<PathBuf>,
    project_trusted: bool,
    options: WizardOptions,
) -> Result<(), Box<dyn Error>> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(
            "goshcoder setup requires an interactive terminal (use `goshcoder config validate|export|import` in scripts)"
                .into(),
        );
    }

    let initial_scope = if options.project_scope && workspace.is_some() {
        Scope::Project
    } else {
        Scope::Global
    };
    let mut store = AutoStore::load(&agent_dir, workspace.as_deref(), project_trusted);
    // S02: Load the target scope cleanly so editing Global never copies project overrides!
    let existing = store.layer_settings(initial_scope);
    let mut wizard = SetupWizard::new(
        Arc::clone(&catalog),
        agent_dir.clone(),
        workspace.clone(),
        project_trusted,
        existing,
        options,
        false,
        true,
    )
    .with_baseline_from_store(&store);

    enable_raw_mode()?;
    let mut term_guard = TerminalRestoreGuard {
        raw_enabled: true,
        alt_screen: false,
    };
    let mut err_out = BufWriter::with_capacity(64 * 1024, io::stderr());
    execute!(err_out, EnterAlternateScreen)?;
    term_guard.alt_screen = true;
    let backend = CrosstermBackend::new(err_out);
    let mut terminal = Terminal::new(backend)?;

    let no_color = std::env::var_os("NO_COLOR").is_some();
    let mut dirty = true;
    let run_result: Result<(), Box<dyn Error>> = 'wizard: loop {
        if wizard.poll_background() {
            dirty = true;
        }
        if dirty {
            let _ = crossterm::queue!(terminal.backend_mut(), BeginSynchronizedUpdate);
            let draw_res = terminal
                .draw(|frame| {
                    wizard.draw(frame, frame.area());
                    if no_color {
                        strip_buffer_colors(frame.buffer_mut());
                    }
                })
                .map(|_| ());
            let _ = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
            if let Err(err) = draw_res {
                break Err(err.into());
            }
            dirty = false;
        }

        let poll_wait = if wizard.is_busy() {
            Duration::from_millis(60)
        } else {
            Duration::from_millis(120)
        };
        if !event::poll(poll_wait)? {
            continue;
        }
        loop {
            match event::read()? {
                Event::Key(key) => {
                    dirty = true;
                    match wizard.handle_key(key) {
                        WizardAction::Continue => {}
                        WizardAction::Close => break 'wizard Ok(()),
                        WizardAction::SaveRequested {
                            scope,
                            settings,
                            diff,
                            unknown_fields,
                            expected_prior_raw: _,
                            expected_companion_raw: _,
                        } => {
                            let res = crate::presets::apply_standalone_wizard_save(
                                &mut store,
                                &agent_dir,
                                workspace.as_deref(),
                                scope,
                                &settings,
                                &unknown_fields,
                            )
                            .map(|bak| {
                                let bak_note = bak
                                    .as_deref()
                                    .map(|p| format!(" (backup: {})", p.display()))
                                    .unwrap_or_default();
                                format!(
                                    "Saved {} change(s) atomically{bak_note}.",
                                    diff.entries.len()
                                )
                            });
                            wizard.set_save_result_with_committed_raws(
                                res,
                                Some(store.loaded_layer_raw(Scope::Global).map(str::to_owned)),
                                Some(store.loaded_layer_raw(Scope::Project).map(str::to_owned)),
                            );
                        }
                        WizardAction::RollbackRequested { scope, backup_path } => {
                            let res = restore_config_backup(
                                &mut store,
                                &agent_dir,
                                workspace.as_deref(),
                                scope,
                                &backup_path,
                                &catalog,
                            )
                            .map(|_| {
                                (
                                    store.layer_settings(scope),
                                    format!("Rolled back from backup {}", backup_path.display()),
                                )
                            });
                            wizard.set_rollback_result_with_committed_raws(
                                res,
                                Some(store.loaded_layer_raw(Scope::Global).map(str::to_owned)),
                                Some(store.loaded_layer_raw(Scope::Project).map(str::to_owned)),
                            );
                        }
                    }
                }
                Event::Paste(text) => {
                    if wizard.handle_paste(&text) {
                        dirty = true;
                    }
                }
                Event::Resize(_, _) | Event::FocusGained | Event::FocusLost => {
                    dirty = true;
                }
                _ => {}
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    };

    wizard.cancel_background_tasks();
    drop(terminal);
    drop(term_guard);

    run_result
}

// ---------------------------------------------------------------------------
// Helpers

fn sync_picker_thinking(picker: &mut ModelPickerState) {
    if let Some(item) = picker.items.get(picker.selected) {
        picker.supported_thinking = if item.supported_thinking.is_empty() {
            vec!["off".to_owned()]
        } else {
            item.supported_thinking.clone()
        };
        // Default to highest sensible supported reasoning (high/xhigh/medium/off).
        picker.thinking_idx = ["high", "xhigh", "medium", "low", "max", "off"]
            .iter()
            .find_map(|want| picker.supported_thinking.iter().position(|s| s == want))
            .unwrap_or(0);
    } else {
        picker.supported_thinking = vec!["off".to_owned()];
        picker.thinking_idx = 0;
    }
}

fn format_target_compact(t: &RoleTarget) -> String {
    if !t.is_configured() {
        return "unset".to_owned();
    }
    if t.thinking.trim().is_empty() {
        t.reference()
    } else {
        format!("{} [{}]", t.reference(), t.thinking.to_ascii_uppercase())
    }
}

fn format_target_detailed(catalog: &Catalog, t: &RoleTarget) -> String {
    if !t.is_configured() {
        return "unset — Enter to choose".to_owned();
    }
    let think = if t.thinking.trim().is_empty() {
        "default".to_owned()
    } else {
        t.thinking.to_ascii_uppercase()
    };
    let supported_note = catalog
        .model(&t.provider, &t.model)
        .map(|m| {
            let levels = stream::supported_thinking_levels(&m);
            if !t.thinking.is_empty() && !levels.iter().any(|l| l == &t.thinking) {
                " [unsupported effort!]".to_owned()
            } else {
                String::new()
            }
        })
        .unwrap_or_else(|| " [not in catalog]".to_owned());
    format!("{} [{think}]{supported_note}", t.reference())
}

fn stage_for_issue_path(path: &str) -> WizardStage {
    if path.starts_with("profiles.") {
        WizardStage::EngineeringTeam
    } else if path.starts_with("decision.")
        || path.starts_with("rubric.")
        || path.starts_with("escalation.")
        || path.starts_with("missionScope.")
    {
        WizardStage::AutoModeMission
    } else if path.starts_with("summarizer.")
        || path.starts_with("audit.")
        || path.starts_with("rotation.")
    {
        WizardStage::ContextAndAudits
    } else if path.starts_with("git.") {
        WizardStage::GitAutomation
    } else if path.starts_with("failover.") {
        WizardStage::ProviderFailover
    } else if path.starts_with("budgets.") {
        WizardStage::BudgetsAndLimits
    } else {
        WizardStage::ValidationReview
    }
}

fn bool_badge(v: bool) -> &'static str {
    if v { "● On" } else { "○ Off" }
}

fn tone_color(tone: RowTone) -> Color {
    match tone {
        RowTone::Normal => TEXT,
        RowTone::Good => GREEN,
        RowTone::Warn => AMBER,
        RowTone::Bad => RED,
        RowTone::Accent => ACCENT,
        RowTone::Muted => MUTED,
    }
}

fn cycle_slice<T: Copy + PartialEq>(items: &[T], current: T, dir: isize) -> T {
    let pos = items.iter().position(|x| *x == current).unwrap_or(0);
    items[wrap_idx(pos, items.len(), dir)]
}

fn wrap_idx(pos: usize, len: usize, dir: isize) -> usize {
    if len == 0 {
        return 0;
    }
    let next = (pos as isize + dir).rem_euclid(len as isize);
    next as usize
}

fn pad_or_truncate(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut cols = 0usize;
    for ch in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if cols + w > width {
            break;
        }
        out.push(ch);
        cols += w;
    }
    while cols < width {
        out.push(' ');
        cols += 1;
    }
    out
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn strip_buffer_colors(buf: &mut ratatui::buffer::Buffer) {
    for cell in &mut buf.content {
        if cell.bg == SELECTED_BG {
            cell.modifier.insert(Modifier::REVERSED);
        }
        cell.fg = Color::Reset;
        cell.bg = Color::Reset;
    }
}

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(i64::MAX as u128) as i64)
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;

    use super::*;

    fn test_catalog() -> Arc<Catalog> {
        Arc::new(
            Catalog::with_environment(
                None,
                Arc::new(|k| match k {
                    "OPENROUTER_API_KEY" => Some("sk-or-v1-test-wizard".to_owned()),
                    "ANTHROPIC_API_KEY" => Some("sk-ant-test-wizard".to_owned()),
                    "OPENAI_API_KEY" => Some("sk-proj-test-wizard".to_owned()),
                    "TYPESAFE_API_KEY" => Some("ts-test-wizard".to_owned()),
                    _ => None,
                }),
            )
            .expect("catalog"),
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn wizard_renders_all_ten_stages_cleanly_across_all_five_terminal_sizes() {
        let catalog = test_catalog();
        let temp =
            std::env::temp_dir().join(format!("goshcoder-wiz-sizes-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&temp).unwrap();

        let mut wiz = SetupWizard::new(
            catalog,
            temp.clone(),
            None,
            false,
            AutoSettings::default(),
            WizardOptions {
                advanced: true,
                project_scope: false,
                edit_existing: false,
            },
            false,
            false,
        );

        let sizes = [(80, 24), (100, 30), (120, 40), (160, 50), (200, 60)];
        for stage in WizardStage::ALL {
            wiz.goto_stage(stage);
            for (w, h) in sizes {
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|f| wiz.draw(f, f.area()))
                    .expect("wizard draw must never panic");
                let buf = terminal.backend().buffer();
                let rendered: String = buf.content().iter().map(|c| c.symbol()).collect();
                assert!(
                    rendered.contains("SETUP WIZARD") || rendered.contains("Stage"),
                    "missing wizard header at {w}x{h} stage {:?}",
                    stage
                );
            }
        }
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn wizard_navigation_preset_model_picker_unsaved_guard_and_save() {
        let catalog = test_catalog();
        let temp = std::env::temp_dir().join(format!("goshcoder-wiz-nav-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&temp).unwrap();

        let mut wiz = SetupWizard::new(
            catalog,
            temp.clone(),
            None,
            false,
            AutoSettings::default(),
            WizardOptions::default(),
            false,
            false,
        );
        assert_eq!(wiz.stage, WizardStage::WelcomePreset);
        assert!(!wiz.is_dirty());

        // Forward & backward navigation
        wiz.handle_key(key(KeyCode::Tab));
        assert_eq!(wiz.stage, WizardStage::ProviderDiscovery);
        wiz.handle_key(key(KeyCode::Char('[')));
        assert_eq!(wiz.stage, WizardStage::WelcomePreset);

        // Select Balanced preset (makes draft dirty!)
        wiz.execute_row_action(RowAction::SelectPreset(TeamPresetId::Balanced), 1);
        assert!(wiz.is_dirty());
        assert_eq!(wiz.draft.profiles.len(), 6);

        // Esc triggers unsaved-change protection modal instead of silently closing!
        let act = wiz.handle_key(key(KeyCode::Esc));
        assert!(matches!(act, WizardAction::Continue));
        assert!(matches!(wiz.overlay, WizardOverlay::ConfirmDiscard));
        // Press C to continue editing
        wiz.handle_key(key(KeyCode::Char('c')));
        assert!(matches!(wiz.overlay, WizardOverlay::None));

        // Open searchable model picker in Stage 3 and search for Gemini Neon
        wiz.goto_stage(WizardStage::EngineeringTeam);
        wiz.open_model_picker(ModelPickerTarget {
            profile: Some("sustained".to_owned()),
            role: ModelSearchRole::Executor,
            add_to_failover_fallbacks: false,
        });
        for ch in "gemini neon".chars() {
            wiz.handle_key(key(KeyCode::Char(ch)));
        }
        // Confirm selection
        wiz.handle_key(key(KeyCode::Enter));
        assert!(matches!(wiz.overlay, WizardOverlay::None));
        let exec = &wiz.draft.profiles.get("sustained").unwrap().executor;
        assert!(
            exec.model.to_ascii_lowercase().contains("neon"),
            "expected neon selected, got {}",
            exec.reference()
        );

        // Stage 10 Save emits SaveRequested with non-empty diff
        wiz.goto_stage(WizardStage::SaveAndActivate);
        let save_act = wiz.execute_row_action(RowAction::CommitSave, 1);
        assert!(matches!(save_act, WizardAction::SaveRequested { .. }));

        let _ = fs::remove_dir_all(temp);
    }
}
