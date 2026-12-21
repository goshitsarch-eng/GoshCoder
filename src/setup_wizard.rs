//! The configuration wizard: nine steps over `team.json`.
//!
//! 1. Coder  2. Advisor  3. Engineering Lead  4. Mission authorization
//! 5. Budgets  6. Git permissions  7. Review and audits  8. Fallbacks
//! 9. Review and save.
//!
//! Every step has defaults; the advanced toggle (`a`) exposes the bounds that
//! rarely need changing. The same type runs standalone (`goshcoder setup`)
//! and inside the fullscreen session (`/setup`).

use std::{
    cell::Cell,
    collections::BTreeSet,
    error::Error,
    io::{self, BufWriter, IsTerminal},
    path::PathBuf,
    sync::{Arc, mpsc::Receiver},
    thread::JoinHandle,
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
    agent::CancellationToken,
    catalog::Catalog,
    discovery::{
        BillingFilter, DiscoveryEvent, ModelSearchQuery, ModelSearchRole, ProviderDiscoveryReport,
        SelectableModel, build_static_catalog_report, search_models,
        spawn_provider_discovery_tracked,
    },
    git_auto::{GitRepoSnapshot, inspect_repository},
    mission::{GitMode, Role, ScopePolicy},
    team::{self, RoleModel, Severity, TeamSettings},
};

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
const REASONING_LEVELS: [&str; 6] = ["", "low", "medium", "high", "xhigh", "max"];

