//! Auto Mode user interface: interactive configuration/profiles/rubric/history
//! panel, `/auto` slash-command family, sidebar section, and palette completions.
//!
//! Follows the exact pure state-machine pattern established by [`crate::advisor_ui`]:
//! nothing here blocks or performs network I/O directly; key events yield
//! [`Command`]s and slash commands yield [`CommandOutcome`]s for the frontend to
//! dispatch cleanly on or off the UI thread.

use std::{cell::Cell, fmt, fs, path::Path};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};

use crate::{
    advisor::{self, Scope},
    advisor_ui::{PanelView, Tone, ViewRow},
    auto_config::{
        ContextStrategy, DecisionFailurePolicy, EngineeringProfile, OperatingMode, ProfileRole,
        RiskLevel, RoleTarget, RubricRule, SummarizerFailurePolicy, TaskCategory,
        ValidationSeverity, sanitize_profile_name, validate_settings,
    },
    auto_lifecycle::{LifecyclePhase, OrchestrationPlan},
    auto_runtime::{AutoOverview, ConnectionTestReport},
    catalog::{AuthMechanism, Catalog},
    decision::{DecisionProvider, OpenRouterSurface, is_jev_router_model},
    llm, providers,
    runtime::PreparedSession,
    state::{SidebarLine, Suggestion},
    stream,
};

// ---------------------------------------------------------------------------
// Panel Tabs, Edits & Commands

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PanelTab {
    #[default]
    Settings,
    Profiles,
    Rubric,
    History,
}

impl PanelTab {
    pub const ALL: [Self; 4] = [Self::Settings, Self::Profiles, Self::Rubric, Self::History];

    pub const fn title(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::Profiles => "Profiles",
            Self::Rubric => "Rubric",
            Self::History => "History",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Settings => Self::Profiles,
            Self::Profiles => Self::Rubric,
            Self::Rubric => Self::History,
            Self::History => Self::Settings,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::Settings => Self::History,
            Self::Profiles => Self::Settings,
            Self::Rubric => Self::Profiles,
            Self::History => Self::Rubric,
        }
    }
}

/// One configuration mutation emitted by [`Panel`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AutoEdit {
    Set(String, Value),
    Unset(String),
    Clear,
}

/// Actions requested by [`Panel`] for the TUI event loop to execute.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Close,
    Apply {
        scope: Scope,
        edits: Vec<AutoEdit>,
    },
    UpsertProfile {
        scope: Scope,
        profile: Box<EngineeringProfile>,
    },
    DeleteProfile {
        scope: Scope,
        name: String,
    },
    TestConnections,
    ResetState,
}

/// Outcome of executing a `/auto ...` slash command.
#[derive(Clone, Debug)]
pub enum CommandOutcome {
    /// Open interactive Auto Mode panel on a specific tab (fullscreen only).
    OpenPanel(PanelTab),
    /// Show formatted informational text in the transcript.
    Message(String),
    /// Show an error message in the transcript.
    Error(String),
    /// Run live connectivity test off the UI thread.
    RunConnectionTest,
    /// Run dry-run evaluation for `prompt` off the UI thread.
    RunDryRun(String),
    /// Run shadow evaluation of the current session off the UI thread.
    RunShadowEval(usize),
    /// Trigger an explicit independent audit checkpoint.
    RunExplicitAudit,
    /// Recover an inconsistent 2.3.1 audit transition without losing transcripts or budgets.
    RecoverAudit,
    /// Submit a validated structured audit result from inline JSON or a file path.
    SubmitAuditResult(String),
    /// Approve and apply pending Assisted Auto transition (may summarize/rotate).
    ApprovePending,
    /// Resume Auto Mode with full runtime handles (supports 2.3.2 recovery,
    /// incomplete hardening/audit continuation, and optional `--reapply-profile`).
    ResumeAuto { reapply_profile: bool },
    /// Explicitly reload `auto.json`, validate provider/model/reasoning/auth, and
    /// safely reapply the active (or named) profile onto the current mission.
    ReapplyProfile {
        profile: Option<String>,
        restart_audit: bool,
        resume: bool,
    },
    /// R10-08: Explicit operator resolution for an indeterminate stage dispatch
    /// (`/auto dispatch ack [id]` or `/auto dispatch replay [id]`).
    ResolveDispatch {
        dispatch_id: Option<String>,
        replay: bool,
    },
}

// ---------------------------------------------------------------------------
// Interactive Panel State Machine

#[derive(Clone, Debug)]
struct Choice {
    value: String,
    label: String,
    detail: String,
    unavailable: Option<String>,
}

#[derive(Clone, Debug)]
enum Control {
    Static,
    Toggle(bool),
    Cycle(Vec<Choice>),
    Pick(PickKind),
    Number {
        value: u64,
        min: u64,
        max: u64,
        step: u64,
    },
    Float {
        value: f64,
        min: f64,
        max: f64,
        step: f64,
    },
    Text(String),
    Action(PanelAction),
}

#[derive(Clone, Debug)]
enum PickKind {
    DecisionModel,
    SummarizerModel,
    EditSummarizerThinking,
    ProfilePick { key: String },
    NewProfileExecutor,
    EditProfileExecutor(String),
    EditProfileExecutorThinking(String),
    EditProfileAdvisor(String),
    EditProfileAdvisorThinking(String),
    EditProfileAdvisorFallback(String),
    EditProfileAdvisorFallbackThinking(String),
    EditProfileArbitrator(String),
    EditProfileArbitratorThinking(String),
}

#[derive(Clone, Debug)]
enum PanelAction {
    SwitchScope,
    TestConnections,
    ResetConfig,
    ResetState,
    CreateQuickProfile(ProfileRole),
    DeleteProfile(String),
    ToggleProfileRalph(String),
    ToggleProfileArbitratorSubstitute(String),
    CycleProfileContext(String),
    CycleProfileAdvisorPolicy(String),
}

#[derive(Clone, Debug)]
struct Row {
    key: String,
    section: bool,
    label: String,
    value: String,
    tag: String,
    tone: Tone,
    detail: String,
    control: Control,
    locked: Option<String>,
}

#[derive(Clone, Debug)]
enum Mode {
    Browse,
    Choose {
        title: String,
        kind: PickKind,
        choices: Vec<Choice>,
        filter: String,
        selected: usize,
    },
    Edit {
        key: String,
        label: String,
        buffer: String,
        numeric: Option<(u64, u64)>,
        float_range: Option<(f64, f64)>,
    },
    ConfirmReset,
}

/// Pure state-machine interactive configuration panel for GoshCoder Auto Mode.
pub struct Panel {
    catalog: Catalog,
    overview: AutoOverview,
    history: Vec<crate::auto_lifecycle::DecisionHistoryEntry>,
    project_trusted: bool,
    has_project: bool,
    tab: PanelTab,
    scope: Scope,
    rows: Vec<Row>,
    selected: usize,
    mode: Mode,
    notice: Option<(Tone, String)>,
    test_status: Option<(Tone, String)>,
    pub first_visible: Cell<usize>,
}