/// Which file the wizard edits.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WizardScope {
    #[default]
    Global,
    Project,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WizardOptions {
    pub advanced: bool,
    pub project_scope: bool,
    pub edit_existing: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum WizardStage {
    #[default]
    Coder = 0,
    Advisor = 1,
    Lead = 2,
    Mission = 3,
    Budgets = 4,
    Git = 5,
    Review = 6,
    Fallbacks = 7,
    Save = 8,
}

impl WizardStage {
    pub const ALL: [Self; 9] = [
        Self::Coder,
        Self::Advisor,
        Self::Lead,
        Self::Mission,
        Self::Budgets,
        Self::Git,
        Self::Review,
        Self::Fallbacks,
        Self::Save,
    ];

    pub const fn number(self) -> usize {
        self as usize + 1
    }

    pub const fn short_title(self) -> &'static str {
        match self {
            Self::Coder => "Coder",
            Self::Advisor => "Advisor",
            Self::Lead => "Engineering Lead",
            Self::Mission => "Mission authorization",
            Self::Budgets => "Budgets",
            Self::Git => "Git permissions",
            Self::Review => "Review and audits",
            Self::Fallbacks => "Fallback models",
            Self::Save => "Review and save",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Coder => {
                "The model that does the engineering work: edits, builds, tests, documents."
            }
            Self::Advisor => {
                "An independent model that reviews completed work and audits the workspace. It must differ from the Coder."
            }
            Self::Lead => {
                "The senior technical authority that settles disputes and directs recovery. It must differ from the Coder."
            }
            Self::Mission => {
                "What the team may do on its own: scope policy, roadmap files, exclusions and workspace boundaries."
            }
            Self::Budgets => {
                "Spending the project owner authorizes. The Engineering Lead cannot raise these."
            }
            Self::Git => {
                "Whether the team commits verified work locally and whether it may publish to an authorized remote."
            }
            Self::Review => {
                "How often the Advisor reviews and audits, and how mandatory verification is produced."
            }
            Self::Fallbacks => {
                "Authorized replacements for a role whose model becomes unavailable. They never add a role."
            }
            Self::Save => "Check the configuration and write team.json.",
        }
    }

    fn next(self) -> Self {
        let idx = (self as usize + 1).min(Self::ALL.len() - 1);
        Self::ALL[idx]
    }

    fn prev(self) -> Self {
        let idx = (self as usize).saturating_sub(1);
        Self::ALL[idx]
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum WizardAction {
    Continue,
    Close,
    SaveRequested {
        scope: WizardScope,
        settings: Box<TeamSettings>,
    },
}

// ---------------------------------------------------------------------------
// Rows and overlays

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RowTone {
    Normal,
    Good,
    Warn,
    Bad,
    Accent,
    Muted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LimitField {
    CoderTurns,
    IdleTurns,
    VerificationFailures,
    RecoveryAttempts,
    DispatchRetries,
    Backoff,
}

impl LimitField {
    const fn label(self) -> &'static str {
        match self {
            Self::CoderTurns => "Coder turns per assignment before the Lead is asked",
            Self::IdleTurns => "Idle Coder turns before the Lead is asked",
            Self::VerificationFailures => "Verification failures before the Lead is asked",
            Self::RecoveryAttempts => "Identical recovery attempts before the Lead is asked",
            Self::DispatchRetries => "Retries of one dispatch after a transient failure",
            Self::Backoff => "First retry backoff (seconds)",
        }
    }
}

#[derive(Clone, Debug)]
enum RowAction {
    None,
    PickModel { role: Role, fallback: bool },
    CycleReasoning(Role),
    ToggleMetered(Role),
    EditText(TextTarget),
    RemoveFallback { role: Role, index: usize },
    ClearFallbacks(Role),
    RescanProviders,
    CycleScopePolicy,
    RemoveExclusion(usize),
    CycleGitMode,
    ToggleSecretScanning,
    ToggleReviewEach,
    ToggleVerifyLead,
    ToggleVerificationRequired,
    ToggleScope,
    Jump(WizardStage),
    Save,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TextTarget {
    RoleCalls(Role),
    RoleSpend(Role),
    RotateAt(Role),
    Timeout(Role),
    RoadmapPaths,
    Exclusion,
    Boundaries,
    BudgetUsd,
    RevisionRounds,
    AuditEvery,
    AuditHours,
    VerificationCommands,
    VerificationTimeout,
    Limit(LimitField),
}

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

    fn badge(mut self, badge: impl Into<String>) -> Self {
        self.badge = Some(badge.into());
        self
    }

    fn is_selectable(&self) -> bool {
        self.section.is_none()
    }
}

#[derive(Clone, Debug)]
struct PickerState {
    role: Role,
    fallback: bool,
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
struct TextEditState {
    title: String,
    prompt: String,
    buffer: String,
    target: TextTarget,
    error: Option<String>,
}

#[derive(Clone, Debug)]
enum Overlay {
    None,
    Help,
    ConfirmDiscard,
    Picker(Box<PickerState>),
    TextEdit(TextEditState),
}

// ---------------------------------------------------------------------------
// The wizard

pub struct SetupWizard {
    pub stage: WizardStage,
    pub advanced: bool,
    pub scope: WizardScope,
    pub project_trusted: bool,
    pub workspace: Option<PathBuf>,
    pub agent_dir: PathBuf,
    pub catalog: Arc<Catalog>,
    pub original: TeamSettings,
    pub draft: TeamSettings,
    repo_snapshot: Option<GitRepoSnapshot>,
    discovery_rx: Option<Receiver<DiscoveryEvent>>,
    discovery_cancel: CancellationToken,
    discovery_worker: Option<JoinHandle<()>>,
    pub discovery_in_progress: bool,
    discovery_progress: Option<(usize, usize, String)>,
    discovery_report: Option<ProviderDiscoveryReport>,
    static_report: Option<ProviderDiscoveryReport>,
    selected_row: usize,
    first_visible: Cell<usize>,
    visited: BTreeSet<WizardStage>,
    overlay: Overlay,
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
            .finish()
    }
}

impl Drop for SetupWizard {
    fn drop(&mut self) {
        self.cancel_background_tasks();
        if let Some(handle) = self.discovery_worker.take() {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                crate::process::park_retiring_worker(handle);
            }
        }
    }
}

impl SetupWizard {
    pub fn new(
        catalog: Arc<Catalog>,
        agent_dir: PathBuf,
        workspace: Option<PathBuf>,
        project_trusted: bool,
        existing: TeamSettings,
        options: WizardOptions,
    ) -> Self {
        let scope = if options.project_scope && workspace.is_some() && project_trusted {
            WizardScope::Project
        } else {
            WizardScope::Global
        };
        let repo_snapshot = workspace
            .as_deref()
            .map(|ws| inspect_repository(ws, 10))
            .filter(|snap| snap.is_git_repo);
        let mut wizard = Self {
            stage: if options.edit_existing && existing.is_complete() {
                WizardStage::Save
            } else {
                WizardStage::Coder
            },
            advanced: options.advanced,
            scope,
            project_trusted,
            workspace,
            agent_dir,
            catalog,
            original: existing.clone(),
            draft: existing,
            repo_snapshot,
            discovery_rx: None,
            discovery_cancel: CancellationToken::new(),
            discovery_worker: None,
            discovery_in_progress: false,
            discovery_progress: None,
            discovery_report: None,
            static_report: None,
            selected_row: 0,
            first_visible: Cell::new(0),
            visited: BTreeSet::new(),
            overlay: Overlay::None,
            status_notice: None,
            saved_summary: None,
            spinner_tick: 0,
        };
        wizard.visited.insert(wizard.stage);
        wizard.start_discovery();
        wizard.clamp_selected_row();
        wizard
    }

    pub fn is_dirty(&self) -> bool {
        self.draft != self.original
    }

    /// The engine reads role limits from the budget; one removed here must
    /// not go on being enforced from there.
    fn mirror_limits(&mut self, role: Role) {
        let limits = self.draft.role(role).primary.limits.clone();
        if limits.max_calls.is_none() && limits.max_spend_usd.is_none() {
            self.draft.budget.roles.remove(&role);
        } else {
            self.draft.budget.roles.insert(role, limits);
        }
    }

    /// Turns to the other team.json. Each file is edited as itself: what was
    /// loaded from one is never saved over the other.
    fn switch_scope(&mut self) {
        if self.is_dirty() {
            self.status_notice = Some((
                RowTone::Warn,
                "Save or discard the changes to this file first; the other team.json is edited separately."
                    .to_owned(),
            ));
            return;
        }
        let scope = match self.scope {
            WizardScope::Global => WizardScope::Project,
            WizardScope::Project => WizardScope::Global,
        };
        let project = self
            .workspace
            .as_deref()
            .filter(|_| scope == WizardScope::Project);
        match team::load_for_editing(&self.agent_dir, project) {
            Ok(settings) => {
                self.scope = scope;
                self.original = settings.clone();
                self.draft = settings;
            }
            Err(error) => {
                self.status_notice = Some((RowTone::Bad, error.to_string()));
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.discovery_in_progress
    }

    pub fn start_discovery(&mut self) {
        self.discovery_cancel.cancel();
        if let Some(prev) = self.discovery_worker.take() {
            if prev.is_finished() {
                let _ = prev.join();
            } else {
                crate::process::park_retiring_worker(prev);
            }
        }
        self.discovery_cancel = CancellationToken::new();
        let (rx, handle) = spawn_provider_discovery_tracked(
            Arc::clone(&self.catalog),
            self.workspace.clone(),
            true,
            self.discovery_cancel.clone(),
        );
        self.discovery_rx = Some(rx);
        self.discovery_worker = Some(handle);
        self.discovery_in_progress = true;
        self.discovery_progress = None;
    }

    pub fn cancel_background_tasks(&mut self) {
        self.discovery_cancel.cancel();
        self.discovery_in_progress = false;
    }

    pub fn poll_background(&mut self) -> bool {
        let mut changed = false;
        if self.is_busy() {
            self.spinner_tick = self.spinner_tick.wrapping_add(1);
            changed = true;
        }
        let mut finished = false;
        if let Some(rx) = &self.discovery_rx {
            while let Ok(event) = rx.try_recv() {
                changed = true;
                match event {
                    DiscoveryEvent::Progress {
                        completed,
                        total,
                        provider_id,
                    } => self.discovery_progress = Some((completed, total, provider_id)),
                    DiscoveryEvent::ProviderUpdated(card) => {
                        let report = self.discovery_report.get_or_insert_with(Default::default);
                        match report.provider_mut(&card.provider_id) {
                            Some(existing) => *existing = *card,
                            None => report.providers.push(*card),
                        }
                    }
                    DiscoveryEvent::Finished(report) => {
                        self.discovery_report = Some(report);
                        finished = true;
                    }
                }
            }
        }
        if finished {
            self.discovery_in_progress = false;
            self.discovery_rx = None;
            if let Overlay::Picker(_) = &self.overlay {
                let mut picker = match std::mem::replace(&mut self.overlay, Overlay::None) {
                    Overlay::Picker(p) => p,
                    _ => unreachable!(),
                };
                self.refresh_picker(&mut picker);
                self.overlay = Overlay::Picker(picker);
            }
        }
        changed
    }

    pub fn set_save_result(&mut self, result: Result<String, String>) {
        match result {
            Ok(summary) => {
                self.original = self.draft.clone();
                self.saved_summary = Some(summary.clone());
                self.status_notice = Some((RowTone::Good, summary));
            }
            Err(error) => {
                self.status_notice = Some((RowTone::Bad, format!("Save failed: {error}")));
            }
        }
    }

    pub fn goto_stage(&mut self, stage: WizardStage) {
        self.stage = stage;
        self.visited.insert(stage);
        self.selected_row = 0;
        self.first_visible.set(0);
        self.clamp_selected_row();
    }

    fn request_close(&mut self) -> WizardAction {
        if self.is_dirty() {
            self.overlay = Overlay::ConfirmDiscard;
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
        let current = selectable
            .iter()
            .position(|&i| i == self.selected_row)
            .unwrap_or(0);
        let next = (current as isize + delta).clamp(0, selectable.len() as isize - 1) as usize;
        self.selected_row = selectable[next];
    }

    // -----------------------------------------------------------------------
    // Keys

    pub fn handle_key(&mut self, key: KeyEvent) -> WizardAction {
        if key.kind == KeyEventKind::Release {
            return WizardAction::Continue;
        }
        match &self.overlay {
            Overlay::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc
                        | KeyCode::Enter
                        | KeyCode::Char('?')
                        | KeyCode::Char('q')
                        | KeyCode::F(1)
                ) {
                    self.overlay = Overlay::None;
                }
                return WizardAction::Continue;
            }
            Overlay::ConfirmDiscard => {
                match key.code {
                    KeyCode::Char('d' | 'D' | 'y' | 'Y') => {
                        self.cancel_background_tasks();
                        self.overlay = Overlay::None;
                        return WizardAction::Close;
                    }
                    KeyCode::Char('s' | 'S') => {
                        self.overlay = Overlay::None;
                        self.goto_stage(WizardStage::Save);
                    }
                    KeyCode::Esc | KeyCode::Char('c' | 'C' | 'n' | 'N') => {
                        self.overlay = Overlay::None;
                    }
                    _ => {}
                }
                return WizardAction::Continue;
            }
            Overlay::Picker(_) => {
                self.handle_picker_key(key);
                return WizardAction::Continue;
            }
            Overlay::TextEdit(_) => {
                self.handle_text_edit_key(key);
                return WizardAction::Continue;
            }
            Overlay::None => {}
        }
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
                self.request_close()
            }
            KeyCode::Char('q') => self.request_close(),
            KeyCode::Char('?') | KeyCode::F(1) => {
                self.overlay = Overlay::Help;
                WizardAction::Continue
            }
            KeyCode::Char('a') => {
                self.advanced = !self.advanced;
                self.status_notice = Some((
                    RowTone::Accent,
                    format!(
                        "{} settings shown.",
                        if self.advanced { "Advanced" } else { "Basic" }
                    ),
                ));
                self.clamp_selected_row();
                WizardAction::Continue
            }
            KeyCode::Char(']') | KeyCode::Tab => {
                self.goto_stage(self.stage.next());
                WizardAction::Continue
            }
            KeyCode::Char('[') | KeyCode::BackTab => {
                self.goto_stage(self.stage.prev());
                WizardAction::Continue
            }
            KeyCode::Char(d @ '1'..='9') if key.modifiers.contains(KeyModifiers::ALT) => {
                if let Some(&stage) = WizardStage::ALL.get((d as u8 - b'1') as usize) {
                    self.goto_stage(stage);
                }
                WizardAction::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                WizardAction::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                WizardAction::Continue
            }
            KeyCode::PageUp => {
                self.move_selection(-8);
                WizardAction::Continue
            }
            KeyCode::PageDown => {
                self.move_selection(8);
                WizardAction::Continue
            }
            KeyCode::Home => {
                self.selected_row = 0;
                self.clamp_selected_row();
                WizardAction::Continue
            }
            KeyCode::End => {
                let rows = self.build_stage_rows();
                if let Some(pos) = rows.iter().rposition(StageRow::is_selectable) {
                    self.selected_row = pos;
                }
                WizardAction::Continue
            }
            KeyCode::Left | KeyCode::Char('h') => {
                let rows = self.build_stage_rows();
                if let Some(row) = rows.get(self.selected_row).filter(|r| r.adjustable) {
                    return self.execute(row.action.clone(), -1);
                }
                self.goto_stage(self.stage.prev());
                WizardAction::Continue
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let rows = self.build_stage_rows();
                if let Some(row) = rows.get(self.selected_row).filter(|r| r.adjustable) {
                    return self.execute(row.action.clone(), 1);
                }
                self.goto_stage(self.stage.next());
                WizardAction::Continue
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let rows = self.build_stage_rows();
                match rows.get(self.selected_row) {
                    Some(row) => self.execute(row.action.clone(), 1),
                    None => WizardAction::Continue,
                }
            }
            KeyCode::Char('r') => {
                self.start_discovery();
                WizardAction::Continue
            }
            _ => WizardAction::Continue,
        }
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        let cleaned: String = text
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
            .collect();
        if cleaned.is_empty() {
            return true;
        }
        match &mut self.overlay {
            Overlay::TextEdit(edit) => {
                edit.buffer.push_str(&cleaned);
                edit.error = None;
            }
            Overlay::Picker(_) => {
                let mut picker = match std::mem::replace(&mut self.overlay, Overlay::None) {
                    Overlay::Picker(p) => p,
                    _ => return true,
                };
                picker.query.push_str(&cleaned);
                self.refresh_picker(&mut picker);
                self.overlay = Overlay::Picker(picker);
            }
            _ => {}
        }
        true
    }

    fn execute(&mut self, action: RowAction, direction: isize) -> WizardAction {
        match action {
            RowAction::None => {}
            RowAction::PickModel { role, fallback } => self.open_picker(role, fallback),
            RowAction::CycleReasoning(role) => {
                let model = &mut self.draft.role_mut(role).primary;
                let current = REASONING_LEVELS
                    .iter()
                    .position(|l| *l == model.reasoning)
                    .unwrap_or(0);
                let next = (current as isize + direction)
                    .rem_euclid(REASONING_LEVELS.len() as isize)
                    as usize;
                model.reasoning = REASONING_LEVELS[next].to_owned();
            }
            RowAction::ToggleMetered(role) => {
                let model = &mut self.draft.role_mut(role).primary;
                model.metered_allowed = !model.metered_allowed;
            }
            RowAction::EditText(target) => self.open_text_edit(target),
            RowAction::RemoveFallback { role, index } => {
                let config = self.draft.role_mut(role);
                if index < config.fallbacks.len() {
                    config.fallbacks.remove(index);
                }
                self.clamp_selected_row();
            }
            RowAction::ClearFallbacks(role) => {
                self.draft.role_mut(role).fallbacks.clear();
                self.clamp_selected_row();
            }
            RowAction::RescanProviders => self.start_discovery(),
            RowAction::CycleScopePolicy => {
                let current = ScopePolicy::ALL
                    .iter()
                    .position(|p| *p == self.draft.authorization.scope_policy)
                    .unwrap_or(0);
                let next = (current as isize + direction)
                    .rem_euclid(ScopePolicy::ALL.len() as isize)
                    as usize;
                self.draft.authorization.scope_policy = ScopePolicy::ALL[next];
            }
            RowAction::RemoveExclusion(index) => {
                if index < self.draft.authorization.exclusions.len() {
                    self.draft.authorization.exclusions.remove(index);
                }
                self.clamp_selected_row();
            }
            RowAction::CycleGitMode => {
                let modes = [
                    GitMode::Manual,
                    GitMode::LocalCheckpoints,
                    GitMode::VerifiedPublish,
                ];
                let current = modes
                    .iter()
                    .position(|m| *m == self.draft.git.mode)
                    .unwrap_or(0);
                let next = (current as isize + direction).rem_euclid(modes.len() as isize) as usize;
                self.draft.git.mode = modes[next];
            }
            RowAction::ToggleSecretScanning => {
                self.draft.git.secret_scanning = !self.draft.git.secret_scanning;
            }
            RowAction::ToggleReviewEach => {
                self.draft.review.review_each_assignment =
                    !self.draft.review.review_each_assignment;
            }
            RowAction::ToggleVerifyLead => {
                self.draft.review.verify_lead_decisions = !self.draft.review.verify_lead_decisions;
            }
            RowAction::ToggleVerificationRequired => {
                self.draft.verification.required = !self.draft.verification.required;
            }
            RowAction::ToggleScope => {
                if self.workspace.is_some() && self.project_trusted {
                    self.switch_scope();
                } else {
                    self.status_notice = Some((
                        RowTone::Warn,
                        "A project team.json needs a trusted workspace (goshcoder trust)."
                            .to_owned(),
                    ));
                }
            }
            RowAction::Jump(stage) => self.goto_stage(stage),
            RowAction::Save => {
                let errors: Vec<String> = team::validate(&self.draft, Some(&self.catalog))
                    .into_iter()
                    .filter(|i| i.severity == Severity::Error)
                    .map(|i| format!("{}: {}", i.path, i.message))
                    .collect();
                if !errors.is_empty() {
                    self.status_notice = Some((RowTone::Bad, errors.join("; ")));
                    return WizardAction::Continue;
                }
                return WizardAction::SaveRequested {
                    scope: self.scope,
                    settings: Box::new(self.draft.clone().sanitized()),
                };
            }
        }
        WizardAction::Continue
    }

    // -----------------------------------------------------------------------
    // Model picker

    fn search_role(role: Role) -> ModelSearchRole {
        match role {
            Role::Coder => ModelSearchRole::Executor,
            Role::Advisor => ModelSearchRole::Advisor,
            Role::Lead => ModelSearchRole::Arbitrator,
        }
    }

    fn open_picker(&mut self, role: Role, fallback: bool) {
        if self.discovery_report.is_none() && self.static_report.is_none() {
            self.static_report = Some(build_static_catalog_report(&self.catalog));
        }
        let mut provider_filters: Vec<Option<String>> = vec![None];
        if let Some(report) = self
            .discovery_report
            .as_ref()
            .or(self.static_report.as_ref())
        {
            for provider in &report.providers {
                if !provider.available_models.is_empty() {
                    provider_filters.push(Some(provider.provider_id.clone()));
                }
            }
        }
        let mut picker = PickerState {
            role,
            fallback,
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
        self.refresh_picker(&mut picker);
        self.overlay = Overlay::Picker(Box::new(picker));
    }

    fn refresh_picker(&self, picker: &mut PickerState) {
        let provider_filter = picker
            .provider_filters
            .get(picker.provider_filter_idx)
            .cloned()
            .flatten();
        let exclude_same_as = match picker.role {
            Role::Coder => None,
            Role::Advisor | Role::Lead => {
                let coder = &self.draft.coder.primary;
                coder.is_configured().then(|| coder.reference())
            }
        };
        picker.items = search_models(
            &self.catalog,
            self.discovery_report
                .as_ref()
                .or(self.static_report.as_ref()),
            &ModelSearchQuery {
                text: picker.query.clone(),
                provider_filter,
                billing_filter: picker.billing_filter,
                role: Some(Self::search_role(picker.role)),
                ready_only: false,
                exclude_same_as,
            },
        );
        if picker.selected >= picker.items.len() {
            picker.selected = 0;
        }
        picker.first_visible.set(0);
        sync_picker_thinking(picker);
    }

    fn handle_picker_key(&mut self, key: KeyEvent) {
        let Overlay::Picker(mut picker) = std::mem::replace(&mut self.overlay, Overlay::None)
        else {
            return;
        };
        let mut close = false;
        let mut chosen: Option<RoleModel> = None;
        match key.code {
            KeyCode::Esc => close = true,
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
                picker.provider_filter_idx =
                    wrap_idx(picker.provider_filter_idx, picker.provider_filters.len(), 1);
                self.refresh_picker(&mut picker);
            }
            KeyCode::BackTab => {
                picker.provider_filter_idx = wrap_idx(
                    picker.provider_filter_idx,
                    picker.provider_filters.len(),
                    -1,
                );
                self.refresh_picker(&mut picker);
            }
            KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.billing_filter = picker.billing_filter.next();
                self.refresh_picker(&mut picker);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.query.clear();
                self.refresh_picker(&mut picker);
            }
            KeyCode::Backspace => {
                picker.query.pop();
                self.refresh_picker(&mut picker);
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
                        let mut model = RoleModel {
                            provider: item.provider.clone(),
                            model: item.model_id.clone(),
                            reasoning: if thinking == "off" {
                                String::new()
                            } else {
                                thinking
                            },
                            ..RoleModel::default()
                        };
                        // Before discovery has finished the list does not say
                        // how a model is paid for; the credential does.
                        model.metered_allowed = !crate::agents::is_agent_provider(&item.provider)
                            && match item.billing_kind {
                                Some(kind) => matches!(
                                    kind,
                                    crate::advisor::BillingKind::ApiUsage
                                        | crate::advisor::BillingKind::Gateway
                                        | crate::advisor::BillingKind::CloudAccount
                                ),
                                None => crate::mission_runtime::billing_of(&self.catalog, &model)
                                    .is_some_and(|billing| {
                                        crate::mission_runtime::is_metered(&billing)
                                    }),
                            };
                        chosen = Some(model);
                        close = true;
                    }
                }
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.query.push(ch);
                picker.error_banner = None;
                self.refresh_picker(&mut picker);
            }
            _ => {}
        }
        if let Some(model) = chosen {
            let reference = model.reference();
            let config = self.draft.role_mut(picker.role);
            if picker.fallback {
                if !config.fallbacks.iter().any(|f| f.same_model_as(&model))
                    && !config.primary.same_model_as(&model)
                {
                    config.fallbacks.push(model);
                }
                self.status_notice = Some((
                    RowTone::Good,
                    format!("Added {} fallback {reference}.", picker.role.title()),
                ));
            } else {
                // Keep the limits the human already set for this seat.
                let limits = config.primary.limits.clone();
                let mut model = model;
                model.limits = limits;
                config.primary = model;
                self.status_notice = Some((
                    RowTone::Good,
                    format!("{} set to {reference}.", picker.role.title()),
                ));
            }
        }
        if !close {
            self.overlay = Overlay::Picker(picker);
        }
    }

    // -----------------------------------------------------------------------
    // Text edits

    fn open_text_edit(&mut self, target: TextTarget) {
        let (title, prompt, buffer) = match target {
            TextTarget::RoleCalls(role) => (
                format!("{} call limit", role.title()),
                "Maximum calls for this role in a mission (empty for none).".to_owned(),
                self.draft.role(role).primary.limits.max_calls.map(|v| v.to_string()).unwrap_or_default(),
            ),
            TextTarget::RoleSpend(role) => (
                format!("{} spend limit", role.title()),
                "Maximum metered spend for this role, in US dollars (empty for none).".to_owned(),
                self.draft.role(role).primary.limits.max_spend_usd.map(|v| format!("{v:.2}")).unwrap_or_default(),
            ),
            TextTarget::RotateAt(role) => (
                format!("{} context rotation", role.title()),
                "Start a fresh session when the context is this full, in percent (30-95; empty for the provider default).".to_owned(),
                self.draft.role(role).primary.rotate_at_context_percent.map(|v| v.to_string()).unwrap_or_default(),
            ),
            TextTarget::Timeout(role) => (
                format!("{} request timeout", role.title()),
                "Seconds one review or decision may take (10-3600; empty for the default 900).".to_owned(),
                self.draft.role(role).primary.timeout_seconds.map(|v| v.to_string()).unwrap_or_default(),
            ),
            TextTarget::RoadmapPaths => (
                "Roadmap files".to_owned(),
                "Comma-separated paths, relative to the workspace, that hold the authorized roadmap.".to_owned(),
                self.draft.authorization.roadmap_paths.join(", "),
            ),
            TextTarget::Exclusion => (
                "Add an exclusion".to_owned(),
                "Something the team must never do without your explicit approval, in your own words.".to_owned(),
                String::new(),
            ),
            TextTarget::Boundaries => (
                "Workspace boundaries".to_owned(),
                "Comma-separated directories the team may change (empty for the whole workspace).".to_owned(),
                self.draft.authorization.workspace_boundaries.join(", "),
            ),
            TextTarget::BudgetUsd => (
                "Metered spending limit".to_owned(),
                "Total metered spend the mission may incur, in US dollars (empty for no limit).".to_owned(),
                self.draft.budget.max_spend_usd.map(|v| format!("{v:.2}")).unwrap_or_default(),
            ),
            TextTarget::RevisionRounds => (
                "Revision rounds".to_owned(),
                "Advisor revise rounds before a disagreement goes to the Engineering Lead (1-10).".to_owned(),
                self.draft.review.max_revision_rounds.to_string(),
            ),
            TextTarget::AuditEvery => (
                "Audit cadence (assignments)".to_owned(),
                "Independent audit after this many completed assignments (0 disables).".to_owned(),
                self.draft.review.audit_every_assignments.to_string(),
            ),
            TextTarget::AuditHours => (
                "Audit cadence (hours)".to_owned(),
                "Independent audit when this many hours have passed since the last one (0 disables).".to_owned(),
                self.draft.review.audit_every_hours.to_string(),
            ),
            TextTarget::VerificationCommands => (
                "Verification commands".to_owned(),
                "Commands GoshCoder runs itself after every completion claim, separated by ` && ` (plain commands, no pipes).".to_owned(),
                self.draft.verification.commands.join(" && "),
            ),
            TextTarget::VerificationTimeout => (
                "Verification timeout".to_owned(),
                "Seconds a managed verification command may run (30-86400).".to_owned(),
                self.draft.verification.timeout_seconds.to_string(),
            ),
            TextTarget::Limit(field) => (
                field.label().to_owned(),
                "A whole number.".to_owned(),
                match field {
                    LimitField::CoderTurns => self.draft.limits.max_coder_turns_per_assignment.to_string(),
                    LimitField::IdleTurns => self.draft.limits.max_idle_turns.to_string(),
                    LimitField::VerificationFailures => self.draft.limits.max_verification_failures.to_string(),
                    LimitField::RecoveryAttempts => self.draft.limits.max_identical_recovery_attempts.to_string(),
                    LimitField::DispatchRetries => self.draft.limits.max_dispatch_retries.to_string(),
                    LimitField::Backoff => self.draft.limits.retry_backoff_seconds.to_string(),
                },
            ),
        };
        self.overlay = Overlay::TextEdit(TextEditState {
            title,
            prompt,
            buffer,
            target,
            error: None,
        });
    }

    fn handle_text_edit_key(&mut self, key: KeyEvent) {
        let Overlay::TextEdit(mut edit) = std::mem::replace(&mut self.overlay, Overlay::None)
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
            KeyCode::Enter => match self.apply_text_edit(edit.target, &edit.buffer) {
                Ok(()) => close = true,
                Err(error) => edit.error = Some(error),
            },
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                edit.buffer.push(ch);
                edit.error = None;
            }
            _ => {}
        }
        if !close {
            self.overlay = Overlay::TextEdit(edit);
        }
    }

    fn apply_text_edit(&mut self, target: TextTarget, raw: &str) -> Result<(), String> {
        let trimmed = raw.trim();
        let optional_u64 = |text: &str| -> Result<Option<u64>, String> {
            if text.is_empty() {
                Ok(None)
            } else {
                text.parse::<u64>()
                    .map(Some)
                    .map_err(|_| format!("`{text}` is not a whole number"))
            }
        };
        let optional_f64 = |text: &str| -> Result<Option<f64>, String> {
            if text.is_empty() {
                Ok(None)
            } else {
                text.trim_start_matches('$')
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(Some)
                    .ok_or_else(|| format!("`{text}` is not a non-negative amount"))
            }
        };
        let required_u32 = |text: &str, min: u32, max: u32| -> Result<u32, String> {
            let value: u32 = text
                .parse()
                .map_err(|_| format!("`{text}` is not a whole number"))?;
            if value < min || value > max {
                return Err(format!("must be between {min} and {max}"));
            }
            Ok(value)
        };
        let list = |text: &str| -> Vec<String> {
            text.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };
        match target {
            TextTarget::RoleCalls(role) => {
                self.draft.role_mut(role).primary.limits.max_calls = optional_u64(trimmed)?;
                self.mirror_limits(role);
            }
            TextTarget::RoleSpend(role) => {
                self.draft.role_mut(role).primary.limits.max_spend_usd = optional_f64(trimmed)?;
                self.mirror_limits(role);
            }
            TextTarget::RotateAt(role) => {
                self.draft.role_mut(role).primary.rotate_at_context_percent =
                    match optional_u64(trimmed)? {
                        None => None,
                        Some(v) if (30..=95).contains(&v) => Some(v as u8),
                        Some(_) => return Err("must be between 30 and 95".into()),
                    }
            }
            TextTarget::Timeout(role) => {
                self.draft.role_mut(role).primary.timeout_seconds = match optional_u64(trimmed)? {
                    None => None,
                    Some(v) if (10..=3600).contains(&v) => Some(v as u32),
                    Some(_) => return Err("must be between 10 and 3600".into()),
                }
            }
            TextTarget::RoadmapPaths => self.draft.authorization.roadmap_paths = list(trimmed),
            TextTarget::Exclusion => {
                if trimmed.is_empty() {
                    return Err("an exclusion cannot be empty".into());
                }
                self.draft.authorization.exclusions.push(trimmed.to_owned());
            }
            TextTarget::Boundaries => self.draft.authorization.workspace_boundaries = list(trimmed),
            TextTarget::BudgetUsd => self.draft.budget.max_spend_usd = optional_f64(trimmed)?,
            TextTarget::RevisionRounds => {
                self.draft.review.max_revision_rounds = required_u32(trimmed, 1, 10)?
            }
            TextTarget::AuditEvery => {
                self.draft.review.audit_every_assignments = required_u32(trimmed, 0, 1_000)?
            }
            TextTarget::AuditHours => {
                self.draft.review.audit_every_hours = required_u32(trimmed, 0, 24 * 30)?
            }
            TextTarget::VerificationCommands => {
                let commands: Vec<String> = trimmed
                    .split("&&")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if let Some(bad) = commands
                    .iter()
                    .find(|c| c.contains(['|', ';', '>', '<', '`', '$']))
                {
                    return Err(format!(
                        "`{bad}` has shell operators; monitored commands must be plain"
                    ));
                }
                self.draft.verification.commands = commands;
            }
            TextTarget::VerificationTimeout => {
                self.draft.verification.timeout_seconds =
                    u64::from(required_u32(trimmed, 30, 86_400)?);
            }
            TextTarget::Limit(field) => {
                let limits = &mut self.draft.limits;
                match field {
                    LimitField::CoderTurns => {
                        limits.max_coder_turns_per_assignment = required_u32(trimmed, 2, 1_000)?
                    }
                    LimitField::IdleTurns => limits.max_idle_turns = required_u32(trimmed, 1, 20)?,
                    LimitField::VerificationFailures => {
                        limits.max_verification_failures = required_u32(trimmed, 1, 20)?
                    }
                    LimitField::RecoveryAttempts => {
                        limits.max_identical_recovery_attempts = required_u32(trimmed, 1, 10)?
                    }
                    LimitField::DispatchRetries => {
                        limits.max_dispatch_retries = required_u32(trimmed, 0, 10)?
                    }
                    LimitField::Backoff => {
                        limits.retry_backoff_seconds = u64::from(required_u32(trimmed, 1, 600)?)
                    }
                }
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Rows

    fn build_stage_rows(&self) -> Vec<StageRow> {
        match self.stage {
            WizardStage::Coder => self.rows_role(Role::Coder),
            WizardStage::Advisor => self.rows_role(Role::Advisor),
            WizardStage::Lead => self.rows_role(Role::Lead),
            WizardStage::Mission => self.rows_mission(),
            WizardStage::Budgets => self.rows_budgets(),
            WizardStage::Git => self.rows_git(),
            WizardStage::Review => self.rows_review(),
            WizardStage::Fallbacks => self.rows_fallbacks(),
            WizardStage::Save => self.rows_save(),
        }
    }

    fn rows_role(&self, role: Role) -> Vec<StageRow> {
        let config = self.draft.role(role);
        let model = &config.primary;
        let mut rows = vec![StageRow::section(format!("{} model", role.title()))];
        let (value, tone) = if model.is_configured() {
            (model.reference(), RowTone::Good)
        } else {
            ("not set — press Enter to choose".to_owned(), RowTone::Warn)
        };
        rows.push(StageRow::item(
            "Model",
            value,
            "Opens the searchable model picker over your installed coding agents and configured providers.",
            tone,
            false,
            RowAction::PickModel { role, fallback: false },
        ));
        rows.push(StageRow::item(
            "Reasoning effort",
            if model.reasoning.is_empty() { "provider default".to_owned() } else { model.reasoning.clone() },
            "Reasoning level in the provider's vocabulary; each model clamps it to what it supports.",
            RowTone::Normal,
            true,
            RowAction::CycleReasoning(role),
        ));
        rows.push(StageRow::item(
            "Metered API charges allowed",
            if model.metered_allowed { "yes" } else { "no" },
            "Subscription and coding-agent logins are never metered. Allow this only for API keys you accept charges on.",
            if model.metered_allowed { RowTone::Warn } else { RowTone::Good },
            false,
            RowAction::ToggleMetered(role),
        ));
        if role != Role::Coder
            && self.draft.coder.primary.is_configured()
            && model.same_model_as(&self.draft.coder.primary)
        {
            rows.push(StageRow::item(
                "Independence",
                "same model as the Coder",
                "The Advisor and the Engineering Lead must be different models from the Coder.",
                RowTone::Bad,
                false,
                RowAction::None,
            ));
        }
        if self.advanced {
            rows.push(StageRow::section("Limits"));
            rows.push(StageRow::item(
                "Max calls in a mission",
                model
                    .limits
                    .max_calls
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "none".to_owned()),
                "Reaching it pauses the mission safely for you.",
                RowTone::Normal,
                false,
                RowAction::EditText(TextTarget::RoleCalls(role)),
            ));
            rows.push(StageRow::item(
                "Max metered spend",
                model
                    .limits
                    .max_spend_usd
                    .map(|v| format!("${v:.2}"))
                    .unwrap_or_else(|| "none".to_owned()),
                "Per-role spending limit in US dollars.",
                RowTone::Normal,
                false,
                RowAction::EditText(TextTarget::RoleSpend(role)),
            ));
            if role == Role::Coder {
                rows.push(StageRow::item(
                    "Fresh session at context %",
                    model.rotate_at_context_percent.map(|v| format!("{v}%")).unwrap_or_else(|| "provider default".to_owned()),
                    "Rotate to a fresh session with a handover built from the mission record when the context is this full.",
                    RowTone::Normal,
                    false,
                    RowAction::EditText(TextTarget::RotateAt(role)),
                ));
            } else {
                rows.push(StageRow::item(
                    "Request timeout (s)",
                    model
                        .timeout_seconds
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "900".to_owned()),
                    "How long one review or decision may take.",
                    RowTone::Normal,
                    false,
                    RowAction::EditText(TextTarget::Timeout(role)),
                ));
            }
        }
        rows.push(StageRow::section("Host providers"));
        rows.push(self.discovery_row());
        if let Some(report) = &self.discovery_report {
            let mut ready: Vec<&str> = report.ready_providers().map(|p| p.name.as_str()).collect();
            ready.sort_unstable();
            rows.push(StageRow::item(
                "Ready",
                if ready.is_empty() {
                    "none yet".to_owned()
                } else {
                    ready.join(", ")
                },
                "Providers with credentials or an installed, signed-in coding agent.",
                if ready.is_empty() {
                    RowTone::Warn
                } else {
                    RowTone::Good
                },
                false,
                RowAction::None,
            ));
        }
        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue",
            format!("step {} of 9", self.stage.next().number()),
            "Next step.",
            RowTone::Accent,
            false,
            RowAction::Jump(self.stage.next()),
        ));
        rows
    }

    fn discovery_row(&self) -> StageRow {
        if self.discovery_in_progress {
            let spinner = SPINNER[self.spinner_tick % SPINNER.len()];
            let progress = self
                .discovery_progress
                .as_ref()
                .map(|(done, total, id)| format!("{done}/{total} · {id}"))
                .unwrap_or_else(|| "starting".to_owned());
            StageRow::item(
                "Discovery",
                format!("{spinner} scanning {progress}"),
                "Installed coding agents, sign-in status and available models are being discovered. Press r to rescan.",
                RowTone::Accent,
                false,
                RowAction::RescanProviders,
            )
        } else {
            StageRow::item(
                "Discovery",
                self.discovery_report
                    .as_ref()
                    .map(|r| format!("{} providers scanned", r.providers.len()))
                    .unwrap_or_else(|| "not run".to_owned()),
                "Press Enter or r to scan the host again.",
                RowTone::Normal,
                false,
                RowAction::RescanProviders,
            )
        }
    }

    fn rows_mission(&self) -> Vec<StageRow> {
        let auth = &self.draft.authorization;
        let mut rows = vec![StageRow::section("Autonomy")];
        rows.push(StageRow::item(
            "Scope policy",
            auth.scope_policy.as_str(),
            match auth.scope_policy {
                ScopePolicy::StrictTaskScope => "Only the stated objective; anything else is your decision.",
                ScopePolicy::ApprovedRoadmapProgression => "The authorized roadmap phases, in any order, with prerequisite work.",
                ScopePolicy::ApprovedRoadmapWithBoundedImprovements => "The roadmap plus defects, tests, docs, performance, compatibility and refactoring that serve it.",
                ScopePolicy::AskBeforeMaterialExpansion => "Everything the team judges in scope; it asks only before material expansion.",
            },
            RowTone::Normal,
            true,
            RowAction::CycleScopePolicy,
        ));
        rows.push(StageRow::item(
            "Roadmap files",
            if auth.roadmap_paths.is_empty() {
                "none".to_owned()
            } else {
                auth.roadmap_paths.join(", ")
            },
            "Markdown files whose headings and checklists are the authorized phases.",
            RowTone::Normal,
            false,
            RowAction::EditText(TextTarget::RoadmapPaths),
        ));
        rows.push(StageRow::item(
            "Workspace boundaries",
            if auth.workspace_boundaries.is_empty() {
                "whole workspace".to_owned()
            } else {
                auth.workspace_boundaries.join(", ")
            },
            "Directories the team may change.",
            RowTone::Normal,
            false,
            RowAction::EditText(TextTarget::Boundaries),
        ));
        rows.push(StageRow::section(
            "Exclusions (never without your approval)",
        ));
        for (i, exclusion) in auth.exclusions.iter().enumerate() {
            rows.push(StageRow::item(
                format!("Exclusion {}", i + 1),
                exclusion.clone(),
                "Enter removes this exclusion.",
                RowTone::Warn,
                false,
                RowAction::RemoveExclusion(i),
            ));
        }
        rows.push(StageRow::item(
            "Add exclusion",
            "…",
            "For example: do not push to remote branches; do not flash physical hardware.",
            RowTone::Accent,
            false,
            RowAction::EditText(TextTarget::Exclusion),
        ));
        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue",
            "step 5 of 9",
            "Next step.",
            RowTone::Accent,
            false,
            RowAction::Jump(WizardStage::Budgets),
        ));
        rows
    }

    fn rows_budgets(&self) -> Vec<StageRow> {
        let mut rows = vec![StageRow::section("Spending")];
        rows.push(StageRow::item(
            "Metered spending limit",
            self.draft.budget.max_spend_usd.map(|v| format!("${v:.2}")).unwrap_or_else(|| "no limit".to_owned()),
            "Total metered API spend the mission may incur. Reaching it pauses the mission safely for you.",
            if self.draft.budget.max_spend_usd.is_some() { RowTone::Good } else { RowTone::Warn },
            false,
            RowAction::EditText(TextTarget::BudgetUsd),
        ));
        rows.push(StageRow::section("Per-role call limits"));
        for role in Role::ALL {
            rows.push(StageRow::item(
                format!("{} max calls", role.title()),
                self.draft
                    .role(role)
                    .primary
                    .limits
                    .max_calls
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "none".to_owned()),
                "Calls this role may make in a mission; none means only the shared limit applies.",
                RowTone::Normal,
                false,
                RowAction::EditText(TextTarget::RoleCalls(role)),
            ));
        }
        if self.advanced {
            rows.push(StageRow::section("Per-role spend limits"));
            for role in Role::ALL {
                rows.push(StageRow::item(
                    format!("{} max spend", role.title()),
                    self.draft
                        .role(role)
                        .primary
                        .limits
                        .max_spend_usd
                        .map(|v| format!("${v:.2}"))
                        .unwrap_or_else(|| "none".to_owned()),
                    "Metered spend this role may incur.",
                    RowTone::Normal,
                    false,
                    RowAction::EditText(TextTarget::RoleSpend(role)),
                ));
            }
        }
        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue",
            "step 6 of 9",
            "Next step.",
            RowTone::Accent,
            false,
            RowAction::Jump(WizardStage::Git),
        ));
        rows
    }

    fn rows_git(&self) -> Vec<StageRow> {
        let git = &self.draft.git;
        let mut rows = vec![StageRow::section("Git automation")];
        rows.push(StageRow::item(
            "Mode",
            git.mode.as_str(),
            match git.mode {
                GitMode::Manual => "The team never runs Git; you commit.",
                GitMode::LocalCheckpoints => "Verified work is committed locally after each assignment; nothing is pushed.",
                GitMode::VerifiedPublish => "Verified work is committed; `goshcoder git publish` sends it to an explicitly authorized remote and branch.",
            },
            RowTone::Normal,
            true,
            RowAction::CycleGitMode,
        ));
        rows.push(StageRow::item(
            "Secret scanning",
            if git.secret_scanning { "on" } else { "off" },
            "Diffs are scanned for credentials before any commit.",
            if git.secret_scanning {
                RowTone::Good
            } else {
                RowTone::Bad
            },
            false,
            RowAction::ToggleSecretScanning,
        ));
        rows.push(StageRow::section("This repository"));
        match &self.repo_snapshot {
            Some(snap) => {
                rows.push(StageRow::item(
                    "Branch",
                    snap.current_branch
                        .clone()
                        .unwrap_or_else(|| "detached".to_owned()),
                    "The branch local checkpoints are made on.",
                    RowTone::Normal,
                    false,
                    RowAction::None,
                ));
                rows.push(StageRow::item(
                    "Remotes",
                    if snap.remotes.is_empty() { "none".to_owned() } else { snap.remotes.keys().cloned().collect::<Vec<_>>().join(", ") },
                    "Publication needs `goshcoder git authorize --remote <name> --branch <branch>`.",
                    RowTone::Normal,
                    false,
                    RowAction::None,
                ));
            }
            None => rows.push(StageRow::item(
                "Repository",
                "not a Git repository",
                "Git automation needs a repository in the workspace.",
                RowTone::Muted,
                false,
                RowAction::None,
            )),
        }
        rows.push(StageRow::item(
            "Authorized for publication",
            if git.authorized_repositories.is_empty() {
                "none".to_owned()
            } else {
                git.authorized_repositories
                    .iter()
                    .map(|r| format!("{}/{}", r.remote_name, r.destination_branch))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
            "Set with `goshcoder git authorize`; the wizard never authorizes a remote on its own.",
            if git.mode == GitMode::VerifiedPublish && git.authorized_repositories.is_empty() {
                RowTone::Bad
            } else {
                RowTone::Normal
            },
            false,
            RowAction::None,
        ));
        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue",
            "step 7 of 9",
            "Next step.",
            RowTone::Accent,
            false,
            RowAction::Jump(WizardStage::Review),
        ));
        rows
    }

    fn rows_review(&self) -> Vec<StageRow> {
        let review = &self.draft.review;
        let verification = &self.draft.verification;
        let mut rows = vec![StageRow::section("Independent review")];
        rows.push(StageRow::item(
            "Review each completed assignment",
            if review.review_each_assignment {
                "yes"
            } else {
                "no"
            },
            "The Advisor reviews every completion claim after verification.",
            if review.review_each_assignment {
                RowTone::Good
            } else {
                RowTone::Warn
            },
            false,
            RowAction::ToggleReviewEach,
        ));
        rows.push(StageRow::item(
            "Revision rounds before a dispute",
            review.max_revision_rounds.to_string(),
            "After this many Advisor revise rounds the disagreement goes to the Engineering Lead.",
            RowTone::Normal,
            false,
            RowAction::EditText(TextTarget::RevisionRounds),
        ));
        rows.push(StageRow::item(
            "Advisor verifies Lead decisions",
            if review.verify_lead_decisions {
                "yes"
            } else {
                "no"
            },
            "After the Coder carries out a decision, the Advisor checks the outcome.",
            RowTone::Normal,
            false,
            RowAction::ToggleVerifyLead,
        ));
        rows.push(StageRow::section("Audits"));
        rows.push(StageRow::item(
            "Audit every N assignments",
            if review.audit_every_assignments == 0 { "off".to_owned() } else { review.audit_every_assignments.to_string() },
            "Independent audit of the workspace by the Advisor; blocking findings become a corrective assignment.",
            RowTone::Normal,
            false,
            RowAction::EditText(TextTarget::AuditEvery),
        ));
        rows.push(StageRow::item(
            "Audit every N hours",
            if review.audit_every_hours == 0 {
                "off".to_owned()
            } else {
                review.audit_every_hours.to_string()
            },
            "Time-based audit cadence.",
            RowTone::Normal,
            false,
            RowAction::EditText(TextTarget::AuditHours),
        ));
        rows.push(StageRow::section("Verification"));
        rows.push(StageRow::item(
            "Managed commands",
            if verification.commands.is_empty() { "none (Coder's own runs are the evidence)".to_owned() } else { verification.commands.join(" && ") },
            "GoshCoder runs these itself, monitored to exit, after every completion claim. Strongly recommended.",
            if verification.commands.is_empty() { RowTone::Warn } else { RowTone::Good },
            false,
            RowAction::EditText(TextTarget::VerificationCommands),
        ));
        rows.push(StageRow::item(
            "Verification required",
            if verification.required { "yes" } else { "no" },
            "An assignment cannot complete without verification evidence.",
            if verification.required {
                RowTone::Good
            } else {
                RowTone::Bad
            },
            false,
            RowAction::ToggleVerificationRequired,
        ));
        if self.advanced {
            rows.push(StageRow::item(
                "Verification timeout (s)",
                verification.timeout_seconds.to_string(),
                "How long a managed command may run.",
                RowTone::Normal,
                false,
                RowAction::EditText(TextTarget::VerificationTimeout),
            ));
            rows.push(StageRow::section("Bounds"));
            let limits = &self.draft.limits;
            for (field, value) in [
                (
                    LimitField::CoderTurns,
                    limits.max_coder_turns_per_assignment.to_string(),
                ),
                (LimitField::IdleTurns, limits.max_idle_turns.to_string()),
                (
                    LimitField::VerificationFailures,
                    limits.max_verification_failures.to_string(),
                ),
                (
                    LimitField::RecoveryAttempts,
                    limits.max_identical_recovery_attempts.to_string(),
                ),
                (
                    LimitField::DispatchRetries,
                    limits.max_dispatch_retries.to_string(),
                ),
                (
                    LimitField::Backoff,
                    limits.retry_backoff_seconds.to_string(),
                ),
            ] {
                rows.push(StageRow::item(field.label(), value, "Bounds on autonomous behavior; the Engineering Lead is asked when one is reached.", RowTone::Normal, false, RowAction::EditText(TextTarget::Limit(field))));
            }
        }
        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue",
            "step 8 of 9",
            "Next step.",
            RowTone::Accent,
            false,
            RowAction::Jump(WizardStage::Fallbacks),
        ));
        rows
    }

    fn rows_fallbacks(&self) -> Vec<StageRow> {
        let mut rows = Vec::new();
        for role in Role::ALL {
            let config = self.draft.role(role);
            rows.push(StageRow::section(format!("{} fallbacks", role.title())));
            for (i, fallback) in config.fallbacks.iter().enumerate() {
                rows.push(StageRow::item(
                    format!("Fallback {}", i + 1),
                    fallback.reference(),
                    "Used, in order, when the model before it is confirmed unavailable or exhausted. Enter removes it.",
                    RowTone::Normal,
                    false,
                    RowAction::RemoveFallback { role, index: i },
                ));
            }
            rows.push(StageRow::item(
                "Add fallback",
                "…",
                "A fallback replaces an unavailable role; it never adds a role. Independence from the Coder still applies.",
                RowTone::Accent,
                false,
                RowAction::PickModel { role, fallback: true },
            ));
            if !config.fallbacks.is_empty() {
                rows.push(StageRow::item(
                    "Clear fallbacks",
                    "",
                    "Remove every fallback for this role.",
                    RowTone::Muted,
                    false,
                    RowAction::ClearFallbacks(role),
                ));
            }
        }
        rows.push(StageRow::section("Navigation"));
        rows.push(StageRow::item(
            "Continue",
            "step 9 of 9",
            "Review and save.",
            RowTone::Accent,
            false,
            RowAction::Jump(WizardStage::Save),
        ));
        rows
    }

    fn rows_save(&self) -> Vec<StageRow> {
        let mut rows = vec![StageRow::section("Team")];
        for role in Role::ALL {
            let model = &self.draft.role(role).primary;
            rows.push(StageRow::item(
                role.title(),
                if model.is_configured() {
                    let mut s = model.reference();
                    if !model.reasoning.is_empty() {
                        s.push_str(&format!(" ({})", model.reasoning));
                    }
                    s
                } else {
                    "NOT SET".to_owned()
                },
                "Enter jumps to this role's step.",
                if model.is_configured() {
                    RowTone::Good
                } else {
                    RowTone::Bad
                },
                false,
                RowAction::Jump(match role {
                    Role::Coder => WizardStage::Coder,
                    Role::Advisor => WizardStage::Advisor,
                    Role::Lead => WizardStage::Lead,
                }),
            ));
        }
        rows.push(StageRow::section("Validation"));
        let issues = team::validate(&self.draft, Some(&self.catalog));
        if issues.is_empty() {
            rows.push(StageRow::item(
                "Result",
                "no issues",
                "",
                RowTone::Good,
                false,
                RowAction::None,
            ));
        }
        for issue in &issues {
            rows.push(StageRow::item(
                match issue.severity {
                    Severity::Error => "Error",
                    Severity::Warning => "Warning",
                },
                format!("{}: {}", issue.path, issue.message),
                "Errors block saving; warnings do not.",
                match issue.severity {
                    Severity::Error => RowTone::Bad,
                    Severity::Warning => RowTone::Warn,
                },
                false,
                RowAction::None,
            ));
        }
        rows.push(StageRow::section("Changes"));
        let changed = changed_sections(&self.original, &self.draft);
        rows.push(StageRow::item(
            "Unsaved",
            if changed.is_empty() {
                "none".to_owned()
            } else {
                changed.join(", ")
            },
            "Top-level sections of team.json that differ from what is on disk.",
            if changed.is_empty() {
                RowTone::Muted
            } else {
                RowTone::Accent
            },
            false,
            RowAction::None,
        ));
        rows.push(StageRow::section("Save"));
        rows.push(StageRow::item(
            "Destination",
            match self.scope {
                WizardScope::Global => team::global_path(&self.agent_dir).display().to_string(),
                WizardScope::Project => self
                    .workspace
                    .as_deref()
                    .map(team::project_path)
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            },
            "Enter toggles between the global file and a trusted project's override (roles and preferences only).",
            RowTone::Normal,
            false,
            RowAction::ToggleScope,
        ));
        let has_errors = issues.iter().any(|i| i.severity == Severity::Error);
        rows.push(
            StageRow::item(
                "Save team.json",
                if has_errors {
                    "fix the errors first"
                } else {
                    "write and keep a backup of the previous file"
                },
                "Writes atomically; the previous file is kept as a timestamped backup.",
                if has_errors {
                    RowTone::Bad
                } else {
                    RowTone::Good
                },
                false,
                RowAction::Save,
            )
            .badge(if self.is_dirty() { "unsaved" } else { "saved" }),
        );
        if let Some(summary) = &self.saved_summary {
            rows.push(StageRow::item(
                "Last save",
                summary.clone(),
                "",
                RowTone::Good,
                false,
                RowAction::None,
            ));
        }
        rows
    }

    // -----------------------------------------------------------------------
    // Drawing

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(
            Block::default().style(Style::default().bg(BACKGROUND).fg(TEXT)),
            area,
        );
        if area.width < 40 || area.height < 12 {
            frame.render_widget(
                Paragraph::new("GoshCoder Setup\nResize terminal >= 40x12")
                    .style(Style::default().fg(AMBER).bg(BACKGROUND))
                    .wrap(Wrap { trim: true }),
                area,
            );
            return;
        }
        let outer = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Min(8),
                Constraint::Length(1),
            ])
            .split(area);
        self.render_header(frame, outer[0]);
        if outer[1].width >= 110 {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Length(30),
                    Constraint::Length(1),
                    Constraint::Min(40),
                ])
                .split(outer[1]);
            self.render_rail(frame, cols[0]);
            self.render_body(frame, cols[2]);
        } else {
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Min(6)])
                .split(outer[1]);
            self.render_compact_progress(frame, rows[0]);
            self.render_body(frame, rows[1]);
        }
        self.render_footer(frame, outer[2]);
        match &self.overlay {
            Overlay::None => {}
            Overlay::Help => self.render_help(frame, area),
            Overlay::ConfirmDiscard => self.render_confirm_discard(frame, area),
            Overlay::Picker(picker) => self.render_picker(frame, area, picker),
            Overlay::TextEdit(edit) => self.render_text_edit(frame, area, edit),
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let dirty = if self.is_dirty() {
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
                "  TEAM SETUP  ",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("[{}]", if self.advanced { "ADVANCED" } else { "BASIC" }),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                format!(
                    "[{}]",
                    match self.scope {
                        WizardScope::Global => "GLOBAL",
                        WizardScope::Project => "PROJECT",
                    }
                ),
                Style::default().fg(VIOLET).add_modifier(Modifier::BOLD),
            ),
            dirty,
        ]);
        let line1 = Line::from(vec![
            Span::styled(
                format!(
                    " Step {}/9: {} ",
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
            Paragraph::new(vec![line0, line1]).style(Style::default().bg(PANEL_BG)),
            area,
        );
    }

    fn render_rail(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(Span::styled(
                " Steps ",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(VIOLET))
            .style(Style::default().bg(PANEL_BG));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let mut lines = Vec::new();
        for stage in WizardStage::ALL {
            let current = stage == self.stage;
            let visited = self.visited.contains(&stage);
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
            lines.push(Line::from(Span::styled(
                pad_or_truncate(
                    &format!("{marker} {}. {}", stage.number(), stage.short_title()),
                    inner.width as usize,
                ),
                style,
            )));
        }
        if let Some((tone, message)) = &self.status_notice {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "Status:",
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                message.clone(),
                Style::default().fg(tone_color(*tone)),
            )));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    fn render_compact_progress(&self, frame: &mut Frame, area: Rect) {
        let filled = self.stage.number();
        let bar = format!(
            " [{}{}] Step {}/9 · {} ",
            "█".repeat(filled),
            "░".repeat(9 - filled),
            filled,
            self.stage.short_title()
        );
        let mut spans = vec![Span::styled(
            bar,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )];
        if let Some((tone, message)) = &self.status_notice {
            spans.push(Span::styled(
                format!("| {message}"),
                Style::default().fg(tone_color(*tone)),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(PANEL_BG)),
            area,
        );
    }

    fn render_body(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(Span::styled(
                format!(" {} ({}/9) ", self.stage.short_title(), self.stage.number()),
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
        let visible = parts[0].height as usize;
        let selected = self.selected_row.min(rows.len().saturating_sub(1));
        let mut first = self.first_visible.get();
        if selected < first {
            first = selected;
        }
        if visible > 0 && selected >= first + visible {
            first = selected + 1 - visible;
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
        let width = parts[0].width as usize;
        let mut lines = Vec::with_capacity(visible);
        for (idx, row) in rows.iter().enumerate().skip(first).take(visible) {
            if let Some(section) = &row.section {
                lines.push(Line::from(Span::styled(
                    format!(" {}", section.to_ascii_uppercase()),
                    Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
                )));
                continue;
            }
            let is_selected = idx == selected;
            let prefix = if is_selected { "▌ " } else { "  " };
            let value = if row.adjustable && is_selected {
                format!("‹ {} ›", row.value)
            } else {
                row.value.clone()
            };
            let badge = row
                .badge
                .as_deref()
                .map(|b| format!(" [{b}]"))
                .unwrap_or_default();
            let label_width = (width / 2).clamp(16, 44);
            let label = pad_or_truncate(&format!("{prefix}{}", row.label), label_width);
            let value = pad_or_truncate(
                &value,
                width.saturating_sub(label_width + badge.chars().count() + 1),
            );
            if is_selected {
                lines.push(Line::from(vec![
                    Span::styled(
                        label,
                        Style::default()
                            .bg(SELECTED_BG)
                            .fg(SELECTED_TEXT)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" {value}"),
                        Style::default()
                            .bg(SELECTED_BG)
                            .fg(ACCENT)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        badge,
                        Style::default()
                            .bg(SELECTED_BG)
                            .fg(GREEN)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(label, Style::default().fg(TEXT)),
                    Span::styled(
                        format!(" {value}"),
                        Style::default().fg(tone_color(row.tone)),
                    ),
                    Span::styled(badge, Style::default().fg(ACCENT)),
                ]));
            }
        }
        frame.render_widget(Paragraph::new(lines), parts[0]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(parts[1].width as usize),
                Style::default().fg(FAINT),
            ))),
            parts[1],
        );
        let help = rows
            .get(selected)
            .map(|r| r.help.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.stage.description());
        let mut help_lines = vec![Line::from(Span::styled(help, Style::default().fg(TEXT)))];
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
            " ↑↓ Move · Enter Select/Edit · ←→ Adjust/Step · Tab/] Next · [/Shift+Tab Prev · a Basic/Adv · r Rescan · ? Help · Esc/q Exit"
        } else {
            " ↑↓ Move · Enter Edit · Tab Next · [ Prev · a Adv · ? Help · Esc Exit"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, Style::default().fg(MUTED))))
                .style(Style::default().bg(PANEL_BG)),
            area,
        );
    }

    fn render_help(&self, frame: &mut Frame, area: Rect) {
        let popup = centered_rect(area, 76, 15);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                format!(
                    " Help — Step {}/9: {} ",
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
                "Keys:",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::from("  ↑/↓ or j/k, PgUp/PgDn : move between rows"),
            Line::from("  Enter / Space         : toggle, open the model picker, or edit a value"),
            Line::from(
                "  ←/→ or h/l            : cycle an adjustable value, or move between steps",
            ),
            Line::from("  Tab / ] and [         : next / previous step; Alt+1..9 jumps"),
            Line::from("  a                     : show or hide advanced settings"),
            Line::from("  r                     : rescan installed coding agents and providers"),
            Line::from("  Esc / q               : cancel a scan, or exit (asks when unsaved)"),
            Line::raw(""),
            Line::from(Span::styled(
                "Press Esc or Enter to close.",
                Style::default().fg(MUTED),
            )),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
    }

    fn render_confirm_discard(&self, frame: &mut Frame, area: Rect) {
        let popup = centered_rect(area, 64, 8);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                " Unsaved changes ",
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(AMBER))
            .style(Style::default().bg(PANEL_BG).fg(TEXT));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        let changed = changed_sections(&self.original, &self.draft);
        let lines = vec![
            Line::from(format!(
                "Unsaved changes in: {}.",
                if changed.is_empty() {
                    "nothing".to_owned()
                } else {
                    changed.join(", ")
                }
            )),
            Line::raw(""),
            Line::from(vec![
                Span::styled(
                    "[S]",
                    Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" Review & save   "),
                Span::styled(
                    "[C]",
                    Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" Keep editing   "),
                Span::styled("[D]", Style::default().fg(RED).add_modifier(Modifier::BOLD)),
                Span::raw(" Discard & exit"),
            ]),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
    }

    fn render_picker(&self, frame: &mut Frame, area: Rect, picker: &PickerState) {
        let popup = centered_rect(
            area,
            area.width.saturating_sub(6).min(110),
            area.height.saturating_sub(4).min(30),
        );
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(
                format!(
                    " Choose the {}{} ",
                    picker.role.title(),
                    if picker.fallback { " fallback" } else { "" }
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
                Constraint::Length(2),
                Constraint::Min(3),
                Constraint::Length(3),
            ])
            .split(inner);
        let provider_label = picker
            .provider_filters
            .get(picker.provider_filter_idx)
            .and_then(|o| o.as_deref())
            .unwrap_or("All providers");
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(vec![
                    Span::styled(
                        " Search: ",
                        Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(picker.query.clone(), Style::default().fg(SELECTED_TEXT)),
                    Span::styled("▏", Style::default().fg(ACCENT)),
                    Span::styled(
                        format!(
                            "   ({} matches{})",
                            picker.items.len(),
                            if self.discovery_in_progress {
                                ", scanning"
                            } else {
                                ""
                            }
                        ),
                        Style::default().fg(MUTED),
                    ),
                ]),
                Line::from(vec![
                    Span::styled(" Provider [Tab]: ", Style::default().fg(MUTED)),
                    Span::styled(provider_label, Style::default().fg(ACCENT)),
                    Span::styled("  · Billing [Ctrl+B]: ", Style::default().fg(MUTED)),
                    Span::styled(picker.billing_filter.label(), Style::default().fg(CYAN)),
                ]),
            ]),
            chunks[0],
        );
        let visible = chunks[1].height as usize;
        let mut first = picker.first_visible.get();
        if picker.selected < first {
            first = picker.selected;
        }
        if visible > 0 && picker.selected >= first + visible {
            first = picker.selected + 1 - visible;
        }
        picker.first_visible.set(first);
        let mut rows = Vec::new();
        for (i, item) in picker.items.iter().enumerate().skip(first).take(visible) {
            let selected = i == picker.selected;
            let text = format!(
                "{}{} {} ({}){} — {} [{}]",
                if selected { "▌ " } else { "  " },
                if item.auth_ready { "✓" } else { "○" },
                item.reference(),
                item.effective_label(),
                if item.is_rolling_alias {
                    " [alias]"
                } else {
                    ""
                },
                item.billing_label,
                item.cost_summary
            );
            let style = if selected {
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
                "  No models match the search and filters.",
                Style::default().fg(MUTED),
            )));
        }
        frame.render_widget(Paragraph::new(rows), chunks[1]);
        let effort = picker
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
                format!("‹ {effort} ›"),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  (supported: {})", picker.supported_thinking.join(", ")),
                Style::default().fg(MUTED),
            ),
        ]);
        let second = if let Some(error) = &picker.error_banner {
            Line::from(Span::styled(
                format!(" ! {error}"),
                Style::default().fg(RED),
            ))
        } else if let Some(reason) = picker
            .items
            .get(picker.selected)
            .and_then(|i| i.ineligibility_reason.as_deref())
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
        frame.render_widget(Paragraph::new(vec![effort_line, second]), chunks[2]);
    }

    fn render_text_edit(&self, frame: &mut Frame, area: Rect, edit: &TextEditState) {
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
        lines.push(match &edit.error {
            Some(error) => Line::from(Span::styled(format!("! {error}"), Style::default().fg(RED))),
            None => Line::from(Span::styled(
                "Enter apply · Ctrl+U clear · Esc cancel",
                Style::default().fg(MUTED),
            )),
        });
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
    }
}