impl fmt::Debug for Panel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AutoPanel")
            .field("tab", &self.tab)
            .field("scope", &self.scope)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl Panel {
    pub fn new(session: &PreparedSession, initial_tab: PanelTab) -> Self {
        let overview =
            session
                .auto
                .overview(&session.runtime, &session.advisor, session.ralph.as_ref());
        let history = session.auto.history();
        let (has_project, has_project_overrides) = session
            .auto
            .with_store(|s| (s.project_path().is_some(), s.has_project_overrides()));
        let project_trusted = session.auto.effective_project_trusted();
        let project_quarantined = session.auto.is_current_project_layer_quarantined();
        let scope = if project_trusted && has_project_overrides && !project_quarantined {
            Scope::Project
        } else {
            Scope::Global
        };
        let mut panel = Self {
            catalog: session.catalog.clone(),
            overview,
            history,
            project_trusted,
            has_project,
            tab: initial_tab,
            scope,
            rows: Vec::new(),
            selected: 0,
            mode: Mode::Browse,
            notice: None,
            test_status: None,
            first_visible: Cell::new(0),
        };
        panel.rebuild();
        panel
    }

    /// Refreshes panel data after edits or live state updates.
    pub fn refresh(&mut self, session: &PreparedSession, notice: Option<(Tone, String)>) {
        self.overview =
            session
                .auto
                .overview(&session.runtime, &session.advisor, session.ralph.as_ref());
        self.history = session.auto.history();
        if let Some(n) = notice {
            self.notice = Some(n);
        }
        self.rebuild();
    }

    /// True when the panel is in Browse mode (safe to refresh on background state changes).
    pub fn is_browsing(&self) -> bool {
        matches!(self.mode, Mode::Browse)
    }

    pub fn set_test_running(&mut self) {
        self.test_status = Some((
            Tone::Accent,
            "Testing decision engine and summarizer…".to_owned(),
        ));
        self.rebuild();
    }

    pub fn set_test_result(&mut self, report: &ConnectionTestReport) {
        let tone = if report.decision_ok && (!report.summarizer_checked || report.summarizer_ok) {
            Tone::Good
        } else {
            Tone::Bad
        };
        let msg = format!(
            "Jev: {} | Summarizer: {}",
            report.decision_summary, report.summarizer_summary
        );
        self.test_status = Some((tone, msg.clone()));
        self.notice = Some((tone, msg));
        self.rebuild();
    }

    pub fn paste(&mut self, text: &str) {
        let first = text.lines().next().unwrap_or("").trim();
        if first.is_empty() {
            return;
        }
        match &mut self.mode {
            Mode::Choose {
                filter, selected, ..
            } => {
                filter.push_str(first);
                *selected = 0;
            }
            Mode::Edit { buffer, .. } => {
                buffer.push_str(first);
            }
            _ => {}
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Command> {
        self.notice = None;
        match &self.mode {
            Mode::Browse => self.handle_browse_key(key),
            Mode::Choose { .. } => self.handle_choose_key(key),
            Mode::Edit { .. } => self.handle_edit_key(key),
            Mode::ConfirmReset => self.handle_confirm_reset_key(key),
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent) -> Option<Command> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Some(Command::Close),
            KeyCode::Char('c' | 'd') if ctrl => return Some(Command::Close),
            KeyCode::Char('1') => {
                self.switch_tab(PanelTab::Settings);
            }
            KeyCode::Char('2') => {
                self.switch_tab(PanelTab::Profiles);
            }
            KeyCode::Char('3') => {
                self.switch_tab(PanelTab::Rubric);
            }
            KeyCode::Char('4') => {
                self.switch_tab(PanelTab::History);
            }
            KeyCode::Char('[') => {
                self.switch_tab(self.tab.prev());
            }
            KeyCode::Char(']') => {
                self.switch_tab(self.tab.next());
            }
            KeyCode::Char('s') => {
                self.toggle_scope();
            }
            KeyCode::Char('t') => return Some(Command::TestConnections),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-8),
            KeyCode::PageDown => self.move_selection(8),
            KeyCode::Home => self.select_first_selectable(),
            KeyCode::End => self.select_last_selectable(),
            KeyCode::Tab => self.jump_section(1),
            KeyCode::BackTab => self.jump_section(-1),
            KeyCode::Left | KeyCode::Char('h') => return self.step_selected(-1),
            KeyCode::Right | KeyCode::Char('l') => return self.step_selected(1),
            KeyCode::Enter | KeyCode::Char(' ') => return self.activate_selected(),
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('r') => {
                return self.reset_selected_row();
            }
            _ => {}
        }
        None
    }

    fn handle_choose_key(&mut self, key: KeyEvent) -> Option<Command> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Mode::Choose {
            kind,
            choices,
            filter,
            selected,
            ..
        } = &mut self.mode
        else {
            return None;
        };
        let filtered_indices = filtered_choice_indices(choices, filter);
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Browse;
            }
            KeyCode::Char('c') if ctrl => {
                self.mode = Mode::Browse;
            }
            KeyCode::Char('u') if ctrl => {
                filter.clear();
                *selected = 0;
            }
            KeyCode::Backspace => {
                filter.pop();
                *selected = 0;
            }
            KeyCode::Up => {
                if !filtered_indices.is_empty() {
                    *selected = selected.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                if !filtered_indices.is_empty() {
                    *selected = (*selected + 1).min(filtered_indices.len() - 1);
                }
            }
            KeyCode::PageUp => {
                *selected = selected.saturating_sub(8);
            }
            KeyCode::PageDown => {
                if !filtered_indices.is_empty() {
                    *selected = (*selected + 8).min(filtered_indices.len() - 1);
                }
            }
            KeyCode::Home => *selected = 0,
            KeyCode::End => {
                if !filtered_indices.is_empty() {
                    *selected = filtered_indices.len() - 1;
                }
            }
            KeyCode::Enter => {
                let Some(&real_idx) = filtered_indices.get(*selected) else {
                    self.mode = Mode::Browse;
                    return None;
                };
                let chosen = choices[real_idx].clone();
                if let Some(reason) = chosen.unavailable {
                    self.notice = Some((Tone::Warn, reason));
                    return None;
                }
                let kind_cloned = kind.clone();
                self.mode = Mode::Browse;
                return self.apply_pick(kind_cloned, chosen.value);
            }
            KeyCode::Char(ch) if !ctrl && !ch.is_control() => {
                filter.push(ch);
                *selected = 0;
            }
            _ => {}
        }
        None
    }

    fn handle_edit_key(&mut self, key: KeyEvent) -> Option<Command> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Mode::Edit {
            key: setting_key,
            buffer,
            numeric,
            float_range,
            ..
        } = &mut self.mode
        else {
            return None;
        };
        match key.code {
            KeyCode::Esc => self.mode = Mode::Browse,
            KeyCode::Char('u') if ctrl => buffer.clear(),
            KeyCode::Backspace => {
                buffer.pop();
            }
            KeyCode::Enter => {
                let k = setting_key.clone();
                let raw = buffer.trim().to_owned();
                let num = *numeric;
                let flt = *float_range;
                self.mode = Mode::Browse;
                if let Some((min, max)) = num {
                    match raw.parse::<u64>() {
                        Ok(val) if (min..=max).contains(&val) => {
                            return Some(Command::Apply {
                                scope: self.scope,
                                edits: vec![AutoEdit::Set(k, json!(val))],
                            });
                        }
                        _ => {
                            self.notice = Some((
                                Tone::Bad,
                                format!("Enter a whole number between {min} and {max}."),
                            ));
                            return None;
                        }
                    }
                }
                if let Some((min, max)) = flt {
                    if raw.is_empty() {
                        return Some(Command::Apply {
                            scope: self.scope,
                            edits: vec![AutoEdit::Unset(k)],
                        });
                    }
                    match raw.parse::<f64>() {
                        Ok(val) if val.is_finite() && (min..=max).contains(&val) => {
                            return Some(Command::Apply {
                                scope: self.scope,
                                edits: vec![AutoEdit::Set(k, json!(val))],
                            });
                        }
                        _ => {
                            self.notice = Some((
                                Tone::Bad,
                                format!(
                                    "Enter a number between {min:.2} and {max:.2} (or blank to unset)."
                                ),
                            ));
                            return None;
                        }
                    }
                }
                if raw.is_empty() {
                    return Some(Command::Apply {
                        scope: self.scope,
                        edits: vec![AutoEdit::Unset(k)],
                    });
                }
                return Some(Command::Apply {
                    scope: self.scope,
                    edits: vec![AutoEdit::Set(k, json!(raw))],
                });
            }
            KeyCode::Char(ch) if !ctrl && !ch.is_control() => {
                if numeric.is_some() && !ch.is_ascii_digit() {
                    return None;
                }
                if float_range.is_some() && !ch.is_ascii_digit() && ch != '.' {
                    return None;
                }
                buffer.push(ch);
            }
            _ => {}
        }
        None
    }

    fn handle_confirm_reset_key(&mut self, key: KeyEvent) -> Option<Command> {
        match key.code {
            KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                self.mode = Mode::Browse;
                return Some(Command::Apply {
                    scope: self.scope,
                    edits: vec![AutoEdit::Clear],
                });
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                self.mode = Mode::Browse;
                self.notice = Some((Tone::Muted, "Reset cancelled.".to_owned()));
            }
            _ => {}
        }
        None
    }

    fn switch_tab(&mut self, tab: PanelTab) {
        if self.tab != tab {
            self.tab = tab;
            self.selected = 0;
            self.first_visible.set(0);
            self.rebuild();
        }
    }

    fn toggle_scope(&mut self) {
        if self.scope == Scope::Global {
            if !self.has_project {
                self.notice = Some((Tone::Warn, "No project workspace is open.".to_owned()));
            } else if !self.project_trusted {
                self.notice = Some((
                    Tone::Warn,
                    "Project is not trusted yet; run /trust first to edit project Auto Mode overrides."
                        .to_owned(),
                ));
            } else {
                self.scope = Scope::Project;
                self.rebuild();
            }
        } else {
            self.scope = Scope::Global;
            self.rebuild();
        }
    }

    fn step_selected(&mut self, delta: isize) -> Option<Command> {
        let row = self.rows.get(self.selected)?.clone();
        if let Some(reason) = row.locked {
            self.notice = Some((Tone::Warn, reason));
            return None;
        }
        match row.control {
            Control::Toggle(cur) => Some(Command::Apply {
                scope: self.scope,
                edits: vec![AutoEdit::Set(row.key, json!(!cur))],
            }),
            Control::Cycle(choices) if !choices.is_empty() => {
                let idx = choices
                    .iter()
                    .position(|c| c.value == row.value || c.label == row.value)
                    .unwrap_or(0);
                let next = (idx as isize + delta).rem_euclid(choices.len() as isize) as usize;
                let chosen = &choices[next];
                if let Some(ref reason) = chosen.unavailable {
                    self.notice = Some((Tone::Warn, reason.clone()));
                    return None;
                }
                Some(Command::Apply {
                    scope: self.scope,
                    edits: vec![AutoEdit::Set(row.key, json!(chosen.value))],
                })
            }
            Control::Number {
                value,
                min,
                max,
                step,
            } => {
                let next = if delta >= 0 {
                    value.saturating_add(step).min(max)
                } else {
                    value.saturating_sub(step).max(min)
                };
                Some(Command::Apply {
                    scope: self.scope,
                    edits: vec![AutoEdit::Set(row.key, json!(next))],
                })
            }
            Control::Float {
                value,
                min,
                max,
                step,
            } => {
                let next = (value + step * (delta as f64)).clamp(min, max);
                let rounded = (next * 100.0).round() / 100.0;
                Some(Command::Apply {
                    scope: self.scope,
                    edits: vec![AutoEdit::Set(row.key, json!(rounded))],
                })
            }
            Control::Action(PanelAction::SwitchScope) => {
                self.toggle_scope();
                None
            }
            Control::Action(PanelAction::CycleProfileContext(name)) => {
                self.mutate_profile(&name, |p| {
                    let next = match p.context_policy {
                        ContextStrategy::Continue => ContextStrategy::Compact,
                        ContextStrategy::Compact => ContextStrategy::FreshSession,
                        ContextStrategy::FreshSession => ContextStrategy::Continue,
                    };
                    p.context_policy = next;
                })
            }
            Control::Action(PanelAction::CycleProfileAdvisorPolicy(name)) => {
                self.mutate_profile(&name, |p| {
                    let idx = advisor::Policy::ALL
                        .iter()
                        .position(|pol| *pol == p.advisor_policy)
                        .unwrap_or(2);
                    p.advisor_policy = advisor::Policy::ALL[(idx + 1) % advisor::Policy::ALL.len()];
                })
            }
            Control::Action(PanelAction::ToggleProfileRalph(name)) => {
                self.mutate_profile(&name, |p| p.ralph_enabled = !p.ralph_enabled)
            }
            Control::Action(PanelAction::ToggleProfileArbitratorSubstitute(name)) => self
                .mutate_profile(&name, |p| {
                    p.allow_arbitrator_as_substitute_advisor =
                        !p.allow_arbitrator_as_substitute_advisor;
                }),
            _ => None,
        }
    }

    fn activate_selected(&mut self) -> Option<Command> {
        let row = self.rows.get(self.selected)?.clone();
        if let Some(reason) = row.locked {
            self.notice = Some((Tone::Warn, reason));
            return None;
        }
        match row.control {
            Control::Toggle(_) | Control::Cycle(_) => self.step_selected(1),
            Control::Number {
                value, min, max, ..
            } => {
                self.mode = Mode::Edit {
                    key: row.key,
                    label: row.label,
                    buffer: value.to_string(),
                    numeric: Some((min, max)),
                    float_range: None,
                };
                None
            }
            Control::Float {
                value, min, max, ..
            } => {
                self.mode = Mode::Edit {
                    key: row.key,
                    label: row.label,
                    buffer: format!("{value:.2}"),
                    numeric: None,
                    float_range: Some((min, max)),
                };
                None
            }
            Control::Text(cur) => {
                self.mode = Mode::Edit {
                    key: row.key,
                    label: row.label,
                    buffer: cur,
                    numeric: None,
                    float_range: None,
                };
                None
            }
            Control::Pick(kind) => {
                let (title, choices) = self.build_picker_choices(&kind);
                self.mode = Mode::Choose {
                    title,
                    kind,
                    choices,
                    filter: String::new(),
                    selected: 0,
                };
                None
            }
            Control::Action(action) => match action {
                PanelAction::SwitchScope => {
                    self.toggle_scope();
                    None
                }
                PanelAction::TestConnections => Some(Command::TestConnections),
                PanelAction::ResetConfig => {
                    self.mode = Mode::ConfirmReset;
                    None
                }
                PanelAction::ResetState => Some(Command::ResetState),
                PanelAction::CreateQuickProfile(role) => self.create_profile_from_catalog(role),
                PanelAction::DeleteProfile(name) => Some(Command::DeleteProfile {
                    scope: self.scope,
                    name,
                }),
                PanelAction::ToggleProfileRalph(name) => {
                    self.mutate_profile(&name, |p| p.ralph_enabled = !p.ralph_enabled)
                }
                PanelAction::ToggleProfileArbitratorSubstitute(name) => {
                    self.mutate_profile(&name, |p| {
                        p.allow_arbitrator_as_substitute_advisor =
                            !p.allow_arbitrator_as_substitute_advisor;
                    })
                }
                PanelAction::CycleProfileContext(name) => self.mutate_profile(&name, |p| {
                    p.context_policy = match p.context_policy {
                        ContextStrategy::Continue => ContextStrategy::Compact,
                        ContextStrategy::Compact => ContextStrategy::FreshSession,
                        ContextStrategy::FreshSession => ContextStrategy::Continue,
                    };
                }),
                PanelAction::CycleProfileAdvisorPolicy(name) => self.mutate_profile(&name, |p| {
                    let idx = advisor::Policy::ALL
                        .iter()
                        .position(|pol| *pol == p.advisor_policy)
                        .unwrap_or(2);
                    p.advisor_policy = advisor::Policy::ALL[(idx + 1) % advisor::Policy::ALL.len()];
                }),
            },
            Control::Static => None,
        }
    }

    fn reset_selected_row(&mut self) -> Option<Command> {
        let row = self.rows.get(self.selected)?.clone();
        if row.key.is_empty() || matches!(row.control, Control::Static | Control::Action(_)) {
            return None;
        }
        Some(Command::Apply {
            scope: self.scope,
            edits: vec![AutoEdit::Unset(row.key)],
        })
    }

    fn mutate_profile(
        &mut self,
        name: &str,
        f: impl FnOnce(&mut EngineeringProfile),
    ) -> Option<Command> {
        let mut prof = self.overview.settings.profiles.get(name)?.clone();
        f(&mut prof);
        Some(Command::UpsertProfile {
            scope: self.scope,
            profile: Box::new(prof),
        })
    }

    fn create_profile_from_catalog(&mut self, role: ProfileRole) -> Option<Command> {
        let models = authenticated_models(&self.catalog, false);
        let Some(first) = models.first() else {
            self.notice = Some((
                Tone::Warn,
                "No authenticated model available in catalog. Run /login first.".to_owned(),
            ));
            return None;
        };
        let auth = self.catalog.auth_overview(&first.provider).active;
        let thinking = stream::clamp_thinking_level(
            first,
            match role {
                ProfileRole::Simple => llm::THINKING_LOW,
                ProfileRole::Architecture | ProfileRole::Audit | ProfileRole::Specialist => {
                    llm::THINKING_HIGH
                }
                _ => llm::THINKING_MEDIUM,
            },
        );
        let (min_c, max_c, cats, ralph, ctx) = match role {
            ProfileRole::Simple => (
                1,
                2,
                vec![
                    TaskCategory::GeneralQuestion,
                    TaskCategory::SimpleModification,
                    TaskCategory::Documentation,
                ],
                false,
                ContextStrategy::Continue,
            ),
            ProfileRole::Sustained => (
                2,
                4,
                vec![
                    TaskCategory::RoutineImplementation,
                    TaskCategory::ProjectContinuation,
                    TaskCategory::NewApplication,
                    TaskCategory::BugInvestigation,
                    TaskCategory::TestingVerification,
                ],
                true,
                ContextStrategy::Compact,
            ),
            ProfileRole::Architecture => (
                4,
                5,
                vec![
                    TaskCategory::ArchitecturePlanning,
                    TaskCategory::NewApplication,
                ],
                false,
                ContextStrategy::FreshSession,
            ),
            ProfileRole::Audit => (
                3,
                5,
                vec![TaskCategory::IndependentAudit],
                false,
                ContextStrategy::FreshSession,
            ),
            ProfileRole::Hardening => (
                3,
                5,
                vec![
                    TaskCategory::FeatureFreezeHardening,
                    TaskCategory::PerformanceOptimization,
                ],
                true,
                ContextStrategy::FreshSession,
            ),
            ProfileRole::Specialist => (
                4,
                5,
                vec![
                    TaskCategory::ComplexDebugging,
                    TaskCategory::PerformanceOptimization,
                ],
                false,
                ContextStrategy::FreshSession,
            ),
            ProfileRole::Custom => (1, 5, Vec::new(), false, ContextStrategy::Continue),
        };
        let profile = EngineeringProfile {
            name: role.as_str().to_owned(),
            description: format!("{} engineering profile", role.as_str()),
            role,
            categories: cats,
            min_complexity: min_c,
            max_complexity: max_c,
            executor: RoleTarget::new(&first.provider, &first.id, thinking, auth),
            ralph_enabled: ralph,
            context_policy: ctx,
            ..EngineeringProfile::default()
        };
        Some(Command::UpsertProfile {
            scope: self.scope,
            profile: Box::new(profile),
        })
    }

    fn build_picker_choices(&self, kind: &PickKind) -> (String, Vec<Choice>) {
        match kind {
            PickKind::DecisionModel => {
                let choices = match self.overview.settings.decision.provider {
                    DecisionProvider::TypeSafe => vec![
                        Choice {
                            value: "jev-latest".to_owned(),
                            label: "jev-latest".to_owned(),
                            detail: "Alias -> jev-1.14.0 ($0.042/M input, $0 output)".to_owned(),
                            unavailable: None,
                        },
                        Choice {
                            value: "jev-1.14.0".to_owned(),
                            label: "jev-1.14.0".to_owned(),
                            detail: "Pinned Jev 1.14 structured decision model".to_owned(),
                            unavailable: None,
                        },
                        Choice {
                            value: "jev-1.13.0".to_owned(),
                            label: "jev-1.13.0".to_owned(),
                            detail: "Pinned Jev 1.13 structured decision model".to_owned(),
                            unavailable: None,
                        },
                    ],
                    DecisionProvider::OpenRouter => vec![
                        Choice {
                            value: "~typesafe/jev-latest".to_owned(),
                            label: "~typesafe/jev-latest".to_owned(),
                            detail: "OpenRouter alias -> latest TypeSafe Jev".to_owned(),
                            unavailable: None,
                        },
                        Choice {
                            value: "typesafe/jev-1.14".to_owned(),
                            label: "typesafe/jev-1.14".to_owned(),
                            detail: "OpenRouter pinned Jev 1.14 ($0.042/M input)".to_owned(),
                            unavailable: None,
                        },
                        Choice {
                            value: "typesafe/jev-1.13".to_owned(),
                            label: "typesafe/jev-1.13".to_owned(),
                            detail: "OpenRouter pinned Jev 1.13".to_owned(),
                            unavailable: None,
                        },
                    ],
                };
                ("Choose Jev decision model".to_owned(), choices)
            }
            PickKind::SummarizerModel => {
                let models = authenticated_models(&self.catalog, true);
                let mut choices: Vec<Choice> = models
                    .into_iter()
                    .filter(|m| m.provider != "typesafe" && !m.id.contains("jev"))
                    .map(|m| {
                        let billing = model_billing_label(&self.catalog, &m.provider);
                        Choice {
                            value: format!("{}/{}", m.provider, m.id),
                            label: format!("{}/{}", m.provider, m.id),
                            detail: format!("{} · {}", m.name, billing),
                            unavailable: None,
                        }
                    })
                    .collect();
                if choices.is_empty() {
                    choices.push(Choice {
                        value: String::new(),
                        label: "(no authenticated native API models)".to_owned(),
                        detail: "Run /login <provider> to configure a native API model".to_owned(),
                        unavailable: Some("No native API credentials configured.".to_owned()),
                    });
                }
                (
                    "Choose inexpensive context summarizer model (native API)".to_owned(),
                    choices,
                )
            }
            PickKind::ProfilePick { .. } => {
                let mut choices = vec![Choice {
                    value: String::new(),
                    label: "(none)".to_owned(),
                    detail: "Clear profile reference".to_owned(),
                    unavailable: None,
                }];
                for p in self.overview.settings.profiles.values() {
                    choices.push(Choice {
                        value: p.name.clone(),
                        label: p.name.clone(),
                        detail: format!("{} · {}", p.role.as_str(), p.executor.reference()),
                        unavailable: None,
                    });
                }
                ("Choose engineering profile".to_owned(), choices)
            }
            PickKind::NewProfileExecutor
            | PickKind::EditProfileExecutor(_)
            | PickKind::EditProfileAdvisor(_)
            | PickKind::EditProfileAdvisorFallback(_)
            | PickKind::EditProfileArbitrator(_) => {
                let require_ro = matches!(kind, PickKind::EditProfileArbitrator(_));
                let models = authenticated_models(&self.catalog, false);
                let mut choices: Vec<Choice> = Vec::new();
                if matches!(
                    kind,
                    PickKind::EditProfileAdvisor(_)
                        | PickKind::EditProfileAdvisorFallback(_)
                        | PickKind::EditProfileArbitrator(_)
                ) {
                    choices.push(Choice {
                        value: String::new(),
                        label: "(disabled)".to_owned(),
                        detail: "Disable / clear this role on the profile".to_owned(),
                        unavailable: None,
                    });
                }
                for m in models {
                    let unavailable = if require_ro {
                        advisor::arbitrator_read_only_limitation(&m.provider).map(str::to_owned)
                    } else {
                        None
                    };
                    let billing = model_billing_label(&self.catalog, &m.provider);
                    let levels = stream::supported_thinking_levels(&m).join("/");
                    choices.push(Choice {
                        value: format!("{}/{}", m.provider, m.id),
                        label: format!("{}/{}", m.provider, m.id),
                        detail: format!("{billing} · thinking: {levels}"),
                        unavailable,
                    });
                }
                (
                    "Choose model from authenticated catalog".to_owned(),
                    choices,
                )
            }
            PickKind::EditSummarizerThinking => {
                let s = &self.overview.settings.summarizer;
                self.build_thinking_picker_choices("Summarizer", &s.provider, &s.model)
            }
            PickKind::EditProfileExecutorThinking(name) => {
                let target = self
                    .overview
                    .settings
                    .profiles
                    .get(name)
                    .map(|p| (&p.executor.provider[..], &p.executor.model[..]))
                    .unwrap_or(("", ""));
                self.build_thinking_picker_choices(&format!("{name} executor"), target.0, target.1)
            }
            PickKind::EditProfileAdvisorThinking(name) => {
                let target = self
                    .overview
                    .settings
                    .profiles
                    .get(name)
                    .and_then(|p| p.advisor.as_ref())
                    .map(|t| (&t.provider[..], &t.model[..]))
                    .unwrap_or(("", ""));
                self.build_thinking_picker_choices(&format!("{name} advisor"), target.0, target.1)
            }
            PickKind::EditProfileAdvisorFallbackThinking(name) => {
                let target = self
                    .overview
                    .settings
                    .profiles
                    .get(name)
                    .and_then(|p| p.advisor_fallback.as_ref())
                    .map(|t| (&t.provider[..], &t.model[..]))
                    .unwrap_or(("", ""));
                self.build_thinking_picker_choices(
                    &format!("{name} advisor fallback"),
                    target.0,
                    target.1,
                )
            }
            PickKind::EditProfileArbitratorThinking(name) => {
                let target = self
                    .overview
                    .settings
                    .profiles
                    .get(name)
                    .and_then(|p| p.arbitrator.as_ref())
                    .map(|t| (&t.provider[..], &t.model[..]))
                    .unwrap_or(("", ""));
                self.build_thinking_picker_choices(
                    &format!("{name} arbitrator"),
                    target.0,
                    target.1,
                )
            }
        }
    }

    fn build_thinking_picker_choices(
        &self,
        role_label: &str,
        provider: &str,
        model_id: &str,
    ) -> (String, Vec<Choice>) {
        if provider.trim().is_empty() || model_id.trim().is_empty() {
            return (
                format!("Thinking effort for {role_label}"),
                vec![Choice {
                    value: String::new(),
                    label: "(configure model first)".to_owned(),
                    detail: "Select a provider/model before configuring thinking effort."
                        .to_owned(),
                    unavailable: Some("No model configured for this role yet.".to_owned()),
                }],
            );
        }
        if let Some(model) = self.catalog.model(provider, model_id) {
            let levels = stream::supported_thinking_levels(&model);
            let choices = levels
                .into_iter()
                .map(|lvl| {
                    let mapped = model
                        .thinking_level_map
                        .get(&lvl)
                        .and_then(|opt| opt.as_deref());
                    let detail = match mapped {
                        Some(wire) if wire != lvl => format!(
                            "Supported by {provider}/{model_id} (provider effort: `{wire}`)"
                        ),
                        Some(wire) => format!(
                            "Supported by {provider}/{model_id} (provider effort: `{wire}`)"
                        ),
                        None if lvl == llm::THINKING_OFF => {
                            format!("Reasoning disabled for {provider}/{model_id}")
                        }
                        None => format!("Supported by {provider}/{model_id}"),
                    };
                    Choice {
                        value: lvl.clone(),
                        label: lvl,
                        detail,
                        unavailable: None,
                    }
                })
                .collect();
            (
                format!("Thinking effort for {role_label} ({provider}/{model_id})"),
                choices,
            )
        } else {
            (
                format!("Thinking effort for {role_label} ({provider}/{model_id})"),
                vec![
                    Choice {
                        value: String::new(),
                        label: "(provider default)".to_owned(),
                        detail: format!(
                            "Capability metadata unavailable for {provider}/{model_id}; omit explicit effort so the provider uses its default."
                        ),
                        unavailable: None,
                    },
                    Choice {
                        value: String::new(),
                        label: "(capabilities unavailable in catalog)".to_owned(),
                        detail: format!(
                            "Model {provider}/{model_id} is not in the catalog; unsupported generic thinking levels are withheld."
                        ),
                        unavailable: Some(format!(
                            "No capability metadata for {provider}/{model_id}; configure a catalog model or use provider default."
                        )),
                    },
                ],
            )
        }
    }

    fn apply_pick(&mut self, kind: PickKind, value: String) -> Option<Command> {
        match kind {
            PickKind::DecisionModel => {
                if is_jev_router_model(&value) {
                    self.notice = Some((
                        Tone::Bad,
                        "Jev Router is not permitted; pick a Jev structured decision model."
                            .to_owned(),
                    ));
                    return None;
                }
                Some(Command::Apply {
                    scope: self.scope,
                    edits: vec![AutoEdit::Set("decision.model".to_owned(), json!(value))],
                })
            }
            PickKind::SummarizerModel => {
                let (prov, model) = value.split_once('/')?;
                let auth = self.catalog.auth_overview(prov).active;
                let current_thinking = self.overview.settings.summarizer.thinking.clone();
                let desired = if current_thinking.trim().is_empty() {
                    llm::THINKING_OFF
                } else {
                    current_thinking.trim()
                };
                let thinking = self
                    .catalog
                    .model(prov, model)
                    .map(|m| stream::clamp_thinking_level(&m, desired))
                    .unwrap_or_default();
                let mut edits = vec![
                    AutoEdit::Set("summarizer.enabled".to_owned(), json!(true)),
                    AutoEdit::Set("summarizer.provider".to_owned(), json!(prov)),
                    AutoEdit::Set("summarizer.model".to_owned(), json!(model)),
                    AutoEdit::Set("summarizer.thinking".to_owned(), json!(thinking)),
                ];
                if let Some(m) = auth {
                    edits.push(AutoEdit::Set(
                        "summarizer.auth".to_owned(),
                        json!(m.as_str()),
                    ));
                }
                Some(Command::Apply {
                    scope: self.scope,
                    edits,
                })
            }
            PickKind::EditSummarizerThinking => Some(Command::Apply {
                scope: self.scope,
                edits: vec![AutoEdit::Set(
                    "summarizer.thinking".to_owned(),
                    json!(value),
                )],
            }),
            PickKind::ProfilePick { key } => {
                let edit = if value.is_empty() {
                    AutoEdit::Unset(key)
                } else {
                    AutoEdit::Set(key, json!(value))
                };
                Some(Command::Apply {
                    scope: self.scope,
                    edits: vec![edit],
                })
            }
            PickKind::EditProfileExecutor(name) => {
                let (prov, model) = value.split_once('/')?;
                let auth = self.catalog.auth_overview(prov).active;
                let existing = self
                    .overview
                    .settings
                    .profiles
                    .get(&name)
                    .map(|p| p.executor.thinking.clone())
                    .unwrap_or_default();
                let desired = if existing.trim().is_empty() {
                    llm::THINKING_MEDIUM
                } else {
                    existing.trim()
                };
                let thinking = self
                    .catalog
                    .model(prov, model)
                    .map(|m| stream::clamp_thinking_level(&m, desired))
                    .unwrap_or_else(|| existing);
                self.mutate_profile(&name, |p| {
                    p.executor = RoleTarget::new(prov, model, thinking, auth);
                })
            }
            PickKind::EditProfileExecutorThinking(name) => self.mutate_profile(&name, |p| {
                p.executor.thinking = value;
            }),
            PickKind::EditProfileAdvisor(name) => {
                if value.is_empty() {
                    return self.mutate_profile(&name, |p| {
                        p.advisor_enabled = false;
                        p.advisor = None;
                    });
                }
                let (prov, model) = value.split_once('/')?;
                let auth = self.catalog.auth_overview(prov).active;
                let existing = self
                    .overview
                    .settings
                    .profiles
                    .get(&name)
                    .and_then(|p| p.advisor.as_ref())
                    .map(|a| a.thinking.clone())
                    .unwrap_or_default();
                let desired = if existing.trim().is_empty() {
                    llm::THINKING_HIGH
                } else {
                    existing.trim()
                };
                let thinking = self
                    .catalog
                    .model(prov, model)
                    .map(|m| stream::clamp_thinking_level(&m, desired))
                    .unwrap_or_else(|| existing);
                self.mutate_profile(&name, |p| {
                    p.advisor_enabled = true;
                    p.advisor = Some(RoleTarget::new(prov, model, thinking, auth));
                })
            }
            PickKind::EditProfileAdvisorThinking(name) => self.mutate_profile(&name, |p| {
                if let Some(adv) = p.advisor.as_mut() {
                    adv.thinking = value;
                }
            }),
            PickKind::EditProfileAdvisorFallback(name) => {
                if value.is_empty() {
                    return self.mutate_profile(&name, |p| {
                        p.advisor_fallback = None;
                    });
                }
                let (prov, model) = value.split_once('/')?;
                let auth = self.catalog.auth_overview(prov).active;
                let existing = self
                    .overview
                    .settings
                    .profiles
                    .get(&name)
                    .and_then(|p| p.advisor_fallback.as_ref())
                    .map(|a| a.thinking.clone())
                    .unwrap_or_default();
                let desired = if existing.trim().is_empty() {
                    llm::THINKING_HIGH
                } else {
                    existing.trim()
                };
                let thinking = self
                    .catalog
                    .model(prov, model)
                    .map(|m| stream::clamp_thinking_level(&m, desired))
                    .unwrap_or_else(|| existing);
                self.mutate_profile(&name, |p| {
                    p.advisor_fallback = Some(RoleTarget::new(prov, model, thinking, auth));
                })
            }
            PickKind::EditProfileAdvisorFallbackThinking(name) => self.mutate_profile(&name, |p| {
                if let Some(fb) = p.advisor_fallback.as_mut() {
                    fb.thinking = value;
                }
            }),
            PickKind::EditProfileArbitrator(name) => {
                if value.is_empty() {
                    return self.mutate_profile(&name, |p| {
                        p.arbitrator_enabled = false;
                        p.arbitrator = None;
                    });
                }
                let (prov, model) = value.split_once('/')?;
                let auth = self.catalog.auth_overview(prov).active;
                let existing = self
                    .overview
                    .settings
                    .profiles
                    .get(&name)
                    .and_then(|p| p.arbitrator.as_ref())
                    .map(|a| a.thinking.clone())
                    .unwrap_or_default();
                let desired = if existing.trim().is_empty() {
                    llm::THINKING_HIGH
                } else {
                    existing.trim()
                };
                let thinking = self
                    .catalog
                    .model(prov, model)
                    .map(|m| stream::clamp_thinking_level(&m, desired))
                    .unwrap_or_else(|| existing);
                self.mutate_profile(&name, |p| {
                    p.arbitrator_enabled = true;
                    p.arbitrator = Some(RoleTarget::new(prov, model, thinking, auth));
                })
            }
            PickKind::EditProfileArbitratorThinking(name) => self.mutate_profile(&name, |p| {
                if let Some(arb) = p.arbitrator.as_mut() {
                    arb.thinking = value;
                }
            }),
            PickKind::NewProfileExecutor => {
                let (prov, model) = value.split_once('/')?;
                let auth = self.catalog.auth_overview(prov).active;
                let thinking = self
                    .catalog
                    .model(prov, model)
                    .map(|m| stream::clamp_thinking_level(&m, llm::THINKING_MEDIUM))
                    .unwrap_or_default();
                let name = format!("profile-{}", self.overview.settings.profiles.len() + 1);
                Some(Command::UpsertProfile {
                    scope: self.scope,
                    profile: Box::new(EngineeringProfile {
                        name,
                        description: "Custom engineering profile".to_owned(),
                        role: ProfileRole::Custom,
                        executor: RoleTarget::new(prov, model, thinking, auth),
                        ..EngineeringProfile::default()
                    }),
                })
            }
        }
    }

    fn rebuild(&mut self) {
        let mut rows = Vec::new();
        let s = &self.overview.settings;
        match self.tab {
            PanelTab::Settings => {
                rows.push(section_row("Mode & Scope"));
                rows.push(Row {
                    key: "mode".to_owned(),
                    section: false,
                    label: "Operating mode".to_owned(),
                    value: s.mode.title().to_owned(),
                    tag: String::new(),
                    tone: match s.mode {
                        OperatingMode::Manual => Tone::Muted,
                        OperatingMode::Assisted => Tone::Accent,
                        OperatingMode::Full => Tone::Good,
                    },
                    detail: "Manual (disabled, default), Assisted Auto (approves consequential transitions), or Full Auto (automatic within configured policy).".to_owned(),
                    control: Control::Cycle(
                        OperatingMode::ALL
                            .into_iter()
                            .map(|m| Choice {
                                value: m.as_str().to_owned(),
                                label: m.title().to_owned(),
                                detail: String::new(),
                                unavailable: None,
                            })
                            .collect(),
                    ),
                    locked: None,
                });
                rows.push(Row {
                    key: String::new(),
                    section: false,
                    label: "Editing scope".to_owned(),
                    value: match self.scope {
                        Scope::Global => "Global (~/.goshcoder/agent/auto.json)".to_owned(),
                        Scope::Project => "Project (.goshcoder/auto.json)".to_owned(),
                    },
                    tag: "[s]".to_owned(),
                    tone: Tone::Normal,
                    detail:
                        "Switch between global defaults and trusted project-specific overrides."
                            .to_owned(),
                    control: Control::Action(PanelAction::SwitchScope),
                    locked: None,
                });

                rows.push(section_row("Jev Decision Engine"));
                rows.push(Row {
                    key: "decision.provider".to_owned(),
                    section: false,
                    label: "Decision provider".to_owned(),
                    value: s.decision.provider.title().to_owned(),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "TypeSafe direct (POST /v1/systemone) or OpenRouter Decisions API (POST /api/alpha/decisions)."
                        .to_owned(),
                    control: Control::Cycle(
                        DecisionProvider::ALL
                            .into_iter()
                            .map(|p| Choice {
                                value: p.as_str().to_owned(),
                                label: p.title().to_owned(),
                                detail: String::new(),
                                unavailable: None,
                            })
                            .collect(),
                    ),
                    locked: None,
                });
                rows.push(Row {
                    key: "decision.model".to_owned(),
                    section: false,
                    label: "Decision model".to_owned(),
                    value: s.decision.model.clone(),
                    tag: "[Enter]".to_owned(),
                    tone: if is_jev_router_model(&s.decision.model) {
                        Tone::Bad
                    } else {
                        Tone::Accent
                    },
                    detail: "Structured Jev decision model (jev-latest, jev-1.14.0, ~typesafe/jev-latest). Jev Router is rejected.".to_owned(),
                    control: Control::Pick(PickKind::DecisionModel),
                    locked: None,
                });
                if s.decision.provider == DecisionProvider::OpenRouter {
                    rows.push(Row {
                        key: "decision.openrouterSurface".to_owned(),
                        section: false,
                        label: "OpenRouter API surface".to_owned(),
                        value: s.decision.openrouter_surface.as_str().to_owned(),
                        tag: String::new(),
                        tone: Tone::Normal,
                        detail: "decisions (POST /api/alpha/decisions) or system-one (POST /api/v1/systemone)."
                            .to_owned(),
                        control: Control::Cycle(
                            OpenRouterSurface::ALL
                                .into_iter()
                                .map(|sf| Choice {
                                    value: sf.as_str().to_owned(),
                                    label: sf.as_str().to_owned(),
                                    detail: String::new(),
                                    unavailable: None,
                                })
                                .collect(),
                        ),
                        locked: None,
                    });
                }
                rows.push(Row {
                    key: "decision.endpoint".to_owned(),
                    section: false,
                    label: "Custom API endpoint".to_owned(),
                    value: s
                        .decision
                        .endpoint
                        .clone()
                        .unwrap_or_else(|| "(provider default)".to_owned()),
                    tag: String::new(),
                    tone: if s.decision.endpoint.is_some() {
                        Tone::Accent
                    } else {
                        Tone::Muted
                    },
                    detail: "Optional official endpoint override (leave empty to use the provider default; HTTPS required except loopback).".to_owned(),
                    control: Control::Text(s.decision.endpoint.clone().unwrap_or_default()),
                    locked: None,
                });
                rows.push(Row {
                    key: "decision.confidenceThreshold".to_owned(),
                    section: false,
                    label: "Confidence threshold".to_owned(),
                    value: format!("{:.2}", s.decision.confidence_threshold),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail:
                        "Minimum Jev calibrated confidence (0.10–0.99) for routine transitions."
                            .to_owned(),
                    control: Control::Float {
                        value: s.decision.confidence_threshold,
                        min: 0.10,
                        max: 0.99,
                        step: 0.05,
                    },
                    locked: None,
                });
                rows.push(Row {
                    key: "decision.highImpactConfidenceThreshold".to_owned(),
                    section: false,
                    label: "High-impact confidence".to_owned(),
                    value: format!("{:.2}", s.decision.high_impact_confidence_threshold),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "Higher confidence bar required for fresh sessions, audits, and specialist escalation."
                        .to_owned(),
                    control: Control::Float {
                        value: s.decision.high_impact_confidence_threshold,
                        min: 0.20,
                        max: 0.99,
                        step: 0.05,
                    },
                    locked: None,
                });
                rows.push(Row {
                    key: "decision.maxDecisionsPerTask".to_owned(),
                    section: false,
                    label: "Max decisions / task".to_owned(),
                    value: s.decision.max_decisions_per_task.to_string(),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "Caps Jev calls per engineering task to bound orchestration overhead."
                        .to_owned(),
                    control: Control::Number {
                        value: u64::from(s.decision.max_decisions_per_task),
                        min: 0,
                        max: 500,
                        step: 4,
                    },
                    locked: None,
                });
                rows.push(Row {
                    key: "decision.onFailure".to_owned(),
                    section: false,
                    label: "On low confidence / failure".to_owned(),
                    value: s.decision.on_failure.as_str().to_owned(),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "Policy when Jev is uncertain or unreachable: retain-current, conservative-fallback, or pause."
                        .to_owned(),
                    control: Control::Cycle(
                        DecisionFailurePolicy::ALL
                            .into_iter()
                            .map(|f| Choice {
                                value: f.as_str().to_owned(),
                                label: f.as_str().to_owned(),
                                detail: String::new(),
                                unavailable: None,
                            })
                            .collect(),
                    ),
                    locked: None,
                });
                rows.push(Row {
                    key: "decision.allowShadowExternal".to_owned(),
                    section: false,
                    label: "Allow external shadow eval".to_owned(),
                    value: bool_label(s.decision.allow_shadow_external),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "Explicit opt-in before `/auto shadow` may send historical session prompts to an external provider."
                        .to_owned(),
                    control: Control::Toggle(s.decision.allow_shadow_external),
                    locked: None,
                });

                rows.push(section_row("Independent Context Summarizer"));
                rows.push(Row {
                    key: "summarizer.enabled".to_owned(),
                    section: false,
                    label: "Summarizer enabled".to_owned(),
                    value: bool_label(s.summarizer.enabled),
                    tag: String::new(),
                    tone: if s.summarizer.enabled {
                        Tone::Good
                    } else {
                        Tone::Muted
                    },
                    detail: "Uses an independently configured inexpensive generative model (never Jev, zero tools) for handovers and compaction."
                        .to_owned(),
                    control: Control::Toggle(s.summarizer.enabled),
                    locked: None,
                });
                rows.push(Row {
                    key: "summarizer.model".to_owned(),
                    section: false,
                    label: "Summarizer model".to_owned(),
                    value: if s.summarizer.is_configured() {
                        format!("{}/{}", s.summarizer.provider, s.summarizer.model)
                    } else {
                        "(unconfigured)".to_owned()
                    },
                    tag: "[Enter]".to_owned(),
                    tone: Tone::Normal,
                    detail:
                        "Select an inexpensive native API model from your authenticated catalog."
                            .to_owned(),
                    control: Control::Pick(PickKind::SummarizerModel),
                    locked: None,
                });
                rows.push(Row {
                    key: "summarizer.thinking".to_owned(),
                    section: false,
                    label: "Summarizer thinking".to_owned(),
                    value: thinking_value_label(
                        &self.catalog,
                        &s.summarizer.provider,
                        &s.summarizer.model,
                        &s.summarizer.thinking,
                    ),
                    tag: "[Enter]".to_owned(),
                    tone: Tone::Normal,
                    detail: thinking_detail_label(
                        &self.catalog,
                        &s.summarizer.provider,
                        &s.summarizer.model,
                        &s.summarizer.thinking,
                    ),
                    control: Control::Pick(PickKind::EditSummarizerThinking),
                    locked: (!s.summarizer.is_configured())
                        .then(|| "Configure a summarizer model first.".to_owned()),
                });
                rows.push(Row {
                    key: "summarizer.onFailure".to_owned(),
                    section: false,
                    label: "Summarizer failure policy".to_owned(),
                    value: s.summarizer.on_failure.as_str().to_owned(),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "pause, abort-transition, or authoritative-state-only.".to_owned(),
                    control: Control::Cycle(
                        SummarizerFailurePolicy::ALL
                            .into_iter()
                            .map(|p| Choice {
                                value: p.as_str().to_owned(),
                                label: p.as_str().to_owned(),
                                detail: String::new(),
                                unavailable: None,
                            })
                            .collect(),
                    ),
                    locked: None,
                });

                rows.push(section_row("Periodic Audits, Rotation & Escalation"));
                rows.push(Row {
                    key: "audit.enabled".to_owned(),
                    section: false,
                    label: "Independent audits".to_owned(),
                    value: bool_label(s.audit.enabled),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "Periodic fresh-session independent audits followed by hardening and automatic return to development."
                        .to_owned(),
                    control: Control::Toggle(s.audit.enabled),
                    locked: None,
                });
                rows.push(Row {
                    key: "audit.everyNRalphIterations".to_owned(),
                    section: false,
                    label: "Audit every N Ralph iters".to_owned(),
                    value: s.audit.every_n_ralph_iterations.to_string(),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail:
                        "Completed Ralph iterations between periodic independent audits (0 = off)."
                            .to_owned(),
                    control: Control::Number {
                        value: s.audit.every_n_ralph_iterations,
                        min: 0,
                        max: 200,
                        step: 2,
                    },
                    locked: None,
                });
                rows.push(Row {
                    key: "audit.auditProfile".to_owned(),
                    section: false,
                    label: "Audit profile".to_owned(),
                    value: s
                        .audit
                        .audit_profile
                        .clone()
                        .unwrap_or_else(|| "(auto by role)".to_owned()),
                    tag: "[Enter]".to_owned(),
                    tone: Tone::Normal,
                    detail: "Profile used for independent fresh-context audits.".to_owned(),
                    control: Control::Pick(PickKind::ProfilePick {
                        key: "audit.auditProfile".to_owned(),
                    }),
                    locked: None,
                });
                rows.push(Row {
                    key: "audit.hardeningProfile".to_owned(),
                    section: false,
                    label: "Hardening profile".to_owned(),
                    value: s
                        .audit
                        .hardening_profile
                        .clone()
                        .unwrap_or_else(|| "(auto by role)".to_owned()),
                    tag: "[Enter]".to_owned(),
                    tone: Tone::Normal,
                    detail: "Profile used to fix confirmed audit defects during feature-freeze hardening."
                        .to_owned(),
                    control: Control::Pick(PickKind::ProfilePick {
                        key: "audit.hardeningProfile".to_owned(),
                    }),
                    locked: None,
                });
                rows.push(Row {
                    key: "rotation.compactAtPercent".to_owned(),
                    section: false,
                    label: "Auto-compact context %".to_owned(),
                    value: format!("{}%", s.rotation.compact_at_percent),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "Active context occupancy threshold (never cumulative tokens) triggering compaction."
                        .to_owned(),
                    control: Control::Number {
                        value: u64::from(s.rotation.compact_at_percent),
                        min: 30,
                        max: 95,
                        step: 5,
                    },
                    locked: None,
                });
                rows.push(Row {
                    key: "escalation.enabled".to_owned(),
                    section: false,
                    label: "Specialist escalation".to_owned(),
                    value: bool_label(s.escalation.enabled),
                    tag: String::new(),
                    tone: Tone::Normal,
                    detail: "Allows bounded escalation to a specialist profile on genuine technical stalls."
                        .to_owned(),
                    control: Control::Toggle(s.escalation.enabled),
                    locked: None,
                });

                rows.push(section_row("Actions"));
                rows.push(Row {
                    key: String::new(),
                    section: false,
                    label: "Test Jev & summarizer connectivity".to_owned(),
                    value: "[t]".to_owned(),
                    tag: String::new(),
                    tone: Tone::Accent,
                    detail: "Sends a single structured smoke decision to Jev and verifies configured summarizer."
                        .to_owned(),
                    control: Control::Action(PanelAction::TestConnections),
                    locked: None,
                });
                rows.push(Row {
                    key: String::new(),
                    section: false,
                    label: "Reset Auto Mode lifecycle state".to_owned(),
                    value: "reset state".to_owned(),
                    tag: String::new(),
                    tone: Tone::Warn,
                    detail: "Clears workspace phase, overrides, cache, and history while preserving saved config."
                        .to_owned(),
                    control: Control::Action(PanelAction::ResetState),
                    locked: None,
                });
                rows.push(Row {
                    key: String::new(),
                    section: false,
                    label: "Reset settings in active scope".to_owned(),
                    value: "clear layer".to_owned(),
                    tag: String::new(),
                    tone: Tone::Warn,
                    detail:
                        "Removes all Auto Mode settings from the selected Global or Project layer."
                            .to_owned(),
                    control: Control::Action(PanelAction::ResetConfig),
                    locked: None,
                });
            }
            PanelTab::Profiles => {
                rows.push(section_row("Quick Add Profile From Authenticated Catalog"));
                for role in [
                    ProfileRole::Simple,
                    ProfileRole::Sustained,
                    ProfileRole::Architecture,
                    ProfileRole::Audit,
                    ProfileRole::Hardening,
                    ProfileRole::Specialist,
                ] {
                    rows.push(Row {
                        key: String::new(),
                        section: false,
                        label: format!("+ Add/reset `{}` profile", role.as_str()),
                        value: "[Enter]".to_owned(),
                        tag: String::new(),
                        tone: Tone::Accent,
                        detail: format!(
                            "Creates a {} profile using your first authenticated catalog model; edit executor/advisor/arbitrator below.",
                            role.as_str()
                        ),
                        control: Control::Action(PanelAction::CreateQuickProfile(role)),
                        locked: None,
                    });
                }
                rows.push(Row {
                    key: String::new(),
                    section: false,
                    label: "+ Add custom profile from catalog".to_owned(),
                    value: "[Enter]".to_owned(),
                    tag: String::new(),
                    tone: Tone::Accent,
                    detail: "Pick any native API model or official coding-agent bridge from the catalog as executor for a new custom profile.".to_owned(),
                    control: Control::Pick(PickKind::NewProfileExecutor),
                    locked: None,
                });
                rows.push(section_row("Configured Engineering Profiles"));
                if s.profiles.is_empty() {
                    rows.push(Row {
                        key: String::new(),
                        section: false,
                        label: "(no profiles configured yet)".to_owned(),
                        value: String::new(),
                        tag: String::new(),
                        tone: Tone::Muted,
                        detail: "Use the quick-add rows above or `/auto profiles add <name> <provider/model>`."
                            .to_owned(),
                        control: Control::Static,
                        locked: None,
                    });
                } else {
                    for profile in s.profiles.values() {
                        let active_badge = if !self.overview.active_profile.is_empty()
                            && profile.name == self.overview.active_profile
                        {
                            " [ACTIVE]"
                        } else {
                            ""
                        };
                        rows.push(section_row(&format!(
                            "Profile: {} ({}){active_badge}",
                            profile.name,
                            profile.role.as_str()
                        )));
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Executor".to_owned(),
                            value: profile.executor.reference(),
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: format!(
                                "Thinking: {} · Auth: {}",
                                thinking_value_label(
                                    &self.catalog,
                                    &profile.executor.provider,
                                    &profile.executor.model,
                                    &profile.executor.thinking,
                                ),
                                profile.executor.auth.map_or("auto", AuthMechanism::as_str)
                            ),
                            control: Control::Pick(PickKind::EditProfileExecutor(
                                profile.name.clone(),
                            )),
                            locked: None,
                        });
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Executor thinking".to_owned(),
                            value: thinking_value_label(
                                &self.catalog,
                                &profile.executor.provider,
                                &profile.executor.model,
                                &profile.executor.thinking,
                            ),
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: thinking_detail_label(
                                &self.catalog,
                                &profile.executor.provider,
                                &profile.executor.model,
                                &profile.executor.thinking,
                            ),
                            control: Control::Pick(PickKind::EditProfileExecutorThinking(
                                profile.name.clone(),
                            )),
                            locked: None,
                        });
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Advisor".to_owned(),
                            value: if profile.advisor_enabled {
                                profile
                                    .advisor
                                    .as_ref()
                                    .map(RoleTarget::reference)
                                    .unwrap_or_else(|| "(unset)".to_owned())
                            } else {
                                "disabled".to_owned()
                            },
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: format!("Advisor policy: {}", profile.advisor_policy.as_str()),
                            control: Control::Pick(PickKind::EditProfileAdvisor(
                                profile.name.clone(),
                            )),
                            locked: None,
                        });
                        let adv_target = profile.advisor.as_ref();
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Advisor thinking".to_owned(),
                            value: if let Some(adv) = adv_target.filter(|_| profile.advisor_enabled)
                            {
                                thinking_value_label(
                                    &self.catalog,
                                    &adv.provider,
                                    &adv.model,
                                    &adv.thinking,
                                )
                            } else {
                                "disabled".to_owned()
                            },
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: if let Some(adv) =
                                adv_target.filter(|_| profile.advisor_enabled)
                            {
                                thinking_detail_label(
                                    &self.catalog,
                                    &adv.provider,
                                    &adv.model,
                                    &adv.thinking,
                                )
                            } else {
                                "Configure an advisor model first to set advisor thinking effort."
                                    .to_owned()
                            },
                            control: Control::Pick(PickKind::EditProfileAdvisorThinking(
                                profile.name.clone(),
                            )),
                            locked: (!profile.advisor_enabled || adv_target.is_none())
                                .then(|| "Enable and select an advisor model first.".to_owned()),
                        });
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Advisor policy".to_owned(),
                            value: profile.advisor_policy.as_str().to_owned(),
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: "Cycle advisor oversight policy for this profile (off / light / standard / strict).".to_owned(),
                            control: Control::Action(PanelAction::CycleProfileAdvisorPolicy(
                                profile.name.clone(),
                            )),
                            locked: None,
                        });
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Advisor fallback".to_owned(),
                            value: profile
                                .advisor_fallback
                                .as_ref()
                                .map(RoleTarget::reference)
                                .unwrap_or_else(|| "none".to_owned()),
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: "Optional explicit substitute advisor when primary advisor is unavailable.".to_owned(),
                            control: Control::Pick(PickKind::EditProfileAdvisorFallback(
                                profile.name.clone(),
                            )),
                            locked: (!profile.advisor_enabled)
                                .then(|| "Enable advisor first.".to_owned()),
                        });
                        if let Some(fb) = profile.advisor_fallback.as_ref() {
                            rows.push(Row {
                                key: String::new(),
                                section: false,
                                label: "  Fallback thinking".to_owned(),
                                value: thinking_value_label(
                                    &self.catalog,
                                    &fb.provider,
                                    &fb.model,
                                    &fb.thinking,
                                ),
                                tag: "[Enter]".to_owned(),
                                tone: Tone::Normal,
                                detail: thinking_detail_label(
                                    &self.catalog,
                                    &fb.provider,
                                    &fb.model,
                                    &fb.thinking,
                                ),
                                control: Control::Pick(
                                    PickKind::EditProfileAdvisorFallbackThinking(
                                        profile.name.clone(),
                                    ),
                                ),
                                locked: None,
                            });
                        }
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Arbitrator".to_owned(),
                            value: if profile.arbitrator_enabled {
                                profile
                                    .arbitrator
                                    .as_ref()
                                    .map(RoleTarget::reference)
                                    .unwrap_or_else(|| "(unset)".to_owned())
                            } else {
                                "disabled".to_owned()
                            },
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: "Independent read-only deadlock arbitrator.".to_owned(),
                            control: Control::Pick(PickKind::EditProfileArbitrator(
                                profile.name.clone(),
                            )),
                            locked: None,
                        });
                        let arb_target = profile.arbitrator.as_ref();
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Arbitrator thinking".to_owned(),
                            value: if let Some(arb) =
                                arb_target.filter(|_| profile.arbitrator_enabled)
                            {
                                thinking_value_label(
                                    &self.catalog,
                                    &arb.provider,
                                    &arb.model,
                                    &arb.thinking,
                                )
                            } else {
                                "disabled".to_owned()
                            },
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: if let Some(arb) =
                                arb_target.filter(|_| profile.arbitrator_enabled)
                            {
                                thinking_detail_label(
                                    &self.catalog,
                                    &arb.provider,
                                    &arb.model,
                                    &arb.thinking,
                                )
                            } else {
                                "Configure an arbitrator model first to set arbitrator thinking effort."
                                    .to_owned()
                            },
                            control: Control::Pick(PickKind::EditProfileArbitratorThinking(
                                profile.name.clone(),
                            )),
                            locked: (!profile.arbitrator_enabled || arb_target.is_none())
                                .then(|| "Enable and select an arbitrator model first.".to_owned()),
                        });
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Arbitrator as substitute".to_owned(),
                            value: if profile.allow_arbitrator_as_substitute_advisor {
                                "on (opt-in)".to_owned()
                            } else {
                                "off".to_owned()
                            },
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: "Allow the arbitrator to act as a temporary substitute advisor if the primary advisor is unavailable (never arbitrates its own disputed verdict).".to_owned(),
                            control: Control::Action(
                                PanelAction::ToggleProfileArbitratorSubstitute(
                                    profile.name.clone(),
                                ),
                            ),
                            locked: (!profile.arbitrator_enabled || arb_target.is_none())
                                .then(|| "Configure an arbitrator model first.".to_owned()),
                        });
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Ralph loop".to_owned(),
                            value: if profile.ralph_enabled {
                                format!("on (max {})", profile.ralph_max_iterations)
                            } else {
                                "off".to_owned()
                            },
                            tag: "[Enter]".to_owned(),
                            tone: Tone::Normal,
                            detail: "Toggle automatic Ralph activation for this profile."
                                .to_owned(),
                            control: Control::Action(PanelAction::ToggleProfileRalph(
                                profile.name.clone(),
                            )),
                            locked: None,
                        });
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Context policy".to_owned(),
                            value: profile.context_policy.title().to_owned(),
                            tag: "[←/→]".to_owned(),
                            tone: Tone::Normal,
                            detail: "Continue, Compact, or Fresh session with handover.".to_owned(),
                            control: Control::Action(PanelAction::CycleProfileContext(
                                profile.name.clone(),
                            )),
                            locked: None,
                        });
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: "  Delete profile".to_owned(),
                            value: "remove".to_owned(),
                            tag: String::new(),
                            tone: Tone::Warn,
                            detail: format!("Remove profile {:?} from active scope.", profile.name),
                            control: Control::Action(PanelAction::DeleteProfile(
                                profile.name.clone(),
                            )),
                            locked: None,
                        });
                    }
                }
            }
            PanelTab::Rubric => {
                rows.push(section_row("Complexity Levels (1–5)"));
                for lvl in &s.rubric.complexity_levels {
                    rows.push(Row {
                        key: String::new(),
                        section: false,
                        label: format!("Level {} — {}", lvl.level, lvl.name),
                        value: lvl
                            .default_profile
                            .clone()
                            .unwrap_or_else(|| "auto".to_owned()),
                        tag: String::new(),
                        tone: Tone::Normal,
                        detail: lvl.description.clone(),
                        control: Control::Static,
                        locked: None,
                    });
                }
                rows.push(section_row("Custom Mapping Rules"));
                if s.rubric.rules.is_empty() {
                    rows.push(Row {
                        key: String::new(),
                        section: false,
                        label: "(using profile category/complexity ranges)".to_owned(),
                        value: String::new(),
                        tag: String::new(),
                        tone: Tone::Muted,
                        detail: "Add custom rules via `/auto rubric add <name> <category> <min>-<max> <profile>`."
                            .to_owned(),
                        control: Control::Static,
                        locked: None,
                    });
                } else {
                    for rule in &s.rubric.rules {
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: rule.name.clone(),
                            value: format!("-> {}", rule.target_profile),
                            tag: format!("L{}-L{}", rule.min_complexity, rule.max_complexity),
                            tone: Tone::Accent,
                            detail: format!(
                                "Categories: {:?} | Risk: {:?}..{:?} | Projects: {:?}",
                                rule.categories, rule.min_risk, rule.max_risk, rule.project_types
                            ),
                            control: Control::Static,
                            locked: None,
                        });
                    }
                }
            }
            PanelTab::History => {
                rows.push(section_row("Recent Orchestration Decisions & Transitions"));
                if self.history.is_empty() {
                    rows.push(Row {
                        key: String::new(),
                        section: false,
                        label: "(no Auto Mode decisions recorded yet)".to_owned(),
                        value: String::new(),
                        tag: String::new(),
                        tone: Tone::Muted,
                        detail: "Enable Assisted or Full Auto, or run `/auto test <prompt>` to inspect routing."
                            .to_owned(),
                        control: Control::Static,
                        locked: None,
                    });
                } else {
                    for entry in self.history.iter().rev() {
                        let conf_str = entry.format_confidence();
                        let threshold_note = entry
                            .effective_confidence()
                            .and(entry.applied_threshold)
                            .map(|t| format!(", req >= {:.0}%", t * 100.0))
                            .unwrap_or_default();
                        rows.push(Row {
                            key: String::new(),
                            section: false,
                            label: format!("#{} {} ({})", entry.id, entry.trigger, entry.category),
                            value: format!(
                                "{} -> {} ({conf_str}{threshold_note})",
                                entry.from_phase, entry.to_phase,
                            ),
                            tag: entry.policy_outcome.clone(),
                            tone: if entry.succeeded {
                                Tone::Good
                            } else {
                                Tone::Warn
                            },
                            detail: format!(
                                "Authority: {} (Jev: {}) | Profile: {} -> {} | Context: {} | {}",
                                entry.decision_authority.as_str(),
                                if entry.jev_recommendation_status.is_empty() {
                                    "n/a"
                                } else {
                                    &entry.jev_recommendation_status
                                },
                                entry.from_profile,
                                entry.to_profile,
                                entry.context_strategy,
                                entry.rationale
                            ),
                            control: Control::Static,
                            locked: None,
                        });
                    }
                }
            }
        }

        self.rows = rows;
        if self.selected >= self.rows.len()
            || self.rows.get(self.selected).is_some_and(|r| r.section)
        {
            self.select_first_selectable();
        }
    }

    fn select_first_selectable(&mut self) {
        self.selected = self.rows.iter().position(|r| !r.section).unwrap_or(0);
    }

    fn select_last_selectable(&mut self) {
        self.selected = self.rows.iter().rposition(|r| !r.section).unwrap_or(0);
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let step = if delta >= 0 { 1isize } else { -1isize };
        let mut remaining = delta.unsigned_abs();
        let mut idx = self.selected;
        while remaining > 0 {
            let next = idx as isize + step;
            if next < 0 || next as usize >= self.rows.len() {
                break;
            }
            idx = next as usize;
            if !self.rows[idx].section {
                self.selected = idx;
                remaining -= 1;
            }
        }
    }

    fn jump_section(&mut self, dir: isize) {
        if self.rows.is_empty() {
            return;
        }
        let mut idx = self.selected;
        loop {
            let next = idx as isize + dir;
            if next < 0 || next as usize >= self.rows.len() {
                break;
            }
            idx = next as usize;
            if self.rows[idx].section {
                if let Some(target) = self.rows.iter().skip(idx + 1).position(|r| !r.section) {
                    self.selected = idx + 1 + target;
                }
                break;
            }
        }
    }

    /// Produces a [`PanelView`] rendered directly by `src/ui.rs`'s shared
    /// interactive panel renderer (small-terminal & `NO_COLOR` safe).
    pub fn view(&self) -> PanelView {
        let tabs_bar = PanelTab::ALL
            .into_iter()
            .enumerate()
            .map(|(i, t)| {
                if t == self.tab {
                    format!("[{}:{}]", i + 1, t.title())
                } else {
                    format!(" {}:{} ", i + 1, t.title())
                }
            })
            .collect::<Vec<_>>()
            .join(" ");

        let issues = validate_settings(&self.overview.settings, &self.catalog);
        let err_count = issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Error)
            .count();

        let mut header = vec![
            (Tone::Accent, tabs_bar),
            (
                Tone::Normal,
                format!(
                    "Mode: {} · Phase: {} · Profile: {} · Jev: {}",
                    self.overview.mode.title(),
                    self.overview.phase.title(),
                    if self.overview.active_profile.is_empty() {
                        "none"
                    } else {
                        &self.overview.active_profile
                    },
                    self.overview.decision_engine
                ),
            ),
        ];
        if err_count > 0 {
            header.push((
                Tone::Warn,
                format!(
                    "Validation: {err_count} issue(s) — {}",
                    issues
                        .iter()
                        .find(|i| i.severity == ValidationSeverity::Error)
                        .map(|i| i.to_string())
                        .unwrap_or_default()
                ),
            ));
        }
        if let Some((tone, msg)) = self.test_status.as_ref() {
            header.push((*tone, msg.clone()));
        }

        match &self.mode {
            Mode::Choose {
                title,
                choices,
                filter,
                selected,
                ..
            } => {
                let idxs = filtered_choice_indices(choices, filter);
                let rows = idxs
                    .iter()
                    .map(|&i| {
                        let c = &choices[i];
                        ViewRow {
                            section: false,
                            label: c.label.clone(),
                            value: c.detail.clone(),
                            tag: if c.unavailable.is_some() {
                                "unavailable".to_owned()
                            } else {
                                String::new()
                            },
                            tone: if c.unavailable.is_some() {
                                Tone::Muted
                            } else {
                                Tone::Normal
                            },
                            adjustable: false,
                            dim: c.unavailable.is_some(),
                        }
                    })
                    .collect();
                let mut detail = Vec::new();
                if let Some((t, msg)) = self.notice.as_ref() {
                    detail.push((*t, msg.clone()));
                } else if let Some(&real) = idxs.get(*selected) {
                    let c = &choices[real];
                    if let Some(ref reason) = c.unavailable {
                        detail.push((Tone::Warn, reason.clone()));
                    } else {
                        detail.push((Tone::Normal, c.detail.clone()));
                    }
                }
                PanelView {
                    title: format!("Auto Mode — {title}"),
                    header,
                    input: Some(("Filter".to_owned(), filter.clone())),
                    rows,
                    selected: (!idxs.is_empty()).then_some(*selected),
                    detail,
                    footer: "Type to filter · ↑/↓ select · Enter choose · Esc back".to_owned(),
                }
            }
            Mode::Edit { label, buffer, .. } => {
                let mut detail = vec![(Tone::Normal, format!("Editing {label}"))];
                if let Some((t, msg)) = self.notice.as_ref() {
                    detail.push((*t, msg.clone()));
                }
                PanelView {
                    title: "Auto Mode — Edit Setting".to_owned(),
                    header,
                    input: Some((label.clone(), buffer.clone())),
                    rows: Vec::new(),
                    selected: None,
                    detail,
                    footer: "Enter save · Ctrl-U clear · Esc cancel".to_owned(),
                }
            }
            Mode::ConfirmReset => PanelView {
                title: "Auto Mode — Confirm Reset".to_owned(),
                header,
                input: None,
                rows: Vec::new(),
                selected: None,
                detail: vec![(
                    Tone::Warn,
                    format!(
                        "Clear all Auto Mode settings in {:?} scope? Press Y/Enter to confirm, N/Esc to cancel.",
                        self.scope
                    ),
                )],
                footer: "Y/Enter confirm · N/Esc cancel".to_owned(),
            },
            Mode::Browse => {
                let rows = self
                    .rows
                    .iter()
                    .map(|r| ViewRow {
                        section: r.section,
                        label: r.label.clone(),
                        value: r.value.clone(),
                        tag: r.tag.clone(),
                        tone: r.tone,
                        adjustable: matches!(
                            r.control,
                            Control::Toggle(_)
                                | Control::Cycle(_)
                                | Control::Number { .. }
                                | Control::Float { .. }
                        ),
                        dim: r.locked.is_some(),
                    })
                    .collect();
                let mut detail = Vec::new();
                if let Some((t, msg)) = self.notice.as_ref() {
                    detail.push((*t, msg.clone()));
                }
                if let Some(row) = self.rows.get(self.selected) {
                    if !row.detail.is_empty() {
                        detail.push((Tone::Muted, row.detail.clone()));
                    }
                    if let Some(ref lock_msg) = row.locked {
                        detail.push((Tone::Warn, lock_msg.clone()));
                    }
                }
                PanelView {
                    title: format!("Auto Mode — {}", self.tab.title()),
                    header,
                    input: None,
                    rows,
                    selected: (!self.rows.is_empty()).then_some(self.selected),
                    detail,
                    footer: "1-4 tabs · ↑/↓ move · ←/→ change · Enter open · s scope · t test · q/Esc close"
                        .to_owned(),
                }
            }
        }
    }
}