// ---------------------------------------------------------------------------
// Standalone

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

/// `goshcoder setup`: the wizard on its own terminal.
pub fn run_standalone_wizard(
    catalog: Arc<Catalog>,
    agent_dir: PathBuf,
    workspace: Option<PathBuf>,
    project_trusted: bool,
    options: WizardOptions,
) -> Result<(), Box<dyn Error>> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(
            "goshcoder setup needs an interactive terminal; edit team.json directly in scripts"
                .into(),
        );
    }
    let scope_path = |scope: WizardScope| match scope {
        WizardScope::Global => team::global_path(&agent_dir),
        WizardScope::Project => workspace
            .as_deref()
            .map(team::project_path)
            .unwrap_or_else(|| team::global_path(&agent_dir)),
    };
    let initial = if options.project_scope && workspace.is_some() && project_trusted {
        WizardScope::Project
    } else {
        WizardScope::Global
    };
    let existing = team::load_for_editing(
        &agent_dir,
        workspace
            .as_deref()
            .filter(|_| initial == WizardScope::Project),
    )?;
    let mut wizard = SetupWizard::new(
        Arc::clone(&catalog),
        agent_dir.clone(),
        workspace.clone(),
        project_trusted,
        existing,
        options,
    );
    enable_raw_mode()?;
    let mut guard = TerminalRestoreGuard {
        raw_enabled: true,
        alt_screen: false,
    };
    let mut out = BufWriter::with_capacity(64 * 1024, io::stderr());
    execute!(out, EnterAlternateScreen)?;
    guard.alt_screen = true;
    let mut terminal = Terminal::new(CrosstermBackend::new(out))?;
    let no_color = std::env::var_os("NO_COLOR").is_some();
    let mut dirty = true;
    let result: Result<(), Box<dyn Error>> = 'wizard: loop {
        if wizard.poll_background() {
            dirty = true;
        }
        if dirty {
            let _ = crossterm::queue!(terminal.backend_mut(), BeginSynchronizedUpdate);
            let drawn = terminal
                .draw(|frame| {
                    wizard.draw(frame, frame.area());
                    if no_color {
                        strip_buffer_colors(frame.buffer_mut());
                    }
                })
                .map(|_| ());
            let _ = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
            if let Err(error) = drawn {
                break Err(error.into());
            }
            dirty = false;
        }
        let wait = if wizard.is_busy() {
            Duration::from_millis(60)
        } else {
            Duration::from_millis(120)
        };
        if !event::poll(wait)? {
            continue;
        }
        loop {
            match event::read()? {
                Event::Key(key) => {
                    dirty = true;
                    match wizard.handle_key(key) {
                        WizardAction::Continue => {}
                        WizardAction::Close => break 'wizard Ok(()),
                        WizardAction::SaveRequested { scope, settings } => {
                            let path = scope_path(scope);
                            let result = team::save_file(&path, &settings)
                                .map(|backup| {
                                    format!(
                                        "Saved {}{}.",
                                        path.display(),
                                        backup
                                            .map(|b| format!(" (previous kept as {})", b.display()))
                                            .unwrap_or_default()
                                    )
                                })
                                .map_err(|e| e.to_string());
                            wizard.set_save_result(result);
                        }
                    }
                }
                Event::Paste(text) => {
                    if wizard.handle_paste(&text) {
                        dirty = true;
                    }
                }
                Event::Resize(_, _) | Event::FocusGained | Event::FocusLost => dirty = true,
                _ => {}
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    };
    wizard.cancel_background_tasks();
    drop(terminal);
    drop(guard);
    result
}