fn section_row(title: &str) -> Row {
    Row {
        key: String::new(),
        section: true,
        label: title.to_owned(),
        value: String::new(),
        tag: String::new(),
        tone: Tone::Accent,
        detail: String::new(),
        control: Control::Static,
        locked: None,
    }
}

fn bool_label(value: bool) -> String {
    if value {
        "on".to_owned()
    } else {
        "off".to_owned()
    }
}

/// Formats the current thinking effort for display, explicitly surfacing any
/// requested-vs-effective translation or missing catalog capability metadata.
fn thinking_value_label(
    catalog: &Catalog,
    provider: &str,
    model_id: &str,
    requested: &str,
) -> String {
    let req = requested.trim();
    if provider.trim().is_empty() || model_id.trim().is_empty() {
        return if req.is_empty() {
            "(provider default)".to_owned()
        } else {
            req.to_owned()
        };
    }
    let Some(model) = catalog.model(provider, model_id) else {
        return if req.is_empty() {
            "provider default (capabilities unavailable)".to_owned()
        } else {
            format!("{req} (capabilities unavailable)")
        };
    };
    if req.is_empty() {
        let supported = stream::supported_thinking_levels(&model);
        return format!("provider default ({})", supported.join("/"));
    }
    let supported = stream::supported_thinking_levels(&model);
    if supported.iter().any(|l| l == req) {
        req.to_owned()
    } else {
        let effective = stream::clamp_thinking_level(&model, req);
        format!("{req} -> effective {effective} (unsupported)")
    }
}