// ---------------------------------------------------------------------------
// Helpers

fn sync_picker_thinking(picker: &mut PickerState) {
    if let Some(item) = picker.items.get(picker.selected) {
        let mut levels = item.supported_thinking.clone();
        if levels.is_empty() {
            levels.push("off".to_owned());
        }
        picker.supported_thinking = levels;
        if picker.thinking_idx >= picker.supported_thinking.len() {
            picker.thinking_idx = picker.supported_thinking.len() - 1;
        }
    }
}

/// Top-level sections of team.json that differ.
fn changed_sections(original: &TeamSettings, draft: &TeamSettings) -> Vec<String> {
    let (Ok(a), Ok(b)) = (serde_json::to_value(original), serde_json::to_value(draft)) else {
        return Vec::new();
    };
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
        return Vec::new();
    };
    let mut keys: BTreeSet<&String> = a.keys().collect();
    keys.extend(b.keys());
    keys.into_iter()
        .filter(|k| a.get(*k) != b.get(*k))
        .cloned()
        .collect()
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

fn wrap_idx(pos: usize, len: usize, dir: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (pos as isize + dir).rem_euclid(len as isize) as usize
}

fn pad_or_truncate(s: &str, width: usize) -> String {
    let count = s.chars().count();
    if count >= width {
        s.chars().take(width).collect()
    } else {
        let mut out = s.to_owned();
        out.extend(std::iter::repeat_n(' ', width - count));
        out
    }
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + (area.width - w) / 2;
    let y = area.y + (area.height - h) / 2;
    Rect::new(x, y, w, h)
}