fn thinking_detail_label(
    catalog: &Catalog,
    provider: &str,
    model_id: &str,
    requested: &str,
) -> String {
    if provider.trim().is_empty() || model_id.trim().is_empty() {
        return "Select a model first to view provider-specific reasoning effort options."
            .to_owned();
    }
    let Some(model) = catalog.model(provider, model_id) else {
        return format!(
            "Model {provider}/{model_id} is not in the bundled catalog; capability metadata is unavailable."
        );
    };
    let supported = stream::supported_thinking_levels(&model);
    let req = requested.trim();
    if req.is_empty() {
        format!(
            "Supported levels for {provider}/{model_id}: {}. Leave blank for provider default.",
            supported.join(", ")
        )
    } else if supported.iter().any(|l| l == req) {
        let wire = model
            .thinking_level_map
            .get(req)
            .and_then(|o| o.as_deref())
            .unwrap_or(req);
        if wire == req {
            format!(
                "Requested `{req}` (effective `{wire}`). Supported for {provider}/{model_id}: {}.",
                supported.join(", ")
            )
        } else {
            format!(
                "Requested `{req}` -> provider wire effort `{wire}`. Supported for {provider}/{model_id}: {}.",
                supported.join(", ")
            )
        }
    } else {
        let effective = stream::clamp_thinking_level(&model, req);
        format!(
            "Requested `{req}` is NOT supported by {provider}/{model_id} (effective fallback `{effective}`). Supported: {}.",
            supported.join(", ")
        )
    }
}

/// Validates a CLI-supplied thinking level against the model catalog.
/// Returns `Ok(Some(warning))` when capability metadata is unavailable for an
/// uncatalogued model, or `Err(msg)` when a catalogued model rejects the level.
fn validate_cli_thinking(
    catalog: &Catalog,
    role_label: &str,
    provider: &str,
    model_id: &str,
    requested: &str,
) -> Result<Option<String>, String> {
    let req = requested.trim();
    if req.is_empty() {
        return Ok(None);
    }
    if let Some(model) = catalog.model(provider, model_id) {
        let supported = stream::supported_thinking_levels(&model);
        if !supported.iter().any(|lvl| lvl == req) {
            return Err(format!(
                "{role_label} reasoning effort {req:?} is not supported by {provider}/{model_id} (supported: {})",
                supported.join(", ")
            ));
        }
        Ok(None)
    } else {
        let canonical = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
        if !canonical.contains(&req) {
            return Err(format!(
                "{role_label} reasoning effort {req:?} is not a recognized thinking level (expected one of: {})",
                canonical.join(", ")
            ));
        }
        Ok(Some(format!(
            "note: capability metadata unavailable for {provider}/{model_id}; {role_label} thinking `{req}` was not catalog-verified"
        )))
    }
}

fn parse_optional_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn filtered_choice_indices(choices: &[Choice], filter: &str) -> Vec<usize> {
    let terms: Vec<String> = filter
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    choices
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            if terms.is_empty() {
                return true;
            }
            let hay = format!("{} {} {}", c.value, c.label, c.detail).to_ascii_lowercase();
            terms.iter().all(|t| hay.contains(t))
        })
        .map(|(i, _)| i)
        .collect()
}

fn authenticated_models(catalog: &Catalog, native_only: bool) -> Vec<llm::Model> {
    catalog
        .providers()
        .into_iter()
        .filter(|p| catalog.auth_overview(&p.id).active.is_some())
        .filter(|p| !native_only || !crate::agents::is_agent_provider(&p.id))
        .flat_map(|p| p.models())
        .filter(|m| providers::supports_api(&m.api))
        .collect()
}

fn model_billing_label(catalog: &Catalog, provider: &str) -> String {
    let ov = catalog.auth_overview(provider);
    ov.active
        .map(|m| {
            advisor::billing(provider, m, &ov.environment)
                .kind
                .short()
                .to_owned()
        })
        .unwrap_or_else(|| "unconfigured".to_owned())
}

// ---------------------------------------------------------------------------
// Apply Panel Edits

pub fn apply_edits(
    session: &PreparedSession,
    scope: Scope,
    edits: &[AutoEdit],
) -> Result<(), String> {
    session.auto.edit_store_detailed(scope, |store| {
        for edit in edits {
            match edit {
                AutoEdit::Set(k, v) => store.set_detailed(scope, k, v.clone())?,
                AutoEdit::Unset(k) => store.unset_detailed(scope, k)?,
                AutoEdit::Clear => store.clear_detailed(scope)?,
            }
        }
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// Slash Command Family (`/auto ...`) (Section 5)

pub fn subcommand_suggestions() -> Vec<Suggestion> {
    vec![
        Suggestion {
            label: "/auto".to_owned(),
            description: "Open interactive Auto Mode settings panel".to_owned(),
            value: "/auto".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto on".to_owned(),
            description: "Enable Auto Mode (Assisted Auto)".to_owned(),
            value: "/auto on".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto off".to_owned(),
            description: "Switch to Manual Mode (disable Auto Mode)".to_owned(),
            value: "/auto off".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto assisted".to_owned(),
            description: "Assisted Auto: Jev recommends, you approve transitions".to_owned(),
            value: "/auto assisted".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto full".to_owned(),
            description: "Full Auto: automatic transitions within configured policy".to_owned(),
            value: "/auto full".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto status".to_owned(),
            description: "Show phase, active profile, Jev, summarizer, and budgets".to_owned(),
            value: "/auto status".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto settings".to_owned(),
            description: "Open interactive Auto Mode settings panel".to_owned(),
            value: "/auto settings".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto profiles".to_owned(),
            description: "View or edit engineering profiles (or add/rm/export/import)".to_owned(),
            value: "/auto profiles".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto rubric".to_owned(),
            description: "View or edit classification rubric and profile mappings".to_owned(),
            value: "/auto rubric".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto history".to_owned(),
            description: "Show recent Auto Mode decisions and lifecycle transitions".to_owned(),
            value: "/auto history".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto explain".to_owned(),
            description: "Explain the latest (or #id) Auto Mode decision".to_owned(),
            value: "/auto explain".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto test".to_owned(),
            description: "Test Jev & summarizer, or dry-run `/auto test <prompt>`".to_owned(),
            value: "/auto test".to_owned(),
            execute: false,
        },
        Suggestion {
            label: "/auto shadow".to_owned(),
            description: "Shadow-evaluate historical session prompts without executing".to_owned(),
            value: "/auto shadow".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto pause".to_owned(),
            description: "Pause automatic lifecycle transitions".to_owned(),
            value: "/auto pause".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto resume".to_owned(),
            description: "Resume Auto Mode (and approve pending Assisted plan)".to_owned(),
            value: "/auto resume".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto approve".to_owned(),
            description: "Approve and apply pending Assisted Auto transition".to_owned(),
            value: "/auto approve".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto reject".to_owned(),
            description: "Reject pending Assisted Auto transition".to_owned(),
            value: "/auto reject".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto override".to_owned(),
            description: "Pin profile/phase override or `/auto override clear`".to_owned(),
            value: "/auto override ".to_owned(),
            execute: false,
        },
        Suggestion {
            label: "/auto audit".to_owned(),
            description: "Trigger an independent audit, or status / recover / submit".to_owned(),
            value: "/auto audit".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto jobs".to_owned(),
            description: "Inspect, reconcile, or recover tracked background verification jobs"
                .to_owned(),
            value: "/auto jobs".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto audit recover".to_owned(),
            description: "Recover an unvalidated 2.3.1 audit transition back to Audit Stage 2"
                .to_owned(),
            value: "/auto audit recover".to_owned(),
            execute: true,
        },
        Suggestion {
            label: "/auto audit submit".to_owned(),
            description: "Submit a validated structured audit result JSON or file".to_owned(),
            value: "/auto audit submit ".to_owned(),
            execute: false,
        },
        Suggestion {
            label: "/auto reset".to_owned(),
            description: "Reset Auto Mode lifecycle state (or `/auto reset config`)".to_owned(),
            value: "/auto reset".to_owned(),
            execute: true,
        },
    ]
}

/// Parses and executes `/auto [subcommand ...]` for both fullscreen and line modes.
pub fn dispatch_command(session: &PreparedSession, rest: &str, fullscreen: bool) -> CommandOutcome {
    let trimmed = rest.trim();
    let (sub, args) = trimmed
        .split_once(char::is_whitespace)
        .map_or((trimmed, ""), |(a, b)| (a, b.trim()));

    match sub.to_ascii_lowercase().as_str() {
        "" | "settings" => {
            if fullscreen {
                CommandOutcome::OpenPanel(PanelTab::Settings)
            } else {
                CommandOutcome::Message(format_status(session))
            }
        }
        "on" | "assisted" => {
            if let Err(err) = session
                .auto
                .set_mode(Scope::Global, OperatingMode::Assisted)
            {
                return CommandOutcome::Error(err);
            }
            session.auto.resume();
            let warnings = validation_summary(session);
            CommandOutcome::Message(format!(
                "Auto Mode set to Assisted Auto (Jev recommends; you approve consequential transitions).{warnings}"
            ))
        }
        "full" => {
            if let Err(err) = session.auto.set_mode(Scope::Global, OperatingMode::Full) {
                return CommandOutcome::Error(err);
            }
            session.auto.resume();
            let warnings = validation_summary(session);
            CommandOutcome::Message(format!(
                "Auto Mode set to Full Auto (permitted transitions apply automatically within configured policy and budgets).{warnings}"
            ))
        }
        "off" | "manual" => {
            if let Err(err) = session.auto.set_mode(Scope::Global, OperatingMode::Manual) {
                return CommandOutcome::Error(err);
            }
            CommandOutcome::Message(
                "Auto Mode set to Manual (disabled). Existing GoshCoder behavior is active."
                    .to_owned(),
            )
        }
        "status" => CommandOutcome::Message(format_status(session)),
        "profile" | "profiles" => dispatch_profiles_subcommand(session, args, fullscreen),
        "reload-profile" | "reapply-profile" | "reapply" => parse_reapply_profile_args(args),
        "rubric" => dispatch_rubric_subcommand(session, args, fullscreen),
        "history" => {
            let limit = args.parse::<usize>().ok().unwrap_or(15).clamp(1, 200);
            if fullscreen && args.is_empty() {
                CommandOutcome::OpenPanel(PanelTab::History)
            } else {
                CommandOutcome::Message(format_history(session, limit))
            }
        }
        "explain" => {
            let id = (!args.is_empty())
                .then(|| args.trim_start_matches('#').parse::<u64>().ok())
                .flatten();
            match session.auto.explain_decision(id) {
                Ok(text) => CommandOutcome::Message(text),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        "test" => {
            if args.is_empty() {
                CommandOutcome::RunConnectionTest
            } else {
                CommandOutcome::RunDryRun(args.to_owned())
            }
        }
        "shadow" => {
            let limit = args.parse::<usize>().ok().unwrap_or(10).clamp(1, 50);
            CommandOutcome::RunShadowEval(limit)
        }
        "pause" => {
            let reason = (!args.is_empty()).then(|| args.to_owned());
            session.auto.pause(reason);
            session.auto.sync_session_label(&session.runtime);
            CommandOutcome::Message(
                "Auto Mode paused. Current profile and state preserved; run `/auto resume` to continue."
                    .to_owned(),
            )
        }
        "resume" => {
            let reapply = args
                .split_whitespace()
                .any(|tok| matches!(tok, "--reapply-profile" | "--reapply" | "--reload-profile"));
            // R49A1-F14: Never take the `ApprovePending` shortcut while forced safe mode, deferred
            // startup, or a durability recovery fence is active — route through `ResumeAuto` so
            // `resume_with_options` runs full safe-mode exit & CLI override restoration first!
            if !reapply
                && !session.auto.startup_safe_mode_forced()
                && !session.auto.startup_writes_deferred()
                && !session.auto.has_active_durability_fence()
                && session.auto.state_snapshot().pending_transition.is_some()
            {
                session.auto.resume();
                session.auto.sync_session_label(&session.runtime);
                CommandOutcome::ApprovePending
            } else {
                CommandOutcome::ResumeAuto {
                    reapply_profile: reapply,
                }
            }
        }
        "approve" => CommandOutcome::ApprovePending,
        "reject" => match session.auto.reject_pending() {
            Ok(msg) => CommandOutcome::Message(msg),
            Err(err) => CommandOutcome::Error(err),
        },
        "override" => dispatch_override_subcommand(session, args),
        "audit" => dispatch_audit_subcommand(session, args),
        "jobs" | "job" | "bg" => dispatch_jobs_subcommand(session, args),
        "dispatch" => {
            let mut parts = args.split_whitespace();
            let action = parts.next().unwrap_or("").to_ascii_lowercase();
            let dispatch_id = parts.next().map(str::to_owned);
            if parts.next().is_some() {
                return CommandOutcome::Error(
                    "usage: /auto dispatch <ack|replay> [dispatch-id]".to_owned(),
                );
            }
            match action.as_str() {
                "ack" | "acknowledge" => CommandOutcome::ResolveDispatch {
                    dispatch_id,
                    replay: false,
                },
                "replay" => CommandOutcome::ResolveDispatch {
                    dispatch_id,
                    replay: true,
                },
                _ => CommandOutcome::Error(
                    "usage: /auto dispatch <ack|replay> [dispatch-id]".to_owned(),
                ),
            }
        }
        "ralph" => {
            let sub = args.trim().to_ascii_lowercase();
            match sub.as_str() {
                "accept-superseded" | "ack-superseded" => match session
                    .auto
                    .acknowledge_superseded_ralph_reconciliation(session.ralph.as_ref())
                {
                    Ok(msg) => CommandOutcome::Message(msg),
                    Err(err) => CommandOutcome::Error(err),
                },
                _ => CommandOutcome::Error("usage: /auto ralph accept-superseded".to_owned()),
            }
        }
        "reset" => match args.to_ascii_lowercase().as_str() {
            "" | "state" => match session.auto.try_reset_state() {
                Ok(()) => CommandOutcome::Message(
                    "Auto Mode workspace lifecycle state, cache, and counters reset.".to_owned(),
                ),
                Err(err) => CommandOutcome::Error(err),
            },
            "config" => match session
                .auto
                .edit_store_detailed(Scope::Global, |s| s.clear_detailed(Scope::Global))
            {
                Ok(()) => CommandOutcome::Message(
                    "Cleared global Auto Mode configuration (returned to Manual default)."
                        .to_owned(),
                ),
                Err(err) => CommandOutcome::Error(err),
            },
            _ => CommandOutcome::Error("usage: /auto reset [state|config]".to_owned()),
        },
        "set" => {
            let Some((key, val_raw)) = args.split_once(char::is_whitespace) else {
                return CommandOutcome::Error(
                    "usage: /auto set <dotted.key> <json-or-string>".to_owned(),
                );
            };
            let val_raw = val_raw.trim();
            let val: Value =
                serde_json::from_str(val_raw).unwrap_or_else(|_| Value::String(val_raw.to_owned()));
            match session.auto.edit_store_detailed(Scope::Global, |s| {
                s.set_detailed(Scope::Global, key.trim(), val)
            }) {
                Ok(()) => CommandOutcome::Message(format!("Saved Auto Mode setting `{key}`.")),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        "unset" => {
            if args.is_empty() {
                return CommandOutcome::Error("usage: /auto unset <dotted.key>".to_owned());
            }
            match session
                .auto
                .edit_store_detailed(Scope::Global, |s| s.unset_detailed(Scope::Global, args))
            {
                Ok(()) => CommandOutcome::Message(format!("Removed Auto Mode setting `{args}`.")),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        "help" => CommandOutcome::Message(AUTO_HELP.to_owned()),
        other => CommandOutcome::Error(format!(
            "unknown /auto subcommand {other:?}; try `/auto help`, `/auto status`, `/auto profile reapply`, `/auto reload-profile`, `/auto settings`, `/auto profiles`, `/auto rubric`, `/auto test`, `/auto history`, `/auto explain`"
        )),
    }
}

fn parse_reapply_profile_args(args: &str) -> CommandOutcome {
    let mut profile: Option<String> = None;
    let mut restart_audit = false;
    let mut resume = false;
    for tok in args.split_whitespace() {
        match tok {
            "--restart-audit" | "--restart" => restart_audit = true,
            "--resume" => resume = true,
            other if other.starts_with("--") => {
                return CommandOutcome::Error(format!(
                    "unknown flag {other:?}; usage: /auto profile reapply [profile] [--restart-audit] [--resume]"
                ));
            }
            other => {
                if profile.is_none() {
                    profile = Some(other.to_owned());
                } else {
                    return CommandOutcome::Error(
                        "usage: /auto profile reapply [profile] [--restart-audit] [--resume]"
                            .to_owned(),
                    );
                }
            }
        }
    }
    CommandOutcome::ReapplyProfile {
        profile,
        restart_audit,
        resume,
    }
}

fn dispatch_audit_subcommand(session: &PreparedSession, args: &str) -> CommandOutcome {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandOutcome::RunExplicitAudit;
    }
    let (sub, rest) = trimmed
        .split_once(char::is_whitespace)
        .map_or((trimmed, ""), |(a, b)| (a, b.trim()));
    match sub.to_ascii_lowercase().as_str() {
        "run" | "now" | "start" => CommandOutcome::RunExplicitAudit,
        "recover" => CommandOutcome::RecoverAudit,
        "submit" => {
            if rest.is_empty() {
                CommandOutcome::Error(
                    "usage: /auto audit submit <path/to/audit_result.json | inline-json>"
                        .to_owned(),
                )
            } else {
                CommandOutcome::SubmitAuditResult(rest.to_owned())
            }
        }
        "status" => {
            let st = session.auto.state_snapshot();
            let sched = session
                .auto
                .compute_live_audit_schedule(session.ralph.as_ref());
            let phase_display = match (st.phase, st.pre_pause_phase) {
                (LifecyclePhase::Paused, Some(prev)) => {
                    format!("Paused (from {})", prev.title())
                }
                _ => st.phase.title().to_owned(),
            };
            let mut lines = vec![format!(
                "Audit status: phase={phase_display} · stage_state={} · unique cycles={}/{} (attempts={}, restarts={}) · open findings={} (blocking={})",
                st.effective_stage_state(
                    &session.auto.settings(),
                    session.advisor.paused().is_some(),
                )
                .as_str(),
                sched.unique_cycles,
                sched.max_cycles,
                sched.total_attempts,
                sched.restarts,
                st.open_audit_findings_count(),
                st.open_blocking_findings_count()
            )];
            lines.push(format!("  Next scheduled audit: {}", sched.summary));
            if let Some(ref prev_reason) = sched.previous_audit_reason {
                lines.push(format!("  Previous audit reason: {prev_reason}"));
            }
            if let Some(ref rec) = st.active_audit {
                lines.push(format!(
                    "  Active audit: id={} stage={} rev={} status={} confirmed={} suspected={} advisor_reviewed={}",
                    rec.audit_id,
                    rec.stage,
                    rec.revision_number,
                    rec.status.as_str(),
                    rec.confirmed_findings.len(),
                    rec.suspected_findings.len(),
                    rec.has_valid_advisor_approval()
                ));
                if let Some(ref ap) = rec.advisor_approval {
                    lines.push(format!(
                        "  Advisor approval: #{} {} by {} (purpose={}, audit={} stage {} rev {})",
                        ap.consultation_id,
                        ap.verdict,
                        ap.advisor_identity,
                        ap.review_purpose,
                        ap.audit_id,
                        ap.stage,
                        ap.result_revision
                    ));
                }
                if !rec.validation_errors.is_empty() {
                    lines.push(format!(
                        "  Validation errors: {}",
                        rec.validation_errors.join("; ")
                    ));
                }
            }
            if let Some(ref s1) = st.audit_stage1_result {
                lines.push(format!(
                    "  Preserved Stage 1 result: id={} rev={} confirmed={} suspected={} advisor_reviewed={}",
                    s1.audit_id,
                    s1.revision_number,
                    s1.confirmed_findings.len(),
                    s1.suspected_findings.len(),
                    s1.has_valid_advisor_approval()
                ));
            }
            if let Some(notice) = st.detect_completed_stage1_recovery() {
                lines.push(format!("  Recovery available: {notice}"));
            }
            if let Some(notice) = st.detect_completed_stage2_recovery() {
                lines.push(format!("  Recovery available: {notice}"));
            }
            if !st.archived_audit_attempts.is_empty() {
                lines.push(format!(
                    "  Archived incomplete audit attempts: {}",
                    st.archived_audit_attempts.len()
                ));
            }
            if let Some(ref last) = st.last_audit_result {
                lines.push(format!(
                    "  Last audit: id={} status={} confirmed={} suspected={} via={}",
                    last.audit_id,
                    last.status.as_str(),
                    last.confirmed_findings.len(),
                    last.suspected_findings.len(),
                    last.submitted_via
                ));
            }
            if let Some(ref notice) = st.inconsistent_audit_notice {
                lines.push(format!("  WARNING: {notice}"));
                lines.push(
                    "  Recovery: run `/auto audit recover` or `/auto audit submit <audit_result.json>`."
                        .to_owned(),
                );
            }
            CommandOutcome::Message(lines.join("\n"))
        }
        other => CommandOutcome::Error(format!(
            "unknown `/auto audit` action {other:?}; try `/auto audit`, `/auto audit status`, `/auto audit recover`, or `/auto audit submit <file.json>`"
        )),
    }
}

fn dispatch_jobs_subcommand(session: &PreparedSession, args: &str) -> CommandOutcome {
    let trimmed = args.trim();
    let (sub, rest) = trimmed
        .split_once(char::is_whitespace)
        .map_or((trimmed, ""), |(a, b)| (a, b.trim()));
    match sub.to_ascii_lowercase().as_str() {
        "" | "status" | "list" => CommandOutcome::Message(format_background_jobs_status(session)),
        "reconcile" => {
            let target = if rest.is_empty() || rest == "--all" || rest == "all" {
                None
            } else {
                Some(rest)
            };
            match session.auto.reconcile_background_jobs_command(
                target,
                &session.runtime,
                &session.advisor,
                session.ralph.as_ref(),
            ) {
                Ok(msg) => CommandOutcome::Message(msg),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        "recover" => {
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            if tokens.is_empty() {
                return CommandOutcome::Error(
                    "usage: /auto jobs recover <job-id|--all> [--status unverifiable|cancelled|failed] [--reason <text>] [--force]"
                        .to_owned(),
                );
            }
            let target = tokens[0];
            let mut status = crate::background::BackgroundJobStatus::Unverifiable;
            let mut force = false;
            let mut reason_parts: Vec<&str> = Vec::new();
            let mut i = 1;
            while i < tokens.len() {
                match tokens[i] {
                    "--force" => {
                        force = true;
                        i += 1;
                    }
                    "--status" => {
                        let Some(val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--status requires one of: unverifiable, cancelled, failed"
                                    .to_owned(),
                            );
                        };
                        status = match val.to_ascii_lowercase().as_str() {
                            "unverifiable" => crate::background::BackgroundJobStatus::Unverifiable,
                            "cancelled" | "canceled" => {
                                crate::background::BackgroundJobStatus::Cancelled
                            }
                            "failed" => crate::background::BackgroundJobStatus::Failed,
                            other => {
                                return CommandOutcome::Error(format!(
                                    "unsupported recovery status {other:?}; only `unverifiable`, `cancelled`, or `failed` are permitted (never mark a job `completed`/`passed` without real verification)"
                                ));
                            }
                        };
                        i += 2;
                    }
                    "--reason" => {
                        reason_parts.extend_from_slice(&tokens[i + 1..]);
                        break;
                    }
                    other if other.starts_with("--") => {
                        return CommandOutcome::Error(format!(
                            "unknown flag {other:?}; usage: /auto jobs recover <job-id|--all> [--status unverifiable|cancelled|failed] [--reason <text>] [--force]"
                        ));
                    }
                    other => {
                        reason_parts.push(other);
                        i += 1;
                    }
                }
            }
            let reason = reason_parts.join(" ");
            match session.auto.recover_background_jobs_command(
                target,
                status,
                &reason,
                force,
                &session.runtime,
                &session.advisor,
                session.ralph.as_ref(),
            ) {
                Ok(msg) => CommandOutcome::Message(msg),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        other => CommandOutcome::Error(format!(
            "unknown `/auto jobs` action {other:?}; try `/auto jobs status`, `/auto jobs reconcile [job-id|--all]`, or `/auto jobs recover <job-id|--all> [--status unverifiable|cancelled|failed] [--reason <text>] [--force]`"
        )),
    }
}

fn format_background_jobs_status(session: &PreparedSession) -> String {
    let mut jobs = session.background.snapshot_records();
    if jobs.is_empty() {
        jobs = session.auto.state_snapshot().background_jobs;
    }
    if jobs.is_empty() {
        return "No background verification jobs recorded for this workspace.".to_owned();
    }
    let now_ms = crate::activity::now_ms();
    let active = jobs.iter().filter(|j| j.status.is_active()).count();
    let mut lines = vec![format!(
        "Background jobs ({} total · {} active · {} terminal):",
        jobs.len(),
        active,
        jobs.len().saturating_sub(active)
    )];
    for j in &jobs {
        let el = crate::activity::format_elapsed_ms(j.elapsed_ms(now_ms));
        let ext = j
            .external_task_id
            .as_deref()
            .map(|id| format!(" ext={id}"))
            .unwrap_or_default();
        let exit = j
            .exit_code
            .map(|c| format!(" exit={c}"))
            .unwrap_or_default();
        let sup = j
            .superseded_by
            .as_deref()
            .map(|s| format!(" superseded-by={s}"))
            .unwrap_or_default();
        let ev = j
            .evidence_source
            .as_deref()
            .map(|s| format!(" [{s}]"))
            .unwrap_or_default();
        lines.push(format!(
            "  [{}] {} | status={} | verif={}{}{}{} ({el}) — {}{ev}",
            j.id,
            j.display_label(),
            j.status.as_str(),
            j.verification_status.as_str(),
            exit,
            ext,
            sup,
            j.provider
        ));
    }
    if active > 0 {
        lines.push(
            "Recovery: `/auto jobs reconcile` checks trustworthy job evidence and running processes; `/auto jobs recover <job-id> [--status unverifiable|cancelled|failed] [--force]` clears exceptional stuck jobs without assuming pass."
                .to_owned(),
        );
    }
    lines.join("\n")
}

fn dispatch_profiles_subcommand(
    session: &PreparedSession,
    args: &str,
    fullscreen: bool,
) -> CommandOutcome {
    let (action, rest) = args
        .split_once(char::is_whitespace)
        .map_or((args, ""), |(a, b)| (a, b.trim()));
    match action.to_ascii_lowercase().as_str() {
        "reapply" | "reload" | "apply" => parse_reapply_profile_args(rest),
        "" | "list" => {
            if fullscreen && action.is_empty() {
                return CommandOutcome::OpenPanel(PanelTab::Profiles);
            }
            let s = session.auto.settings();
            if s.profiles.is_empty() {
                return CommandOutcome::Message(
                    "No engineering profiles configured yet.\nAdd one with `/auto profiles add <name> <provider/model> [--role sustained] [--thinking max] [--ralph]` or open `/auto profiles`."
                        .to_owned(),
                );
            }
            let active_profile = session.auto.state_snapshot().active_profile;
            let mut lines = vec!["Configured engineering profiles:".to_owned()];
            for p in s.profiles.values() {
                let marker = if !active_profile.is_empty() && p.name == active_profile {
                    "[ACTIVE] "
                } else {
                    "         "
                };
                let exec_disp = if p.executor.thinking.is_empty() {
                    p.executor.reference()
                } else {
                    format!("{}({})", p.executor.reference(), p.executor.thinking)
                };
                let adv_disp = if p.advisor_enabled {
                    p.advisor
                        .as_ref()
                        .map(|a| {
                            if a.thinking.is_empty() {
                                a.reference()
                            } else {
                                format!("{}({})", a.reference(), a.thinking)
                            }
                        })
                        .unwrap_or_else(|| "unset".to_owned())
                } else {
                    "off".to_owned()
                };
                let arb_disp = if p.arbitrator_enabled {
                    p.arbitrator
                        .as_ref()
                        .map(|a| {
                            let base = if a.thinking.is_empty() {
                                a.reference()
                            } else {
                                format!("{}({})", a.reference(), a.thinking)
                            };
                            if p.allow_arbitrator_as_substitute_advisor {
                                format!("{base}[sub]")
                            } else {
                                base
                            }
                        })
                        .unwrap_or_else(|| "unset".to_owned())
                } else {
                    "off".to_owned()
                };
                let timeout_disp = match (
                    p.advisor_timeout_seconds,
                    p.advisor_retries,
                    p.advisor_retry_on_timeout,
                ) {
                    (Some(t), Some(r), true) => {
                        format!("  advTimeout={t}s(retries={r},retryTimeout=on)")
                    }
                    (Some(t), Some(r), false) => format!("  advTimeout={t}s(retries={r})"),
                    (Some(t), None, true) => format!("  advTimeout={t}s(retryTimeout=on)"),
                    (Some(t), None, false) => format!("  advTimeout={t}s"),
                    (None, Some(r), true) => format!("  advRetries={r}(retryTimeout=on)"),
                    (None, Some(r), false) => format!("  advRetries={r}"),
                    (None, None, true) => "  advRetryTimeout=on".to_owned(),
                    (None, None, false) => String::new(),
                };
                lines.push(format!(
                    "  {marker}{:<16} role={:<12} L{}-L{}  exec={}  advisor={}  arb={}  ralph={}  ctx={}{timeout_disp}",
                    p.name,
                    p.role.as_str(),
                    p.min_complexity,
                    p.max_complexity,
                    exec_disp,
                    adv_disp,
                    arb_disp,
                    if p.ralph_enabled { "on" } else { "off" },
                    p.context_policy.as_str(),
                ));
            }
            CommandOutcome::Message(lines.join("\n"))
        }
        "add" | "set" => {
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            if tokens.len() < 2 {
                return CommandOutcome::Error(
                    "usage: /auto profiles add <name> <provider/model> [--role simple|sustained|architecture|audit|hardening|specialist] [--thinking <lvl>] [--advisor <provider/model>] [--advisor-thinking <lvl>] [--advisor-policy off|light|standard|strict] [--advisor-fallback <provider/model>] [--advisor-fallback-thinking <lvl>] [--allow-arbitrator-substitute[=true|false]] [--advisor-timeout <secs>] [--advisor-retries <n>] [--advisor-retry-timeout[=true|false]] [--arbitrator <provider/model>] [--arbitrator-thinking <lvl>] [--ralph] [--ralph-max <n>] [--ralph-reflect <n>] [--min-complexity <1-5>] [--max-complexity <1-5>] [--context continue|compact|fresh_session]"
                        .to_owned(),
                );
            }
            let name = sanitize_profile_name(tokens[0]);
            if name.is_empty() {
                return CommandOutcome::Error(
                    "profile name must contain alphanumeric characters".to_owned(),
                );
            }
            let Some((prov, model)) = tokens[1].split_once('/') else {
                return CommandOutcome::Error("executor model must be `provider/model`".to_owned());
            };
            let auth = session.catalog.auth_overview(prov).active;
            let mut profile = EngineeringProfile {
                name: name.clone(),
                description: format!("{name} profile"),
                executor: RoleTarget::new(prov, model, "", auth),
                ..EngineeringProfile::default()
            };
            let mut explicit_exec_thinking: Option<String> = None;
            let mut explicit_advisor_thinking: Option<String> = None;
            let mut explicit_fallback_thinking: Option<String> = None;
            let mut explicit_arbitrator_thinking: Option<String> = None;
            let mut i = 2;
            while i < tokens.len() {
                let tok = tokens[i];
                if let Some(raw_val) = tok.strip_prefix("--allow-arbitrator-substitute=") {
                    let Some(val) = parse_optional_bool_flag(raw_val) else {
                        return CommandOutcome::Error(format!(
                            "invalid boolean for --allow-arbitrator-substitute: {raw_val:?}"
                        ));
                    };
                    profile.allow_arbitrator_as_substitute_advisor = val;
                    i += 1;
                    continue;
                }
                if let Some(raw_val) = tok.strip_prefix("--advisor-retry-timeout=") {
                    let Some(val) = parse_optional_bool_flag(raw_val) else {
                        return CommandOutcome::Error(format!(
                            "invalid boolean for --advisor-retry-timeout: {raw_val:?}"
                        ));
                    };
                    profile.advisor_retry_on_timeout = val;
                    i += 1;
                    continue;
                }
                match tok {
                    "--role" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error("--role requires a value".to_owned());
                        };
                        let Some(r) = ProfileRole::parse(val) else {
                            return CommandOutcome::Error(format!(
                                "unknown --role {val:?} (expected simple|sustained|architecture|audit|hardening|specialist|custom)"
                            ));
                        };
                        profile.role = r;
                        i += 2;
                    }
                    "--thinking" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error("--thinking requires a value".to_owned());
                        };
                        explicit_exec_thinking = Some(val.to_owned());
                        i += 2;
                    }
                    "--advisor" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--advisor requires `provider/model`".to_owned(),
                            );
                        };
                        let Some((ap, am)) = val.split_once('/') else {
                            return CommandOutcome::Error(format!(
                                "--advisor must be `provider/model` (got {val:?})"
                            ));
                        };
                        let a_auth = session.catalog.auth_overview(ap).active;
                        profile.advisor_enabled = true;
                        profile.advisor = Some(RoleTarget::new(ap, am, "", a_auth));
                        i += 2;
                    }
                    "--advisor-thinking" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--advisor-thinking requires a value".to_owned(),
                            );
                        };
                        explicit_advisor_thinking = Some(val.to_owned());
                        i += 2;
                    }
                    "--advisor-policy" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--advisor-policy requires a value".to_owned(),
                            );
                        };
                        let Some(pol) = advisor::Policy::parse(val) else {
                            return CommandOutcome::Error(format!(
                                "unknown --advisor-policy {val:?} (expected off|light|standard|strict)"
                            ));
                        };
                        profile.advisor_policy = pol;
                        i += 2;
                    }
                    "--advisor-fallback" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--advisor-fallback requires `provider/model`".to_owned(),
                            );
                        };
                        let Some((fp, fm)) = val.split_once('/') else {
                            return CommandOutcome::Error(format!(
                                "--advisor-fallback must be `provider/model` (got {val:?})"
                            ));
                        };
                        let f_auth = session.catalog.auth_overview(fp).active;
                        profile.advisor_fallback = Some(RoleTarget::new(fp, fm, "", f_auth));
                        i += 2;
                    }
                    "--advisor-fallback-thinking" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--advisor-fallback-thinking requires a value".to_owned(),
                            );
                        };
                        explicit_fallback_thinking = Some(val.to_owned());
                        i += 2;
                    }
                    "--allow-arbitrator-substitute" => {
                        profile.allow_arbitrator_as_substitute_advisor = true;
                        i += 1;
                    }
                    "--advisor-timeout" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--advisor-timeout requires seconds".to_owned(),
                            );
                        };
                        let Ok(secs) = val.parse::<u32>() else {
                            return CommandOutcome::Error(format!(
                                "invalid --advisor-timeout {val:?} (expected positive integer seconds)"
                            ));
                        };
                        profile.advisor_timeout_seconds = Some(secs);
                        i += 2;
                    }
                    "--advisor-retries" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--advisor-retries requires a count (0-5)".to_owned(),
                            );
                        };
                        let Ok(retries) = val.parse::<u32>() else {
                            return CommandOutcome::Error(format!(
                                "invalid --advisor-retries {val:?} (expected integer 0-5)"
                            ));
                        };
                        profile.advisor_retries = Some(retries);
                        i += 2;
                    }
                    "--advisor-retry-timeout" => {
                        profile.advisor_retry_on_timeout = true;
                        i += 1;
                    }
                    "--arbitrator" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--arbitrator requires `provider/model`".to_owned(),
                            );
                        };
                        let Some((ap, am)) = val.split_once('/') else {
                            return CommandOutcome::Error(format!(
                                "--arbitrator must be `provider/model` (got {val:?})"
                            ));
                        };
                        let a_auth = session.catalog.auth_overview(ap).active;
                        profile.arbitrator_enabled = true;
                        profile.arbitrator = Some(RoleTarget::new(ap, am, "", a_auth));
                        i += 2;
                    }
                    "--arbitrator-thinking" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--arbitrator-thinking requires a value".to_owned(),
                            );
                        };
                        explicit_arbitrator_thinking = Some(val.to_owned());
                        i += 2;
                    }
                    "--ralph" => {
                        profile.ralph_enabled = true;
                        i += 1;
                    }
                    "--no-ralph" => {
                        profile.ralph_enabled = false;
                        i += 1;
                    }
                    "--ralph-max" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--ralph-max requires an integer".to_owned(),
                            );
                        };
                        let Ok(max_it) = val.parse::<i64>() else {
                            return CommandOutcome::Error(format!("invalid --ralph-max {val:?}"));
                        };
                        profile.ralph_max_iterations = max_it;
                        i += 2;
                    }
                    "--ralph-reflect" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--ralph-reflect requires an integer".to_owned(),
                            );
                        };
                        let Ok(reflect) = val.parse::<i64>() else {
                            return CommandOutcome::Error(format!(
                                "invalid --ralph-reflect {val:?}"
                            ));
                        };
                        profile.ralph_reflect_every = reflect;
                        i += 2;
                    }
                    "--min-complexity" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--min-complexity requires 1-5".to_owned(),
                            );
                        };
                        let Ok(min_c) = val.parse::<u8>() else {
                            return CommandOutcome::Error(format!(
                                "invalid --min-complexity {val:?}"
                            ));
                        };
                        profile.min_complexity = min_c;
                        i += 2;
                    }
                    "--max-complexity" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--max-complexity requires 1-5".to_owned(),
                            );
                        };
                        let Ok(max_c) = val.parse::<u8>() else {
                            return CommandOutcome::Error(format!(
                                "invalid --max-complexity {val:?}"
                            ));
                        };
                        profile.max_complexity = max_c;
                        i += 2;
                    }
                    "--context" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--context requires continue|compact|fresh_session".to_owned(),
                            );
                        };
                        let Some(c) = ContextStrategy::parse(val) else {
                            return CommandOutcome::Error(format!(
                                "unknown --context {val:?} (expected continue|compact|fresh_session)"
                            ));
                        };
                        profile.context_policy = c;
                        i += 2;
                    }
                    "--description" => {
                        let Some(&val) = tokens.get(i + 1) else {
                            return CommandOutcome::Error(
                                "--description requires a value".to_owned(),
                            );
                        };
                        profile.description = val.to_owned();
                        i += 2;
                    }
                    unknown => {
                        return CommandOutcome::Error(format!(
                            "unknown option {unknown:?} for `auto profiles add`; run `goshcoder auto --help` for supported flags"
                        ));
                    }
                }
            }

            let mut notes = Vec::new();
            // Resolve & validate executor thinking
            if let Some(req) = explicit_exec_thinking {
                match validate_cli_thinking(&session.catalog, "executor", prov, model, &req) {
                    Ok(Some(note)) => notes.push(note),
                    Ok(None) => {}
                    Err(err) => return CommandOutcome::Error(err),
                }
                profile.executor.thinking = req;
            } else {
                let default_lvl = match profile.role {
                    ProfileRole::Simple => llm::THINKING_LOW,
                    ProfileRole::Architecture
                    | ProfileRole::Audit
                    | ProfileRole::Hardening
                    | ProfileRole::Specialist => llm::THINKING_HIGH,
                    _ => llm::THINKING_MEDIUM,
                };
                profile.executor.thinking = session
                    .catalog
                    .model(prov, model)
                    .map(|m| stream::clamp_thinking_level(&m, default_lvl))
                    .unwrap_or_else(|| default_lvl.to_owned());
            }

            // Resolve & validate advisor thinking
            if let Some(adv) = profile.advisor.as_mut() {
                if let Some(req) = explicit_advisor_thinking {
                    match validate_cli_thinking(
                        &session.catalog,
                        "advisor",
                        &adv.provider,
                        &adv.model,
                        &req,
                    ) {
                        Ok(Some(note)) => notes.push(note),
                        Ok(None) => {}
                        Err(err) => return CommandOutcome::Error(err),
                    }
                    adv.thinking = req;
                } else {
                    adv.thinking = session
                        .catalog
                        .model(&adv.provider, &adv.model)
                        .map(|m| stream::clamp_thinking_level(&m, llm::THINKING_HIGH))
                        .unwrap_or_else(|| llm::THINKING_HIGH.to_owned());
                }
            } else if explicit_advisor_thinking.is_some() {
                return CommandOutcome::Error(
                    "--advisor-thinking requires --advisor <provider/model>".to_owned(),
                );
            }

            // Resolve & validate advisor fallback thinking
            if let Some(fb) = profile.advisor_fallback.as_mut() {
                if let Some(req) = explicit_fallback_thinking {
                    match validate_cli_thinking(
                        &session.catalog,
                        "advisor fallback",
                        &fb.provider,
                        &fb.model,
                        &req,
                    ) {
                        Ok(Some(note)) => notes.push(note),
                        Ok(None) => {}
                        Err(err) => return CommandOutcome::Error(err),
                    }
                    fb.thinking = req;
                } else {
                    fb.thinking = session
                        .catalog
                        .model(&fb.provider, &fb.model)
                        .map(|m| stream::clamp_thinking_level(&m, llm::THINKING_HIGH))
                        .unwrap_or_else(|| llm::THINKING_HIGH.to_owned());
                }
            } else if explicit_fallback_thinking.is_some() {
                return CommandOutcome::Error(
                    "--advisor-fallback-thinking requires --advisor-fallback <provider/model>"
                        .to_owned(),
                );
            }

            // Resolve & validate arbitrator thinking
            if let Some(arb) = profile.arbitrator.as_mut() {
                if let Some(req) = explicit_arbitrator_thinking {
                    match validate_cli_thinking(
                        &session.catalog,
                        "arbitrator",
                        &arb.provider,
                        &arb.model,
                        &req,
                    ) {
                        Ok(Some(note)) => notes.push(note),
                        Ok(None) => {}
                        Err(err) => return CommandOutcome::Error(err),
                    }
                    arb.thinking = req;
                } else {
                    arb.thinking = session
                        .catalog
                        .model(&arb.provider, &arb.model)
                        .map(|m| stream::clamp_thinking_level(&m, llm::THINKING_HIGH))
                        .unwrap_or_else(|| llm::THINKING_HIGH.to_owned());
                }
            } else if explicit_arbitrator_thinking.is_some() {
                return CommandOutcome::Error(
                    "--arbitrator-thinking requires --arbitrator <provider/model>".to_owned(),
                );
            }

            match session.auto.edit_store_detailed(Scope::Global, |s| {
                s.upsert_profile_detailed(Scope::Global, profile)
            }) {
                Ok(saved) => {
                    let mut summary = format!(
                        "Saved engineering profile {:?} (executor {} [{}], role {}, ralph={}, context={}",
                        saved.name,
                        saved.executor.reference(),
                        if saved.executor.thinking.is_empty() {
                            "default"
                        } else {
                            &saved.executor.thinking
                        },
                        saved.role.as_str(),
                        if saved.ralph_enabled { "on" } else { "off" },
                        saved.context_policy.as_str()
                    );
                    if let Some(adv) = saved.advisor.as_ref().filter(|_| saved.advisor_enabled) {
                        summary.push_str(&format!(
                            ", advisor {} [{}]",
                            adv.reference(),
                            if adv.thinking.is_empty() {
                                "default"
                            } else {
                                &adv.thinking
                            }
                        ));
                    }
                    if let Some(arb) = saved
                        .arbitrator
                        .as_ref()
                        .filter(|_| saved.arbitrator_enabled)
                    {
                        summary.push_str(&format!(
                            ", arbitrator {} [{}]",
                            arb.reference(),
                            if arb.thinking.is_empty() {
                                "default"
                            } else {
                                &arb.thinking
                            }
                        ));
                        if saved.allow_arbitrator_as_substitute_advisor {
                            summary.push_str(" [substitute-opt-in]");
                        }
                    }
                    summary.push_str(").");
                    if !notes.is_empty() {
                        summary.push('\n');
                        summary.push_str(&notes.join("\n"));
                    }
                    CommandOutcome::Message(summary)
                }
                Err(err) => CommandOutcome::Error(err),
            }
        }
        "rm" | "remove" | "delete" => {
            if rest.is_empty() {
                return CommandOutcome::Error("usage: /auto profiles rm <name>".to_owned());
            }
            match session.auto.edit_store_detailed(Scope::Global, |s| {
                s.remove_profile_detailed(Scope::Global, rest)
            }) {
                Ok(true) => CommandOutcome::Message(format!("Removed profile {rest:?}.")),
                Ok(false) => CommandOutcome::Error(format!("No profile named {rest:?}.")),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        "export" => match session.auto.export_bundle() {
            Ok(json_text) => {
                if rest.is_empty() {
                    CommandOutcome::Message(json_text)
                } else {
                    let dest = Path::new(rest);
                    match fs::write(dest, &json_text) {
                        Ok(()) => CommandOutcome::Message(format!(
                            "Exported credential-free Auto Mode bundle to {}.",
                            dest.display()
                        )),
                        Err(err) => {
                            CommandOutcome::Error(format!("write {}: {err}", dest.display()))
                        }
                    }
                }
            }
            Err(err) => CommandOutcome::Error(err),
        },
        "import" => {
            if rest.is_empty() {
                return CommandOutcome::Error(
                    "usage: /auto profiles import <path.json>".to_owned(),
                );
            }
            match fs::read_to_string(rest)
                .map_err(|e| format!("read {rest}: {e}"))
                .and_then(|raw| session.auto.import_bundle(Scope::Global, &raw))
            {
                Ok(count) => CommandOutcome::Message(format!(
                    "Imported {count} profile(s) and rubric configuration from {rest} (credentials stripped/verified)."
                )),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        other => CommandOutcome::Error(format!(
            "unknown `/auto profiles` action {other:?}; try list, add, rm, export, import"
        )),
    }
}

fn dispatch_rubric_subcommand(
    session: &PreparedSession,
    args: &str,
    fullscreen: bool,
) -> CommandOutcome {
    let (action, rest) = args
        .split_once(char::is_whitespace)
        .map_or((args, ""), |(a, b)| (a, b.trim()));
    match action.to_ascii_lowercase().as_str() {
        "" | "list" => {
            if fullscreen && action.is_empty() {
                return CommandOutcome::OpenPanel(PanelTab::Rubric);
            }
            let s = session.auto.settings();
            let mut lines = vec!["Classification complexity rubric (1–5):".to_owned()];
            for lvl in &s.rubric.complexity_levels {
                lines.push(format!(
                    "  L{} {} — {}",
                    lvl.level, lvl.name, lvl.description
                ));
            }
            lines.push(format!(
                "\nCustom mapping rules ({}):",
                s.rubric.rules.len()
            ));
            for r in &s.rubric.rules {
                lines.push(format!(
                    "  {} -> profile={} (L{}-L{}, risk {:?}..{:?})",
                    r.name,
                    r.target_profile,
                    r.min_complexity,
                    r.max_complexity,
                    r.min_risk,
                    r.max_risk
                ));
            }
            CommandOutcome::Message(lines.join("\n"))
        }
        "add" => {
            // /auto rubric add <name> <category> <min>-<max> <profile>
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 4 {
                return CommandOutcome::Error(
                    "usage: /auto rubric add <rule-name> <category> <min-max> <profile>".to_owned(),
                );
            }
            let Some(cat) = TaskCategory::parse(parts[1]) else {
                return CommandOutcome::Error(format!("unknown task category {:?}", parts[1]));
            };
            let (min_c, max_c) = parts[2]
                .split_once('-')
                .and_then(|(a, b)| Some((a.parse::<u8>().ok()?, b.parse::<u8>().ok()?)))
                .unwrap_or((1, 5));
            let target = sanitize_profile_name(parts[3]);
            let rule = RubricRule {
                name: parts[0].to_owned(),
                categories: vec![cat],
                min_complexity: min_c.clamp(1, 5),
                max_complexity: max_c.clamp(min_c.clamp(1, 5), 5),
                min_risk: RiskLevel::Low,
                max_risk: RiskLevel::Critical,
                project_types: Vec::new(),
                target_profile: target.clone(),
                require_advisor: None,
                require_ralph: None,
                context_strategy: None,
                require_audit: None,
                escalation_profile: None,
            };
            match session.auto.edit_store_detailed(Scope::Global, |s| {
                s.add_rubric_rule_detailed(Scope::Global, rule)
            }) {
                Ok(()) => CommandOutcome::Message(format!(
                    "Added rubric rule {:?}: {} (L{}-L{}) -> profile {:?}.",
                    parts[0],
                    cat.as_str(),
                    min_c,
                    max_c,
                    target
                )),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        "rm" | "remove" => {
            if rest.is_empty() {
                return CommandOutcome::Error("usage: /auto rubric rm <rule-name>".to_owned());
            }
            match session.auto.edit_store_detailed(Scope::Global, |s| {
                s.remove_rubric_rule_detailed(Scope::Global, rest)
            }) {
                Ok(true) => CommandOutcome::Message(format!("Removed rubric rule {rest:?}.")),
                Ok(false) => CommandOutcome::Error(format!("No rubric rule named {rest:?}.")),
                Err(err) => CommandOutcome::Error(err),
            }
        }
        other => CommandOutcome::Error(format!(
            "unknown `/auto rubric` action {other:?}; try list, add, rm"
        )),
    }
}

fn dispatch_override_subcommand(session: &PreparedSession, args: &str) -> CommandOutcome {
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        let st = session.auto.state_snapshot();
        let status_detail = match st.effective_override_state() {
            Some(ov) => format!(
                "Override status: {} (requested profile={}, requested phase={}, scope={}, active profile={}, active phase={}){}",
                ov.status.as_str(),
                ov.requested_profile.as_deref().unwrap_or("auto"),
                ov.requested_phase.map_or("auto", LifecyclePhase::as_str),
                ov.scope_phase.map_or("session", LifecyclePhase::as_str),
                if st.active_profile.is_empty() {
                    "none"
                } else {
                    st.active_profile.as_str()
                },
                st.phase.as_str(),
                ov.reason
                    .as_deref()
                    .map(|r| format!("\nDetail: {r}"))
                    .unwrap_or_default()
            ),
            None => format!(
                "Override status: none (active profile={}, active phase={})",
                if st.active_profile.is_empty() {
                    "none"
                } else {
                    st.active_profile.as_str()
                },
                st.phase.as_str()
            ),
        };
        return CommandOutcome::Message(format!(
            "{status_detail}\nUsage: /auto override <profile> | /auto override phase:<phase> | /auto override clear"
        ));
    }
    if trimmed.eq_ignore_ascii_case("clear") || trimmed.eq_ignore_ascii_case("off") {
        return match session.auto.apply_override_with_session(
            None,
            None,
            &session.runtime,
            &session.advisor,
            session.ralph.as_ref(),
            &|| session.sync_auto_runtime(),
        ) {
            Ok(msg) => CommandOutcome::Message(msg),
            Err(err) => CommandOutcome::Error(err),
        };
    }
    if let Some(phase_str) = trimmed.strip_prefix("phase:") {
        let Some(phase) = LifecyclePhase::parse(phase_str) else {
            return CommandOutcome::Error(format!("unknown lifecycle phase {phase_str:?}"));
        };
        let cur_prof = session.auto.state_snapshot().user_override_profile;
        return match session.auto.apply_override_with_session(
            cur_prof,
            Some(phase),
            &session.runtime,
            &session.advisor,
            session.ralph.as_ref(),
            &|| session.sync_auto_runtime(),
        ) {
            Ok(msg) => CommandOutcome::Message(msg),
            Err(err) => CommandOutcome::Error(err),
        };
    }
    let cur_phase = session.auto.state_snapshot().user_override_phase;
    match session.auto.apply_override_with_session(
        Some(sanitize_profile_name(trimmed)),
        cur_phase,
        &session.runtime,
        &session.advisor,
        session.ralph.as_ref(),
        &|| session.sync_auto_runtime(),
    ) {
        Ok(msg) => CommandOutcome::Message(msg),
        Err(err) => CommandOutcome::Error(err),
    }
}

fn format_role_cost(cost_usd: f64, is_subscription: bool) -> String {
    if is_subscription && cost_usd <= 0.0 {
        "subscription".to_owned()
    } else if is_subscription {
        format!("${cost_usd:.4} + subscription")
    } else {
        format!("${cost_usd:.4}")
    }
}

fn format_role_with_agent_identity(session: &PreparedSession, raw_role: &str) -> String {
    let trimmed = raw_role.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return trimmed.to_owned();
    }
    let first_tok = trimmed.split_whitespace().next().unwrap_or(trimmed);
    let Some((prov, model)) = first_tok.split_once('/') else {
        return trimmed.to_owned();
    };
    if !crate::agents::is_agent_provider(prov) {
        return trimmed.to_owned();
    }
    let cwd = session
        .workspace
        .as_ref()
        .map(|w| w.root())
        .or(Some(session.config.workdir.as_path()));
    let ident = crate::agents::bridge()
        .map(|b| b.resolve_model_identity(prov, model))
        .unwrap_or_else(|| crate::agents::resolve_agent_model_identity(prov, model, cwd));
    let display = ident.display_model_name();
    let prov_name = crate::provider_usage::short_provider_name(prov);
    let billing = ident
        .billing_detail
        .as_deref()
        .map(|b| format!(" · {b}"))
        .unwrap_or_default();
    let concrete = ident
        .resolved_id
        .as_deref()
        .map(|id| format!("{id}, "))
        .unwrap_or_default();
    format!(
        "{trimmed} -> {display} ({concrete}{prov_name}{billing}; {})",
        ident.source.detail_label()
    )
}

pub fn format_status(session: &PreparedSession) -> String {
    let ov = session
        .auto
        .overview(&session.runtime, &session.advisor, session.ralph.as_ref());
    let mode_state = if !ov.mode.is_active() {
        "inactive — Manual Mode"
    } else if ov.paused {
        "PAUSED"
    } else {
        "active"
    };
    let mut lines = vec![
        format!(
            "Auto Mode: {} ({}, source={}, global default={})",
            ov.mode.title(),
            mode_state,
            ov.mode_source,
            session
                .auto
                .with_store(|s| s.layer_settings(Scope::Global).mode.title())
        ),
        format!("Lifecycle phase: {}", ov.phase.title()),
        format!("Stage state: {}", ov.stage_state.title()),
        format!(
            "Classification: {} (complexity: {})",
            ov.current_category.as_deref().unwrap_or("none"),
            ov.current_complexity
                .map_or_else(|| "n/a".to_owned(), |c| format!("L{c}"))
        ),
        format!(
            "Active profile: {} (configured: {})",
            if ov.active_profile.is_empty() {
                "none"
            } else {
                &ov.active_profile
            },
            ov.settings.profiles.len()
        ),
        format!(
            "Executor (effective): {}",
            format_role_with_agent_identity(session, &ov.active_executor)
        ),
        format!(
            "Advisor (effective): {}",
            format_role_with_agent_identity(session, &ov.active_advisor)
        ),
        format!(
            "Arbitrator (effective): {}",
            format_role_with_agent_identity(session, &ov.active_arbitrator)
        ),
        format!("Ralph: {}", ov.ralph_summary),
        format!("Decision engine: {}", ov.decision_engine),
        format!("Context summarizer: {}", ov.summarizer),
        format!(
            "Counters: decisions task {}/{} · session {}/{} · summarizations={} · rotations={} · audits={} unique (attempts={}, restarts={}, open findings={}, blocking={}, suspected={}) · hardening cycles={} (continuation turns={}) · escalations={} · archived sessions={}",
            ov.decisions_task,
            ov.settings.decision.max_decisions_per_task,
            ov.decisions_session,
            ov.settings.decision.max_decisions_per_session,
            ov.summarizations_task,
            ov.context_rotations,
            ov.audits_completed,
            ov.audit_attempts,
            ov.audit_restarts,
            ov.open_audit_findings,
            ov.blocking_audit_findings,
            ov.suspected_audit_findings,
            ov.hardening_cycles,
            ov.hardening_continuation_turns,
            ov.escalations,
            ov.archived_sessions_count
        ),
    ];
    if ov.profile_drift.has_drift() {
        lines.push(format!(
            "PROFILE DRIFT WARNING: {}",
            ov.profile_drift.summary_line()
        ));
        for d in &ov.profile_drift.diffs {
            lines.push(format!(
                "  {}: configured={} | effective={}{}",
                d.role,
                d.configured,
                d.effective,
                if d.affects_audit_independence {
                    " (reapplying will archive incomplete audit and restart independently)"
                } else {
                    ""
                }
            ));
        }
        lines.push(
            "  Action: run `/auto profile reapply --resume` (or `/auto reload-profile`) to validate and switch safely."
                .to_owned(),
        );
    } else if !ov.active_profile.is_empty() {
        lines.push(format!(
            "Configured profile `{}` alignment: aligned (configured executor={})",
            ov.active_profile, ov.profile_drift.configured_executor
        ));
    }
    let sched = session
        .auto
        .compute_live_audit_schedule(session.ralph.as_ref());
    lines.push(format!("Next scheduled audit: {}", sched.summary));
    if let Some(ref prev_reason) = sched.previous_audit_reason {
        lines.push(format!("Previous audit reason: {prev_reason}"));
    }
    let (sess_tokens, sess_cost_usd, sess_unknown_cost) =
        session.runtime.agent().session_usage_totals();
    lines.push(format!(
        "Task metered expenditure (known total): ${:.5} (executor={}, advisor={}, arbitrator={}, Jev=${:.5}, summarizer=${:.5}; audits=${:.4}, specialist=${:.4})",
        ov.total_metered_cost_usd,
        format_role_cost(ov.executor_cost_usd, ov.executor_is_subscription),
        format_role_cost(ov.advisor_cost_usd, ov.advisor_is_subscription),
        format_role_cost(ov.arbitrator_cost_usd, ov.arbitrator_is_subscription),
        ov.decision_cost_usd,
        ov.summarizer_cost_usd,
        ov.audits_cost_usd,
        ov.specialist_cost_usd,
    ));
    let unknown_note = if sess_unknown_cost {
        " (some provider replies omitted cost metadata)"
    } else {
        ""
    };
    lines.push(format!(
        "Current session usage: cumulative tokens={} · metered session spend=${:.5}{unknown_note}",
        sess_tokens, sess_cost_usd
    ));
    if ov.active_background_jobs > 0 || ov.completed_background_jobs > 0 {
        let jobs = session.background.snapshot_records();
        let active_labels: Vec<String> = jobs
            .iter()
            .filter(|j| j.status.is_active())
            .map(|j| {
                let el =
                    crate::activity::format_elapsed_ms(j.elapsed_ms(crate::activity::now_ms()));
                format!("{} ({}, {})", j.display_label(), j.status.as_str(), el)
            })
            .collect();
        let running_desc = if active_labels.is_empty() {
            "none".to_owned()
        } else {
            active_labels.join("; ")
        };
        lines.push(format!(
            "Background verification jobs: {} running, {} completed [{}]",
            ov.active_background_jobs, ov.completed_background_jobs, running_desc
        ));
    }
    lines.push(format!("Next checkpoint: {}", ov.next_checkpoint));
    if let Some(ref prereq) = ov.unmet_prerequisite {
        lines.push(format!("Unmet prerequisite: {prereq}"));
    }
    if let Some(ref audit_status) = ov.active_audit_status {
        lines.push(format!("Active audit: {audit_status}"));
    }
    if let Some(ref ap) = ov.audit_advisor_approval_summary {
        lines.push(format!("Audit advisor approval: {ap}"));
    }
    if let Some(ref notice) = ov.completed_stage1_recovery_notice {
        lines.push(format!("Recovery available: {notice}"));
    }
    if let Some(ref notice) = ov.completed_stage2_recovery_notice {
        lines.push(format!("Recovery available: {notice}"));
    }
    if let Some(ref notice) = ov.paused_verified_hardening_notice {
        lines.push(format!("Recovery available: {notice}"));
    }
    if let Some(ref notice) = session.auto.mismatched_profile_phase_recovery_notice() {
        lines.push(format!("Profile/phase mismatch recovery: {notice}"));
    }
    if let Some(ref ov_st) = ov.override_state {
        lines.push(format!(
            "Profile override: {} (requested profile={}, phase={}{})",
            ov_st.status.as_str(),
            ov_st.requested_profile.as_deref().unwrap_or("auto"),
            ov_st.requested_phase.map_or("auto", LifecyclePhase::as_str),
            ov_st
                .reason
                .as_deref()
                .map(|r| format!("; {r}"))
                .unwrap_or_default()
        ));
    }
    if let Some(ref warn) = ov.inconsistent_audit_notice {
        lines.push(format!(
            "Audit recovery warning: {warn} (run `/auto audit recover` or `/auto audit submit <file.json>`)"
        ));
    }
    if let Some(ref parent) = ov.parent_mission_summary {
        lines.push(format!("Parent mission: {parent}"));
    }
    if let Some(ref temp) = ov.temporary_objective {
        lines.push(format!(
            "Active temporary objective: {} ({})",
            temp.title,
            temp.kind.title()
        ));
    } else if let Some(ref closed) = ov.last_completed_temporary_objective {
        lines.push(format!(
            "Active temporary objective: none (restored to parent mission; last completed: {} — {})",
            closed.title, closed.outcome_summary
        ));
    }
    if let Some(ref ms) = ov.mission_scope {
        let phase_suffix = ms
            .active_phase_id
            .as_deref()
            .and_then(|aid| ms.approved_phases.iter().find(|p| p.phase_id == aid))
            .map(|p| format!(" · active phase: {} ({})", p.title, p.phase_id))
            .unwrap_or_default();
        lines.push(format!(
            "Mission scope: AUTHORIZED — {}{phase_suffix}",
            ms.compact_sidebar_badge()
        ));
    } else {
        lines.push(format!(
            "Mission scope: NOT AUTHORIZED (unconfigured default policy: {}; run `goshcoder scope authorize --roadmap ROADMAP.md`)",
            ov.settings.mission_scope.policy.as_str()
        ));
    }
    lines.push(format!(
        "Git automation: {} (checkpoint={} · published={})",
        ov.settings.git.mode.as_str(),
        ov.git_state
            .last_checkpoint
            .as_ref()
            .map(|c| c.short_sha.as_str())
            .unwrap_or("none"),
        ov.git_state
            .last_published
            .as_ref()
            .map(|p| p.short_sha.as_str())
            .unwrap_or("none")
    ));
    for warn in &ov.limit_warnings {
        lines.push(format!("LIMIT WARNING: {warn}"));
    }
    if let Some(ref reason) = ov.pause_reason {
        lines.push(format!("Pause reason: {reason}"));
    }
    if let Some(ref diag) = ov.pause_diagnosis {
        lines.push(format!(
            "Pause diagnosis: [{}] human_intervention_required={} | reason: {}",
            diag.category.title(),
            diag.human_intervention_required,
            diag.reason
        ));
        if !diag.authority_checked.is_empty() {
            lines.push(format!(
                "  Authority checked: {} (advisor/arbitrator attempted: {})",
                diag.authority_checked, diag.advisor_or_arbitrator_attempted
            ));
        }
        if !diag.next_action.is_empty() {
            lines.push(format!("  Next action: {}", diag.next_action));
        }
    }
    if let Some(ref last) = ov.last_decision {
        let conf_str = last.format_confidence();
        let jev_rec = if last.jev_recommendation.is_empty() {
            String::new()
        } else {
            format!(", jev_rec={}", last.jev_recommendation)
        };
        lines.push(format!(
            "Last decision #{}: {} -> {} ({} {}, authority={}, outcome={}{jev_rec})",
            last.id,
            last.from_phase,
            last.to_phase,
            conf_str,
            if last.confidence_kind.is_empty() {
                "conf"
            } else {
                &last.confidence_kind
            },
            last.decision_authority.as_str(),
            last.policy_outcome
        ));
    }
    if let Some(ref pending) = ov.pending_transition {
        lines.push(format!(
            "Pending transition (Assisted Auto): profile={:?}, phase={}, context={} — run `/auto approve` or `/auto reject`",
            pending.plan.effective_profile,
            pending.plan.target_phase.as_str(),
            pending.plan.context_strategy.as_str()
        ));
    }
    if let Some(ref af) = ov.active_failover {
        let status_word = if af.awaiting_user_approval {
            format!(
                "AWAITING APPROVAL (/failover approve --proposal-id {})",
                af.failover_id
            )
        } else if af.restoration_pending {
            "ACTIVE (restoration queued at next safe checkpoint)".to_owned()
        } else {
            "ACTIVE (temporary replacement team)".to_owned()
        };
        let billing_note = if crate::agents::is_agent_provider(&af.effective_team.executor.provider)
        {
            "subscription-backed"
        } else {
            "metered API"
        };
        lines.push(format!(
            "Provider failover: {status_word} · configured profile `{}` -> effective team [{}] · reason: {} ({billing_note})",
            af.original_profile,
            af.effective_team.summary(),
            af.reason,
        ));
        if let Some(reset_ms) = af.known_reset_at_ms {
            lines.push(format!("  Known provider reset timestamp (ms): {reset_ms}"));
        }
    } else if ov.settings.failover.strategy != crate::failover::FailoverStrategy::Disabled {
        lines.push(format!(
            "Provider failover: {} (idle — running configured team; billing={})",
            ov.settings.failover.strategy.as_str(),
            ov.settings.failover.billing_policy.as_str()
        ));
    }
    if ov.settings.git.mode != crate::git_auto::GitAutomationMode::Manual
        || ov.git_state.last_checkpoint.is_some()
        || ov.git_state.pending_publication.is_some()
        || ov.git_state.last_failure.is_some()
    {
        let cp = ov
            .git_state
            .last_checkpoint
            .as_ref()
            .map(|c| c.short_sha.as_str())
            .unwrap_or("none");
        let pub_c = ov
            .git_state
            .last_published
            .as_ref()
            .map(|c| c.short_sha.as_str())
            .unwrap_or("none");
        let pend = ov
            .git_state
            .pending_publication
            .as_ref()
            .map(|p| {
                format!(
                    " · PENDING push {} -> {}/{}",
                    &p.target_sha[..p.target_sha.len().min(10)],
                    p.remote_name,
                    p.destination_branch
                )
            })
            .unwrap_or_default();
        let fail = ov
            .git_state
            .last_failure
            .as_deref()
            .map(|f| format!(" · LAST ERROR: {f}"))
            .unwrap_or_default();
        lines.push(format!(
            "Git automation: {} (last checkpoint={cp} · last published={pub_c}{pend}{fail})",
            ov.settings.git.mode.as_str(),
        ));
    }
    if let Some(ref pend_cfg) = ov.pending_config_activation {
        lines.push(format!(
            "Pending configuration activation: {} ({} change(s)) — waiting for next safe checkpoint ({})",
            pend_cfg.summary,
            pend_cfg.changed_keys_count,
            pend_cfg.reason
        ));
    }
    if let Some(ref ms) = ov.mission_scope {
        lines.push(format!("Mission scope: {}", ms.authorization_summary()));
        if let Some(ref pend_scope) = ms.pending_clarification {
            lines.push(format!(
                "Pending mission scope decision: {} ({}) — run `/scope status`",
                pend_scope.proposed_work,
                pend_scope.classification.title()
            ));
        }
    }
    lines.join("\n")
}

/// Truthful external CLI status formatter for `goshcoder auto status`.
///
/// Distinguishes live running sessions (via [`crate::auto_lifecycle::LiveSessionSnapshot`])
/// from persisted workspace state and global configured defaults, and NEVER
/// prints global Manual defaults as though they were an active Full Auto team.
pub fn format_external_status(
    session: &PreparedSession,
    live: Option<&crate::auto_lifecycle::LiveSessionSnapshot>,
    read_only_ralph: Option<&str>,
) -> String {
    let now_ms = crate::activity::now_ms();
    if let Some(snap) = live
        && snap.is_live(now_ms)
    {
        let age =
            crate::activity::format_age_ms(now_ms.saturating_sub(snap.updated_at_ms).max(0) as u64);
        let state_word = if snap.paused { "PAUSED" } else { "active" };
        let mut lines = vec![
            format!(
                "Status source: LIVE session (pid={}, updated {age}, mode_source={})",
                snap.pid, snap.mode_source
            ),
            format!("Auto Mode: {} ({state_word})", snap.effective_mode),
            format!("Lifecycle phase: {}", snap.phase),
            format!(
                "Stage state: {}",
                if snap.stage_state.is_empty() {
                    "incomplete"
                } else {
                    &snap.stage_state
                }
            ),
            format!(
                "Active profile: {}",
                if snap.active_profile.is_empty() {
                    "none"
                } else {
                    &snap.active_profile
                }
            ),
            format!("Executor (effective): {}", snap.executor),
            format!("Advisor (effective): {}", snap.advisor),
            format!("Arbitrator (effective): {}", snap.arbitrator),
            format!("Decision engine: {}", snap.decision_engine),
            format!("Context summarizer: {}", snap.summarizer),
            format!("Ralph: {}", snap.ralph_summary),
        ];
        // Re-check live runtime against current on-disk auto.json so external config
        // edits show drift immediately in `goshcoder auto status`!
        let live_exec_think = snap
            .roles
            .iter()
            .find(|r| r.role.eq_ignore_ascii_case("Executor"))
            .map(|r| r.reasoning.as_str())
            .unwrap_or("");
        let drift = session.auto.detect_profile_drift_against(
            &snap.executor,
            live_exec_think,
            (!snap.advisor.eq_ignore_ascii_case("off")).then(|| {
                let base = snap.advisor.split(" (").next().unwrap_or(&snap.advisor);
                (base, "")
            }),
            (!snap.arbitrator.eq_ignore_ascii_case("off"))
                .then_some((snap.arbitrator.as_str(), "")),
        );
        if drift.has_drift() {
            lines.push(format!("PROFILE DRIFT WARNING: {}", drift.summary_line()));
            for d in &drift.diffs {
                lines.push(format!(
                    "  {}: configured={} | effective={}",
                    d.role, d.configured, d.effective
                ));
            }
            lines.push(
                "  Action: run `/auto profile reapply --resume` in the live TUI (or `goshcoder auto profile reapply` once paused/stopped)."
                    .to_owned(),
            );
        } else if !drift.active_profile.is_empty() {
            lines.push(format!(
                "Configured profile `{}`: executor={} (aligned with effective runtime)",
                drift.active_profile, drift.configured_executor
            ));
        }
        if !snap.roles.is_empty() {
            lines.push("Live engineering team activity:".to_owned());
            for r in &snap.roles {
                let elapsed = r
                    .started_at_ms
                    .map(|s| {
                        format!(
                            " · {}",
                            crate::activity::format_elapsed_ms(
                                now_ms.saturating_sub(s).max(0) as u64
                            )
                        )
                    })
                    .unwrap_or_default();
                let reasoning = if r.reasoning.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", r.reasoning.to_ascii_uppercase())
                };
                lines.push(format!(
                    "  {:<16} {}{} — {} ({}{elapsed})",
                    r.role, r.model, reasoning, r.detail, r.state
                ));
            }
        }
        if !snap.background_jobs.is_empty() {
            let running = snap
                .background_jobs
                .iter()
                .filter(|j| j.status.is_active())
                .count();
            let done = snap.background_jobs.len().saturating_sub(running);
            lines.push(format!(
                "Background verification jobs: {running} running, {done} completed"
            ));
            for j in &snap.background_jobs {
                let el = crate::activity::format_elapsed_ms(j.elapsed_ms(now_ms));
                lines.push(format!(
                    "  [{}] {} — {} ({el})",
                    j.id,
                    j.display_label(),
                    j.status.as_str()
                ));
            }
        }
        let acc = &snap.accounting;
        lines.push(format!(
            "Task metered expenditure (known total): ${:.5} (executor={}, advisor={}, arbitrator={}, Jev=${:.5}, summarizer=${:.5})",
            acc.total_known_metered_task_usd,
            format_role_cost(acc.executor_task_metered_usd, acc.executor_subscription_backed),
            format_role_cost(acc.advisor_task_metered_usd, acc.advisor_subscription_backed),
            format_role_cost(
                acc.arbitrator_task_metered_usd,
                acc.arbitrator_subscription_backed
            ),
            acc.decision_engine_task_metered_usd,
            acc.summarizer_task_metered_usd,
        ));
        let ctx = acc
            .active_context_percent
            .map(|p| format!(" · active context {p}%"))
            .unwrap_or_default();
        let unk = if acc.has_unknown_costs {
            " · unknown/unreported costs present"
        } else {
            ""
        };
        lines.push(format!(
            "Current session usage: cumulative tokens={} · metered session spend=${:.5}{ctx}{unk}",
            acc.session_cumulative_tokens, acc.current_session_metered_usd
        ));
        if let Some(ref reason) = snap.pause_reason {
            lines.push(format!("Pause reason: {reason}"));
        }
        if let Some(ref diag) = snap.pause_diagnosis {
            lines.push(format!(
                "Pause diagnosis: [{}] human_intervention_required={} | reason: {}",
                diag.category.title(),
                diag.human_intervention_required,
                diag.reason
            ));
            if !diag.authority_checked.is_empty() {
                lines.push(format!(
                    "  Authority checked: {} (advisor/arbitrator attempted: {})",
                    diag.authority_checked, diag.advisor_or_arbitrator_attempted
                ));
            }
            if !diag.next_action.is_empty() {
                lines.push(format!("  Next action: {}", diag.next_action));
            }
        }
        if let Some(ref parent) = snap.parent_mission_summary {
            lines.push(format!("Parent mission: {parent}"));
        }
        if let Some(ref temp) = snap.temporary_objective_summary {
            lines.push(format!("Active temporary objective: {temp}"));
        } else if let Some(ref closed) = snap.last_completed_temporary_objective_summary {
            lines.push(format!(
                "Active temporary objective: none (restored to parent mission; last completed: {closed})"
            ));
        }
        if let Some(ref af) = snap.active_failover {
            let status_word = if af.awaiting_user_approval {
                "AWAITING APPROVAL"
            } else if af.restoration_pending {
                "ACTIVE (restoration queued)"
            } else {
                "ACTIVE (temporary team)"
            };
            lines.push(format!(
                "Provider failover: {status_word} · configured `{}` -> effective [{}] ({})",
                af.original_profile,
                af.effective_team.summary(),
                af.reason
            ));
        }
        {
            let cp = snap.git_last_checkpoint.as_deref().unwrap_or("none");
            let pub_c = snap.git_last_published.as_deref().unwrap_or("none");
            let pend = snap
                .git_pending_publication
                .as_deref()
                .map(|p| format!(" · pending: {p}"))
                .unwrap_or_default();
            let fail = snap
                .git_last_failure
                .as_deref()
                .map(|f| format!(" · error: {f}"))
                .unwrap_or_default();
            lines.push(format!(
                "Git automation: {} (checkpoint={cp} · published={pub_c}{pend}{fail})",
                if snap.git_mode.is_empty() {
                    "manual"
                } else {
                    snap.git_mode.as_str()
                }
            ));
        }
        if let Some(ref pend_cfg) = snap.pending_config_activation {
            lines.push(format!(
                "Pending configuration activation: {} ({})",
                pend_cfg.summary, pend_cfg.reason
            ));
        }
        if let Some(ref ms_sum) = snap.mission_scope_summary {
            let phase_suffix = snap
                .active_roadmap_phase
                .as_deref()
                .map(|p| format!(" · active phase: {p}"))
                .unwrap_or_default();
            lines.push(format!(
                "Mission scope: AUTHORIZED — {ms_sum}{phase_suffix}"
            ));
        } else {
            let def_pol = snap
                .mission_scope_policy
                .as_deref()
                .unwrap_or("approved-roadmap-progression");
            lines.push(format!(
                "Mission scope: NOT AUTHORIZED (unconfigured default policy: {def_pol}; run `goshcoder scope authorize --roadmap ROADMAP.md`)"
            ));
        }
        for warn in &snap.limit_warnings {
            lines.push(format!("LIMIT WARNING: {warn}"));
        }
        if let Some(ref pend_scope) = snap.pending_scope_clarification {
            lines.push(format!(
                "Pending scope decision: {pend_scope} (run `goshcoder scope status` or `/scope status`)"
            ));
        }
        let ov = session
            .auto
            .overview(&session.runtime, &session.advisor, session.ralph.as_ref());
        if let Some(ref sched) = snap.next_audit_schedule {
            lines.push(format!(
                "Audit cycles: {} unique / {} max (attempts={}, restarts={})",
                sched.unique_cycles, sched.max_cycles, sched.total_attempts, sched.restarts
            ));
            lines.push(format!("Next scheduled audit: {}", sched.summary));
            if let Some(ref prev_reason) = sched.previous_audit_reason {
                lines.push(format!("Previous audit reason: {prev_reason}"));
            }
        }
        if let Some(ref prereq) = snap.unmet_prerequisite {
            lines.push(format!("Unmet prerequisite: {prereq}"));
        }
        if let Some(ref audit_status) = ov.active_audit_status {
            lines.push(format!("Active audit: {audit_status}"));
        }
        if let Some(ref ap) = ov.audit_advisor_approval_summary {
            lines.push(format!("Audit advisor approval: {ap}"));
        }
        if let Some(ref notice) = ov.completed_stage1_recovery_notice {
            lines.push(format!("Recovery available: {notice}"));
        }
        if let Some(ref notice) = ov.completed_stage2_recovery_notice {
            lines.push(format!("Recovery available: {notice}"));
        }
        if let Some(ref notice) = ov.paused_verified_hardening_notice {
            lines.push(format!("Recovery available: {notice}"));
        }
        if let Some(ref warn) = ov.inconsistent_audit_notice {
            lines.push(format!(
                "Audit recovery warning: {warn} (run `/auto audit recover` or `/auto audit submit <file.json>`)"
            ));
        }
        if let Some(ref last) = ov.last_decision {
            lines.push(format!(
                "Last decision #{}: {} -> {} ({} {}, authority={}, outcome={})",
                last.id,
                last.from_phase,
                last.to_phase,
                last.format_confidence(),
                if last.confidence_kind.is_empty() {
                    "conf"
                } else {
                    &last.confidence_kind
                },
                last.decision_authority.as_str(),
                last.policy_outcome
            ));
        }
        return lines.join("\n");
    }

    // No live session detected: clearly separate configured defaults from persisted workspace state!
    let ov = session
        .auto
        .overview(&session.runtime, &session.advisor, session.ralph.as_ref());
    let st = session.auto.state_snapshot();
    let persisted_ts = st
        .history
        .back()
        .map(|h| h.timestamp_ms)
        .unwrap_or(0)
        .max(st.last_decision_at_ms)
        .max(st.task_started_at_ms);
    let persisted_age = if persisted_ts >= 946_684_800_000 {
        crate::activity::format_age_ms(now_ms.saturating_sub(persisted_ts).max(0) as u64)
    } else if persisted_ts > 0 {
        "recorded timestamp".to_owned()
    } else {
        "never persisted".to_owned()
    };
    let stale_live_note = live
        .map(|s| format!("; last live heartbeat pid={} is no longer active", s.pid))
        .unwrap_or_default();
    let mut lines = vec![
        format!(
            "Status source: PERSISTED workspace state & configured defaults (no live TUI session active; persisted updated {persisted_age}{stale_live_note})"
        ),
        format!(
            "Configured default mode: {} (source={}, last active mission mode={})",
            ov.mode.title(),
            ov.mode_source,
            st.last_effective_mode
                .map(OperatingMode::title)
                .unwrap_or("unrecorded")
        ),
        format!("Persisted lifecycle phase: {}", ov.phase.title()),
        format!("Persisted stage state: {}", ov.stage_state.title()),
        format!(
            "Persisted active profile: {} (configured profiles: {})",
            if ov.active_profile.is_empty() {
                "none"
            } else {
                &ov.active_profile
            },
            ov.settings.profiles.len()
        ),
    ];
    if let Some(prof) = ov.settings.profiles.get(&ov.active_profile) {
        let exec_str = format_role_with_agent_identity(session, &prof.executor.reference());
        let adv_str = if prof.advisor_enabled {
            prof.advisor
                .as_ref()
                .map(|t| format_role_with_agent_identity(session, &t.reference()))
                .unwrap_or_else(|| "unconfigured".to_owned())
        } else {
            "off".to_owned()
        };
        let arb_str = if prof.arbitrator_enabled {
            prof.arbitrator
                .as_ref()
                .map(|t| format_role_with_agent_identity(session, &t.reference()))
                .unwrap_or_else(|| "unconfigured".to_owned())
        } else {
            "off".to_owned()
        };
        lines.push(format!(
            "Configured profile team (`{}`): executor={} [{}] · advisor={} · arbitrator={}",
            prof.name,
            exec_str,
            if prof.executor.thinking.is_empty() {
                "MEDIUM".to_owned()
            } else {
                prof.executor.thinking.to_ascii_uppercase()
            },
            adv_str,
            arb_str
        ));
        let drift_opt = if let Some(last_live) = live {
            let last_exec_think = last_live
                .roles
                .iter()
                .find(|r| r.role.eq_ignore_ascii_case("Executor"))
                .map(|r| r.reasoning.as_str())
                .unwrap_or("");
            Some(
                session.auto.detect_profile_drift_against(
                    &last_live.executor,
                    last_exec_think,
                    (!last_live.advisor.eq_ignore_ascii_case("off")).then(|| {
                        let base = last_live
                            .advisor
                            .split(" (")
                            .next()
                            .unwrap_or(&last_live.advisor);
                        (base, "")
                    }),
                    (!last_live.arbitrator.eq_ignore_ascii_case("off"))
                        .then_some((last_live.arbitrator.as_str(), "")),
                ),
            )
        } else {
            crate::session::most_recent_persisted_executor(
                session.auto.agent_dir(),
                session.auto.workspace_root(),
            )
            .map(|(persisted_exec, persisted_thinking)| {
                // Session JSONL only persists executor model/thinking changes;
                // advisor and arbitrator bindings are re-applied from the active
                // profile when a session opens, so avoid falsely reporting them
                // as `off` when no live snapshot exists.
                let active_prof = ov.settings.profiles.get(&ov.active_profile);
                let cfg_adv = active_prof
                    .filter(|p| p.advisor_enabled)
                    .and_then(|p| p.advisor.as_ref())
                    .filter(|t| t.is_configured())
                    .map(|t| (t.reference(), t.thinking.clone()));
                let cfg_arb = active_prof
                    .filter(|p| p.arbitrator_enabled)
                    .and_then(|p| p.arbitrator.as_ref())
                    .filter(|t| t.is_configured())
                    .map(|t| (t.reference(), t.thinking.clone()));
                session.auto.detect_profile_drift_against(
                    &persisted_exec,
                    &persisted_thinking,
                    cfg_adv.as_ref().map(|(r, t)| (r.as_str(), t.as_str())),
                    cfg_arb.as_ref().map(|(r, t)| (r.as_str(), t.as_str())),
                )
            })
        };
        if let Some(drift) = drift_opt
            && drift.has_drift()
        {
            lines.push(format!(
                "PROFILE DRIFT DETECTED (configured != last persisted session): {}",
                drift.summary_line()
            ));
            for d in &drift.diffs {
                lines.push(format!(
                    "  {}: configured={} | last session effective={}",
                    d.role, d.configured, d.effective
                ));
            }
            lines.push(
                "  Action: run `goshcoder auto profile reapply` before resuming, or run `/auto profile reapply --resume` inside `goshcoder -continue -auto=full`."
                    .to_owned(),
            );
        }
    } else {
        lines.push(format!(
            "Configured default bindings (inactive): executor={} · advisor={} · arbitrator={}",
            ov.active_executor, ov.active_advisor, ov.active_arbitrator
        ));
    }
    lines.push(format!(
        "Ralph (workspace .ralph/): {}",
        read_only_ralph.unwrap_or(&ov.ralph_summary)
    ));
    lines.push(format!("Decision engine: {}", ov.decision_engine));
    lines.push(format!("Context summarizer: {}", ov.summarizer));
    lines.push(format!(
        "Counters: decisions task {}/{} · session {}/{} · audits={} unique (attempts={}, restarts={}, open findings={}, blocking={}) · hardening cycles={}",
        ov.decisions_task,
        ov.settings.decision.max_decisions_per_task,
        ov.decisions_session,
        ov.settings.decision.max_decisions_per_session,
        ov.audits_completed,
        ov.audit_attempts,
        ov.audit_restarts,
        ov.open_audit_findings,
        ov.blocking_audit_findings,
        ov.hardening_cycles,
    ));
    let sched = session
        .auto
        .compute_live_audit_schedule(session.ralph.as_ref());
    lines.push(format!("Next scheduled audit: {}", sched.summary));
    if let Some(ref prev_reason) = sched.previous_audit_reason {
        lines.push(format!("Previous audit reason: {prev_reason}"));
    }
    lines.push(format!(
        "Persisted task metered expenditure (known total): ${:.5} (executor={}, advisor={}, arbitrator={}, Jev=${:.5}, summarizer=${:.5})",
        ov.total_metered_cost_usd,
        format_role_cost(ov.executor_cost_usd, ov.executor_is_subscription),
        format_role_cost(ov.advisor_cost_usd, ov.advisor_is_subscription),
        format_role_cost(ov.arbitrator_cost_usd, ov.arbitrator_is_subscription),
        ov.decision_cost_usd,
        ov.summarizer_cost_usd,
    ));
    if let Some(ref prereq) = ov.unmet_prerequisite {
        lines.push(format!("Unmet prerequisite: {prereq}"));
    }
    if let Some(ref audit_status) = ov.active_audit_status {
        lines.push(format!("Active audit: {audit_status}"));
    }
    if let Some(ref ap) = ov.audit_advisor_approval_summary {
        lines.push(format!("Audit advisor approval: {ap}"));
    }
    if let Some(ref notice) = ov.completed_stage1_recovery_notice {
        lines.push(format!("Recovery available: {notice}"));
    }
    if let Some(ref notice) = ov.completed_stage2_recovery_notice {
        lines.push(format!("Recovery available: {notice}"));
    }
    if let Some(ref notice) = ov.paused_verified_hardening_notice {
        lines.push(format!("Recovery available: {notice}"));
    }
    if let Some(ref notice) = session.auto.mismatched_profile_phase_recovery_notice() {
        lines.push(format!("Profile/phase mismatch recovery: {notice}"));
    }
    if let Some(ref ov_st) = ov.override_state {
        lines.push(format!(
            "Profile override: {} (requested profile={}, phase={}{})",
            ov_st.status.as_str(),
            ov_st.requested_profile.as_deref().unwrap_or("auto"),
            ov_st.requested_phase.map_or("auto", LifecyclePhase::as_str),
            ov_st
                .reason
                .as_deref()
                .map(|r| format!("; {r}"))
                .unwrap_or_default()
        ));
    }
    if let Some(ref warn) = ov.inconsistent_audit_notice {
        lines.push(format!(
            "Audit recovery warning: {warn} (run `/auto audit recover` or `/auto audit submit <file.json>`)"
        ));
    }
    if let Some(ref parent) = ov.parent_mission_summary {
        lines.push(format!("Parent mission: {parent}"));
    }
    if let Some(ref temp) = ov.temporary_objective {
        lines.push(format!(
            "Active temporary objective: {} ({})",
            temp.title,
            temp.kind.title()
        ));
    } else if let Some(ref closed) = ov.last_completed_temporary_objective {
        lines.push(format!(
            "Active temporary objective: none (restored to parent mission; last completed: {} — {})",
            closed.title, closed.outcome_summary
        ));
    }
    if let Some(ref ms) = ov.mission_scope {
        let phase_suffix = ms
            .active_phase_id
            .as_deref()
            .and_then(|aid| ms.approved_phases.iter().find(|p| p.phase_id == aid))
            .map(|p| format!(" · active phase: {} ({})", p.title, p.phase_id))
            .unwrap_or_default();
        lines.push(format!(
            "Mission scope: AUTHORIZED — {}{phase_suffix}",
            ms.compact_sidebar_badge()
        ));
    } else {
        lines.push(format!(
            "Mission scope: NOT AUTHORIZED (unconfigured default policy: {}; run `goshcoder scope authorize --roadmap ROADMAP.md`)",
            ov.settings.mission_scope.policy.as_str()
        ));
    }
    lines.push(format!(
        "Git automation: {} (checkpoint={} · published={})",
        ov.settings.git.mode.as_str(),
        ov.git_state
            .last_checkpoint
            .as_ref()
            .map(|c| c.short_sha.as_str())
            .unwrap_or("none"),
        ov.git_state
            .last_published
            .as_ref()
            .map(|p| p.short_sha.as_str())
            .unwrap_or("none")
    ));
    for warn in &ov.limit_warnings {
        lines.push(format!("LIMIT WARNING: {warn}"));
    }
    if let Some(ref reason) = ov.pause_reason {
        lines.push(format!("Pause reason: {reason}"));
    }
    if let Some(ref diag) = ov.pause_diagnosis {
        lines.push(format!(
            "Pause diagnosis: [{}] human_intervention_required={} | reason: {}",
            diag.category.title(),
            diag.human_intervention_required,
            diag.reason
        ));
        if !diag.authority_checked.is_empty() {
            lines.push(format!(
                "  Authority checked: {} (advisor/arbitrator attempted: {})",
                diag.authority_checked, diag.advisor_or_arbitrator_attempted
            ));
        }
        if !diag.next_action.is_empty() {
            lines.push(format!("  Next action: {}", diag.next_action));
        }
    }
    if let Some(ref last) = ov.last_decision {
        lines.push(format!(
            "Last decision #{}: {} -> {} ({} {}, authority={}, outcome={})",
            last.id,
            last.from_phase,
            last.to_phase,
            last.format_confidence(),
            if last.confidence_kind.is_empty() {
                "conf"
            } else {
                &last.confidence_kind
            },
            last.decision_authority.as_str(),
            last.policy_outcome
        ));
    }
    lines.join("\n")
}

pub fn format_history(session: &PreparedSession, limit: usize) -> String {
    let entries = session.auto.history();
    if entries.is_empty() {
        return "No Auto Mode decisions recorded yet.".to_owned();
    }
    let mut lines = vec![format!(
        "Auto Mode decision history (showing last {} of {}):",
        entries.len().min(limit),
        entries.len()
    )];
    for e in entries.iter().rev().take(limit) {
        lines.push(format!(
            "  #{:<3} [{:<16}] {:<22} L{} conf={:<11}  {}->{}  prof={}->{}  ctx={}  [{} | {}]",
            e.id,
            e.trigger,
            e.category,
            e.complexity,
            e.format_confidence(),
            e.from_phase,
            e.to_phase,
            if e.from_profile.is_empty() {
                "-"
            } else {
                &e.from_profile
            },
            if e.to_profile.is_empty() {
                "-"
            } else {
                &e.to_profile
            },
            e.context_strategy,
            e.policy_outcome,
            e.decision_authority.as_str(),
        ));
    }
    lines.push("Run `/auto explain <id>` for structured rationale.".to_owned());
    lines.join("\n")
}

pub fn format_dry_run_report(prompt: &str, plan: &OrchestrationPlan) -> String {
    let thresh = plan
        .applied_threshold
        .map(|t| format!(", threshold={:.0}%", t * 100.0))
        .unwrap_or_default();
    let conf_display = match plan.effective_jev_confidence() {
        Some(c) => format!("{:.0}%", c * 100.0),
        None => "unavailable".to_owned(),
    };
    let mut lines = vec![
        "Auto Mode Dry-Run Evaluation (non-executing — no state modified):".to_owned(),
        format!(
            "  Prompt: {:?}",
            prompt.chars().take(120).collect::<String>()
        ),
        format!(
            "  Classification: {} (complexity L{}, risk {})",
            plan.category.title(),
            plan.complexity,
            plan.risk.as_str()
        ),
        if plan.effective_jev_confidence().is_some() {
            format!(
                "  Confidence ({}): overall={conf_display}{thresh} (category={:.0}%, complexity={:.0}%)",
                plan.confidence_kind,
                plan.category_confidence * 100.0,
                plan.complexity_confidence * 100.0
            )
        } else {
            format!(
                "  Confidence ({}): {} (authority={})",
                plan.confidence_kind,
                match plan.decision_authority {
                    crate::auto_lifecycle::DecisionAuthority::DeterministicPolicy => {
                        "policy (deterministic)"
                    }
                    crate::auto_lifecycle::DecisionAuthority::UserOverride => "override (user)",
                    _ => "unavailable",
                },
                plan.decision_authority.as_str()
            )
        },
        format!(
            "  Decision authority: {} (Jev status: {})",
            plan.decision_authority.as_str(),
            plan.jev_recommendation_status
        ),
        format!(
            "  Recommended profile: {} -> Effective profile: {}",
            plan.recommended_profile.as_deref().unwrap_or("(none)"),
            plan.effective_profile
                .as_deref()
                .unwrap_or("(retain current)")
        ),
        format!(
            "  Target phase: {} | Advisor: {} | Ralph: {} | Context: {}",
            plan.target_phase.title(),
            if plan.enable_advisor { "yes" } else { "no" },
            if plan.activate_ralph {
                "activate"
            } else {
                "no"
            },
            plan.context_strategy.title()
        ),
        format!(
            "  Policy validation: {} ({}) | Model: {} ({}ms, {} in tokens, ${:.6})",
            if plan.accepted_by_policy {
                "PASSED"
            } else {
                "REJECTED / PAUSED"
            },
            plan.canonical_policy_outcome(),
            plan.jev_model,
            plan.jev_duration_ms,
            plan.jev_input_tokens,
            plan.jev_cost_usd
        ),
        format!("  Rationale: {}", plan.rationale),
    ];
    for w in &plan.warnings {
        lines.push(format!("  Warning: {w}"));
    }
    for r in &plan.rejections {
        lines.push(format!("  Rejection: {r}"));
    }
    lines.join("\n")
}

pub fn format_connection_report(report: &ConnectionTestReport) -> String {
    let mut lines = vec![
        "Auto Mode Connectivity & Configuration Test:".to_owned(),
        format!("  Decision engine (Jev): {}", report.decision_summary),
        format!("  Context summarizer:    {}", report.summarizer_summary),
    ];
    if !report.validation_issues.is_empty() {
        lines.push("  Configuration diagnostics:".to_owned());
        for issue in &report.validation_issues {
            lines.push(format!("    {issue}"));
        }
    }
    lines.join("\n")
}

fn validation_summary(session: &PreparedSession) -> String {
    let issues = validate_settings(&session.auto.settings(), &session.catalog);
    if issues.is_empty() {
        return String::new();
    }
    let summary = issues
        .iter()
        .take(3)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    format!("\nValidation notes ({}): {summary}", issues.len())
}

// ---------------------------------------------------------------------------
// Auto Mode Sidebar Section (Section 24)

/// Produces Auto Mode sidebar lines. Returns empty in Manual Mode so existing
/// Manual sidebar layout stays 100% uncluttered and unchanged.
pub fn sidebar_lines(overview: &AutoOverview) -> Vec<SidebarLine> {
    if !overview.mode.is_active() {
        return Vec::new();
    }
    let mut lines = vec![
        SidebarLine::blank(),
        SidebarLine::section("Auto Mode"),
        SidebarLine {
            kind: crate::state::SidebarKind::Active,
            value: format!(
                "{} · {}",
                overview.mode.title(),
                if overview.paused {
                    "paused"
                } else {
                    overview.phase.title()
                }
            ),
        },
    ];
    if !overview.active_profile.is_empty() {
        lines.push(SidebarLine::accent(format!(
            "profile: {}",
            overview.active_profile
        )));
    }
    if let Some(ref cat) = overview.current_category {
        let lvl = overview
            .current_complexity
            .map(|c| format!(" · L{c}"))
            .unwrap_or_default();
        lines.push(SidebarLine::meta(format!("{cat}{lvl}")));
    }
    lines.push(SidebarLine::meta(format!(
        "jev: {}",
        overview.decision_engine
    )));
    if overview.summarizer != "disabled" {
        lines.push(SidebarLine::meta(format!(
            "sum: {} · rot {}",
            overview.summarizer, overview.context_rotations
        )));
    } else if overview.context_rotations > 0 {
        lines.push(SidebarLine::meta(format!(
            "context transitions: {}",
            overview.context_rotations
        )));
    }
    if let Some(ref last) = overview.last_decision {
        lines.push(SidebarLine::meta(format!(
            "last: {} ({})",
            last.policy_outcome,
            last.format_confidence()
        )));
    }
    if overview.audits_completed > 0 || overview.open_audit_findings > 0 {
        lines.push(SidebarLine::meta(format!(
            "audits: {} · findings: {} ({} blocking)",
            overview.audits_completed,
            overview.open_audit_findings,
            overview.blocking_audit_findings
        )));
    }
    if let Some(ref status) = overview.active_audit_status {
        lines.push(SidebarLine::meta(format!("audit: {status}")));
    }
    if overview.paused_verified_hardening_notice.is_some() {
        lines.push(SidebarLine::accent("recovery: /auto resume".to_owned()));
    } else if overview.inconsistent_audit_notice.is_some() {
        lines.push(SidebarLine::accent(
            "recovery: /auto audit recover".to_owned(),
        ));
    }
    if overview.pending_transition.is_some() {
        lines.push(SidebarLine::accent("pending: /auto approve".to_owned()));
    } else if let Some(ref ms) = overview.mission_scope {
        if ms.pending_clarification.is_some() {
            lines.push(SidebarLine::accent("scope: /scope status".to_owned()));
        } else {
            lines.push(SidebarLine::meta(format!(
                "scope: {}",
                ms.compact_sidebar_badge()
            )));
        }
    } else {
        lines.push(SidebarLine::meta(format!(
            "next: {}",
            overview.next_checkpoint
        )));
    }
    if overview.decision_cost_usd > 0.0 || overview.summarizer_cost_usd > 0.0 {
        lines.push(SidebarLine::meta(format!(
            "auto spend: ${:.4} ({} dec)",
            overview.decision_cost_usd + overview.summarizer_cost_usd,
            overview.decisions_task
        )));
    }
    lines
}

const AUTO_HELP: &str = r#"Auto Mode commands:
  /auto                       Open interactive Auto Mode panel (or status in line mode)
  /auto on | off | manual     Enable Assisted Auto or return to Manual Mode
  /auto assisted | full       Switch between Assisted Auto and Full Auto
  /auto status                Show Auto Mode phase, profile, configured vs effective roles, audit schedule, and budgets
  /auto settings              Open interactive Auto Mode settings panel
  /auto profiles [list|add|rm|reapply|export|import]
                              Manage engineering profiles (supports --thinking, --advisor-thinking,
                              --arbitrator-thinking, --advisor-fallback, --allow-arbitrator-substitute)
  /auto profile reapply [p] [--restart-audit] [--resume]
                              Reload auto.json, validate provider/model/reasoning/auth, and safely reassign
                              roles (preserves mission/budgets/Ralph; archives incomplete audit on auditor change)
  /auto reload-profile [--restart-audit] [--resume]
                              Alias for `/auto profile reapply`
  /auto rubric [list|add|rm]  Inspect or customize task classification rubric
  /auto history [n]           Show recent decision and transition history
  /auto explain [id]          Explain a structured decision from probabilities and policy
  /auto test [prompt]         Test Jev & summarizer connectivity, or dry-run a task prompt
  /auto shadow [n]            Shadow-evaluate historical session prompts without executing
  /auto pause | resume [--reapply-profile]
                              Pause or resume automatic transitions (also recovers 2.3.2 verified hardening)
  /auto approve | reject      Approve or reject a pending Assisted Auto recommendation
  /auto override <p|phase:X|clear>
                              Pin explicit user profile/phase override over Jev
  /auto audit [status|recover|submit <file.json>]
                              Trigger an audit, inspect audit status/schedule, recover 2.3.1 state, or submit results
  /auto jobs [status|reconcile [id|--all]|recover <id|--all> [--status unverifiable|cancelled|failed] [--reason <text>] [--force]]
                              Inspect, reconcile, or recover stuck external background jobs (never assumes pass)
  /auto set <key> <value>     Set a global Auto Mode dotted setting
  /auto unset <key>           Remove a global Auto Mode dotted setting
  /auto reset [state|config]  Reset workspace lifecycle state or clear saved settings"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_config::AutoSettings;

    #[test]
    fn sidebar_is_empty_in_manual_mode_and_concise_in_auto_mode() {
        let mut ov = AutoOverview {
            settings: AutoSettings::default(),
            mode: OperatingMode::Manual,
            mode_source: "global-config".to_owned(),
            phase: LifecyclePhase::Idle,
            stage_state: crate::auto_lifecycle::StageLifecycleState::Incomplete,
            unmet_prerequisite: None,
            paused: false,
            pause_reason: None,
            active_profile: String::new(),
            current_category: None,
            current_complexity: None,
            active_executor: "openai/gpt-4o".to_owned(),
            active_advisor: "off".to_owned(),
            active_arbitrator: "off".to_owned(),
            ralph_summary: "inactive".to_owned(),
            ralph_status: crate::auto_lifecycle::RalphLifecycleStatus::DisabledByConfig,
            decision_engine: "typesafe/jev-latest".to_owned(),
            summarizer: "disabled".to_owned(),
            last_decision: None,
            pending_transition: None,
            override_state: None,
            context_rotations: 0,
            audits_completed: 0,
            audit_attempts: 0,
            audit_restarts: 0,
            open_audit_findings: 0,
            blocking_audit_findings: 0,
            suspected_audit_findings: 0,
            active_audit_status: None,
            audit_advisor_approval_summary: None,
            inconsistent_audit_notice: None,
            paused_verified_hardening_notice: None,
            completed_stage1_recovery_notice: None,
            completed_stage2_recovery_notice: None,
            hardening_cycles: 0,
            hardening_continuation_turns: 0,
            hardening_resolution_submitted: false,
            hardening_advisor_reviewed: false,
            escalations: 0,
            decisions_task: 0,
            decisions_session: 0,
            summarizations_task: 0,
            total_metered_cost_usd: 0.0,
            executor_cost_usd: 0.0,
            advisor_cost_usd: 0.0,
            arbitrator_cost_usd: 0.0,
            audits_cost_usd: 0.0,
            specialist_cost_usd: 0.0,
            decision_cost_usd: 0.0,
            summarizer_cost_usd: 0.0,
            executor_is_subscription: false,
            advisor_is_subscription: false,
            arbitrator_is_subscription: false,
            active_background_jobs: 0,
            completed_background_jobs: 0,
            next_checkpoint: "none".to_owned(),
            user_override_profile: None,
            user_override_phase: None,
            archived_sessions_count: 0,
            by_model: std::collections::BTreeMap::new(),
            has_unknown_metered_costs: false,
            profile_drift: crate::auto_lifecycle::ProfileDriftReport::default(),
            next_audit_schedule: crate::auto_lifecycle::NextAuditSchedule::default(),
            git_state: crate::git_auto::GitAutomationState::default(),
            active_failover: None,
            provider_availability: crate::failover::ProviderAvailabilityTracker::default(),
            pending_config_activation: None,
            mission_scope: None,
            parent_mission_summary: None,
            temporary_objective: None,
            last_completed_temporary_objective: None,
            pause_diagnosis: None,
            limit_warnings: Vec::new(),
        };
        assert!(
            sidebar_lines(&ov).is_empty(),
            "Manual Mode must add zero sidebar clutter"
        );

        ov.mode = OperatingMode::Full;
        ov.phase = LifecyclePhase::Implementation;
        ov.active_profile = "sustained".to_owned();
        ov.current_category = Some("New application development".to_owned());
        ov.current_complexity = Some(4);
        let lines = sidebar_lines(&ov);
        assert!(!lines.is_empty());
        assert!(lines.iter().any(|l| l.value.contains("Full Auto")));
        assert!(lines.iter().any(|l| l.value.contains("sustained")));
    }

    #[test]
    fn palette_suggestions_cover_entire_auto_command_family() {
        let suggestions = subcommand_suggestions();
        for required in [
            "/auto",
            "/auto on",
            "/auto off",
            "/auto assisted",
            "/auto full",
            "/auto status",
            "/auto settings",
            "/auto profiles",
            "/auto rubric",
            "/auto history",
            "/auto explain",
            "/auto test",
            "/auto pause",
            "/auto resume",
            "/auto override",
            "/auto reset",
        ] {
            assert!(
                suggestions.iter().any(|s| s.label == required),
                "missing palette suggestion {required}"
            );
        }
    }

    #[test]
    fn small_terminal_panel_rendering_and_tab_navigation_succeed() {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-autoui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let ws = root.join("ws");
        let agent_dir = root.join("agent");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        let catalog = Catalog::with_environment(
            None,
            std::sync::Arc::new(|k| match k {
                "OPENAI_API_KEY" => Some("sk-test-openai-key-123456".to_owned()),
                "TYPESAFE_API_KEY" => Some("ts-test-key-123456".to_owned()),
                _ => None,
            }),
        )
        .unwrap();
        let cfg = crate::runtime::SessionConfig {
            workdir: ws.clone(),
            agent_dir: Some(agent_dir.clone()),
            allow_unselected_model: true,
            no_session: true,
            enable_tools: false,
            enable_ralph: false,
            quiet: true,
            ..crate::runtime::SessionConfig::default()
        };
        let prepared = crate::runtime::prepare_session(&catalog, cfg, None, Vec::new()).unwrap();

        // Exercise slash commands: on, full, status, override, pause, resume, reset, off.
        assert!(matches!(
            dispatch_command(&prepared, "on", true),
            CommandOutcome::Message(_)
        ));
        assert_eq!(prepared.auto.mode(), OperatingMode::Assisted);
        assert!(matches!(
            dispatch_command(&prepared, "full", true),
            CommandOutcome::Message(_)
        ));
        assert_eq!(prepared.auto.mode(), OperatingMode::Full);
        assert!(matches!(
            dispatch_command(&prepared, "status", true),
            CommandOutcome::Message(_)
        ));
        assert!(matches!(
            dispatch_command(&prepared, "override phase:planning", true),
            CommandOutcome::Message(_)
        ));
        assert!(matches!(
            dispatch_command(&prepared, "override clear", true),
            CommandOutcome::Message(_)
        ));
        assert!(matches!(
            dispatch_command(&prepared, "pause testing", true),
            CommandOutcome::Message(_)
        ));
        assert!(matches!(
            dispatch_command(&prepared, "resume", true),
            CommandOutcome::ResumeAuto {
                reapply_profile: false
            }
        ));
        assert!(matches!(
            dispatch_command(&prepared, "resume --reapply-profile", true),
            CommandOutcome::ResumeAuto {
                reapply_profile: true
            }
        ));
        assert!(matches!(
            dispatch_command(&prepared, "profile reapply --restart-audit --resume", true),
            CommandOutcome::ReapplyProfile {
                profile: None,
                restart_audit: true,
                resume: true,
            }
        ));
        assert!(matches!(
            dispatch_command(&prepared, "reload-profile audit", true),
            CommandOutcome::ReapplyProfile {
                profile: Some(ref p),
                restart_audit: false,
                resume: false,
            } if p == "audit"
        ));
        assert!(matches!(
            dispatch_command(&prepared, "off", true),
            CommandOutcome::Message(_)
        ));
        assert_eq!(prepared.auto.mode(), OperatingMode::Manual);
        // Confirm hermeticity: settings were written strictly inside isolated agent_dir.
        assert!(agent_dir.join("auto.json").is_file());

        // Exercise genuine tab switching across ALL 4 tabs using '1'-'4' and '[' / ']'.
        let mut panel = Panel::new(&prepared, PanelTab::Settings);
        let expected_tabs = [
            ('1', PanelTab::Settings),
            ('2', PanelTab::Profiles),
            ('3', PanelTab::Rubric),
            ('4', PanelTab::History),
        ];
        for (key_ch, expected_tab) in expected_tabs {
            let _ = panel.handle_key(KeyEvent::new(KeyCode::Char(key_ch), KeyModifiers::NONE));
            assert_eq!(panel.tab, expected_tab);
            let view = panel.view();
            assert!(
                !view.rows.is_empty(),
                "tab {expected_tab:?} must render rows"
            );
            assert!(view.title.contains(expected_tab.title()));
            let _ = panel.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
            let _ = panel.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
            let _ = panel.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        }
        // Verify '[' and ']' cycle tabs cleanly.
        let _ = panel.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert_eq!(panel.tab, PanelTab::Settings);
        let _ = panel.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE));
        assert_eq!(panel.tab, PanelTab::History);

        // Render across narrow (60x20), standard (80x24), large (160x50), and resize transitions.
        let mut app = crate::state::App::new();
        app.auto_panel = Some(panel);
        for (w, h) in [(60, 20), (80, 24), (160, 50), (80, 24), (50, 16)] {
            let backend = ratatui::backend::TestBackend::new(w, h);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| crate::ui::draw(frame, &app))
                .unwrap_or_else(|e| panic!("render at {w}x{h} failed: {e}"));
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tui_distinguishes_active_profile_handles_long_names_invalid_config_and_export_import() {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-autoui-usability-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let ws = root.join("ws");
        let agent_dir = root.join("agent");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        let catalog = Catalog::with_environment(
            None,
            std::sync::Arc::new(|k| match k {
                "OPENAI_API_KEY" => Some("sk-test-openai-key-123456".to_owned()),
                "TYPESAFE_API_KEY" => Some("ts-test-key-123456".to_owned()),
                _ => None,
            }),
        )
        .unwrap();
        let cfg = crate::runtime::SessionConfig {
            workdir: ws.clone(),
            agent_dir: Some(agent_dir.clone()),
            allow_unselected_model: true,
            no_session: true,
            enable_tools: false,
            enable_ralph: false,
            quiet: true,
            ..crate::runtime::SessionConfig::default()
        };
        let prepared = crate::runtime::prepare_session(&catalog, cfg, None, Vec::new()).unwrap();

        // Add two profiles (one with very long model name) and activate one.
        let long_profile = EngineeringProfile {
            name: "very-long-profile-name-for-stress-layout".to_owned(),
            role: ProfileRole::Sustained,
            executor: RoleTarget::new(
                "openai",
                "gpt-4o-mini",
                "medium",
                Some(AuthMechanism::Environment),
            ),
            ..EngineeringProfile::default()
        };
        let bad_profile = EngineeringProfile {
            name: "invalid-provider-profile".to_owned(),
            role: ProfileRole::Audit,
            executor: RoleTarget::new(
                "nonexistent-very-long-provider-identifier-name",
                "nonexistent-very-long-model-identifier-v99-preview-2026",
                "high",
                None,
            ),
            ..EngineeringProfile::default()
        };
        prepared
            .auto
            .edit_store(|s| {
                s.upsert_profile(Scope::Global, long_profile)?;
                s.upsert_profile(Scope::Global, bad_profile)?;
                s.set(Scope::Global, "mode", json!("full"))?;
                Ok(())
            })
            .unwrap();
        // Apply plan so the sustained profile becomes active.
        let plan = crate::auto_lifecycle::OrchestrationPlan {
            effective_profile: Some("very-long-profile-name-for-stress-layout".to_owned()),
            target_phase: LifecyclePhase::Implementation,
            rationale: "Selected sustained profile for multi-file build".to_owned(),
            ..crate::auto_lifecycle::OrchestrationPlan::default()
        };
        prepared
            .auto
            .execute_plan(&plan, &prepared.runtime, &prepared.advisor, None, &|| {})
            .unwrap();

        // CLI `/auto profiles list` must clearly mark the active profile.
        match dispatch_command(&prepared, "profiles list", false) {
            CommandOutcome::Message(msg) => {
                assert!(msg.contains("[ACTIVE] very-long-profile-name-for-stress-layout"));
                assert!(!msg.contains("[ACTIVE] invalid-provider-profile"));
            }
            other => panic!("expected profiles list message, got {other:?}"),
        }

        // Profiles tab must show `[ACTIVE]` badge AND validation warning banner for invalid profile!
        let mut panel = Panel::new(&prepared, PanelTab::Profiles);
        let view = panel.view();
        assert!(
            view.rows.iter().any(|r| r.section
                && r.label.contains("very-long-profile-name-for-stress-layout")
                && r.label.contains("[ACTIVE]")),
            "Profiles tab must clearly distinguish active profile"
        );
        assert!(
            view.header
                .iter()
                .any(|(_, line)| line.contains("Validation:")),
            "Invalid profile must surface validation banner in panel header"
        );

        // History tab must explain why the transition occurred!
        let _ = panel.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
        let hist_view = panel.view();
        assert!(
            hist_view
                .rows
                .iter()
                .any(|r| r.value.contains("idle -> implementation")),
            "History tab must display recorded transition"
        );

        // Export and re-import round-trip via slash command.
        let export_path = root.join("bundle.json");
        assert!(matches!(
            dispatch_command(
                &prepared,
                &format!("profiles export {}", export_path.display()),
                false
            ),
            CommandOutcome::Message(_)
        ));
        assert!(export_path.is_file());
        assert!(matches!(
            dispatch_command(
                &prepared,
                &format!("profiles import {}", export_path.display()),
                false
            ),
            CommandOutcome::Message(_)
        ));

        // Render all 4 tabs with active + invalid + long names on 80x24 without panic.
        let mut app = crate::state::App::new();
        for ch in ['1', '2', '3', '4'] {
            let _ = panel.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            app.auto_panel = Some(panel);
            let backend = ratatui::backend::TestBackend::new(80, 24);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| crate::ui::draw(frame, &app))
                .expect("render with long names & warnings must succeed");
            panel = app.auto_panel.take().unwrap();
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn independent_role_thinking_effort_muse_max_and_unknown_flag_validation_in_cli_and_tui() {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-autoui-thinking-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let ws = root.join("ws");
        let agent_dir = root.join("agent");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        let catalog = Catalog::with_environment(
            None,
            std::sync::Arc::new(|k| match k {
                "OPENAI_API_KEY" => Some("sk-test-openai-key-123456".to_owned()),
                "ANTHROPIC_API_KEY" => Some("sk-ant-test-key-123456".to_owned()),
                "OPENROUTER_API_KEY" => Some("sk-or-test-key-123456".to_owned()),
                "META_API_KEY" => Some("meta-test-key-123456".to_owned()),
                _ => None,
            }),
        )
        .unwrap();
        for muse_id in ["muse-ember-1.1", "muse-wonder-full-1.0"] {
            let m = catalog
                .model("muse-code", muse_id)
                .unwrap_or_else(|| panic!("muse-code/{muse_id} must exist in catalog"));
            let levels = stream::supported_thinking_levels(&m);
            assert!(
                levels.iter().any(|l| l == "max"),
                "muse-code/{muse_id} must support `max`: {levels:?}"
            );
            assert!(
                !levels.iter().any(|l| l == "off"),
                "muse-code/{muse_id} must NOT claim `off`: {levels:?}"
            );
        }

        let cfg = crate::runtime::SessionConfig {
            workdir: ws.clone(),
            agent_dir: Some(agent_dir.clone()),
            allow_unselected_model: true,
            no_session: true,
            enable_tools: false,
            enable_ralph: false,
            quiet: true,
            ..crate::runtime::SessionConfig::default()
        };
        let prepared = crate::runtime::prepare_session(&catalog, cfg, None, Vec::new()).unwrap();

        let add_ok = dispatch_command(
            &prepared,
            "profiles add sustained muse-code/muse-ember-1.1 --role sustained --thinking max --advisor claude-code/opus --advisor-thinking high --arbitrator muse-code/muse-wonder-full-1.0 --arbitrator-thinking xhigh --allow-arbitrator-substitute --ralph --ralph-max 100 --ralph-reflect 5 --context compact",
            false,
        );
        match add_ok {
            CommandOutcome::Message(msg) => {
                assert!(msg.contains("muse-code/muse-ember-1.1 [max]"), "{msg}");
                assert!(msg.contains("claude-code/opus [high]"), "{msg}");
                assert!(
                    msg.contains("muse-code/muse-wonder-full-1.0 [xhigh]"),
                    "{msg}"
                );
                assert!(msg.contains("substitute-opt-in"), "{msg}");
            }
            other => panic!("expected successful profile add, got {other:?}"),
        }
        let saved = prepared.auto.settings().profiles["sustained"].clone();
        assert_eq!(saved.executor.thinking, "max");
        assert_eq!(saved.advisor.as_ref().unwrap().thinking, "high");
        assert_eq!(saved.arbitrator.as_ref().unwrap().thinking, "xhigh");
        assert!(saved.allow_arbitrator_as_substitute_advisor);
        assert_eq!(saved.ralph_max_iterations, 100);

        let bad_think = dispatch_command(
            &prepared,
            "profiles add bad-spark muse-code/muse-spark-1.2 --thinking max",
            false,
        );
        assert!(
            matches!(bad_think, CommandOutcome::Error(ref e) if e.contains("not supported")),
            "muse-spark-1.2 does not support max: got {bad_think:?}"
        );

        let bad_flag = dispatch_command(
            &prepared,
            "profiles add bad-flag muse-code/muse-ember-1.1 --nonexistent-flag foo",
            false,
        );
        assert!(
            matches!(bad_flag, CommandOutcome::Error(ref e) if e.contains("unknown option")),
            "unknown CLI flags must error: got {bad_flag:?}"
        );

        let panel_settings = Panel::new(&prepared, PanelTab::Settings);
        assert!(
            panel_settings
                .view()
                .rows
                .iter()
                .any(|r| r.label == "Summarizer thinking"),
            "Settings tab must expose Summarizer thinking"
        );
        let panel_profiles = Panel::new(&prepared, PanelTab::Profiles);
        let labels: Vec<String> = panel_profiles
            .view()
            .rows
            .iter()
            .map(|r| r.label.trim().to_owned())
            .collect();
        for required in [
            "Executor thinking",
            "Advisor thinking",
            "Advisor fallback",
            "Arbitrator thinking",
            "Arbitrator as substitute",
        ] {
            assert!(
                labels.iter().any(|l| l == required),
                "Profiles tab missing row `{required}`; saw {labels:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