fn strip_buffer_colors(buf: &mut ratatui::buffer::Buffer) {
    for cell in buf.content.iter_mut() {
        cell.set_style(Style::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wizard() -> SetupWizard {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-team-wizard-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let catalog =
            Arc::new(Catalog::with_environment(None, Arc::new(|_| None)).expect("catalog"));
        let mut w = SetupWizard::new(
            catalog,
            dir,
            None,
            false,
            TeamSettings::default(),
            WizardOptions::default(),
        );
        w.cancel_background_tasks();
        w
    }

    #[test]
    fn stages_navigate_and_rows_exist_for_each() {
        let mut w = wizard();
        for stage in WizardStage::ALL {
            w.goto_stage(stage);
            let rows = w.build_stage_rows();
            assert!(
                rows.iter().any(StageRow::is_selectable),
                "{stage:?} has selectable rows"
            );
        }
        assert_eq!(WizardStage::Save.next(), WizardStage::Save);
        assert_eq!(WizardStage::Coder.prev(), WizardStage::Coder);
    }

    #[test]
    fn text_edits_apply_and_validate() {
        let mut w = wizard();
        assert!(w.apply_text_edit(TextTarget::BudgetUsd, "$25").is_ok());
        assert_eq!(w.draft.budget.max_spend_usd, Some(25.0));
        assert!(w.apply_text_edit(TextTarget::RevisionRounds, "0").is_err());
        assert!(
            w.apply_text_edit(TextTarget::VerificationCommands, "cargo test && make check")
                .is_ok()
        );
        assert_eq!(
            w.draft.verification.commands,
            vec!["cargo test", "make check"]
        );
        assert!(
            w.apply_text_edit(TextTarget::VerificationCommands, "cargo test | tee log")
                .is_err()
        );
        assert!(
            w.apply_text_edit(TextTarget::Exclusion, "no hardware flashing")
                .is_ok()
        );
        assert_eq!(w.draft.authorization.exclusions.len(), 1);
        assert!(w.is_dirty());
    }

    #[test]
    fn save_is_refused_with_validation_errors() {
        let mut w = wizard();
        w.goto_stage(WizardStage::Save);
        let action = w.execute(RowAction::Save, 1);
        assert!(
            matches!(action, WizardAction::Continue),
            "no team configured"
        );
        assert!(
            w.status_notice
                .as_ref()
                .is_some_and(|(tone, _)| *tone == RowTone::Bad)
        );
        w.draft.coder.primary = RoleModel::new("muse-code", "muse-ember-1.1");
        w.draft.advisor.primary = RoleModel::new("claude-code", "opus");
        w.draft.lead.primary = RoleModel::new("codex-cli", "default");
        let action = w.execute(RowAction::Save, 1);
        assert!(matches!(
            action,
            WizardAction::SaveRequested {
                scope: WizardScope::Global,
                ..
            }
        ));
    }

    #[test]
    fn changed_sections_lists_only_differences() {
        let a = TeamSettings::default();
        let mut b = a.clone();
        b.git.mode = GitMode::LocalCheckpoints;
        assert_eq!(changed_sections(&a, &b), vec!["git"]);
        assert!(changed_sections(&a, &a).is_empty());
    }
}
