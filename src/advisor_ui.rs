//! The advisor's interface: the settings panel, the `/advisor` commands, the
//! sidebar section and the transcript cards.
//!
//! Nothing here blocks or talks to a provider. The panel is a state machine
//! over key presses that asks for changes as [`Command`]s; the command parser
//! says what the frontend should do next as an [`Outcome`]. The fullscreen
//! interface and line mode drive the same code, so neither can change a
//! setting the other cannot.

use std::{
    cell::Cell,
    collections::BTreeMap,
    fmt,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};

use crate::{
    advisor::{
        self, ARBITRATOR_LIMITS, ArbitrationOutcome, ArbitratorUnavailable, Billing, Category,
        Display, Failure, Independence, LIMITS, Policy, Scope, Stance, Status, THRESHOLDS,
        TRIGGERS, TestReport, Unavailable,
    },
    advisor_policy::Objection,
    advisor_runtime::{
        ActiveKind, AdvisorRuntime, AdvisorUse, ArbitrationRecord, Consulted, Origin, Overview,
        Record, Refused, ResponseRecord,
    },
    agents,
    catalog::{AuthMechanism, Catalog},
    llm, providers,
    runtime::{self, PreparedSession},
    state::{ComposerPrompt, Message, MessageRole, SidebarKind, SidebarLine, Suggestion},
    stream,
};

/// What the primary model is told when the user retries a paused
/// consultation. These are sent as the user's message, because they are the
/// user's decision.
pub const RETRY_PROMPT: &str = "The advisor should be reachable again. Repeat the consultation that was required, then continue with the task.";
pub const OVERRIDE_PROMPT: &str = "I am allowing the step that was waiting on the advisor to go ahead without its advice, this once. Continue with the task, and say in your summary that this step was not reviewed.";
pub const STANDOFF_RETRY_PROMPT: &str = "I am allowing more revision rounds with the advisor. Reconsider its last recommendation on its merits: consult it again with a corrected approach, or record your answer to it, and then continue with the task.";
pub const STANDOFF_OVERRIDE_PROMPT: &str = "I have read both positions and decided: continue with your approach, without the advisor's agreement. In your summary, say that the advisor disagreed and name the concerns it left unresolved.";
pub const OFF_PROMPT: &str =
    "I have turned the advisor off. Continue with the task on your own judgment.";

// ---------------------------------------------------------------------------
// Edits

/// One change to the saved settings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Edit {
    Set(String, Value),
    /// Remove the key from the layer, so the layer beneath shows through.
    Unset(String),
    /// Empty the layer.
    Clear,
}

fn set(key: &str, value: impl Into<Value>) -> Edit {
    Edit::Set(key.to_owned(), value.into())
}

/// What applying edits did, for the interface to report.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Applied {
    /// Shown once in the transcript when the change means project content
    /// will go to a provider it did not go to before.
    pub privacy: Option<String>,
}

/// Saves `edits` to one layer of the settings and brings the running session
/// in line with them.
pub fn apply(session: &PreparedSession, scope: Scope, edits: &[Edit]) -> Result<Applied, String> {
    let before = session.advisor.overview();
    for edit in edits {
        match edit {
            // Turning the advisor on or off in the session also supersedes
            // how the session was started (`-advisor=false`).
            Edit::Set(key, Value::Bool(enabled)) if key == "enabled" => {
                session.advisor.set_enabled_in(scope, *enabled)?;
            }
            Edit::Set(key, value) => session
                .advisor
                .edit(|store| store.set(scope, key, value.clone()))?,
            Edit::Unset(key) => session.advisor.edit(|store| store.unset(scope, key))?,
            Edit::Clear => session.advisor.edit(|store| store.clear(scope))?,
        }
    }
    session.sync_advisor();
    let after = session.advisor.overview();
    let sends_elsewhere = |overview: &Overview| {
        overview.settings.enabled
            && overview.settings.target().is_configured()
            && provider_of(&overview.primary_model) != overview.settings.provider
    };
    let arb_sends_elsewhere = |overview: &Overview| {
        overview.settings.enabled
            && overview.settings.arbitrator.is_active()
            && provider_of(&overview.primary_model) != overview.settings.arbitrator.provider
    };
    let mut notices = Vec::new();
    if sends_elsewhere(&after)
        && (!sends_elsewhere(&before) || before.settings.provider != after.settings.provider)
    {
        notices.push(privacy_notice(session.advisor.catalog(), &after));
    }
    if arb_sends_elsewhere(&after)
        && (!arb_sends_elsewhere(&before)
            || before.settings.arbitrator.provider != after.settings.arbitrator.provider)
    {
        notices.push(arbitrator_privacy_notice(session.advisor.catalog(), &after));
    }
    let privacy = (!notices.is_empty()).then(|| notices.join("\n"));
    Ok(Applied { privacy })
}

fn provider_of(reference: &str) -> &str {
    reference
        .split_once('/')
        .map_or("", |(provider, _)| provider)
}

fn provider_name(catalog: &Catalog, id: &str) -> String {
    catalog
        .provider(id)
        .map(|provider| provider.name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| id.to_owned())
}

/// What a consultation sends, and to whom, when the advisor is not on the
/// primary model's provider.
pub fn privacy_notice(catalog: &Catalog, overview: &Overview) -> String {
    let advisor = provider_name(catalog, &overview.settings.provider);
    let primary = provider_of(&overview.primary_model);
    let primary = if primary.is_empty() {
        "the primary model's provider".to_owned()
    } else {
        provider_name(catalog, primary)
    };
    format!(
        "Privacy: the advisor is on {advisor}, a different provider from the primary model ({primary}). Each consultation sends {advisor} the consultation request and excerpts of this session: your requests, project instructions, recent command output, the working-tree diff and the files the primary model names. Credentials, tokens and files that hold secrets are left out."
    )
}

/// What an arbitration sends, and to whom, when the arbitrator is not on the
/// primary model's provider.
pub fn arbitrator_privacy_notice(catalog: &Catalog, overview: &Overview) -> String {
    let arbitrator = provider_name(catalog, &overview.settings.arbitrator.provider);
    let primary = provider_of(&overview.primary_model);
    let primary = if primary.is_empty() {
        "the primary model's provider".to_owned()
    } else {
        provider_name(catalog, primary)
    };
    format!(
        "Privacy: the arbitrator is on {arbitrator}, a different provider from the primary model ({primary}). It remains dormant during normal work; only when a technical disagreement would otherwise pause for you does GoshCoder send {arbitrator} a bounded, redacted evidence package (requirements, both positions, diffs, test results and relevant excerpts). Credentials, tokens and secret files are left out."
    )
}

/// The edits that make `provider/model` the advisor, pinned to the credential
/// the provider resolves to right now. Pinning is what turns a later change
/// of credential into an error instead of a change of who is billed.
pub fn target_edits(
    catalog: &Catalog,
    provider: &str,
    model: &str,
    thinking: &str,
) -> Result<Vec<Edit>, String> {
    let found = catalog
        .model(provider, model)
        .ok_or_else(|| format!("{provider}/{model} is not in the model catalog."))?;
    if !providers::supports_api(&found.api) {
        return Err(format!(
            "GoshCoder cannot talk to {provider}/{model}: its protocol ({}) is not supported.",
            found.api
        ));
    }
    let Some(mechanism) = catalog.auth_overview(provider).active else {
        return Err(match catalog.retired_login(provider) {
            Some(retired) => format!(
                "{} has no credentials GoshCoder can use. {retired}",
                provider_name(catalog, provider)
            ),
            None => format!(
                "{} has no credentials yet. Add them with /login {provider} first; the advisor uses the same ones.",
                provider_name(catalog, provider)
            ),
        });
    };
    Ok(vec![
        set("provider", provider),
        set("model", model),
        set("auth", mechanism.as_str()),
        set("thinking", stream::clamp_thinking_level(&found, thinking)),
    ])
}

/// The edits that make `provider/model` the independent arbitrator, enforcing
/// read-only safety and pinning the credential that is active right now.
pub fn arbitrator_target_edits(
    catalog: &Catalog,
    provider: &str,
    model: &str,
    thinking: &str,
) -> Result<Vec<Edit>, String> {
    if let Some(limitation) = advisor::arbitrator_read_only_limitation(provider) {
        return Err(limitation.to_owned());
    }
    let found = catalog
        .model(provider, model)
        .ok_or_else(|| format!("{provider}/{model} is not in the model catalog."))?;
    if !providers::supports_api(&found.api) {
        return Err(format!(
            "GoshCoder cannot talk to {provider}/{model}: its protocol ({}) is not supported.",
            found.api
        ));
    }
    let Some(mechanism) = catalog.auth_overview(provider).active else {
        return Err(match catalog.retired_login(provider) {
            Some(retired) => format!(
                "{} has no credentials GoshCoder can use. {retired}",
                provider_name(catalog, provider)
            ),
            None => format!(
                "{} has no credentials yet. Add them with /login {provider} first; the arbitrator uses the same ones.",
                provider_name(catalog, provider)
            ),
        });
    };
    Ok(vec![
        set("arbitrator.provider", provider),
        set("arbitrator.model", model),
        set("arbitrator.auth", mechanism.as_str()),
        set(
            "arbitrator.thinking",
            stream::clamp_thinking_level(&found, thinking),
        ),
    ])
}

/// Splits `provider/model`, or finds the provider of a bare model id when
/// only one authenticated provider lists it.
fn resolve_reference(catalog: &Catalog, reference: &str) -> Result<(String, String), String> {
    let reference = reference.trim();
    if let Some((provider, model)) = reference.split_once('/')
        && catalog.model(provider, model).is_some()
    {
        return Ok((provider.to_owned(), model.to_owned()));
    }
    let matches = usable_models(catalog)
        .into_iter()
        .filter(|model| model.id == reference)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [model] => Ok((model.provider.clone(), model.id.clone())),
        [] => Err(format!(
            "No authenticated provider lists a model called {reference:?}. Use provider/model, as /advisor model shows them."
        )),
        several => Err(format!(
            "{reference:?} is listed by {}; say which as provider/model.",
            several
                .iter()
                .map(|model| model.provider.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Every model of every provider that has credentials, in catalog order.
fn usable_models(catalog: &Catalog) -> Vec<llm::Model> {
    catalog
        .providers()
        .into_iter()
        .filter(|provider| catalog.auth_overview(&provider.id).active.is_some())
        .flat_map(|provider| provider.models())
        .filter(|model| providers::supports_api(&model.api))
        .collect()
}

fn short_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        if tokens.is_multiple_of(1_000_000) {
            format!("{}M", tokens / 1_000_000)
        } else {
            format!("{millions:.1}M")
        }
    } else if tokens >= 1_000 {
        if tokens.is_multiple_of(1_000) || tokens >= 100_000 {
            format!("{}k", tokens / 1_000)
        } else {
            format!("{:.1}k", tokens as f64 / 1_000.0)
        }
    } else {
        tokens.to_string()
    }
}

fn model_description(model: &llm::Model) -> String {
    let mut parts = Vec::new();
    if !model.name.is_empty() && model.name != model.id {
        parts.push(model.name.clone());
    }
    if model.context_window > 0 {
        parts.push(format!("{} ctx", short_tokens(model.context_window)));
    }
    if model.reasoning {
        parts.push("reasoning".to_owned());
    }
    parts.join(" · ")
}

fn billing_for(catalog: &Catalog, provider: &str) -> Option<(AuthMechanism, Billing)> {
    let overview = catalog.auth_overview(provider);
    overview.active.map(|mechanism| {
        (
            mechanism,
            advisor::billing(provider, mechanism, &overview.environment),
        )
    })
}

/// `/advisor model `'s palette: every model the advisor could be, with who
/// would be billed.
pub fn model_suggestions(advisor: &AdvisorRuntime) -> Vec<Suggestion> {
    let catalog = advisor.catalog();
    let current = advisor.overview().settings.target();
    let mut billing = BTreeMap::new();
    let mut suggestions = usable_models(catalog)
        .into_iter()
        .map(|model| {
            let paid_by = billing
                .entry(model.provider.clone())
                .or_insert_with(|| {
                    billing_for(catalog, &model.provider)
                        .map(|(_, billing)| billing.kind.short().to_owned())
                        .unwrap_or_default()
                })
                .clone();
            let mut description = model_description(&model);
            if !paid_by.is_empty() {
                if !description.is_empty() {
                    description.push_str(" · ");
                }
                description.push_str(&paid_by);
            }
            if model.provider == current.provider && model.id == current.model {
                description.push_str(" · current advisor");
            }
            Suggestion {
                label: format!("{}/{}", model.provider, model.id),
                description,
                value: format!("/advisor model {}/{}", model.provider, model.id),
                execute: true,
            }
        })
        .collect::<Vec<_>>();
    if suggestions.is_empty() {
        suggestions.push(Suggestion {
            label: "/login".to_owned(),
            description: "No authenticated models yet; add a provider".to_owned(),
            value: "/login ".to_owned(),
            execute: false,
        });
    }
    suggestions
}

/// `/advisor arbitrator model `'s palette: every authenticated model whose
/// provider satisfies read-only arbitration requirements.
pub fn arbitrator_model_suggestions(advisor: &AdvisorRuntime) -> Vec<Suggestion> {
    let catalog = advisor.catalog();
    let current = advisor.overview().settings.arbitrator.target();
    let mut billing = BTreeMap::new();
    let mut suggestions = usable_models(catalog)
        .into_iter()
        .filter(|model| advisor::arbitrator_read_only_limitation(&model.provider).is_none())
        .map(|model| {
            let paid_by = billing
                .entry(model.provider.clone())
                .or_insert_with(|| {
                    billing_for(catalog, &model.provider)
                        .map(|(_, billing)| billing.kind.short().to_owned())
                        .unwrap_or_default()
                })
                .clone();
            let mut description = model_description(&model);
            if !paid_by.is_empty() {
                if !description.is_empty() {
                    description.push_str(" · ");
                }
                description.push_str(&paid_by);
            }
            if model.provider == current.provider && model.id == current.model {
                description.push_str(" · current arbitrator");
            }
            Suggestion {
                label: format!("{}/{}", model.provider, model.id),
                description,
                value: format!("/advisor arbitrator model {}/{}", model.provider, model.id),
                execute: true,
            }
        })
        .collect::<Vec<_>>();
    if suggestions.is_empty() {
        suggestions.push(Suggestion {
            label: "/login".to_owned(),
            description: "No authenticated read-only-safe models yet; add a provider".to_owned(),
            value: "/login ".to_owned(),
            execute: false,
        });
    }
    suggestions
}

/// `/advisor policy `'s palette.
pub fn policy_suggestions(advisor: &AdvisorRuntime) -> Vec<Suggestion> {
    let current = advisor.overview().settings.policy;
    Policy::ALL
        .into_iter()
        .map(|policy| Suggestion {
            label: policy.as_str().to_owned(),
            description: format!(
                "{}{}",
                policy.description(),
                if policy == current { " · current" } else { "" }
            ),
            value: format!("/advisor policy {}", policy.as_str()),
            execute: true,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The settings panel

/// How a line is coloured. The renderer owns the palette.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Tone {
    #[default]
    Normal,
    Muted,
    Good,
    Warn,
    Bad,
    Accent,
}

/// One entry of a list the panel opens: a provider, a model, a policy.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub label: String,
    pub description: String,
    edits: Vec<Edit>,
    current: bool,
    /// Why the entry cannot be chosen, when it cannot.
    unavailable: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pick {
    Provider,
    Model,
    Auth,
    Fallback,
    ArbitratorProvider,
    ArbitratorModel,
    ArbitratorAuth,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Act {
    Test,
    TestArbitrator,
    Scope,
    Reset,
}

#[derive(Clone, Debug, PartialEq)]
enum Control {
    /// A heading, or a line that only informs.
    Static,
    Toggle(bool),
    /// A short list: Left and Right step through it, Enter lists it.
    Cycle(Vec<Choice>),
    /// A long list: Enter opens it and typing filters it.
    Pick(Pick),
    Number {
        value: u32,
        min: u32,
        max: u32,
        step: u32,
    },
    /// A comma-separated list.
    List(Vec<String>),
    Action(Act),
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    section: bool,
    /// The setting's key in `advisor.json`; empty for headings.
    key: String,
    label: String,
    value: String,
    tag: String,
    tone: Tone,
    help: String,
    control: Control,
    /// Why the row cannot be changed here, when it cannot.
    locked: Option<String>,
}

impl Row {
    fn section(label: &str) -> Self {
        Self {
            section: true,
            key: String::new(),
            label: label.to_owned(),
            value: String::new(),
            tag: String::new(),
            tone: Tone::Muted,
            help: String::new(),
            control: Control::Static,
            locked: None,
        }
    }

    fn new(key: &str, label: &str, value: impl Into<String>, control: Control) -> Self {
        Self {
            section: false,
            key: key.to_owned(),
            label: label.to_owned(),
            value: value.into(),
            tag: String::new(),
            tone: Tone::Normal,
            help: String::new(),
            control,
            locked: None,
        }
    }

    fn help(mut self, help: impl Into<String>) -> Self {
        self.help = help.into();
        self
    }

    fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    fn locked(mut self, reason: impl Into<String>) -> Self {
        self.locked = Some(reason.into());
        self
    }

    fn selectable(&self) -> bool {
        !self.section && self.control != Control::Static
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Mode {
    Browse,
    Choose {
        title: String,
        choices: Vec<Choice>,
        filter: String,
        selected: usize,
    },
    Edit {
        key: String,
        label: String,
        buffer: String,
        /// The accepted range, for a number.
        range: Option<(u32, u32)>,
    },
    ConfirmReset,
}

#[derive(Clone, Debug, PartialEq)]
enum TestState {
    Idle,
    Running(Instant),
    Passed(String),
    Failed(String),
}

/// What the panel asks the frontend to do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Close,
    /// Save these edits (see [`apply`]), then call [`Panel::applied`].
    Apply {
        scope: Scope,
        edits: Vec<Edit>,
    },
    /// Run an advisor connection test, then call [`Panel::tested`].
    Test,
    /// Run an arbitrator connection test, then call [`Panel::tested_arbitrator`].
    TestArbitrator,
}

/// A row as the renderer draws it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ViewRow {
    pub section: bool,
    pub label: String,
    pub value: String,
    pub tag: String,
    pub tone: Tone,
    /// Left and Right change the value, so the selected row shows arrows.
    pub adjustable: bool,
    pub dim: bool,
}

/// Everything the renderer needs to draw the panel.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PanelView {
    pub title: String,
    pub header: Vec<(Tone, String)>,
    /// A filter or an edit field: its label and what was typed.
    pub input: Option<(String, String)>,
    pub rows: Vec<ViewRow>,
    pub selected: Option<usize>,
    pub detail: Vec<(Tone, String)>,
    pub footer: String,
}

/// The advisor settings screen.
pub struct Panel {
    catalog: Catalog,
    overview: Overview,
    rows: Vec<Row>,
    selected: usize,
    scope: Scope,
    mode: Mode,
    notice: Option<(Tone, String)>,
    test: TestState,
    arb_test: TestState,
    /// Where the global layer is saved, for the help text.
    global_file: String,
    /// The first row on screen; the renderer keeps the selection in view.
    pub first_visible: Cell<usize>,
}

impl fmt::Debug for Panel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Panel")
            .field("selected", &self.selected)
            .field("scope", &self.scope)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

fn capitalized(text: &str) -> String {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().chain(characters).collect(),
        None => String::new(),
    }
}

fn thinking_description(level: &str) -> &'static str {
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

impl Panel {
    pub fn open(advisor: &AdvisorRuntime) -> Self {
        let overview = advisor.overview();
        // A project with overrides opens on them: that is the layer whose
        // values are in force.
        let scope = if overview.project_overrides && overview.project_trusted {
            Scope::Project
        } else {
            Scope::Global
        };
        let mut panel = Self {
            catalog: advisor.catalog().clone(),
            overview,
            rows: Vec::new(),
            selected: 0,
            scope,
            mode: Mode::Browse,
            notice: None,
            test: TestState::Idle,
            arb_test: TestState::Idle,
            global_file: String::new(),
            first_visible: Cell::new(0),
        };
        panel.refresh(advisor);
        panel
    }

    /// Rebuilds the rows from the settings in force, keeping the selection
    /// on the same setting.
    pub fn refresh(&mut self, advisor: &AdvisorRuntime) {
        let key = self
            .rows
            .get(self.selected)
            .map(|row| row.key.clone())
            .unwrap_or_default();
        self.overview = advisor.overview();
        let origins = advisor.with_store(|store| {
            self.global_file = home_relative(&store.global_path().to_string_lossy());
            let mut origins = BTreeMap::new();
            for key in ORIGIN_KEYS {
                origins.insert(*key, store.origin(key));
            }
            origins
        });
        self.rows = self.build_rows(&origins);
        self.selected = self
            .rows
            .iter()
            .position(|row| row.selectable() && row.key == key)
            .or_else(|| self.rows.iter().position(Row::selectable))
            .unwrap_or(0);
    }

    /// The outcome of the [`Command::Apply`] the panel asked for.
    pub fn applied(&mut self, advisor: &AdvisorRuntime, result: Result<(), String>) {
        // A changed advisor or arbitrator makes an earlier test result about something
        // else.
        let target = self.overview.settings.target();
        let arb_target = self.overview.settings.arbitrator.target();
        self.refresh(advisor);
        if target != self.overview.settings.target() && self.test != TestState::Idle {
            self.test = TestState::Idle;
        }
        if arb_target != self.overview.settings.arbitrator.target()
            && self.arb_test != TestState::Idle
        {
            self.arb_test = TestState::Idle;
        }
        self.notice = Some(match result {
            Ok(()) => (
                Tone::Good,
                format!("Saved to {}.", self.scope_name().to_lowercase()),
            ),
            Err(error) => (Tone::Bad, error),
        });
    }

    /// An advisor connection test started.
    pub fn testing(&mut self) {
        self.test = TestState::Running(Instant::now());
        self.notice = None;
    }

    /// The outcome of the [`Command::Test`] the panel asked for.
    pub fn tested(&mut self, result: &Result<TestReport, Failure>) {
        self.test = match result {
            Ok(report) => TestState::Passed(test_summary(report)),
            Err(failure) => {
                TestState::Failed(format!("{}: {}", failure.kind.as_str(), failure.message))
            }
        };
        // The row has room for a few words. The whole outcome, with who is
        // billed, goes where it is read whichever row is selected.
        self.notice = match &self.test {
            TestState::Passed(text) => Some((Tone::Good, text.clone())),
            TestState::Failed(text) => Some((Tone::Bad, text.clone())),
            _ => None,
        };
    }

    /// An arbitrator connection test started.
    pub fn testing_arbitrator(&mut self) {
        self.arb_test = TestState::Running(Instant::now());
        self.notice = None;
    }

    /// The outcome of the [`Command::TestArbitrator`] the panel asked for.
    pub fn tested_arbitrator(&mut self, result: &Result<TestReport, Failure>) {
        self.arb_test = match result {
            Ok(report) => TestState::Passed(test_summary(report)),
            Err(failure) => {
                TestState::Failed(format!("{}: {}", failure.kind.as_str(), failure.message))
            }
        };
        self.notice = match &self.arb_test {
            TestState::Passed(text) => Some((Tone::Good, text.clone())),
            TestState::Failed(text) => Some((Tone::Bad, text.clone())),
            _ => None,
        };
    }

    pub fn is_testing(&self) -> bool {
        matches!(self.test, TestState::Running(_)) || matches!(self.arb_test, TestState::Running(_))
    }

    fn scope_name(&self) -> &'static str {
        match self.scope {
            Scope::Global => "Global defaults",
            Scope::Project => "This project",
        }
    }

    fn project_scope_problem(&self) -> Option<String> {
        if self.overview.project_path.is_none() {
            Some("This session has no project directory, so there is nowhere to keep project settings.".to_owned())
        } else if !self.overview.project_trusted {
            Some("Project advisor settings are read and written only for a trusted project, because they decide which provider your source code is sent to. Close this panel and run /trust first.".to_owned())
        } else {
            None
        }
    }

    // -- Rows ---------------------------------------------------------------

    fn build_rows(&self, origins: &BTreeMap<&'static str, Option<Scope>>) -> Vec<Row> {
        let settings = &self.overview.settings;
        let target = settings.target();
        let model = self.catalog.model(&target.provider, &target.model);
        let tag = |row: Row| {
            let origin = origins
                .get(row.key.as_str())
                .copied()
                .flatten()
                .or_else(|| {
                    let top = row.key.split('.').next().unwrap_or_default();
                    origins.get(top).copied().flatten()
                });
            let tagged = match origin {
                Some(Scope::Project) => "project",
                _ => "",
            };
            Row {
                tag: tagged.to_owned(),
                ..row
            }
        };
        let mut rows = Vec::new();

        rows.push(Row::section("Advisor"));
        rows.push(tag(Row::new(
            "enabled",
            "Advisor",
            on_off(settings.enabled),
            Control::Toggle(settings.enabled),
        )
        .tone(if settings.enabled {
            Tone::Good
        } else {
            Tone::Muted
        })
        .help(match self.overview.session_use {
            AdvisorUse::On => "A second model reviews the primary model's plans, risky operations and stuck debugging. This session was started with -advisor, which turns it on whatever is saved.",
            AdvisorUse::Off if !settings.enabled => "A second model reviews the primary model's plans, risky operations and stuck debugging. Off leaves a session's tools and prompt exactly as they were. (This session was started without it; turning it on here applies now.)",
            _ => "A second model reviews the primary model's plans, risky operations and stuck debugging. Off leaves a session's tools and prompt exactly as they were.",
        })));
        rows.push(tag(Row::new(
            "provider",
            "Provider",
            if target.provider.is_empty() {
                "Choose…".to_owned()
            } else {
                provider_name(&self.catalog, &target.provider)
            },
            Control::Pick(Pick::Provider),
        )
        .help("Any provider GoshCoder is signed in to can advise, whichever one the primary model uses. The advisor reuses that provider's existing login or key; it never needs a credential of its own.")));
        let model_row = Row::new(
            "model",
            "Model",
            if target.model.is_empty() {
                "Choose…".to_owned()
            } else {
                target.model.clone()
            },
            Control::Pick(Pick::Model),
        )
        .help(model.as_ref().map_or_else(
            || "The model that advises. The list is the provider's current catalog.".to_owned(),
            |model| {
                let description = model_description(model);
                if description.is_empty() {
                    "The model that advises.".to_owned()
                } else {
                    format!("The model that advises. {description}.")
                }
            },
        ));
        rows.push(tag(if target.provider.is_empty() {
            model_row.locked("Choose a provider first.")
        } else {
            model_row
        }));
        let status = self.overview.target.as_ref();
        let auth_value = match status {
            Some(status) => match (&status.billing, &status.problem) {
                (Some(billing), _) => capitalized(&billing.label),
                (None, Some(problem)) => format!("Unavailable ({})", problem.kind.as_str()),
                (None, None) => "Unknown".to_owned(),
            },
            None => "—".to_owned(),
        };
        let auth_row = Row::new(
            "auth",
            "Sign-in and billing",
            auth_value,
            Control::Pick(Pick::Auth),
        )
        .tone(match status {
            Some(status) if status.problem.is_some() => Tone::Bad,
            _ => Tone::Normal,
        })
        .help(match status.and_then(|status| status.problem.as_ref()) {
            Some(problem) => problem.message.clone(),
            None => "Which of the provider's credentials the advisor uses, and so who is billed. The choice is pinned: if that credential stops working, consultations fail and say so. They are never sent through another credential instead.".to_owned(),
        });
        rows.push(tag(if target.provider.is_empty() {
            auth_row.locked("Choose a provider first.")
        } else {
            auth_row
        }));
        let levels = model
            .as_ref()
            .map(stream::supported_thinking_levels)
            .unwrap_or_default();
        let thinking = model.as_ref().map_or_else(
            || settings.thinking.clone(),
            |model| stream::clamp_thinking_level(model, &settings.thinking),
        );
        let thinking_row = Row::new(
            "thinking",
            "Reasoning effort",
            thinking.clone(),
            Control::Cycle(
                levels
                    .iter()
                    .map(|level| Choice {
                        label: level.clone(),
                        description: thinking_description(level).to_owned(),
                        edits: vec![set("thinking", level.as_str())],
                        current: *level == thinking,
                        unavailable: None,
                    })
                    .collect(),
            ),
        )
        .help("How much the advisor reasons before answering. Higher levels cost more of the advisor's plan or budget and take longer; the levels offered are the ones this model accepts.");
        rows.push(tag(if levels.len() < 2 {
            thinking_row.locked(if model.is_none() {
                "Choose a model first."
            } else {
                "This model has no adjustable reasoning."
            })
        } else {
            thinking_row
        }));
        rows.push(
            Row::new("test", "Test connection", "", Control::Action(Act::Test)).help(
                "Sends one tiny request to the advisor and reports whether it answered through a stored login, a coding agent's own sign-in, API credentials or a gateway. It uses a few tokens of that plan or budget.",
            ),
        );

        rows.push(Row::section("Consultation"));
        rows.push(tag(Row::new(
            "policy",
            "Policy",
            settings.policy.title(),
            Control::Cycle(
                Policy::ALL
                    .into_iter()
                    .map(|policy| Choice {
                        label: policy.title().to_owned(),
                        description: policy.description().to_owned(),
                        edits: vec![set("policy", policy.as_str())],
                        current: policy == settings.policy,
                        unavailable: None,
                    })
                    .collect(),
            ),
        )
        .help(format!(
            "{}. Policies other than Custom are presets of the triggers below.",
            settings.policy.description()
        ))));
        let (triggers, thresholds) = settings.preset();
        let custom = settings.policy == Policy::Custom;
        if triggers.any_enforced() || custom || settings.policy == Policy::Strict {
            let preset = format!(
                "Set by the {} policy. Choose the Custom policy to change triggers one by one.",
                settings.policy.title()
            );
            for (key, title, description, enforced) in TRIGGERS {
                let on = triggers.get(key).unwrap_or(false);
                let row = Row::new(
                    &format!("triggers.{key}"),
                    title,
                    on_off(on),
                    Control::Toggle(on),
                )
                .tone(if on { Tone::Good } else { Tone::Muted })
                .help(format!(
                    "{description}. {}",
                    if *enforced {
                        "Enforced by GoshCoder: the tool call is held until the consultation has happened."
                    } else {
                        "Not enforceable by a program: the primary model is instructed to consult, and judges when this applies."
                    }
                ));
                let mut row = if custom {
                    tag(row)
                } else {
                    row.locked(preset.clone())
                };
                if !*enforced {
                    row.tag = "model-judged".to_owned();
                }
                rows.push(row);
            }
            for (key, title, min, max) in THRESHOLDS {
                let value = thresholds.get(key).unwrap_or(*min);
                let row = Row::new(
                    &format!("thresholds.{key}"),
                    title,
                    value.to_string(),
                    Control::Number {
                        value,
                        min: *min,
                        max: *max,
                        step: 1,
                    },
                )
                .help(format!(
                    "A count GoshCoder keeps itself; between {min} and {max}."
                ));
                rows.push(if custom {
                    tag(row)
                } else {
                    row.locked(preset.clone())
                });
            }
        } else {
            rows.push(
                Row::new(
                    "",
                    "Triggers",
                    "None: the primary model decides",
                    Control::Static,
                )
                .tone(Tone::Muted),
            );
        }
        rows.push(tag(Row::new(
            "independentReview",
            "Independent review",
            settings.independent_review.title(),
            Control::Cycle(
                Independence::ALL
                    .into_iter()
                    .map(|choice| Choice {
                        label: choice.title().to_owned(),
                        description: choice.description().to_owned(),
                        edits: vec![set("independentReview", choice.as_str())],
                        current: choice == settings.independent_review,
                        unavailable: None,
                    })
                    .collect(),
            ),
        )
        .help(format!(
            "{}. In a two-step review the advisor is first given the task, the recorded evidence and the files, and writes its own assessment; only then is it shown what the primary model proposes. That keeps it from simply agreeing with a confident summary. It is one consultation and two requests to the advisor's provider, so it costs more of that plan or budget and takes longer.",
            settings.independent_review.description()
        ))));
        rows.push(tag(Row::new(
            "requireApproval",
            "High-risk needs \"proceed\"",
            on_off(settings.require_approval),
            Control::Toggle(settings.require_approval),
        )
        .tone(if settings.require_approval { Tone::Good } else { Tone::Muted })
        .help("On: a high-risk operation stays held until the advisor's recommendation is \"proceed\". Off: any consultation about it releases it. Either way this only adds a check; your own approvals, the sandbox and project trust still apply and the advisor cannot waive them.")));
        rows.push(tag(Row::new(
            "protectedPaths",
            "Protected paths",
            if settings.protected_paths.is_empty() {
                "None".to_owned()
            } else {
                settings.protected_paths.join(", ")
            },
            Control::List(settings.protected_paths.clone()),
        )
        .help("Glob patterns, comma-separated (for example migrations/**, *.tf). Changing a matching file counts as a high-risk operation.")));
        rows.push(tag(Row::new(
            "nonInteractive",
            "Use in goshcoder run",
            on_off(settings.non_interactive),
            Control::Toggle(settings.non_interactive),
        )
        .tone(if settings.non_interactive { Tone::Good } else { Tone::Muted })
        .help("Off: unattended `goshcoder run` never consults, so a script cannot spend the advisor's plan unasked. On: it follows these settings; a required consultation that cannot happen ends the run with an error. `-advisor` and `-advisor=false` decide it for one run.")));

        rows.push(Row::section("Limits"));
        for (key, title, min, max, step) in LIMITS {
            let value = settings.limit(key).unwrap_or(*min);
            rows.push(tag(Row::new(
                key,
                title,
                value.to_string(),
                Control::Number {
                    value,
                    min: *min,
                    max: *max,
                    step: *step,
                },
            )
            .help(limit_help(key, *min, *max))));
        }

        rows.push(Row::section("When the advisor is unavailable"));
        rows.push(tag(Row::new(
            "onUnavailable",
            "Then",
            settings.on_unavailable.title(),
            Control::Cycle(
                Unavailable::ALL
                    .into_iter()
                    .map(|choice| Choice {
                        label: choice.title().to_owned(),
                        description: unavailable_description(choice).to_owned(),
                        edits: vec![set("onUnavailable", choice.as_str())],
                        current: choice == settings.on_unavailable,
                        unavailable: None,
                    })
                    .collect(),
            ),
        )
        .help(format!(
            "{} A consultation the policy requires always pauses for your decision when it cannot happen, whatever is chosen here.",
            unavailable_description(settings.on_unavailable)
        ))));
        let fallback_value = match settings
            .fallback
            .as_ref()
            .filter(|fallback| fallback.is_configured())
        {
            Some(fallback) if settings.on_unavailable == Unavailable::Fallback => {
                fallback.reference()
            }
            Some(fallback) => format!("{} (not in use)", fallback.reference()),
            None => "None".to_owned(),
        };
        rows.push(tag(Row::new(
            "fallback",
            "Fallback advisor",
            fallback_value,
            Control::Pick(Pick::Fallback),
        )
        .help("A second advisor to ask when the first cannot answer. It is used only when \"Then\" above is set to the fallback, only for this, and every use is announced. GoshCoder never picks another provider on its own.")));
        rows.push(tag(Row::new(
            "retryOnTimeout",
            "Retry on timeout",
            on_off(settings.retry_on_timeout),
            Control::Toggle(settings.retry_on_timeout),
        )
        .help("When on, bounded retries also apply when an advisor request times out (preserving Step 1 if Step 2 timed out). Default: off.")));
        rows.push(tag(Row::new(
            "allowArbitratorAsSubstitute",
            "Arbitrator as substitute advisor",
            on_off(settings.allow_arbitrator_as_substitute),
            Control::Toggle(settings.allow_arbitrator_as_substitute),
        )
        .help("Explicit opt-in allowing the configured read-only arbitrator to act as a temporary substitute advisor if the primary advisor is unavailable. A substitute advisor is strictly barred from arbitrating its own disputed verdict, and subsequent consultations return to the primary advisor. Default: off.")));

        let arb = &settings.arbitrator;
        let arb_target = arb.target();
        let arb_model = self.catalog.model(&arb_target.provider, &arb_target.model);
        rows.push(Row::section("Independent arbitrator"));
        rows.push(tag(Row::new(
            "arbitrator.enabled",
            "Arbitrator",
            on_off(arb.enabled),
            Control::Toggle(arb.enabled),
        )
        .tone(if arb.enabled {
            Tone::Good
        } else {
            Tone::Muted
        })
        .help("An optional read-only third model that stays dormant during normal work and steps in only when a genuine technical disagreement between the primary model and advisor would otherwise pause the session for you. Off preserves existing Advisor and Ralph behavior. Separate from advisor fallback.")));
        rows.push(tag(Row::new(
            "arbitrator.provider",
            "Arbitrator provider",
            if arb_target.provider.is_empty() {
                "Choose…".to_owned()
            } else {
                provider_name(&self.catalog, &arb_target.provider)
            },
            Control::Pick(Pick::ArbitratorProvider),
        )
        .help("Any authenticated native API, gateway, or read-only-capable coding agent can arbitrate. External agents that cannot enforce read-only behavior through supported interfaces are refused.")));
        let arb_model_row = Row::new(
            "arbitrator.model",
            "Arbitrator model",
            if arb_target.model.is_empty() {
                "Choose…".to_owned()
            } else {
                arb_target.model.clone()
            },
            Control::Pick(Pick::ArbitratorModel),
        )
        .help(arb_model.as_ref().map_or_else(
            || "The model that resolves technical deadlocks. Listed from the provider's current catalog.".to_owned(),
            |model| {
                let description = model_description(model);
                if description.is_empty() {
                    "The model that resolves technical deadlocks.".to_owned()
                } else {
                    format!("The model that resolves technical deadlocks. {description}.")
                }
            },
        ));
        rows.push(tag(if arb_target.provider.is_empty() {
            arb_model_row.locked("Choose an arbitrator provider first.")
        } else {
            arb_model_row
        }));
        let arb_status = self.overview.arbitrator_target.as_ref();
        let arb_auth_value = match arb_status {
            Some(status) => match (&status.billing, &status.problem) {
                (Some(billing), None) => capitalized(&billing.label),
                (Some(billing), Some(problem)) => {
                    format!(
                        "{} ({})",
                        capitalized(&billing.label),
                        problem.kind.as_str()
                    )
                }
                (None, Some(problem)) => format!("Unavailable ({})", problem.kind.as_str()),
                (None, None) => "Unknown".to_owned(),
            },
            None => "—".to_owned(),
        };
        let arb_auth_row = Row::new(
            "arbitrator.auth",
            "Arbitrator sign-in",
            arb_auth_value,
            Control::Pick(Pick::ArbitratorAuth),
        )
        .tone(match arb_status {
            Some(status) if status.problem.is_some() => Tone::Bad,
            _ => Tone::Normal,
        })
        .help(match arb_status.and_then(|status| status.problem.as_ref()) {
            Some(problem) => problem.message.clone(),
            None => "Which credential the arbitrator is pinned to. Arbitration fails loudly instead of silently switching to another credential or metered billing.".to_owned(),
        });
        rows.push(tag(if arb_target.provider.is_empty() {
            arb_auth_row.locked("Choose an arbitrator provider first.")
        } else {
            arb_auth_row
        }));
        let arb_levels = arb_model
            .as_ref()
            .map(stream::supported_thinking_levels)
            .unwrap_or_default();
        let arb_thinking = arb_model.as_ref().map_or_else(
            || arb.thinking.clone(),
            |model| stream::clamp_thinking_level(model, &arb.thinking),
        );
        let arb_thinking_row = Row::new(
            "arbitrator.thinking",
            "Arbitrator reasoning",
            arb_thinking.clone(),
            Control::Cycle(
                arb_levels
                    .iter()
                    .map(|level| Choice {
                        label: level.clone(),
                        description: thinking_description(level).to_owned(),
                        edits: vec![set("arbitrator.thinking", level.as_str())],
                        current: *level == arb_thinking,
                        unavailable: None,
                    })
                    .collect(),
            ),
        )
        .help("Reasoning effort for the arbitrator, where supported by the chosen model.");
        rows.push(tag(if arb_levels.len() < 2 {
            arb_thinking_row.locked(if arb_model.is_none() {
                "Choose an arbitrator model first."
            } else {
                "This arbitrator model has no adjustable reasoning."
            })
        } else {
            arb_thinking_row
        }));
        rows.push(
            Row::new(
                "arbitrator.test",
                "Test arbitrator",
                "",
                Control::Action(Act::TestArbitrator),
            )
            .help("Sends one tiny read-only test request to the arbitrator and verifies its pinned sign-in and billing source."),
        );
        for (key, title, min, max, step) in ARBITRATOR_LIMITS {
            let value = arb.limit(key).unwrap_or(*min);
            rows.push(tag(Row::new(
                &format!("arbitrator.{key}"),
                title,
                value.to_string(),
                Control::Number {
                    value,
                    min: *min,
                    max: *max,
                    step: *step,
                },
            )
            .help(limit_help(&format!("arbitrator.{key}"), *min, *max))));
        }
        rows.push(tag(Row::new(
            "arbitrator.onUnavailable",
            "When arbitrator unavailable",
            arb.on_unavailable.title(),
            Control::Cycle(
                ArbitratorUnavailable::ALL
                    .into_iter()
                    .map(|choice| Choice {
                        label: choice.title().to_owned(),
                        description: arbitrator_unavailable_description(choice).to_owned(),
                        edits: vec![set("arbitrator.onUnavailable", choice.as_str())],
                        current: choice == arb.on_unavailable,
                        unavailable: None,
                    })
                    .collect(),
            ),
        )
        .help(format!(
            "{} The arbitrator never overrides user approvals, confinement, billing pinning or failed verification.",
            arbitrator_unavailable_description(arb.on_unavailable)
        ))));

        rows.push(Row::section("Display"));
        rows.push(tag(Row::new(
            "display",
            "Advice in the transcript",
            match settings.display {
                Display::Summary => "Summary",
                Display::Full => "Full",
            },
            Control::Cycle(
                [
                    (Display::Summary, "Summary", "The recommendation and a few lines; ctrl+o expands"),
                    (Display::Full, "Full", "The whole response, always"),
                ]
                .into_iter()
                .map(|(display, label, description)| Choice {
                    label: label.to_owned(),
                    description: description.to_owned(),
                    edits: vec![set("display", display.as_str())],
                    current: display == settings.display,
                    unavailable: None,
                })
                .collect(),
            ),
        )
        .help("How much of each advisory response the transcript shows before you expand it. The primary model always receives the whole response.")));

        rows.push(Row::section("Saved in"));
        rows.push(
            Row::new("scope", "Changes apply to", self.scope_name(), Control::Action(Act::Scope))
                .tone(Tone::Accent)
                .help(match self.scope {
                    Scope::Global => format!(
                        "Global defaults, for every project: {}. Switch to keep different settings for this project only.",
                        self.global_path()
                    ),
                    Scope::Project => format!(
                        "Overrides for this project only: {}. Rows tagged \"project\" are overridden here; r returns one to the global default.",
                        self.project_path()
                    ),
                }),
        );
        rows.push(
            Row::new("reset", "Reset", match self.scope {
                Scope::Global => "Remove every saved global setting",
                Scope::Project => "Remove this project's overrides",
            }, Control::Action(Act::Reset))
            .tone(Tone::Muted)
            .help("Asks first. The session's advisory history is not touched; /advisor reset clears that."),
        );
        rows
    }

    fn global_path(&self) -> String {
        if self.global_file.is_empty() {
            "kept for this session only".to_owned()
        } else {
            self.global_file.clone()
        }
    }

    fn project_path(&self) -> String {
        self.overview
            .project_path
            .as_ref()
            .map_or_else(String::new, |path| home_relative(&path.to_string_lossy()))
    }

    // -- Lists --------------------------------------------------------------

    fn choices(&self, pick: Pick) -> Vec<Choice> {
        let settings = &self.overview.settings;
        match pick {
            Pick::Provider => {
                let mut choices = self
                    .catalog
                    .providers()
                    .into_iter()
                    .filter_map(|provider| {
                        let models = provider
                            .models()
                            .into_iter()
                            .filter(|model| providers::supports_api(&model.api))
                            .collect::<Vec<_>>();
                        if models.is_empty() {
                            return None;
                        }
                        let current = provider.id == settings.provider;
                        let Some((_, billing)) = billing_for(&self.catalog, &provider.id) else {
                            // A sign-in GoshCoder no longer performs is not
                            // one `/login` brings back: say what does.
                            let (description, unavailable) =
                                match self.catalog.retired_login(&provider.id) {
                                    Some(retired) => (
                                        "a sign-in GoshCoder no longer uses".to_owned(),
                                        format!(
                                            "{} has no credentials GoshCoder can use. {retired}",
                                            provider.name
                                        ),
                                    ),
                                    None => (
                                        format!("not signed in · /login {}", provider.id),
                                        format!(
                                            "{} has no credentials. Close this panel and run /login {}; the advisor then uses what it stores.",
                                            provider.name, provider.id
                                        ),
                                    ),
                                };
                            return Some(Choice {
                                label: provider.name.clone(),
                                description,
                                edits: Vec::new(),
                                current,
                                unavailable: Some(unavailable),
                            });
                        };
                        // Keep the model when only the credential changed.
                        let model = if current
                            && models.iter().any(|model| model.id == settings.model)
                        {
                            settings.model.clone()
                        } else {
                            runtime::preferred_model_reference(
                                &self.catalog,
                                std::slice::from_ref(&provider.id),
                            )
                            .and_then(|reference| {
                                reference
                                    .split_once('/')
                                    .map(|(_, model)| model.to_owned())
                            })
                            .filter(|model| models.iter().any(|listed| listed.id == *model))
                            .or_else(|| models.last().map(|model| model.id.clone()))?
                        };
                        let edits =
                            target_edits(&self.catalog, &provider.id, &model, &settings.thinking);
                        Some(Choice {
                            label: provider.name.clone(),
                            description: format!(
                                "{} · {} models",
                                billing.label,
                                models.len()
                            ),
                            unavailable: edits.as_ref().err().cloned(),
                            edits: edits.unwrap_or_default(),
                            current,
                        })
                    })
                    .collect::<Vec<_>>();
                // What can be used now comes first.
                choices.sort_by_key(|choice| choice.unavailable.is_some());
                choices
            }
            Pick::Model => self
                .catalog
                .provider(&settings.provider)
                .map(|provider| provider.models())
                .unwrap_or_default()
                .into_iter()
                .filter(|model| providers::supports_api(&model.api))
                .map(|model| Choice {
                    label: model.id.clone(),
                    description: model_description(&model),
                    edits: vec![
                        set("model", model.id.as_str()),
                        set(
                            "thinking",
                            stream::clamp_thinking_level(&model, &settings.thinking),
                        ),
                    ],
                    current: model.id == settings.model,
                    unavailable: None,
                })
                .collect(),
            Pick::Auth => self.auth_choices(),
            Pick::Fallback => {
                let mut choices = vec![Choice {
                    label: "None".to_owned(),
                    description: "Do not use a second advisor".to_owned(),
                    edits: vec![Edit::Set("fallback".to_owned(), Value::Null)],
                    current: settings.fallback.is_none(),
                    unavailable: None,
                }];
                let mut billing = BTreeMap::new();
                for model in usable_models(&self.catalog) {
                    if model.provider == settings.provider && model.id == settings.model {
                        continue;
                    }
                    let Some((mechanism, paid_by)) = billing
                        .entry(model.provider.clone())
                        .or_insert_with(|| billing_for(&self.catalog, &model.provider))
                        .clone()
                    else {
                        continue;
                    };
                    let current = settings.fallback.as_ref().is_some_and(|fallback| {
                        fallback.provider == model.provider && fallback.model == model.id
                    });
                    choices.push(Choice {
                        label: format!("{}/{}", model.provider, model.id),
                        description: paid_by.kind.short().to_owned(),
                        edits: vec![set(
                            "fallback",
                            json!({
                                "provider": model.provider,
                                "model": model.id,
                                "auth": mechanism.as_str(),
                                "thinking": stream::clamp_thinking_level(
                                    &model,
                                    advisor::DEFAULT_THINKING
                                ),
                            }),
                        )],
                        current,
                        unavailable: None,
                    });
                }
                choices
            }
            Pick::ArbitratorProvider => {
                let arb = &settings.arbitrator;
                let mut choices = self
                    .catalog
                    .providers()
                    .into_iter()
                    .filter_map(|provider| {
                        let models = provider
                            .models()
                            .into_iter()
                            .filter(|model| providers::supports_api(&model.api))
                            .collect::<Vec<_>>();
                        if models.is_empty() {
                            return None;
                        }
                        let current = provider.id == arb.provider;
                        if let Some(limitation) = advisor::arbitrator_read_only_limitation(&provider.id) {
                            return Some(Choice {
                                label: provider.name.clone(),
                                description: "read-only not guaranteed · unavailable for arbitration".to_owned(),
                                edits: Vec::new(),
                                current,
                                unavailable: Some(limitation.to_owned()),
                            });
                        }
                        let Some((_, billing)) = billing_for(&self.catalog, &provider.id) else {
                            let (description, unavailable) =
                                match self.catalog.retired_login(&provider.id) {
                                    Some(retired) => (
                                        "a sign-in GoshCoder no longer uses".to_owned(),
                                        format!(
                                            "{} has no credentials GoshCoder can use. {retired}",
                                            provider.name
                                        ),
                                    ),
                                    None => (
                                        format!("not signed in · /login {}", provider.id),
                                        format!(
                                            "{} has no credentials. Close this panel and run /login {}; the arbitrator then uses what it stores.",
                                            provider.name, provider.id
                                        ),
                                    ),
                                };
                            return Some(Choice {
                                label: provider.name.clone(),
                                description,
                                edits: Vec::new(),
                                current,
                                unavailable: Some(unavailable),
                            });
                        };
                        let model = if current && models.iter().any(|model| model.id == arb.model) {
                            arb.model.clone()
                        } else {
                            runtime::preferred_model_reference(
                                &self.catalog,
                                std::slice::from_ref(&provider.id),
                            )
                            .and_then(|reference| {
                                reference
                                    .split_once('/')
                                    .map(|(_, model)| model.to_owned())
                            })
                            .filter(|model| models.iter().any(|listed| listed.id == *model))
                            .or_else(|| models.last().map(|model| model.id.clone()))?
                        };
                        let edits = arbitrator_target_edits(
                            &self.catalog,
                            &provider.id,
                            &model,
                            &arb.thinking,
                        );
                        Some(Choice {
                            label: provider.name.clone(),
                            description: format!("{} · {} models", billing.label, models.len()),
                            unavailable: edits.as_ref().err().cloned(),
                            edits: edits.unwrap_or_default(),
                            current,
                        })
                    })
                    .collect::<Vec<_>>();
                choices.sort_by_key(|choice| choice.unavailable.is_some());
                choices
            }
            Pick::ArbitratorModel => self
                .catalog
                .provider(&settings.arbitrator.provider)
                .map(|provider| provider.models())
                .unwrap_or_default()
                .into_iter()
                .filter(|model| providers::supports_api(&model.api))
                .map(|model| Choice {
                    label: model.id.clone(),
                    description: model_description(&model),
                    edits: vec![
                        set("arbitrator.model", model.id.as_str()),
                        set(
                            "arbitrator.thinking",
                            stream::clamp_thinking_level(&model, &settings.arbitrator.thinking),
                        ),
                    ],
                    current: model.id == settings.arbitrator.model,
                    unavailable: None,
                })
                .collect(),
            Pick::ArbitratorAuth => self.auth_choices_for(
                settings.arbitrator.provider.as_str(),
                settings.arbitrator.auth,
                "arbitrator.auth",
            ),
        }
    }

    fn auth_choices(&self) -> Vec<Choice> {
        let settings = &self.overview.settings;
        self.auth_choices_for(settings.provider.as_str(), settings.auth, "auth")
    }

    fn auth_choices_for(
        &self,
        provider: &str,
        pinned: Option<AuthMechanism>,
        setting_key: &str,
    ) -> Vec<Choice> {
        let overview = self.catalog.auth_overview(provider);
        let mut choices = Vec::new();
        let mut mechanisms = Vec::new();
        if let Some(active) = overview.active {
            mechanisms.push(active);
        }
        if overview.environment_shadowed {
            mechanisms.push(AuthMechanism::Environment);
        }
        for mechanism in mechanisms {
            let billing = advisor::billing(provider, mechanism, &overview.environment);
            choices.push(Choice {
                label: capitalized(billing.kind.short()),
                description: billing.label.clone(),
                edits: vec![set(setting_key, mechanism.as_str())],
                current: pinned == Some(mechanism),
                unavailable: None,
            });
        }
        if choices.is_empty() {
            let retired = self.catalog.retired_login(provider);
            choices.push(Choice {
                label: "Not signed in".to_owned(),
                description: match retired {
                    Some(_) => "a sign-in GoshCoder no longer uses".to_owned(),
                    None => format!("/login {provider}"),
                },
                edits: Vec::new(),
                current: false,
                unavailable: Some(match retired {
                    Some(retired) => format!(
                        "{} has no credentials GoshCoder can use. {retired}",
                        provider_name(&self.catalog, provider)
                    ),
                    None => format!(
                        "{} has no credentials. Close this panel and run /login {provider}.",
                        provider_name(&self.catalog, provider)
                    ),
                }),
            });
        }
        choices
    }

    // -- Keys ---------------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Command> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.mode {
            Mode::Browse => {
                if control {
                    return matches!(key.code, KeyCode::Char('c' | 'd')).then_some(Command::Close);
                }
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Some(Command::Close),
                    KeyCode::Up | KeyCode::Char('k') => self.step(-1),
                    KeyCode::Down | KeyCode::Char('j') => self.step(1),
                    KeyCode::PageUp => self.step(-8),
                    KeyCode::PageDown => self.step(8),
                    KeyCode::Home => self.step(-10_000),
                    KeyCode::End => self.step(10_000),
                    KeyCode::Tab => self.jump_section(1),
                    KeyCode::BackTab => self.jump_section(-1),
                    KeyCode::Left | KeyCode::Char('h') => return self.adjust(-1),
                    KeyCode::Right | KeyCode::Char('l') => return self.adjust(1),
                    KeyCode::Enter | KeyCode::Char(' ') => return self.activate(),
                    KeyCode::Char('r') | KeyCode::Delete | KeyCode::Backspace => {
                        return self.reset_row();
                    }
                    KeyCode::Char('t') => {
                        return if self
                            .row()
                            .is_some_and(|row| row.key.starts_with("arbitrator."))
                        {
                            self.start_arbitrator_test()
                        } else {
                            self.start_test()
                        };
                    }
                    KeyCode::Char('s') => self.switch_scope(),
                    _ => {}
                }
                None
            }
            Mode::Choose {
                choices,
                filter,
                selected,
                ..
            } => {
                let visible = filtered(choices, filter);
                match key.code {
                    KeyCode::Esc => self.mode = Mode::Browse,
                    KeyCode::Char('c' | 'd') if control => self.mode = Mode::Browse,
                    KeyCode::Up => *selected = selected.saturating_sub(1),
                    KeyCode::Down => {
                        *selected = (*selected + 1).min(visible.len().saturating_sub(1));
                    }
                    KeyCode::PageUp => *selected = selected.saturating_sub(8),
                    KeyCode::PageDown => {
                        *selected = (*selected + 8).min(visible.len().saturating_sub(1));
                    }
                    KeyCode::Home => *selected = 0,
                    KeyCode::End => *selected = visible.len().saturating_sub(1),
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected = 0;
                    }
                    KeyCode::Char(character) if !control => {
                        filter.push(character);
                        *selected = 0;
                    }
                    KeyCode::Enter => {
                        let choice = visible.get(*selected).map(|index| &choices[*index])?;
                        if let Some(reason) = choice.unavailable.clone() {
                            self.notice = Some((Tone::Warn, reason));
                            return None;
                        }
                        let edits = choice.edits.clone();
                        let unchanged = choice.current;
                        self.mode = Mode::Browse;
                        if unchanged || edits.is_empty() {
                            return None;
                        }
                        return Some(Command::Apply {
                            scope: self.scope,
                            edits,
                        });
                    }
                    _ => {}
                }
                None
            }
            Mode::Edit {
                key: setting,
                buffer,
                range,
                ..
            } => {
                match key.code {
                    KeyCode::Esc => self.mode = Mode::Browse,
                    KeyCode::Char('c' | 'd') if control => self.mode = Mode::Browse,
                    KeyCode::Char('u') if control => buffer.clear(),
                    KeyCode::Backspace => {
                        buffer.pop();
                    }
                    KeyCode::Char(character) if !control => {
                        if range.is_none() || character.is_ascii_digit() {
                            buffer.push(character);
                        }
                    }
                    KeyCode::Enter => {
                        let setting = setting.clone();
                        let edit = match *range {
                            Some((min, max)) => match buffer.trim().parse::<u32>() {
                                Ok(number) if (min..=max).contains(&number) => {
                                    set(&setting, number)
                                }
                                _ => {
                                    self.notice = Some((
                                        Tone::Warn,
                                        format!("Enter a whole number from {min} to {max}."),
                                    ));
                                    return None;
                                }
                            },
                            None => set(&setting, split_list(buffer)),
                        };
                        self.mode = Mode::Browse;
                        return Some(Command::Apply {
                            scope: self.scope,
                            edits: vec![edit],
                        });
                    }
                    _ => {}
                }
                None
            }
            Mode::ConfirmReset => {
                match key.code {
                    KeyCode::Char('y' | 'Y') => {
                        self.mode = Mode::Browse;
                        return Some(Command::Apply {
                            scope: self.scope,
                            edits: vec![Edit::Clear],
                        });
                    }
                    _ => self.mode = Mode::Browse,
                }
                None
            }
        }
    }

    /// Pasted text goes to the open filter or field.
    pub fn paste(&mut self, text: &str) {
        let text = text.lines().next().unwrap_or_default();
        match &mut self.mode {
            Mode::Choose {
                filter, selected, ..
            } => {
                filter.push_str(text);
                *selected = 0;
            }
            Mode::Edit { buffer, range, .. } => {
                if range.is_some() {
                    buffer.extend(text.chars().filter(char::is_ascii_digit));
                } else {
                    buffer.push_str(text);
                }
            }
            Mode::Browse | Mode::ConfirmReset => {}
        }
    }

    fn step(&mut self, delta: isize) {
        self.notice = None;
        let selectable = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.selectable())
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let Some(position) = selectable.iter().position(|index| *index == self.selected) else {
            self.selected = selectable.first().copied().unwrap_or(0);
            return;
        };
        let next = (position as isize + delta).clamp(0, selectable.len() as isize - 1);
        self.selected = selectable[next as usize];
    }

    fn jump_section(&mut self, direction: isize) {
        self.notice = None;
        let starts = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.section)
            .filter_map(|(index, _)| {
                self.rows[index..]
                    .iter()
                    .position(Row::selectable)
                    .map(|offset| index + offset)
            })
            .collect::<Vec<_>>();
        let target = if direction > 0 {
            starts.iter().find(|start| **start > self.selected)
        } else {
            // The start of this section first, then the one before it.
            starts.iter().rev().find(|start| **start < self.selected)
        };
        if let Some(target) = target {
            self.selected = *target;
        }
    }

    fn row(&self) -> Option<&Row> {
        self.rows.get(self.selected).filter(|row| row.selectable())
    }

    fn refuse_locked(&mut self) -> bool {
        let Some(reason) = self.row().and_then(|row| row.locked.clone()) else {
            return false;
        };
        self.notice = Some((Tone::Warn, reason));
        true
    }

    fn save(&self, edits: Vec<Edit>) -> Option<Command> {
        Some(Command::Apply {
            scope: self.scope,
            edits,
        })
    }

    fn adjust(&mut self, delta: i64) -> Option<Command> {
        self.notice = None;
        if self.refuse_locked() {
            return None;
        }
        let row = self.row()?.clone();
        match row.control {
            Control::Toggle(on) => self.save(vec![set(&row.key, !on)]),
            Control::Cycle(choices) => {
                let current = choices
                    .iter()
                    .position(|choice| choice.current)
                    .unwrap_or(0);
                let next = (current as i64 + delta).rem_euclid(choices.len().max(1) as i64);
                let choice = choices.get(next as usize)?;
                self.save(choice.edits.clone())
            }
            Control::Number {
                value,
                min,
                max,
                step,
            } => {
                let next = (i64::from(value) + delta * i64::from(step))
                    .clamp(i64::from(min), i64::from(max)) as u32;
                (next != value)
                    .then(|| self.save(vec![set(&row.key, next)]))
                    .flatten()
            }
            Control::Action(Act::Scope) => {
                self.switch_scope();
                None
            }
            Control::Static | Control::Pick(_) | Control::List(_) | Control::Action(_) => None,
        }
    }

    fn activate(&mut self) -> Option<Command> {
        self.notice = None;
        if self.refuse_locked() {
            return None;
        }
        let row = self.row()?.clone();
        match row.control {
            Control::Toggle(on) => self.save(vec![set(&row.key, !on)]),
            Control::Cycle(choices) => {
                let selected = choices
                    .iter()
                    .position(|choice| choice.current)
                    .unwrap_or(0);
                self.mode = Mode::Choose {
                    title: row.label,
                    choices,
                    filter: String::new(),
                    selected,
                };
                None
            }
            Control::Pick(pick) => {
                let choices = self.choices(pick);
                let selected = choices
                    .iter()
                    .position(|choice| choice.current)
                    .unwrap_or(0);
                self.mode = Mode::Choose {
                    title: row.label,
                    choices,
                    filter: String::new(),
                    selected,
                };
                None
            }
            Control::Number {
                value, min, max, ..
            } => {
                self.mode = Mode::Edit {
                    key: row.key,
                    label: row.label,
                    buffer: value.to_string(),
                    range: Some((min, max)),
                };
                None
            }
            Control::List(items) => {
                self.mode = Mode::Edit {
                    key: row.key,
                    label: row.label,
                    buffer: items.join(", "),
                    range: None,
                };
                None
            }
            Control::Action(Act::Test) => self.start_test(),
            Control::Action(Act::TestArbitrator) => self.start_arbitrator_test(),
            Control::Action(Act::Scope) => {
                self.switch_scope();
                None
            }
            Control::Action(Act::Reset) => {
                if self.scope == Scope::Project
                    && let Some(problem) = self.project_scope_problem()
                {
                    self.notice = Some((Tone::Warn, problem));
                    return None;
                }
                self.mode = Mode::ConfirmReset;
                None
            }
            Control::Static => None,
        }
    }

    fn start_test(&mut self) -> Option<Command> {
        if self.is_testing() {
            self.notice = Some((Tone::Muted, "A test is already running.".to_owned()));
            return None;
        }
        if !self.overview.settings.target().is_configured() {
            self.notice = Some((
                Tone::Warn,
                "Choose a provider and model first; there is nothing to test yet.".to_owned(),
            ));
            return None;
        }
        Some(Command::Test)
    }

    fn start_arbitrator_test(&mut self) -> Option<Command> {
        if self.is_testing() {
            self.notice = Some((Tone::Muted, "A test is already running.".to_owned()));
            return None;
        }
        if !self.overview.settings.arbitrator.target().is_configured() {
            self.notice = Some((
                Tone::Warn,
                "Choose an arbitrator provider and model first; there is nothing to test yet."
                    .to_owned(),
            ));
            return None;
        }
        Some(Command::TestArbitrator)
    }

    fn switch_scope(&mut self) {
        match self.scope {
            Scope::Project => self.scope = Scope::Global,
            Scope::Global => match self.project_scope_problem() {
                Some(problem) => {
                    self.notice = Some((Tone::Warn, problem));
                    return;
                }
                None => self.scope = Scope::Project,
            },
        }
        self.notice = Some((
            Tone::Accent,
            format!(
                "Changes now apply to: {}.",
                self.scope_name().to_lowercase()
            ),
        ));
        // Only the two rows that describe the scope change.
        let scope_name = self.scope_name().to_owned();
        let (global, project) = (self.global_path(), self.project_path());
        for row in &mut self.rows {
            match row.control {
                Control::Action(Act::Scope) => {
                    row.value.clone_from(&scope_name);
                    row.help = match self.scope {
                        Scope::Global => format!(
                            "Global defaults, for every project: {global}. Switch to keep different settings for this project only."
                        ),
                        Scope::Project => format!(
                            "Overrides for this project only: {project}. Rows tagged \"project\" are overridden here; r returns one to the global default."
                        ),
                    };
                }
                Control::Action(Act::Reset) => {
                    row.value = match self.scope {
                        Scope::Global => "Remove every saved global setting",
                        Scope::Project => "Remove this project's overrides",
                    }
                    .to_owned();
                }
                _ => {}
            }
        }
    }

    /// `r`: forget this layer's value for the row, so the layer beneath (or
    /// the built-in default) applies.
    fn reset_row(&mut self) -> Option<Command> {
        self.notice = None;
        let row = self.row()?.clone();
        let keys: &[&str] = match row.key.as_str() {
            "" | "test" | "arbitrator.test" | "scope" | "reset" => return None,
            // The advisor is one choice made of three values.
            "provider" | "model" | "auth" => &["provider", "model", "auth"],
            // The arbitrator target is likewise pinned together.
            "arbitrator.provider" | "arbitrator.model" | "arbitrator.auth" => {
                &["arbitrator.provider", "arbitrator.model", "arbitrator.auth"]
            }
            _ => &[],
        };
        let edits = if keys.is_empty() {
            vec![Edit::Unset(row.key.clone())]
        } else {
            keys.iter()
                .map(|key| Edit::Unset((*key).to_owned()))
                .collect()
        };
        self.save(edits)
    }

    // -- View ---------------------------------------------------------------

    pub fn view(&self) -> PanelView {
        let mut view = PanelView {
            title: format!("ADVISOR SETTINGS · {}", self.scope_name().to_lowercase()),
            header: self.header(),
            ..PanelView::default()
        };
        match &self.mode {
            Mode::Browse | Mode::ConfirmReset | Mode::Edit { .. } => {
                view.rows = self
                    .rows
                    .iter()
                    .map(|row| {
                        let test_row = |state: &TestState| match state {
                            TestState::Idle => (
                                "Press enter to send a one-word request".to_owned(),
                                Tone::Muted,
                            ),
                            TestState::Running(since) => (
                                format!("Testing… {}s", since.elapsed().as_secs()),
                                Tone::Accent,
                            ),
                            TestState::Passed(text) => (format!("✓ {text}"), Tone::Good),
                            TestState::Failed(text) => (format!("× {text}"), Tone::Bad),
                        };
                        let (value, tone) = match &row.control {
                            Control::Action(Act::Test) => test_row(&self.test),
                            Control::Action(Act::TestArbitrator) => test_row(&self.arb_test),
                            Control::Toggle(on) => (
                                format!("{} {}", if *on { "●" } else { "○" }, row.value),
                                row.tone,
                            ),
                            _ => (row.value.clone(), row.tone),
                        };
                        ViewRow {
                            section: row.section,
                            label: row.label.clone(),
                            value,
                            tag: row.tag.clone(),
                            tone,
                            adjustable: row.locked.is_none()
                                && matches!(
                                    row.control,
                                    Control::Cycle(_)
                                        | Control::Number { .. }
                                        | Control::Action(Act::Scope)
                                ),
                            dim: row.locked.is_some(),
                        }
                    })
                    .collect();
                view.selected = Some(self.selected);
                if let Some(row) = self.row() {
                    if !row.help.is_empty() {
                        view.detail.push((Tone::Muted, row.help.clone()));
                    }
                    let selected_test = match &row.control {
                        Control::Action(Act::Test) => Some(&self.test),
                        Control::Action(Act::TestArbitrator) => Some(&self.arb_test),
                        _ => None,
                    };
                    if let Some(state @ (TestState::Passed(text) | TestState::Failed(text))) =
                        selected_test
                        && self.notice.as_ref().is_none_or(|(_, shown)| shown != text)
                    {
                        view.detail.push((
                            if matches!(state, TestState::Passed(_)) {
                                Tone::Good
                            } else {
                                Tone::Bad
                            },
                            text.clone(),
                        ));
                    }
                }
                view.footer =
                    "↑↓ move · ←→ change · enter choose · r default · t test · s scope · esc close"
                        .to_owned();
                match &self.mode {
                    Mode::Edit {
                        label,
                        buffer,
                        range,
                        ..
                    } => {
                        view.input = Some((label.clone(), buffer.clone()));
                        view.footer = match range {
                            Some((min, max)) => {
                                format!(
                                    "type a number from {min} to {max} · enter save · esc cancel"
                                )
                            }
                            None => "comma-separated · enter save · esc cancel".to_owned(),
                        };
                    }
                    Mode::ConfirmReset => {
                        view.detail = vec![(
                            Tone::Warn,
                            match self.scope {
                                Scope::Global => "Remove every saved global advisor setting and return to the built-in defaults (advisor off)? Press y to confirm, any other key to keep them.".to_owned(),
                                Scope::Project => "Remove this project's advisor overrides, so the global defaults apply here? Press y to confirm, any other key to keep them.".to_owned(),
                            },
                        )];
                        view.footer = "y reset · any other key cancel".to_owned();
                    }
                    _ => {}
                }
            }
            Mode::Choose {
                title,
                choices,
                filter,
                selected,
            } => {
                view.title = format!("ADVISOR SETTINGS · {}", title.to_lowercase());
                let visible = filtered(choices, filter);
                view.rows = visible
                    .iter()
                    .map(|index| {
                        let choice = &choices[*index];
                        ViewRow {
                            label: choice.label.clone(),
                            value: choice.description.clone(),
                            tag: if choice.current { "current" } else { "" }.to_owned(),
                            tone: Tone::Muted,
                            dim: choice.unavailable.is_some(),
                            ..ViewRow::default()
                        }
                    })
                    .collect();
                if visible.is_empty() {
                    view.rows.push(ViewRow {
                        label: "Nothing matches".to_owned(),
                        tone: Tone::Muted,
                        dim: true,
                        ..ViewRow::default()
                    });
                } else {
                    view.selected = Some((*selected).min(visible.len() - 1));
                }
                if choices.len() > 8 || !filter.is_empty() {
                    view.input = Some(("Filter".to_owned(), filter.clone()));
                    view.footer = "type to filter · ↑↓ move · enter choose · esc back".to_owned();
                } else {
                    view.footer = "↑↓ move · enter choose · esc back".to_owned();
                }
                if let Some(choice) = visible.get(*selected).map(|index| &choices[*index])
                    && let Some(reason) = choice.unavailable.as_ref()
                {
                    view.detail.push((Tone::Muted, reason.clone()));
                }
            }
        }
        // What the last key did comes before the standing explanation, so
        // a long explanation cannot push it out of the space there is.
        if let Some((tone, text)) = self.notice.as_ref() {
            view.detail.insert(0, (*tone, text.clone()));
        }
        view
    }

    fn header(&self) -> Vec<(Tone, String)> {
        let overview = &self.overview;
        let settings = &overview.settings;
        let mut lines = Vec::new();
        let primary_provider = provider_of(&overview.primary_model);
        let primary_billing = billing_for(&self.catalog, primary_provider)
            .map(|(_, billing)| format!(" · {}", billing.label))
            .unwrap_or_default();
        lines.push((
            Tone::Normal,
            if overview.primary_model.is_empty() || primary_provider.is_empty() {
                "Primary  no model selected".to_owned()
            } else {
                format!("Primary  {}{primary_billing}", overview.primary_model)
            },
        ));
        match overview.target.as_ref() {
            None => lines.push((
                Tone::Muted,
                "Advisor  not chosen yet: pick a provider and a model below".to_owned(),
            )),
            Some(status) => {
                let billing = status
                    .billing
                    .as_ref()
                    .map(|billing| format!(" · {}", billing.label))
                    .unwrap_or_default();
                lines.push((
                    if settings.enabled {
                        Tone::Normal
                    } else {
                        Tone::Muted
                    },
                    format!(
                        "Advisor  {}{billing}{}",
                        status.reference,
                        if settings.enabled { "" } else { " · off" }
                    ),
                ));
                if let Some(problem) = status.problem.as_ref() {
                    lines.push((Tone::Bad, format!("× {}", problem.message)));
                }
            }
        }
        let arb = &settings.arbitrator;
        if arb.enabled || arb.target().is_configured() {
            match overview.arbitrator_target.as_ref() {
                None => lines.push((
                    Tone::Muted,
                    "Arbitrator  enabled, no model chosen yet".to_owned(),
                )),
                Some(status) => {
                    let billing = status
                        .billing
                        .as_ref()
                        .map(|billing| format!(" · {}", billing.label))
                        .unwrap_or_default();
                    let state = if arb.enabled {
                        " · standby"
                    } else {
                        " · off"
                    };
                    lines.push((
                        if arb.enabled {
                            Tone::Normal
                        } else {
                            Tone::Muted
                        },
                        format!("Arbitrator  {}{billing}{state}", status.reference),
                    ));
                    if let Some(problem) = status.problem.as_ref() {
                        lines.push((Tone::Bad, format!("× {}", problem.message)));
                    }
                }
            }
        }
        if settings.target().is_configured()
            && !primary_provider.is_empty()
            && primary_provider != settings.provider
        {
            lines.push((
                Tone::Warn,
                format!(
                    "! Different providers: a consultation sends {} your requests, project instructions, diffs and file excerpts. Secrets are left out.",
                    provider_name(&self.catalog, &settings.provider)
                ),
            ));
        }
        if arb.is_active()
            && !primary_provider.is_empty()
            && primary_provider != arb.provider
            && arb.provider != settings.provider
        {
            lines.push((
                Tone::Warn,
                format!(
                    "! Arbitrator provider: on an unresolved technical disagreement, GoshCoder sends {} a redacted evidence package. Secrets are left out.",
                    provider_name(&self.catalog, &arb.provider)
                ),
            ));
        }
        if overview.project_file_ignored {
            lines.push((
                Tone::Warn,
                "! This project has advisor settings that are being ignored until you /trust it."
                    .to_owned(),
            ));
        }
        lines
    }
}

/// Top-level and nested keys whose layer the panel shows.
const ORIGIN_KEYS: &[&str] = &[
    "enabled",
    "provider",
    "model",
    "auth",
    "thinking",
    "policy",
    "triggers",
    "thresholds",
    "independentReview",
    "requireApproval",
    "protectedPaths",
    "nonInteractive",
    "maxPerTask",
    "maxPerSession",
    "maxRevisionRounds",
    "maxContextTokens",
    "maxResponseTokens",
    "timeoutSeconds",
    "retries",
    "retryOnTimeout",
    "onUnavailable",
    "fallback",
    "allowArbitratorAsSubstitute",
    "arbitrator",
    "arbitrator.enabled",
    "arbitrator.provider",
    "arbitrator.model",
    "arbitrator.auth",
    "arbitrator.thinking",
    "arbitrator.maxPerTask",
    "arbitrator.maxPerSession",
    "arbitrator.maxAttemptsPerDispute",
    "arbitrator.timeoutSeconds",
    "arbitrator.onUnavailable",
    "display",
];

fn filtered(choices: &[Choice], filter: &str) -> Vec<usize> {
    let words = filter
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    choices
        .iter()
        .enumerate()
        .filter(|(_, choice)| {
            let label = choice.label.to_lowercase();
            let description = choice.description.to_lowercase();
            words
                .iter()
                .all(|word| label.contains(word) || description.contains(word))
        })
        .map(|(index, _)| index)
        .collect()
}

fn split_list(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn limit_help(key: &str, min: u32, max: u32) -> String {
    let what = match key {
        "maxPerTask" => {
            "The most consultations the primary model may cause in one task. When they are used up, gated work pauses for you instead of looping. A two-step independent review counts once here and is two requests to the provider. Your own /advisor consult is never refused, and is included in the count"
        }
        "maxPerSession" => "The most consultations in one session",
        "maxRevisionRounds" => {
            "How many times in a row the advisor may answer \"revise\" before the exchange stops. Both models' positions are then put to you (or to the optional arbitrator when enabled), nothing more is sent to the advisor, and gated work waits for a decision: neither model gets the last word"
        }
        "maxContextTokens" => {
            "The most session context attached to a consultation, estimated in tokens. Sections are shortened to fit, oldest first, and the record says which"
        }
        "maxResponseTokens" => "The length the advisor is asked to keep its response within",
        "timeoutSeconds" => "How long one request may take before it is abandoned",
        "retries" => {
            "Extra attempts after a failure that can be temporary (network, overload), with a doubling wait. An expired login or a rate limit is not retried"
        }
        "arbitrator.maxPerTask" => {
            "The most automatic arbitrations allowed within one task. When used up, further disagreements pause for you"
        }
        "arbitrator.maxPerSession" => {
            "The most automatic arbitrations allowed in one session. Reopening the session does not reset this count"
        }
        "arbitrator.maxAttemptsPerDispute" => {
            "How many requests GoshCoder may make to the arbitrator for a single dispute before pausing for you"
        }
        "arbitrator.timeoutSeconds" => {
            "How long one arbitration request may take before it is abandoned"
        }
        _ => "A limit GoshCoder enforces",
    };
    format!("{what}. Between {min} and {max}.")
}

fn unavailable_description(choice: Unavailable) -> &'static str {
    match choice {
        Unavailable::Continue => {
            "An optional consultation that fails is reported, and the primary model continues."
        }
        Unavailable::Pause => "Any consultation that fails pauses the work and asks you.",
        Unavailable::Fallback => {
            "The fallback advisor is asked instead, and the transcript says so."
        }
    }
}

fn arbitrator_unavailable_description(choice: ArbitratorUnavailable) -> &'static str {
    match choice {
        ArbitratorUnavailable::Pause => {
            "Pause the task and present both positions to you (recommended)."
        }
        ArbitratorUnavailable::Escalate => {
            "Escalate immediately to you with both positions and the arbitration failure."
        }
    }
}

fn home_relative(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_owned(),
    }
}

/// Who answered, how fast, and through which credential.
fn test_summary(report: &TestReport) -> String {
    format!(
        "{} answered in {} · {}",
        report.target.reference(),
        duration_text(report.duration),
        billing_text(&report.billing)
    )
}

/// A credential's label normally says what kind it is ("gateway (billed to
/// …)", "API key from … (metered API usage)"). Where one does not, the kind
/// is put in front of it, so the answer to "subscription, API usage or a
/// gateway?" is always in the sentence.
fn billing_text(billing: &advisor::Billing) -> String {
    let kind = billing.kind.short();
    if billing.label.to_lowercase().contains(&kind.to_lowercase()) {
        billing.label.clone()
    } else {
        format!("{kind}: {}", billing.label)
    }
}

fn duration_text(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds < 10.0 {
        format!("{seconds:.1}s")
    } else if seconds < 90.0 {
        format!("{seconds:.0}s")
    } else {
        format!(
            "{}m {:02}s",
            duration.as_secs() / 60,
            duration.as_secs() % 60
        )
    }
}

// ---------------------------------------------------------------------------
// Commands

/// What the frontend does next for an `/advisor` command.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// The command's output.
    Report(String),
    Error(String),
    /// Open the settings panel.
    OpenPanel,
    /// Put this in the composer, which opens its picker.
    Palette(&'static str),
    /// Put this question to the advisor, off the interface's thread.
    Consult(String),
    /// Run a connection test, off the interface's thread.
    Test,
    /// Run an arbitrator connection test, off the interface's thread.
    TestArbitrator,
    /// The user decided what happens to paused work: show `notice` and, when
    /// the agent is idle, send `prompt` as their next message.
    Resume {
        notice: String,
        prompt: &'static str,
    },
}

pub const HELP: &str = "Advisor commands:
  /advisor                          Open the advisor settings
  /advisor on | off                 Turn the advisor on or off
  /advisor model [ref]              Choose the advisor model (provider/model)
  /advisor policy [name]            disabled, on-demand, balanced, strict, custom
  /advisor consult [question]       Ask the advisor yourself
  /advisor status                   Models, sign-in, what is waiting, usage
  /advisor history [n]              List consultations, or show number n in full
  /advisor test [arbitrator]        Check the connection and how it is billed
  /advisor arbitrator [cmd]         Configure or inspect the optional arbitrator
                                    (on | off | model [ref] | test | status | history [n])
  /advisor retry                    Try a paused consultation again
  /advisor override                 Let the waiting step proceed without advice, once
  /advisor cancel                   Stop a consultation or arbitration in progress
  /advisor reset [settings]         Forget this session's advisory history, or the saved settings
  /advisor settings                 List every setting and its key
  /advisor set [--project] <key> <value>, /advisor unset [--project] <key>
                                    Change one setting without the panel";

fn take_scope(argument: &str) -> (Scope, &str) {
    let argument = argument.trim();
    for flag in ["--project", "-project", "project:"] {
        if let Some(rest) = argument.strip_prefix(flag)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace) || flag.ends_with(':'))
        {
            return (Scope::Project, rest.trim());
        }
    }
    (Scope::Global, argument)
}

/// A note when a global change is hidden by this project's own value.
fn shadowed(session: &PreparedSession, scope: Scope, key: &str) -> String {
    if scope == Scope::Global
        && session.advisor.with_store(|store| store.origin(key)) == Some(Scope::Project)
    {
        format!(
            "\nThis project overrides {key} in .goshcoder/advisor.json, so the project's value stays in force here. Add --project to change it for this project."
        )
    } else {
        String::new()
    }
}

fn saved_to(scope: Scope) -> &'static str {
    match scope {
        Scope::Global => "global defaults",
        Scope::Project => "this project",
    }
}

/// Runs an `/advisor` command as far as it can without blocking.
pub fn command(session: &PreparedSession, rest: &str, fullscreen: bool) -> Outcome {
    let rest = rest.trim();
    let (word, argument) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let argument = argument.trim();
    let advisor = &session.advisor;
    match word.to_ascii_lowercase().as_str() {
        "" | "settings" | "config" if fullscreen => Outcome::OpenPanel,
        "" => Outcome::Report(format!(
            "{}\n\n/advisor help lists the commands; /advisor settings lists every setting.",
            status_report(&advisor.overview())
        )),
        "settings" | "config" => Outcome::Report(settings_report(session)),
        "help" | "?" => Outcome::Report(HELP.to_owned()),
        "on" | "enable" | "off" | "disable" => {
            let on = matches!(word.to_ascii_lowercase().as_str(), "on" | "enable");
            let (scope, _) = take_scope(argument);
            match apply(session, scope, &[set("enabled", on)]) {
                Ok(applied) => {
                    let overview = advisor.overview();
                    let mut report = if overview.settings.enabled != on {
                        format!(
                            "Saved, but the advisor is still {} in this session.",
                            on_off(overview.settings.enabled).to_lowercase()
                        )
                    } else if !on {
                        "Advisor off. Sessions run exactly as they did without it.".to_owned()
                    } else if !overview.settings.target().is_configured() {
                        "Advisor on, but no advisor model is chosen yet: /advisor model.".to_owned()
                    } else {
                        format!(
                            "Advisor on: {} advises {} · policy {}.",
                            overview.settings.target().reference(),
                            if overview.primary_model.is_empty() {
                                "the primary model"
                            } else {
                                overview.primary_model.as_str()
                            },
                            overview.settings.policy.title()
                        )
                    };
                    if on && let Some(status) = overview.target.as_ref() {
                        match (&status.problem, &status.billing) {
                            (Some(problem), _) => {
                                report.push_str(&format!("\nProblem: {}", problem.message));
                            }
                            (None, Some(billing)) => {
                                report.push_str(&format!("\nSign-in: {}.", billing.label));
                            }
                            (None, None) => {}
                        }
                    }
                    report.push_str(&shadowed(session, scope, "enabled"));
                    if let Some(privacy) = applied.privacy {
                        report.push_str(&format!("\n{privacy}"));
                    }
                    Outcome::Report(report)
                }
                Err(error) => Outcome::Error(error),
            }
        }
        "model" if argument.is_empty() => {
            if fullscreen {
                Outcome::Palette("/advisor model ")
            } else {
                let current = advisor.overview().settings.target();
                let mut report = format!(
                    "Advisor model: {}\nChoose one with /advisor model <provider/model>:",
                    if current.is_configured() {
                        current.reference()
                    } else {
                        "none chosen".to_owned()
                    }
                );
                for suggestion in model_suggestions(advisor) {
                    report.push_str(&format!(
                        "\n  {}  {}",
                        suggestion.label, suggestion.description
                    ));
                }
                Outcome::Report(report)
            }
        }
        "model" => {
            let (scope, reference) = take_scope(argument);
            let catalog = advisor.catalog();
            let thinking = advisor.overview().settings.thinking;
            let edits = resolve_reference(catalog, reference)
                .and_then(|(provider, model)| target_edits(catalog, &provider, &model, &thinking));
            match edits.and_then(|edits| apply(session, scope, &edits)) {
                Ok(applied) => {
                    let overview = advisor.overview();
                    let mut report =
                        format!("Advisor model: {}.", overview.settings.target().reference());
                    if let Some(billing) = overview
                        .target
                        .as_ref()
                        .and_then(|status| status.billing.as_ref())
                    {
                        report.push_str(&format!(
                            " Sign-in: {}, pinned, so nothing else is ever billed for it.",
                            billing.label
                        ));
                    }
                    if !overview.settings.enabled {
                        report.push_str(" The advisor is off: /advisor on.");
                    }
                    report.push_str(&shadowed(session, scope, "provider"));
                    if let Some(privacy) = applied.privacy {
                        report.push_str(&format!("\n{privacy}"));
                    }
                    Outcome::Report(report)
                }
                Err(error) => Outcome::Error(error),
            }
        }
        "policy" if argument.is_empty() => {
            if fullscreen {
                Outcome::Palette("/advisor policy ")
            } else {
                let current = advisor.overview().settings.policy;
                let mut report = "Consultation policies (/advisor policy <name>):".to_owned();
                for policy in Policy::ALL {
                    report.push_str(&format!(
                        "\n  {:<10} {}{}",
                        policy.as_str(),
                        policy.description(),
                        if policy == current { "  [current]" } else { "" }
                    ));
                }
                Outcome::Report(report)
            }
        }
        "policy" => {
            let (scope, name) = take_scope(argument);
            let Some(policy) = Policy::parse(name) else {
                return Outcome::Error(format!(
                    "{name:?} is not a policy. Choose: disabled, on-demand, balanced, strict, custom."
                ));
            };
            match apply(session, scope, &[set("policy", policy.as_str())]) {
                Ok(_) => Outcome::Report(format!(
                    "Advisor policy: {}. {}.{}{}",
                    policy.title(),
                    policy.description(),
                    if policy == Policy::Custom {
                        " Open /advisor to choose its triggers."
                    } else {
                        ""
                    },
                    shadowed(session, scope, "policy")
                )),
                Err(error) => Outcome::Error(error),
            }
        }
        "consult" | "ask" => Outcome::Consult(argument.to_owned()),
        "test" => {
            if matches!(argument.to_ascii_lowercase().as_str(), "arbitrator" | "arb") {
                Outcome::TestArbitrator
            } else {
                Outcome::Test
            }
        }
        "arbitrator" | "arb" => arbitrator_command(session, argument, fullscreen),
        "status" => Outcome::Report(status_report(&advisor.overview())),
        "history" | "show" => {
            let history = advisor.history();
            let arbitrations = advisor.arbitrations();
            match argument.trim_start_matches('#').parse::<u64>() {
                Ok(id) => match history.iter().find(|record| record.id == id) {
                    Some(record) => Outcome::Report(record_report(record, &advisor.responses())),
                    None => Outcome::Error(format!(
                        "This session has no consultation #{id}. /advisor history lists them."
                    )),
                },
                Err(_) if argument.is_empty() || argument == "all" => {
                    let mut report =
                        history_report(&history, &advisor.responses(), argument == "all");
                    if !arbitrations.is_empty() {
                        report.push_str("\n\n");
                        report.push_str(&arbitrations_report(&arbitrations, argument == "all"));
                    }
                    Outcome::Report(report)
                }
                Err(_) => Outcome::Error(
                    "Usage: /advisor history, or /advisor history <number> to read one in full."
                        .to_owned(),
                ),
            }
        }
        "reset" => {
            let (scope, what) = take_scope(argument);
            match what {
                "" => {
                    advisor.reset();
                    Outcome::Report(
                        "This session's advisory history and task state are cleared. The settings are unchanged."
                            .to_owned(),
                    )
                }
                "settings" | "config" => match apply(session, scope, &[Edit::Clear]) {
                    Ok(_) => Outcome::Report(match scope {
                        Scope::Global => {
                            "The saved global advisor settings are removed; the built-in defaults apply (advisor off)."
                                .to_owned()
                        }
                        Scope::Project => {
                            "This project's advisor overrides are removed; the global defaults apply here."
                                .to_owned()
                        }
                    }),
                    Err(error) => Outcome::Error(error),
                },
                other => Outcome::Error(format!(
                    "Usage: /advisor reset, or /advisor reset settings (got {other:?})."
                )),
            }
        }
        "retry" => {
            if advisor.paused().is_none() {
                return Outcome::Report("Nothing is paused.".to_owned());
            }
            let overview = advisor.overview();
            advisor.retry_after_pause();
            if overview.snapshot.standoff {
                let rounds = overview.settings.max_revision_rounds;
                return Outcome::Resume {
                    notice: format!(
                        "Advisor: up to {} allowed. If they still disagree after that, the decision comes back to you.",
                        plural(
                            u64::from(rounds),
                            "more revision round",
                            "more revision rounds"
                        )
                    ),
                    prompt: STANDOFF_RETRY_PROMPT,
                };
            }
            Outcome::Resume {
                notice: "Advisor: trying the consultation again.".to_owned(),
                prompt: RETRY_PROMPT,
            }
        }
        "override" | "proceed" => {
            let was_paused = advisor.paused().is_some();
            let standoff = advisor.overview().snapshot.standoff;
            let waived = advisor.grant_override();
            if waived.is_empty() && !was_paused {
                return Outcome::Report("Nothing is waiting on the advisor.".to_owned());
            }
            if standoff {
                return Outcome::Resume {
                    notice: "Advisor: you decided to continue with the primary model's approach, without the advisor's agreement. That is recorded as an override. Your own approvals and the sandbox still apply.".to_owned(),
                    prompt: STANDOFF_OVERRIDE_PROMPT,
                };
            }
            let what = if waived.is_empty() {
                "the paused step".to_owned()
            } else {
                waived
                    .iter()
                    .map(|gate| gate.title().to_lowercase())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            Outcome::Resume {
                notice: format!(
                    "Advisor: {what} may go ahead without advice, this once. Your own approvals and the sandbox still apply."
                ),
                prompt: OVERRIDE_PROMPT,
            }
        }
        "cancel" | "stop" => Outcome::Report(
            if advisor.cancel() {
                "Consultation cancelled."
            } else {
                "No consultation is running."
            }
            .to_owned(),
        ),
        "set" => {
            let (scope, pair) = take_scope(argument);
            let Some((key, value)) = pair.split_once(char::is_whitespace) else {
                return Outcome::Error(
                    "Usage: /advisor set [--project] <key> <value>. /advisor settings lists the keys."
                        .to_owned(),
                );
            };
            match parse_setting(advisor.catalog(), key, value.trim()).and_then(|(key, value)| {
                apply(session, scope, &[Edit::Set(key.clone(), value.clone())])
                    .map(|applied| (key, value, applied))
            }) {
                Ok((key, value, applied)) => {
                    let mut report = format!(
                        "{key} = {} (saved to {}).{}",
                        display_value(&value),
                        saved_to(scope),
                        shadowed(session, scope, &key)
                    );
                    if let Some(privacy) = applied.privacy {
                        report.push_str(&format!("\n{privacy}"));
                    }
                    Outcome::Report(report)
                }
                Err(error) => Outcome::Error(error),
            }
        }
        "unset" => {
            let (scope, key) = take_scope(argument);
            match canonical_key(key) {
                Some((key, _)) => match apply(session, scope, &[Edit::Unset(key.clone())]) {
                    Ok(_) => Outcome::Report(format!(
                        "{key} removed from {}; the value beneath it applies.",
                        saved_to(scope)
                    )),
                    Err(error) => Outcome::Error(error),
                },
                None => Outcome::Error(format!(
                    "{key:?} is not an advisor setting. /advisor settings lists them."
                )),
            }
        }
        other => Outcome::Error(format!("Unknown advisor command {other:?}.\n{HELP}")),
    }
}

fn arbitrator_command(session: &PreparedSession, rest: &str, fullscreen: bool) -> Outcome {
    let rest = rest.trim();
    let (word, argument) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let argument = argument.trim();
    let advisor = &session.advisor;
    match word.to_ascii_lowercase().as_str() {
        "" | "status" => Outcome::Report(arbitrator_status_report(&advisor.overview())),
        "on" | "enable" | "off" | "disable" => {
            let on = matches!(word.to_ascii_lowercase().as_str(), "on" | "enable");
            let (scope, _) = take_scope(argument);
            match apply(session, scope, &[set("arbitrator.enabled", on)]) {
                Ok(applied) => {
                    let overview = advisor.overview();
                    let arb = &overview.settings.arbitrator;
                    let mut report = if !on {
                        "Arbitrator off. Existing Advisor and Ralph disagreement handling applies."
                            .to_owned()
                    } else if !arb.target().is_configured() {
                        "Arbitrator on, but no arbitrator model is chosen yet: /advisor arbitrator model <provider/model>."
                            .to_owned()
                    } else {
                        format!(
                            "Arbitrator on (standby): {} · max {}/task, {}/session.",
                            arb.target().reference(),
                            arb.max_per_task,
                            arb.max_per_session
                        )
                    };
                    if on && let Some(status) = overview.arbitrator_target.as_ref() {
                        match (&status.problem, &status.billing) {
                            (Some(problem), _) => {
                                report.push_str(&format!("\nProblem: {}", problem.message));
                            }
                            (None, Some(billing)) => {
                                report.push_str(&format!("\nSign-in: {}.", billing.label));
                            }
                            (None, None) => {}
                        }
                    }
                    report.push_str(&shadowed(session, scope, "arbitrator.enabled"));
                    if let Some(privacy) = applied.privacy {
                        report.push_str(&format!("\n{privacy}"));
                    }
                    Outcome::Report(report)
                }
                Err(error) => Outcome::Error(error),
            }
        }
        "model" if argument.is_empty() => {
            if fullscreen {
                Outcome::Palette("/advisor arbitrator model ")
            } else {
                let current = advisor.overview().settings.arbitrator.target();
                let mut report = format!(
                    "Arbitrator model: {}\nChoose one with /advisor arbitrator model <provider/model>:",
                    if current.is_configured() {
                        current.reference()
                    } else {
                        "none chosen".to_owned()
                    }
                );
                for suggestion in arbitrator_model_suggestions(advisor) {
                    report.push_str(&format!(
                        "\n  {}  {}",
                        suggestion.label, suggestion.description
                    ));
                }
                Outcome::Report(report)
            }
        }
        "model" => {
            let (scope, reference) = take_scope(argument);
            let catalog = advisor.catalog();
            let thinking = advisor.overview().settings.arbitrator.thinking;
            let edits = resolve_reference(catalog, reference).and_then(|(provider, model)| {
                arbitrator_target_edits(catalog, &provider, &model, &thinking)
            });
            match edits.and_then(|edits| apply(session, scope, &edits)) {
                Ok(applied) => {
                    let overview = advisor.overview();
                    let arb = &overview.settings.arbitrator;
                    let mut report = format!("Arbitrator model: {}.", arb.target().reference());
                    if let Some(billing) = overview
                        .arbitrator_target
                        .as_ref()
                        .and_then(|status| status.billing.as_ref())
                    {
                        report.push_str(&format!(
                            " Sign-in: {}, pinned, so nothing else is ever billed for it.",
                            billing.label
                        ));
                    }
                    if !arb.enabled {
                        report.push_str(" The arbitrator is off: /advisor arbitrator on.");
                    }
                    report.push_str(&shadowed(session, scope, "arbitrator.provider"));
                    if let Some(privacy) = applied.privacy {
                        report.push_str(&format!("\n{privacy}"));
                    }
                    Outcome::Report(report)
                }
                Err(error) => Outcome::Error(error),
            }
        }
        "test" => Outcome::TestArbitrator,
        "history" | "show" => {
            let arbitrations = advisor.arbitrations();
            match argument.trim_start_matches('#').parse::<u64>() {
                Ok(id) => match arbitrations.iter().find(|record| record.id == id) {
                    Some(record) => Outcome::Report(arbitration_report(record)),
                    None => Outcome::Error(format!(
                        "This session has no arbitration #{id}. /advisor arbitrator history lists them."
                    )),
                },
                Err(_) if argument.is_empty() || argument == "all" => {
                    Outcome::Report(arbitrations_report(&arbitrations, argument == "all"))
                }
                Err(_) => Outcome::Error(
                    "Usage: /advisor arbitrator history, or /advisor arbitrator history <number>."
                        .to_owned(),
                ),
            }
        }
        other => Outcome::Error(format!(
            "Unknown arbitrator command {other:?}. Use: on, off, model [ref], test, status, history [n]."
        )),
    }
}

/// The user's answer to the pause question ([`pause_prompt`]).
pub fn pause_answer(session: &PreparedSession, answer: &str) -> Outcome {
    match answer {
        "retry" | "override" => command(session, answer, false),
        "off" => match apply(session, Scope::Global, &[set("enabled", false)]).and_then(|done| {
            // A trusted project that turns the advisor on has the last word,
            // so there it is turned off as well.
            if session.advisor.overview().settings.enabled {
                apply(session, Scope::Project, &[set("enabled", false)])
            } else {
                Ok(done)
            }
        }) {
            Ok(_) => Outcome::Resume {
                notice: "Advisor off.".to_owned(),
                prompt: OFF_PROMPT,
            },
            Err(error) => Outcome::Error(error),
        },
        _ => Outcome::Report(paused_hint(&session.advisor.overview()).to_owned()),
    }
}

pub const PAUSED_HINT: &str = "The task stays paused. /advisor retry tries the consultation again, /advisor override lets the waiting step go ahead once, /advisor off continues without the advisor.";
pub const STANDOFF_HINT: &str = "The task stays stopped, and nothing more is sent to the advisor. Reply with your decision or an instruction to settle it; or /advisor override continues with the primary model's approach, /advisor retry allows more rounds, /advisor off continues without the advisor.";

/// What to say when the user leaves a pause unanswered.
pub fn paused_hint(overview: &Overview) -> &'static str {
    if overview.snapshot.standoff {
        STANDOFF_HINT
    } else {
        PAUSED_HINT
    }
}

/// The question asked when a run ends because required advice could not be
/// had, or because the two models did not agree within the revision limit.
pub fn pause_prompt(overview: &Overview) -> ComposerPrompt {
    let option = |label: &str, description: &str, value: &str| Suggestion {
        label: label.to_owned(),
        description: description.to_owned(),
        value: value.to_owned(),
        execute: true,
    };
    if overview.snapshot.standoff {
        let rounds = overview.settings.max_revision_rounds;
        return ComposerPrompt {
            label: "The models disagree".to_owned(),
            secret: false,
            placeholder: "choose, or press esc and reply with your own decision".to_owned(),
            options: vec![
                option(
                    "Keep the primary model's approach",
                    "Continue without the advisor's agreement; recorded as an override",
                    "override",
                ),
                option(
                    "Allow more rounds",
                    &format!(
                        "Let them try up to {} more",
                        plural(u64::from(rounds), "round", "rounds")
                    ),
                    "retry",
                ),
                option(
                    "Turn the advisor off",
                    "Disable it and continue the task",
                    "off",
                ),
                option(
                    "Decide myself",
                    "Leave it stopped; my next message settles it",
                    "stop",
                ),
            ],
        };
    }
    ComposerPrompt {
        label: "Advisor unavailable".to_owned(),
        secret: false,
        placeholder: "choose what happens next · esc leaves the task paused".to_owned(),
        options: vec![
            option("Retry", "Ask the advisor again, then continue", "retry"),
            option(
                "Proceed once",
                "Let the waiting step go ahead without advice",
                "override",
            ),
            option(
                "Turn the advisor off",
                "Disable it and continue the task",
                "off",
            ),
            option("Stop here", "Leave the task paused", "stop"),
        ],
    }
}

// ---------------------------------------------------------------------------
// Settings by key

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Bool,
    Number(u32, u32),
    Policy,
    Unavailable,
    ArbitratorUnavailable,
    Display,
    Independence,
    Auth,
    Thinking,
    List,
    Fallback,
    /// Set through `/advisor model`, which also pins the sign-in.
    Target,
    /// Set through `/advisor arbitrator model`, which checks read-only safety and pins the sign-in.
    ArbitratorTarget,
}

fn setting_kinds() -> Vec<(String, Kind)> {
    let mut kinds = vec![
        ("enabled".to_owned(), Kind::Bool),
        ("provider".to_owned(), Kind::Target),
        ("model".to_owned(), Kind::Target),
        ("auth".to_owned(), Kind::Auth),
        ("thinking".to_owned(), Kind::Thinking),
        ("policy".to_owned(), Kind::Policy),
        ("independentReview".to_owned(), Kind::Independence),
        ("requireApproval".to_owned(), Kind::Bool),
        ("protectedPaths".to_owned(), Kind::List),
        ("nonInteractive".to_owned(), Kind::Bool),
        ("onUnavailable".to_owned(), Kind::Unavailable),
        ("fallback".to_owned(), Kind::Fallback),
        ("retryOnTimeout".to_owned(), Kind::Bool),
        ("allowArbitratorAsSubstitute".to_owned(), Kind::Bool),
        ("display".to_owned(), Kind::Display),
    ];
    for (key, _, min, max, _) in LIMITS {
        kinds.push(((*key).to_owned(), Kind::Number(*min, *max)));
    }
    for (key, ..) in TRIGGERS {
        kinds.push((format!("triggers.{key}"), Kind::Bool));
    }
    for (key, _, min, max) in THRESHOLDS {
        kinds.push((format!("thresholds.{key}"), Kind::Number(*min, *max)));
    }
    kinds.extend([
        ("arbitrator.enabled".to_owned(), Kind::Bool),
        ("arbitrator.provider".to_owned(), Kind::ArbitratorTarget),
        ("arbitrator.model".to_owned(), Kind::ArbitratorTarget),
        ("arbitrator.auth".to_owned(), Kind::Auth),
        ("arbitrator.thinking".to_owned(), Kind::Thinking),
        (
            "arbitrator.onUnavailable".to_owned(),
            Kind::ArbitratorUnavailable,
        ),
    ]);
    for (key, _, min, max, _) in ARBITRATOR_LIMITS {
        kinds.push((format!("arbitrator.{key}"), Kind::Number(*min, *max)));
    }
    kinds
}

/// Finds a setting whatever the spelling: `maxPerTask`, `max-per-task`,
/// `max_per_task`.
fn canonical_key(key: &str) -> Option<(String, Kind)> {
    let fold = |text: &str| {
        text.chars()
            .filter(|character| !matches!(character, '-' | '_'))
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let wanted = fold(key.trim());
    setting_kinds()
        .into_iter()
        .find(|(candidate, _)| fold(candidate) == wanted)
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" | "enabled" => Some(true),
        "off" | "false" | "no" | "0" | "disabled" => Some(false),
        _ => None,
    }
}

/// Reads `/advisor set <key> <value>` into the key and JSON value to save,
/// refusing what the settings would silently ignore.
fn parse_setting(catalog: &Catalog, key: &str, value: &str) -> Result<(String, Value), String> {
    let Some((key, kind)) = canonical_key(key) else {
        return Err(format!(
            "{key:?} is not an advisor setting. /advisor settings lists them."
        ));
    };
    let parsed = match kind {
        Kind::Bool => parse_bool(value)
            .map(Value::Bool)
            .ok_or_else(|| format!("{key} is on or off, not {value:?}."))?,
        Kind::Number(min, max) => match value.replace(['_', ','], "").parse::<u32>() {
            Ok(number) if (min..=max).contains(&number) => json!(number),
            _ => {
                return Err(format!(
                    "{key} takes a whole number from {min} to {max}, not {value:?}."
                ));
            }
        },
        Kind::Policy => Policy::parse(value)
            .map(|policy| json!(policy.as_str()))
            .ok_or_else(|| {
                format!("{key} is one of disabled, on-demand, balanced, strict, custom.")
            })?,
        Kind::Unavailable => Unavailable::parse(value)
            .map(|choice| json!(choice.as_str()))
            .ok_or_else(|| format!("{key} is one of continue, pause, fallback."))?,
        Kind::ArbitratorUnavailable => ArbitratorUnavailable::parse(value)
            .map(|choice| json!(choice.as_str()))
            .ok_or_else(|| format!("{key} is pause or escalate."))?,
        Kind::Display => Display::parse(value)
            .map(|display| json!(display.as_str()))
            .ok_or_else(|| format!("{key} is summary or full."))?,
        Kind::Independence => Independence::parse(value)
            .map(|choice| json!(choice.as_str()))
            .ok_or_else(|| format!("{key} is one of significant, always, off."))?,
        Kind::Auth => AuthMechanism::parse(value)
            .filter(|mechanism| *mechanism != AuthMechanism::Override)
            .map(|mechanism| json!(mechanism.as_str()))
            .ok_or_else(|| {
                format!("{key} is one of oauth-login, stored-key, environment, gateway, ambient.")
            })?,
        Kind::Thinking => {
            let level = value.to_ascii_lowercase();
            if ![
                llm::THINKING_OFF,
                llm::THINKING_MINIMAL,
                llm::THINKING_LOW,
                llm::THINKING_MEDIUM,
                llm::THINKING_HIGH,
                llm::THINKING_XHIGH,
                llm::THINKING_MAX,
            ]
            .contains(&level.as_str())
            {
                return Err(format!(
                    "{key} is one of off, minimal, low, medium, high, xhigh, max."
                ));
            }
            json!(level)
        }
        Kind::List => json!(split_list(value)),
        Kind::Fallback => {
            if matches!(value.to_ascii_lowercase().as_str(), "none" | "off" | "") {
                Value::Null
            } else {
                let (provider, model) = resolve_reference(catalog, value)?;
                let edits = target_edits(catalog, &provider, &model, advisor::DEFAULT_THINKING)?;
                let mut fallback = serde_json::Map::new();
                for edit in edits {
                    if let Edit::Set(field, value) = edit {
                        fallback.insert(field, value);
                    }
                }
                Value::Object(fallback)
            }
        }
        Kind::Target => {
            return Err(format!(
                "Choose the advisor with /advisor model <provider/model>: it sets {key} together with the sign-in the advisor is pinned to."
            ));
        }
        Kind::ArbitratorTarget => {
            return Err(format!(
                "Choose the arbitrator with /advisor arbitrator model <provider/model>: it checks read-only safety and sets {key} together with the sign-in it is pinned to."
            ));
        }
    };
    Ok((key, parsed))
}

fn display_value(value: &Value) -> String {
    match value {
        Value::Null => "none".to_owned(),
        Value::Bool(on) => on_off(*on).to_lowercase(),
        Value::String(text) if text.is_empty() => "(empty)".to_owned(),
        Value::String(text) => text.clone(),
        Value::Array(items) if items.is_empty() => "none".to_owned(),
        Value::Array(items) => items
            .iter()
            .map(display_value)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(object) => match (object.get("provider"), object.get("model")) {
            (Some(Value::String(provider)), Some(Value::String(model))) => {
                format!("{provider}/{model}")
            }
            _ => value.to_string(),
        },
        other => other.to_string(),
    }
}

/// Every setting with its key, value and where the value comes from.
pub fn settings_report(session: &PreparedSession) -> String {
    let overview = session.advisor.overview();
    let settings = &overview.settings;
    let stored = serde_json::to_value(settings).unwrap_or(Value::Null);
    let mut report = String::from("Advisor settings (/advisor set <key> <value>):");
    for (key, kind) in setting_kinds() {
        let value = match key.split_once('.') {
            Some((parent, child)) => stored.get(parent).and_then(|parent| parent.get(child)),
            None => stored.get(&key),
        }
        .cloned()
        .unwrap_or(Value::Null);
        let origin = match session.advisor.with_store(|store| store.origin(&key)) {
            Some(Scope::Project) => "project",
            Some(Scope::Global) => "global",
            None => "default",
        };
        let note = match kind {
            Kind::Target => "  (set with /advisor model)",
            Kind::ArbitratorTarget => "  (set with /advisor arbitrator model)",
            _ => "",
        };
        report.push_str(&format!(
            "\n  {key:<34} {:<30} [{origin}]{note}",
            display_value(&value)
        ));
    }
    if settings.policy != Policy::Custom {
        report.push_str(&format!(
            "\nThe {} policy sets the triggers and thresholds itself; the values above apply under the custom policy.",
            settings.policy.title()
        ));
    }
    report
}

// ---------------------------------------------------------------------------
// Reports

fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// Token counts as the provider reported them, or a plain statement that it
/// reported none. Nothing is estimated and no price is derived.
fn tokens_text(input: u64, output: u64) -> String {
    if input == 0 && output == 0 {
        "token usage not reported by the provider".to_owned()
    } else {
        format!("{} in / {} out tokens", grouped(input), grouped(output))
    }
}

fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// `/advisor status`.
pub fn status_report(overview: &Overview) -> String {
    let settings = &overview.settings;
    let mut lines = Vec::new();
    if !settings.enabled {
        lines.push(format!(
            "Advisor: off{}",
            match overview.session_use {
                AdvisorUse::Off => " (this session was started without it)",
                AdvisorUse::NonInteractive =>
                    " (unattended runs use it only when \"Use in goshcoder run\" is on)",
                _ => "",
            }
        ));
        if settings.target().is_configured() {
            lines.push(format!(
                "  Advisor model   {} (not in use)",
                settings.target().reference()
            ));
        }
        lines.push("  Turn it on with /advisor on, or open /advisor.".to_owned());
        return lines.join("\n");
    }
    lines.push(format!(
        "Advisor: on · policy {}{}",
        settings.policy.title(),
        if overview.session_use == AdvisorUse::On {
            " (forced on by -advisor)"
        } else {
            ""
        }
    ));
    lines.push(format!(
        "  Primary model   {}",
        if overview.primary_model.is_empty() {
            "none selected"
        } else {
            overview.primary_model.as_str()
        }
    ));
    match overview.target.as_ref() {
        None => lines.push("  Advisor model   none chosen: /advisor model".to_owned()),
        Some(status) => {
            lines.push(format!(
                "  Advisor model   {} · reasoning {}",
                status.reference, settings.thinking
            ));
            match (&status.billing, &status.problem) {
                (_, Some(problem)) => lines.push(format!(
                    "  Sign-in         unavailable ({}): {}",
                    problem.kind.as_str(),
                    problem.message
                )),
                (Some(billing), None) => lines.push(format!(
                    "  Sign-in         {}{}",
                    billing.label,
                    if settings.auth.is_some() {
                        " · pinned"
                    } else {
                        ""
                    }
                )),
                (None, None) => {}
            }
        }
    }
    let snapshot = &overview.snapshot;
    let now = if let Some(active) = overview.active.as_ref() {
        match active.kind {
            ActiveKind::Consultation => format!(
                "consulting {} ({}, {})",
                active.target,
                active.category.title(),
                duration_text(active.elapsed)
            ),
            ActiveKind::Arbitration => format!(
                "arbitrating {} ({})",
                active.target,
                duration_text(active.elapsed)
            ),
        }
    } else if snapshot.standoff {
        format!(
            "stopped for your decision: the two models have not agreed after {}",
            plural(
                u64::from(snapshot.rounds),
                "round of revision",
                "rounds of revision"
            )
        )
    } else if let Some(reason) = snapshot.paused.as_ref() {
        format!("paused for your decision: {reason}")
    } else if let Some(objection) = snapshot.objection.as_ref() {
        open_advice_line(objection, settings.rules().triggers.response)
    } else if !snapshot.waiting.is_empty() {
        format!(
            "waiting on the advisor: {}",
            snapshot
                .waiting
                .iter()
                .map(|(gate, reason)| format!("{} ({reason})", gate.title().to_lowercase()))
                .collect::<Vec<_>>()
                .join("; ")
        )
    } else {
        snapshot.phase.label().to_owned()
    };
    lines.push(format!("  Now             {now}"));
    lines.push(format!(
        "  This task       {} · {} of {} consultations used{}{}",
        plural(u64::from(snapshot.changes), "file change", "file changes"),
        snapshot.task_requests,
        snapshot.limits.per_task,
        if snapshot.rounds > 0 {
            format!(
                " · revision round {} of {}",
                snapshot.rounds, snapshot.limits.revision_rounds
            )
        } else {
            String::new()
        },
        if snapshot.final_review_due {
            " · final review due"
        } else {
            ""
        }
    ));
    if let Some(review) = snapshot.review {
        lines.push(format!(
            "  Review          #{} {} · {}",
            review.consultation,
            if review.passed {
                "passed"
            } else {
                "asked for changes"
            },
            if review.current {
                "the files are as it reviewed them"
            } else {
                "stale: the files changed after it"
            }
        ));
    }
    if snapshot.checks_stale {
        lines.push(
            "  Checks          stale: the last test or build ran before the latest change"
                .to_owned(),
        );
    }
    let totals = &overview.totals;
    let mut session = format!(
        "  This session    {}",
        plural(
            u64::from(totals.consultations),
            "consultation",
            "consultations"
        )
    );
    if totals.failures > 0 {
        session.push_str(&format!(" · {} failed", totals.failures));
    }
    if totals.consultations > 0 {
        session.push_str(&format!(
            " · {} · {}",
            tokens_text(totals.input_tokens, totals.output_tokens),
            duration_text(Duration::from_millis(totals.duration_ms))
        ));
    }
    if snapshot.overrides > 0 {
        session.push_str(&format!(
            " · {}",
            plural(u64::from(snapshot.overrides), "override", "overrides")
        ));
    }
    lines.push(session);
    if let Some(record) = overview.last.as_ref() {
        lines.push(format!(
            "  Last advice     #{} {} → {}{}",
            record.id,
            record.category_title(),
            record.status,
            if record.summary.is_empty() {
                String::new()
            } else {
                format!(": {}", first_line(&record.summary, 120))
            }
        ));
    }
    if let Some(response) = overview.last_response.as_ref() {
        lines.push(format!(
            "  Last answer     #{} {} by the primary model: {}",
            response.consultation,
            response.stance_title(),
            first_line(&response.explanation, 120)
        ));
    }
    if let Some(failure) = overview.last_failure.as_ref() {
        lines.push(format!(
            "  Last failure    {}: {}",
            failure.failure,
            first_line(&failure.message, 160)
        ));
    }
    let arb = &settings.arbitrator;
    if arb.enabled || arb.target().is_configured() || overview.arbitration_totals.arbitrations > 0 {
        let state = if arb.is_active() {
            format!(
                "on (standby) · {} · {}/{} task · {}/{} session",
                arb.target().reference(),
                snapshot.arbitrations_task,
                snapshot.arbitration_limits.per_task,
                snapshot.arbitrations_session,
                snapshot.arbitration_limits.per_session,
            )
        } else if arb.enabled {
            "on, no model chosen (/advisor arbitrator model)".to_owned()
        } else if arb.target().is_configured() {
            format!("off · {} (configured)", arb.target().reference())
        } else {
            "off".to_owned()
        };
        lines.push(format!("  Arbitrator      {state}"));
        if let Some(status) = overview.arbitrator_target.as_ref()
            && let Some(problem) = status.problem.as_ref()
        {
            lines.push(format!(
                "  Arbitrator err  unavailable ({}): {}",
                problem.kind.as_str(),
                problem.message
            ));
        }
        if let Some(record) = overview.last_arbitration.as_ref() {
            lines.push(format!(
                "  Last verdict    #{} {} ({}){}",
                record.id,
                record.outcome().title(),
                record.target,
                if record.summary.is_empty() {
                    String::new()
                } else {
                    format!(": {}", first_line(&record.summary, 120))
                }
            ));
        }
        if let Some(failure) = overview.last_arbitration_failure.as_ref() {
            lines.push(format!(
                "  Arb failure     {}: {}",
                failure.failure,
                first_line(&failure.message, 160)
            ));
        }
    }
    if let Some(brief) = overview.standoff.as_ref() {
        lines.push(String::new());
        lines.push(brief.clone());
    }
    if overview.project_overrides {
        lines.push("  Settings        global defaults, with this project's overrides".to_owned());
    } else if overview.project_file_ignored {
        lines.push(
            "  Settings        global defaults (this project's advisor.json is ignored until /trust)"
                .to_owned(),
        );
    }
    for warning in &overview.warnings {
        lines.push(format!("  Warning         {warning}"));
    }
    lines.join("\n")
}

/// `/advisor arbitrator status`.
pub fn arbitrator_status_report(overview: &Overview) -> String {
    let arb = &overview.settings.arbitrator;
    let snapshot = &overview.snapshot;
    let mut lines = Vec::new();
    lines.push(format!(
        "Arbitrator: {}",
        if arb.is_active() {
            "on (standby)"
        } else if arb.enabled {
            "on (no model chosen)"
        } else {
            "off"
        }
    ));
    match overview.arbitrator_target.as_ref() {
        None => lines.push("  Model           none chosen: /advisor arbitrator model".to_owned()),
        Some(status) => {
            let effort = if arb.thinking.trim().is_empty() {
                "default"
            } else {
                arb.thinking.as_str()
            };
            lines.push(format!(
                "  Model           {} · reasoning {effort}",
                status.reference
            ));
            match (&status.billing, &status.problem) {
                (_, Some(problem)) => lines.push(format!(
                    "  Sign-in/safety  unavailable ({}): {}",
                    problem.kind.as_str(),
                    problem.message
                )),
                (Some(billing), None) => lines.push(format!(
                    "  Sign-in         {}{}",
                    billing.label,
                    if arb.auth.is_some() { " · pinned" } else { "" }
                )),
                (None, None) => {}
            }
        }
    }
    lines.push(format!(
        "  Budgets         {}/{} this task · {}/{} this session · {} attempt(s)/dispute · {}s timeout",
        snapshot.arbitrations_task,
        arb.max_per_task,
        snapshot.arbitrations_session,
        arb.max_per_session,
        arb.max_attempts_per_dispute,
        arb.timeout_seconds,
    ));
    lines.push(format!("  On unavailable  {}", arb.on_unavailable.title()));
    let totals = &overview.arbitration_totals;
    if totals.arbitrations > 0 || totals.failures > 0 {
        let mut usage = format!(
            "  This session    {}",
            plural(
                u64::from(totals.arbitrations),
                "arbitration",
                "arbitrations"
            )
        );
        if totals.failures > 0 {
            usage.push_str(&format!(" · {} failed", totals.failures));
        }
        if totals.arbitrations > 0 {
            usage.push_str(&format!(
                " · {} · {}",
                tokens_text(totals.input_tokens, totals.output_tokens),
                duration_text(Duration::from_millis(totals.duration_ms))
            ));
        }
        lines.push(usage);
    }
    if let Some(record) = overview.last_arbitration.as_ref() {
        lines.push(format!(
            "  Last verdict    #{} {} → {}: {}",
            record.id,
            record.outcome().title(),
            record.effect,
            first_line(&record.summary, 140)
        ));
    }
    if let Some(failure) = overview.last_arbitration_failure.as_ref() {
        lines.push(format!(
            "  Last failure    {}: {}",
            failure.failure,
            first_line(&failure.message, 160)
        ));
    }
    lines.join("\n")
}

/// An unanswered recommendation, in a line.
fn open_advice_line(objection: &Objection, enforced: bool) -> String {
    let held = if enforced {
        "; file changes are held"
    } else {
        ""
    };
    match objection.status {
        Status::Escalate => format!(
            "#{} asks for your decision{held}: {}",
            objection.consultation,
            first_line(&objection.summary, 120)
        ),
        _ if objection.adopted => format!(
            "#{} `revise` adopted; the corrected plan is owed to the advisor{held}",
            objection.consultation
        ),
        _ => format!(
            "#{} `revise` not yet answered by the primary model{held}: {}",
            objection.consultation,
            first_line(&objection.summary, 120)
        ),
    }
}

fn first_line(text: &str, limit: usize) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let line = line.trim();
    if line.chars().count() > limit {
        format!("{}…", line.chars().take(limit).collect::<String>())
    } else {
        line.to_owned()
    }
}

fn record_heading(record: &Record) -> String {
    format!(
        "#{} {} → {} · {} · {} · {}{}",
        record.id,
        record.category_title(),
        record.status,
        record.target,
        duration_text(Duration::from_millis(record.duration_ms)),
        tokens_text(record.input_tokens, record.output_tokens),
        match (record.origin, record.requests) {
            (Origin::User, _) => " · asked by you",
            (_, 2) => " · independent assessment first",
            _ => "",
        }
    )
}

fn answer_line(response: &ResponseRecord) -> String {
    format!(
        "The primary model {} this{}: {}",
        response.stance_title(),
        if response.settled {
            ""
        } else {
            " (the corrected plan goes back to the advisor)"
        },
        response.explanation.trim()
    )
}

/// `/advisor history`: the session's consultations, newest last.
pub fn history_report(history: &[Record], responses: &[ResponseRecord], all: bool) -> String {
    if history.is_empty() {
        return "No consultations in this session yet.".to_owned();
    }
    const SHOWN: usize = 15;
    let skipped = if all {
        0
    } else {
        history.len().saturating_sub(SHOWN)
    };
    let mut report = format!(
        "{} in this session{}:",
        plural(history.len() as u64, "consultation", "consultations"),
        if skipped > 0 {
            format!(" (the last {SHOWN}; /advisor history all for every one)")
        } else {
            String::new()
        }
    );
    for record in &history[skipped..] {
        report.push_str(&format!("\n{}", record_heading(record)));
        let summary = first_line(&record.summary, 200);
        if !summary.is_empty() {
            report.push_str(&format!("\n    {summary}"));
        }
        for response in responses
            .iter()
            .filter(|response| response.consultation == record.id)
        {
            report.push_str(&format!(
                "\n    {}",
                first_line(&answer_line(response), 200)
            ));
        }
    }
    report.push_str("\n/advisor history <number> shows one in full.");
    report
}

/// One consultation in full.
pub fn record_report(record: &Record, responses: &[ResponseRecord]) -> String {
    let mut report = record_heading(record);
    report.push_str(&format!("\nBilled through: {}", record.billing));
    if record.requests > 1 {
        report.push_str(&format!(
            "\nRequests: {} (its own assessment of the evidence first, then the proposal)",
            record.requests
        ));
    }
    if !record.reason.is_empty() {
        report.push_str(&format!("\nReason: {}", record.reason));
    }
    if !record.objective.is_empty() {
        report.push_str(&format!(
            "\nObjective: {}",
            first_line(&record.objective, 300)
        ));
    }
    for question in &record.questions {
        report.push_str(&format!("\nQuestion: {question}"));
    }
    report.push_str(&format!(
        "\nContext sent: about {} tokens{}",
        grouped(record.prompt_tokens),
        if record.shortened.is_empty() {
            String::new()
        } else {
            format!(" (shortened to fit: {})", record.shortened.join(", "))
        }
    ));
    let retries = record.attempts.saturating_sub(record.requests.max(1));
    if retries > 0 {
        report.push_str(&format!("\nRetries: {retries}"));
    }
    if !record.fallback.is_empty() {
        report.push_str(&format!(
            "\nAnswered by the fallback advisor: {}",
            record.fallback
        ));
    }
    if !record.cleared.is_empty() {
        report.push_str(&format!(
            "\nSatisfied: {}",
            record.cleared.join(", ").replace('_', " ")
        ));
    }
    if record.truncated {
        report.push_str("\nThe response was cut off at the response budget.");
    }
    if !record.workspace.is_empty() {
        report.push_str(&format!("\nGiven on: {}", record.workspace));
    }
    if !record.proposal.is_empty() {
        report.push_str(&format!(
            "\n\nWhat the primary model proposed\n{}",
            record.proposal.trim()
        ));
    }
    if record.independent.is_empty() {
        report.push_str(&format!("\n\n{}", record.advice.trim()));
    } else {
        report.push_str(&format!(
            "\n\nThe advisor's independent assessment (written before it was shown the proposal)\n{}\n\nIts evaluation of the proposal\n{}",
            record.independent.trim(),
            record.advice.trim()
        ));
    }
    for response in responses
        .iter()
        .filter(|response| response.consultation == record.id)
    {
        report.push_str(&format!("\n\n{}", answer_line(response)));
    }
    report
}

/// The outcome of the user's own consultation, as text.
pub fn consulted_report(consulted: &Consulted) -> String {
    let mut report = record_report(&consulted.record, &[]);
    if consulted.duplicate {
        report.push_str("\n\n(The same question was already answered in this task; this is that answer, and no new request was made.)");
    }
    report.push_str(
        "\n\nThe primary model sees this advice in its advisory record from its next turn.",
    );
    report
}

pub fn refused_report(refused: &Refused) -> String {
    format!(
        "Advisor unavailable ({}): {}",
        refused.failure.kind.as_str(),
        refused.failure.message
    )
}

/// `/advisor test`'s result.
pub fn test_report(result: &Result<TestReport, Failure>) -> Result<String, String> {
    match result {
        Ok(report) => Ok(format!(
            "Advisor connection works: {}.\nIt replied {:?}; {}.",
            test_summary(report),
            report.reply,
            tokens_text(report.usage.input, report.usage.output)
        )),
        Err(failure) => Err(format!(
            "Advisor connection failed ({}): {}",
            failure.kind.as_str(),
            failure.message
        )),
    }
}

/// `/advisor test arbitrator` / `/advisor arbitrator test`'s result.
pub fn test_arbitrator_report(result: &Result<TestReport, Failure>) -> Result<String, String> {
    match result {
        Ok(report) => Ok(format!(
            "Arbitrator connection works: {}.\nIt replied {:?}; {}.",
            test_summary(report),
            report.reply,
            tokens_text(report.usage.input, report.usage.output)
        )),
        Err(failure) => Err(format!(
            "Arbitrator connection failed ({}): {}",
            failure.kind.as_str(),
            failure.message
        )),
    }
}

/// `/advisor arbitrator history`: the session's arbitrations, newest last.
pub fn arbitrations_report(arbitrations: &[ArbitrationRecord], all: bool) -> String {
    if arbitrations.is_empty() {
        return "No arbitrations in this session yet.".to_owned();
    }
    const SHOWN: usize = 15;
    let skipped = if all {
        0
    } else {
        arbitrations.len().saturating_sub(SHOWN)
    };
    let mut report = format!(
        "{} in this session{}:",
        plural(arbitrations.len() as u64, "arbitration", "arbitrations"),
        if skipped > 0 {
            format!(" (the last {SHOWN}; /advisor arbitrator history all for every one)")
        } else {
            String::new()
        }
    );
    for record in &arbitrations[skipped..] {
        report.push_str(&format!(
            "\n#{} {} → {} · {} · {} · {}",
            record.id,
            record.outcome().title(),
            record.effect,
            record.target,
            duration_text(Duration::from_millis(record.duration_ms)),
            tokens_text(record.input_tokens, record.output_tokens),
        ));
        let summary = first_line(&record.summary, 200);
        if !summary.is_empty() {
            report.push_str(&format!("\n    {summary}"));
        }
    }
    report.push_str("\n/advisor arbitrator history <number> shows one in full.");
    report
}

/// One arbitration record in full.
pub fn arbitration_report(record: &ArbitrationRecord) -> String {
    let mut report = format!(
        "Arbitration #{} · {} ({}) → {} · {} · {} · {}",
        record.id,
        record.outcome().title(),
        record.dispute_kind,
        record.effect,
        record.target,
        duration_text(Duration::from_millis(record.duration_ms)),
        tokens_text(record.input_tokens, record.output_tokens),
    );
    report.push_str(&format!("\nBilled through: {}", record.billing));
    report.push_str(&format!(
        "\nValid verdict: {} · May continue: {} · Needs human authorization: {}",
        record.valid, record.may_continue, record.needs_human_authorization
    ));
    if !record.summary.is_empty() {
        report.push_str(&format!("\n\nSummary\n{}", record.summary.trim()));
    }
    if !record.reasoning.is_empty() {
        report.push_str(&format!("\n\nReasoning\n{}", record.reasoning.trim()));
    }
    if !record.evidence.is_empty() {
        report.push_str(&format!("\n\nEvidence\n{}", record.evidence.trim()));
    }
    if !record.risks.is_empty() {
        report.push_str("\n\nOutstanding risks");
        for risk in &record.risks {
            report.push_str(&format!("\n- {risk}"));
        }
    }
    if !record.corrective_actions.is_empty() {
        report.push_str("\n\nRequired corrective actions");
        for action in &record.corrective_actions {
            report.push_str(&format!("\n- {action}"));
        }
    }
    if !record.required_verification.is_empty() {
        report.push_str("\n\nRequired verification");
        for check in &record.required_verification {
            report.push_str(&format!("\n- {check}"));
        }
    }
    if !record.independent.is_empty() {
        report.push_str(&format!(
            "\n\nIndependent assessment (before seeing model positions)\n{}",
            record.independent.trim()
        ));
    }
    report
}

// ---------------------------------------------------------------------------
// The sidebar and the transcript

/// Formats one officially reported allowance or rate-limit window without
/// fabricating missing percentages or reset times. Computes live countdowns
/// from `resets_at_ms` relative to `now_ms` so reset timers never freeze.
fn format_allowance_window(
    window: &agents::AllowanceWindow,
    kind: agents::AllowanceKind,
    prefix: Option<&str>,
    include_label: bool,
    stale_age: Option<&str>,
    now_ms: i64,
) -> String {
    let mut parts = Vec::new();
    let head = if include_label && !window.label.is_empty() {
        format!("{}:", window.label)
    } else if let Some(prefix) = prefix {
        format!("{prefix}:")
    } else {
        String::new()
    };
    let reset_passed = window.reset_has_passed(now_ms);
    let metric = if window.rate_limited {
        let is_sub_exhausted = kind == agents::AllowanceKind::Reported
            && window.remaining_percent.is_some_and(|r| r <= 0.5);
        if reset_passed {
            "previous limit window elapsed (unverified)".to_owned()
        } else if is_sub_exhausted {
            "subscription allowance exhausted".to_owned()
        } else {
            match window.remaining_percent {
                Some(rem) if rem > 0.5 => format!("rate limited ({rem:.0}% left)"),
                _ => "rate limited (throttled)".to_owned(),
            }
        }
    } else if let Some(rem) = window.remaining_percent {
        format!("{rem:.0}% left")
    } else if let Some(used) = window.used_percent {
        format!("{used:.0}% used")
    } else {
        "active".to_owned()
    };
    if head.is_empty() {
        parts.push(metric);
    } else {
        parts.push(format!("{head} {metric}"));
    }
    if !reset_passed && let Some(reset) = window.resets_display(now_ms) {
        if window.rate_limited || window.remaining_percent.is_none() {
            parts.push(format!("resets {reset}"));
        } else {
            parts.push(reset);
        }
    }
    if let Some(age) = stale_age {
        parts.push(format!("stale {age}"));
    }
    parts.join(" · ")
}

fn format_stale_age(snapshot: &agents::AllowanceSnapshot, now_ms: i64) -> Option<String> {
    if !snapshot.is_stale(now_ms) {
        return None;
    }
    match snapshot.age_ms(now_ms) {
        Some(ms) if ms >= 60_000 => Some(crate::activity::format_age_ms(ms)),
        _ => Some("cached".to_owned()),
    }
}

/// Renders compact sidebar lines for an officially reported allowance or
/// rate-limit snapshot. Never conflates context occupancy or session tokens
/// with subscription allowance, and never fabricates missing metrics.
pub fn allowance_lines(
    snapshot: Option<&agents::AllowanceSnapshot>,
    show_unavailable: bool,
    now_ms: i64,
) -> Vec<SidebarLine> {
    let Some(snapshot) = snapshot else {
        return if show_unavailable {
            vec![SidebarLine::meta("allowance: unavailable")]
        } else {
            Vec::new()
        };
    };
    if snapshot.kind == agents::AllowanceKind::Unavailable || snapshot.windows.is_empty() {
        return if show_unavailable {
            vec![SidebarLine::meta("allowance: unavailable")]
        } else {
            Vec::new()
        };
    }
    let stale_age = format_stale_age(snapshot, now_ms);
    let prefix = match snapshot.kind {
        agents::AllowanceKind::Reported => "allowance",
        agents::AllowanceKind::RateLimits => "rate limit",
        agents::AllowanceKind::Unavailable => "allowance",
    };
    let mut lines = Vec::new();
    if snapshot.windows.len() == 1 {
        let w = &snapshot.windows[0];
        let text = format_allowance_window(
            w,
            snapshot.kind,
            Some(prefix),
            false,
            stale_age.as_deref(),
            now_ms,
        );
        if w.rate_limited && !w.reset_has_passed(now_ms) && stale_age.is_none() {
            lines.push(SidebarLine {
                kind: SidebarKind::Active,
                value: text,
            });
        } else {
            lines.push(SidebarLine::meta(text));
        }
    } else {
        let shown = snapshot.windows.len().min(3);
        for (idx, w) in snapshot.windows.iter().take(shown).enumerate() {
            let mark_stale = (idx + 1 == shown).then_some(stale_age.as_deref()).flatten();
            let text =
                format_allowance_window(w, snapshot.kind, Some(prefix), true, mark_stale, now_ms);
            if w.rate_limited && !w.reset_has_passed(now_ms) && stale_age.is_none() {
                lines.push(SidebarLine {
                    kind: SidebarKind::Active,
                    value: text,
                });
            } else {
                lines.push(SidebarLine::meta(text));
            }
        }
    }
    lines
}

/// Concise single-line allowance summary for `/status` and `/advisor status`.
pub fn format_allowance_summary(
    snapshot: Option<&agents::AllowanceSnapshot>,
    now_ms: i64,
) -> String {
    let Some(snapshot) = snapshot else {
        return "unavailable".to_owned();
    };
    if snapshot.kind == agents::AllowanceKind::Unavailable || snapshot.windows.is_empty() {
        return snapshot
            .note
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "unavailable".to_owned());
    }
    let stale_age = format_stale_age(snapshot, now_ms);
    let kind_tag = match snapshot.kind {
        agents::AllowanceKind::Reported => "reported subscription allowance",
        agents::AllowanceKind::RateLimits => "HTTP rate limits",
        agents::AllowanceKind::Unavailable => "unavailable",
    };
    let windows = snapshot
        .windows
        .iter()
        .map(|w| format_allowance_window(w, snapshot.kind, None, !w.label.is_empty(), None, now_ms))
        .collect::<Vec<_>>()
        .join("; ");
    let mut out = format!("{windows} ({kind_tag}");
    if let Some(plan) = snapshot.plan_label.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!(", {plan}"));
    }
    if let Some(age) = stale_age {
        out.push_str(&format!(
            ", stale {age} — cached report, may not reflect current limit"
        ));
    } else if let Some(age_ms) = snapshot.age_ms(now_ms)
        && age_ms >= 5_000
    {
        out.push_str(&format!(
            ", updated {}",
            crate::activity::format_age_ms(age_ms)
        ));
    }
    out.push(')');
    out
}

/// The sidebar's "Advisor" section; empty while the advisor is off.
#[cfg(test)]
pub fn sidebar(overview: &Overview) -> Vec<SidebarLine> {
    sidebar_with_allowance(overview, None, 0)
}

/// The sidebar's "Advisor" section with optional official allowance/rate-limit info.
pub fn sidebar_with_allowance(
    overview: &Overview,
    allowance: Option<&agents::AllowanceSnapshot>,
    now_ms: i64,
) -> Vec<SidebarLine> {
    let settings = &overview.settings;
    if !settings.enabled {
        return Vec::new();
    }
    let active = |value: String| SidebarLine {
        kind: SidebarKind::Active,
        value,
    };
    let mut lines = vec![SidebarLine::section("Advisor")];
    match overview.target.as_ref() {
        None => lines.push(SidebarLine::meta("no model chosen · /advisor")),
        Some(status) => {
            lines.push(SidebarLine::accent(status.reference.clone()));
            let paid_by = match (&status.billing, &status.problem) {
                (_, Some(problem)) => format!("× {}", problem.kind.as_str()),
                (Some(billing), None) => billing.kind.short().to_owned(),
                (None, None) => "sign-in unknown".to_owned(),
            };
            lines.push(SidebarLine::meta(format!(
                "{paid_by} · {}",
                settings.policy.title().to_lowercase()
            )));
        }
    }
    let snapshot = &overview.snapshot;
    if let Some(consulting) = overview.active.as_ref() {
        match consulting.kind {
            ActiveKind::Consultation => {
                lines.push(active(format!(
                    "consulting · {} · {}",
                    consulting.category.title(),
                    duration_text(consulting.elapsed)
                )));
                let reason = first_line(&consulting.reason, 60);
                if !reason.is_empty() {
                    lines.push(SidebarLine::meta(reason));
                }
            }
            ActiveKind::Arbitration => {
                lines.push(active(format!(
                    "arbitrating · {}",
                    duration_text(consulting.elapsed)
                )));
            }
        }
    } else if snapshot.standoff {
        lines.push(active("models disagree · your decision".to_owned()));
    } else if snapshot.paused.is_some() {
        lines.push(active("paused · needs your decision".to_owned()));
    } else if let Some(objection) = snapshot.objection.as_ref() {
        lines.push(active(match objection.status {
            Status::Escalate => format!("#{} asks for your decision", objection.consultation),
            _ if objection.adopted => format!("#{} revise · plan owed", objection.consultation),
            _ => format!("#{} revise · unanswered", objection.consultation),
        }));
    } else if let Some((gate, _)) = snapshot.waiting.first() {
        lines.push(active(format!(
            "waiting: {}{}",
            gate.title().to_lowercase(),
            if snapshot.waiting.len() > 1 {
                format!(" +{}", snapshot.waiting.len() - 1)
            } else {
                String::new()
            }
        )));
    }
    let totals = &overview.totals;
    if totals.consultations > 0 || totals.failures > 0 {
        let mut counts = vec![format!(
            "{} · {}/{} this task",
            plural(u64::from(totals.consultations), "consult", "consults"),
            snapshot.task_requests,
            snapshot.limits.per_task
        )];
        if totals.failures > 0 {
            counts.push(format!("{} failed", totals.failures));
        }
        lines.push(SidebarLine::meta(counts.join(" · ")));
        if totals.input_tokens + totals.output_tokens > 0 {
            lines.push(SidebarLine::meta(format!(
                "{} in · {} out · {}",
                short_tokens(totals.input_tokens),
                short_tokens(totals.output_tokens),
                duration_text(Duration::from_millis(totals.duration_ms))
            )));
        } else if totals.duration_ms > 0 {
            lines.push(SidebarLine::meta(format!(
                "advisory time: {}",
                duration_text(Duration::from_millis(totals.duration_ms))
            )));
        }
    }
    let show_unavailable = overview.target.as_ref().is_some_and(|status| {
        matches!(
            status.billing.as_ref().map(|b| b.kind),
            Some(advisor::BillingKind::Subscription | advisor::BillingKind::AgentSignIn)
        )
    });
    if allowance.is_some() {
        lines.extend(allowance_lines(allowance, show_unavailable, now_ms));
    }
    if let Some(record) = overview.last.as_ref() {
        lines.push(SidebarLine::meta(format!(
            "last: #{} {} → {}",
            record.id,
            record.category_title(),
            record.status
        )));
    }
    if let Some(review) = snapshot.review.filter(|review| !review.current) {
        lines.push(SidebarLine::meta(format!(
            "review #{} stale · files changed",
            review.consultation
        )));
    }
    if snapshot.checks_stale {
        lines.push(SidebarLine::meta("checks stale · rerun"));
    }
    if let Some(failure) = overview.last_failure.as_ref() {
        lines.push(SidebarLine::meta(format!("× {}", failure.failure)));
    }
    lines
}

/// The sidebar's compact "Arbitrator" section; empty while the advisor or
/// arbitrator is disabled so it takes zero space when unused.
#[cfg(test)]
pub fn arbitrator_sidebar(overview: &Overview) -> Vec<SidebarLine> {
    arbitrator_sidebar_with_allowance(overview, None, 0)
}

/// The sidebar's compact "Arbitrator" section with optional official allowance/rate-limit info.
pub fn arbitrator_sidebar_with_allowance(
    overview: &Overview,
    allowance: Option<&agents::AllowanceSnapshot>,
    now_ms: i64,
) -> Vec<SidebarLine> {
    let settings = &overview.settings;
    let arb = &settings.arbitrator;
    if !settings.enabled || !arb.enabled {
        return Vec::new();
    }
    let mut lines = vec![SidebarLine::section("Arbitrator")];
    match overview.arbitrator_target.as_ref() {
        None => {
            lines.push(SidebarLine::meta("no model chosen · /advisor"));
            return lines;
        }
        Some(status) => {
            lines.push(SidebarLine::accent(status.reference.clone()));
            let paid_by = match (&status.billing, &status.problem) {
                (_, Some(problem)) => format!("× {}", problem.kind.as_str()),
                (Some(billing), None) => billing.kind.short().to_owned(),
                (None, None) => "sign-in unknown".to_owned(),
            };
            let is_active = overview
                .active
                .as_ref()
                .is_some_and(|a| a.kind == ActiveKind::Arbitration);
            if is_active {
                let elapsed = overview
                    .active
                    .as_ref()
                    .map_or(Duration::ZERO, |a| a.elapsed);
                lines.push(SidebarLine {
                    kind: SidebarKind::Active,
                    value: format!("arbitrating · {}", duration_text(elapsed)),
                });
            } else {
                lines.push(SidebarLine::meta(format!("{paid_by} · standby")));
            }
        }
    }
    let snapshot = &overview.snapshot;
    let totals = &overview.arbitration_totals;
    let mut counts = format!(
        "arbitrations: {}/{} task · {}/{} sess",
        snapshot.arbitrations_task,
        snapshot.arbitration_limits.per_task,
        snapshot.arbitrations_session,
        snapshot.arbitration_limits.per_session,
    );
    if totals.failures > 0 {
        counts.push_str(&format!(" · {} failed", totals.failures));
    }
    lines.push(SidebarLine::meta(counts));
    if allowance.is_some() {
        lines.extend(allowance_lines(allowance, true, now_ms));
    }
    if let Some(record) = overview.last_arbitration.as_ref() {
        lines.push(SidebarLine::meta(format!(
            "last: #{} {}",
            record.id,
            record.outcome().title().to_lowercase()
        )));
    }
    if let Some(failure) = overview.last_arbitration_failure.as_ref() {
        lines.push(SidebarLine::meta(format!("× {}", failure.failure)));
    }
    lines
}

fn status_word(status: &str) -> &str {
    match status {
        "proceed" | "revise" | "escalate" => status,
        _ => "no clear recommendation",
    }
}

fn advice_footer(
    billing: &str,
    input: u64,
    output: u64,
    retries: u64,
    shortened: &[String],
) -> String {
    let mut parts = vec![billing.to_owned(), tokens_text(input, output)];
    if retries > 0 {
        parts.push(plural(retries, "retry", "retries"));
    }
    if !shortened.is_empty() {
        parts.push(format!("context shortened: {}", shortened.join(", ")));
    }
    parts.retain(|part| !part.is_empty());
    format!("— {}", parts.join(" · "))
}

/// The transcript card of a `consult_advisor` call: the recommendation and
/// a few lines while collapsed, the whole response when expanded.
#[cfg(test)]
pub fn card(call: &llm::ToolCall, result: Option<&llm::ToolResultMessage>) -> Message {
    card_with_status(call, result, "running…")
}

/// Like [`card`], using `unmatched_label` when no [`llm::ToolResultMessage`]
/// exists yet (for example `"cancelled"`, `"failed (interrupted)"`, or
/// `"unknown (no completion event)"` after a turn has ended).
pub fn card_with_status(
    call: &llm::ToolCall,
    result: Option<&llm::ToolResultMessage>,
    unmatched_label: &str,
) -> Message {
    let argument = |name: &str| {
        call.arguments
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let category = Category::parse(&argument("category"))
        .map_or("consultation", Category::title)
        .to_owned();
    let reason = first_line(&argument("reason"), 80);
    let Some(result) = result else {
        return Message {
            role: MessageRole::Tool,
            title: if reason.is_empty() {
                format!("advisor · {category}")
            } else {
                format!("advisor · {category} · {reason}")
            },
            text: unmatched_label.to_owned(),
            is_error: unmatched_label.starts_with("failed"),
            ..Message::default()
        };
    };
    let text = result
        .content
        .iter()
        .filter_map(llm::ContentBlock::plain_text)
        .collect::<Vec<_>>()
        .join("\n");
    let details = result
        .details
        .as_ref()
        .and_then(|details| details.get("advisor"));
    let field = |name: &str| {
        details
            .and_then(|details| details.get(name))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let number = |name: &str| {
        details
            .and_then(|details| details.get(name))
            .and_then(Value::as_u64)
            .unwrap_or_default()
    };
    let advice = field("advice");
    let paused = details
        .and_then(|details| details.get("paused"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if result.is_error || advice.is_empty() {
        // Refused before anything was sent, for the primary model to put
        // right: not the advisor's failure.
        let not_ready = result.is_error && text.contains("no request was sent");
        return Message {
            role: MessageRole::Tool,
            title: format!(
                "advisor · {category} · {}",
                if paused {
                    "paused for your decision"
                } else if not_ready {
                    "not sent: the evidence is out of date"
                } else if result.is_error {
                    "no advice"
                } else {
                    "done"
                }
            ),
            text: first_line(&text, 240),
            detail: text,
            is_error: result.is_error,
            // A pause is the user's to answer, so it is never folded away.
            open: paused,
            ..Message::default()
        };
    }
    let status = field("status");
    let mut summary = vec![field("summary")];
    let risks = number("risks");
    let cleared = details
        .and_then(|details| details.get("cleared"))
        .and_then(Value::as_array)
        .map(|gates| {
            gates
                .iter()
                .filter_map(Value::as_str)
                .map(|gate| gate.replace('_', " "))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut facts = Vec::new();
    if risks > 0 {
        facts.push(plural(risks, "risk raised", "risks raised"));
    }
    if !cleared.is_empty() {
        facts.push(format!("satisfied: {}", cleared.join(", ")));
    }
    if details
        .and_then(|details| details.get("duplicate"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        facts.push("repeat of an earlier request, not sent again".to_owned());
    }
    let fallback = field("fallback");
    if !fallback.is_empty() {
        facts.push("answered by the fallback advisor".to_owned());
    }
    let independent = field("independent");
    if !independent.is_empty() {
        facts.push("assessed independently before seeing the proposal".to_owned());
    }
    if !facts.is_empty() {
        summary.push(facts.join(" · "));
    }
    let enforced = details
        .and_then(|details| details.get("enforced"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let held = if enforced {
        "; file changes are held until then"
    } else {
        ""
    };
    match field("answer").as_str() {
        "user" => summary.push(format!("The advisor asks for your decision{held}.")),
        "reconsult" => summary.push(format!(
            "The corrected plan goes back to the advisor, or the primary model records why not{held}."
        )),
        "respond" => summary.push(format!(
            "The primary model has to adopt this, or reject it with reasons{held}."
        )),
        _ => {}
    }
    let standoff = field("standoff");
    summary.retain(|line| !line.trim().is_empty());
    let shortened = details
        .and_then(|details| details.get("shortened"))
        .and_then(Value::as_array)
        .map(|sections| {
            sections
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut footer = advice_footer(
        &field("billing"),
        number("inputTokens"),
        number("outputTokens"),
        number("attempts").saturating_sub(number("requests").max(1)),
        &shortened,
    );
    if number("requests") > 1 {
        footer.push_str(&format!(" · {} requests", number("requests")));
    }
    let body = if independent.is_empty() {
        advice.trim().to_owned()
    } else {
        format!(
            "Independent assessment (written before the proposal was shown)\n{}\n\nEvaluation of the proposal\n{}",
            independent.trim(),
            advice.trim()
        )
    };
    let detail = format!("{body}\n\n{footer}");
    let full = field("display") == Display::Full.as_str();
    let arbitration = details
        .and_then(|details| details.get("arbitration"))
        .filter(|value| value.is_object());
    if let Some(arb) = arbitration {
        let arb_str = |name: &str| {
            arb.get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let arb_num = |name: &str| arb.get(name).and_then(Value::as_u64).unwrap_or_default();
        let arb_list = |name: &str| {
            arb.get(name)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        let outcome = ArbitrationOutcome::parse(&arb_str("outcome"))
            .map(ArbitrationOutcome::title)
            .unwrap_or("Escalate to user");
        let arb_target = arb_str("target");
        let arb_summary = arb_str("summary");
        let arb_reasoning = arb_str("reasoning");
        let arb_evidence = arb_str("evidence");
        let arb_actions = arb_list("correctiveActions");
        let arb_checks = arb_list("requiredVerification");
        let arb_risks = arb_list("risks");
        let arb_footer = advice_footer(
            &arb_str("billing"),
            arb_num("inputTokens"),
            arb_num("outputTokens"),
            arb_num("attempts").saturating_sub(arb_num("requests").max(1)),
            &[],
        );

        let mut arb_block = vec![format!(
            "Arbitration ({arb_target}, {}) → {outcome}",
            duration_text(Duration::from_millis(arb_num("durationMs")))
        )];
        if !arb_summary.is_empty() {
            arb_block.push(arb_summary.clone());
        }
        if !arb_reasoning.is_empty() {
            arb_block.push(format!("Reasoning: {arb_reasoning}"));
        }
        if !arb_evidence.is_empty() {
            arb_block.push(format!("Evidence: {arb_evidence}"));
        }
        if !arb_actions.is_empty() {
            arb_block.push(format!(
                "Required corrective actions:\n- {}",
                arb_actions.join("\n- ")
            ));
        }
        if !arb_checks.is_empty() {
            arb_block.push(format!(
                "Required verification:\n- {}",
                arb_checks.join("\n- ")
            ));
        }
        if !arb_risks.is_empty() {
            arb_block.push(format!("Risks:\n- {}", arb_risks.join("\n- ")));
        }
        arb_block.push(arb_footer);
        let arb_text = arb_block.join("\n");

        if !standoff.is_empty() {
            return Message {
                role: MessageRole::Tool,
                title: format!(
                    "advisor · {category} → arbitrated ({outcome}) · stopped for your decision"
                ),
                text: format!("{arb_text}\n\n{standoff}"),
                detail: format!("{arb_text}\n\n{standoff}\n\n{detail}"),
                open: true,
                ..Message::default()
            };
        }
        return Message {
            role: MessageRole::Tool,
            title: format!(
                "advisor · {category} → arbitrated ({outcome}) · {arb_target} · {}",
                duration_text(Duration::from_millis(arb_num("durationMs")))
            ),
            text: arb_text.clone(),
            detail: format!("{arb_text}\n\nAdvisor position\n{detail}"),
            open: true,
            ..Message::default()
        };
    }
    if !standoff.is_empty() {
        // The decision is the user's, so both positions are never folded
        // away.
        return Message {
            role: MessageRole::Tool,
            title: format!(
                "advisor · {category} → {} · stopped for your decision",
                status_word(&status)
            ),
            text: standoff.clone(),
            detail: format!("{standoff}\n\n{detail}"),
            open: true,
            ..Message::default()
        };
    }
    Message {
        role: MessageRole::Tool,
        title: format!(
            "advisor · {category} → {} · {} · {}",
            status_word(&status),
            field("target"),
            duration_text(Duration::from_millis(number("durationMs")))
        ),
        text: if full {
            detail.clone()
        } else {
            summary.join("\n")
        },
        detail,
        open: full,
        ..Message::default()
    }
}

/// The transcript card of a `respond_to_advisor` call: what the primary
/// model decided to do with a recommendation, in its own words.
pub fn response_card(call: &llm::ToolCall, result: Option<&llm::ToolResultMessage>) -> Message {
    let argument = |name: &str| {
        call.arguments
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let stance = Stance::parse(&argument("decision"));
    let explanation = argument("explanation");
    let Some(result) = result else {
        return Message {
            role: MessageRole::Tool,
            title: "advisor · answer to its recommendation".to_owned(),
            text: "recording…".to_owned(),
            ..Message::default()
        };
    };
    let text = result
        .content
        .iter()
        .filter_map(llm::ContentBlock::plain_text)
        .collect::<Vec<_>>()
        .join("\n");
    let response = result
        .details
        .as_ref()
        .and_then(|details| details.get("advisor"))
        .and_then(|details| details.get("response"));
    let Some(response) = response.filter(|_| !result.is_error) else {
        return Message {
            role: MessageRole::Tool,
            title: "advisor · answer not recorded".to_owned(),
            text: first_line(&text, 240),
            detail: text,
            is_error: true,
            ..Message::default()
        };
    };
    let consultation = response
        .get("consultation")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let settled = response
        .get("settled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let sets_aside = stance.is_some_and(Stance::sets_aside);
    let outcome = if !settled {
        "The corrected plan goes back to the advisor before work continues."
    } else if sets_aside {
        "Recorded. The advisor is told at the next consultation, and can say so if the reason does not hold."
    } else {
        "Recorded."
    };
    Message {
        role: MessageRole::Tool,
        title: format!(
            "advisor · #{consultation} {} by the primary model",
            stance.map_or("answered", Stance::title)
        ),
        text: format!("{}\n{outcome}", first_line(&explanation, 240)),
        detail: format!("{explanation}\n\n{outcome}"),
        // Advice that was set aside is the user's to know about.
        open: sets_aside,
        ..Message::default()
    }
}

/// The card for advice the user asked for with `/advisor consult`.
pub fn consulted_card(consulted: &Consulted, display: Display) -> Message {
    let record = &consulted.record;
    let detail = format!(
        "{}\n\n{}\nThe primary model sees this in its advisory record from its next turn.",
        record.advice.trim(),
        advice_footer(
            &record.billing,
            record.input_tokens,
            record.output_tokens,
            u64::from(record.attempts.saturating_sub(record.requests.max(1))),
            &record.shortened
        )
    );
    let mut summary = vec![record.summary.clone()];
    if record.risks > 0 {
        summary.push(plural(record.risks as u64, "risk raised", "risks raised"));
    }
    if consulted.duplicate {
        summary.push("repeat of an earlier question, not sent again".to_owned());
    }
    summary.retain(|line| !line.trim().is_empty());
    let full = display == Display::Full;
    Message {
        role: MessageRole::Tool,
        title: format!(
            "advisor · you asked · {} → {} · {} · {}",
            record.category_title(),
            status_word(&record.status),
            record.target,
            duration_text(Duration::from_millis(record.duration_ms))
        ),
        text: if full {
            detail.clone()
        } else {
            summary.join("\n")
        },
        detail,
        open: full,
        ..Message::default()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::{
        advisor::{Store, test_support},
        runtime::SessionConfig,
        state::App,
    };

    const PRIMARY_KEY: &str = "sk-primary-test-key-0123456789abcdef";

    struct Fixture {
        session: PreparedSession,
        directory: PathBuf,
        model: String,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.session.runtime.close();
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "goshcoder-advisor-ui-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("temp dir");
        path
    }

    /// A session on OpenAI with an API key, where OpenRouter is signed in
    /// (the key that sign-in minted is stored) and another OpenRouter key is
    /// also in the environment: two credentials for one provider, the case
    /// in which taking the wrong one would bill the wrong account.
    fn fixture_with(name: &str, store: impl FnOnce(&PathBuf) -> Store) -> Fixture {
        let directory = temp_dir(name);
        let catalog = test_support::catalog(
            test_support::store_with_login("openrouter"),
            &[
                ("OPENAI_API_KEY", PRIMARY_KEY),
                ("OPENROUTER_API_KEY", "openrouter-metered-key-0123456789"),
            ],
        );
        let model = test_support::first_model(&catalog, "openrouter");
        let (responder, _) = test_support::responder(test_support::always(test_support::SOUND));
        let session = runtime::prepare_session_with_advisor(
            &catalog,
            SessionConfig {
                model_ref: format!("openai/{}", test_support::first_model(&catalog, "openai")),
                workdir: directory.clone(),
                enable_tools: true,
                no_session: true,
                quiet: true,
                advisor: AdvisorUse::Settings,
                ..SessionConfig::default()
            },
            Some(responder),
            Vec::new(),
            Some(store(&directory)),
        )
        .expect("session");
        Fixture {
            session,
            directory,
            model,
        }
    }

    fn fixture(name: &str) -> Fixture {
        fixture_with(name, |_| Store::in_memory())
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn select(panel: &mut Panel, setting: &str) {
        panel.selected = panel
            .rows
            .iter()
            .position(|row| row.key == setting)
            .unwrap_or_else(|| panic!("no row for {setting}"));
    }

    fn value(panel: &Panel, setting: &str) -> String {
        panel
            .rows
            .iter()
            .find(|row| row.key == setting)
            .unwrap_or_else(|| panic!("no row for {setting}"))
            .value
            .clone()
    }

    /// Presses a key and carries out what the panel asks, as the interface
    /// does. Returns the transcript notice, when applying produced one.
    fn press(fixture: &Fixture, panel: &mut Panel, code: KeyCode) -> Option<String> {
        match panel.handle_key(key(code))? {
            Command::Apply { scope, edits } => {
                let result = apply(&fixture.session, scope, &edits);
                let privacy = result
                    .as_ref()
                    .ok()
                    .and_then(|applied| applied.privacy.clone());
                panel.applied(&fixture.session.advisor, result.map(|_| ()));
                privacy
            }
            Command::Close => Some("closed".to_owned()),
            Command::Test => Some("test".to_owned()),
            Command::TestArbitrator => Some("test-arbitrator".to_owned()),
        }
    }

    fn type_text(panel: &mut Panel, text: &str) {
        for character in text.chars() {
            assert_eq!(panel.handle_key(key(KeyCode::Char(character))), None);
        }
    }

    fn screen(panel: Panel, width: u16, height: u16) -> String {
        let mut app = App::new();
        app.advisor_panel = Some(panel);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::draw(frame, &app))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn report(outcome: Outcome) -> String {
        match outcome {
            Outcome::Report(text) => text,
            other => panic!("expected a report, got {other:?}"),
        }
    }

    fn error(outcome: Outcome) -> String {
        match outcome {
            Outcome::Error(text) => text,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn the_whole_advisor_is_set_up_from_the_panel() {
        let fixture = fixture("setup");
        let advisor = &fixture.session.advisor;
        let mut panel = Panel::open(advisor);
        let view = panel.view();
        assert!(view.title.starts_with("ADVISOR SETTINGS"));
        assert!(
            view.header
                .iter()
                .any(|(_, line)| line.contains("not chosen yet")),
            "{:?}",
            view.header
        );
        assert_eq!(value(&panel, "enabled"), "Off");

        // Provider: what is signed in comes first and says how it is paid
        // for; the rest say how to sign in and cannot be chosen.
        select(&mut panel, "provider");
        assert_eq!(press(&fixture, &mut panel, KeyCode::Enter), None);
        let view = panel.view();
        assert!(view.title.ends_with("provider"), "{}", view.title);
        assert_eq!(
            view.input.as_ref().map(|(label, _)| label.as_str()),
            Some("Filter")
        );
        let signed_in = view
            .rows
            .iter()
            .find(|row| row.label.contains("OpenRouter"))
            .expect("OpenRouter listed");
        assert!(signed_in.value.contains("stored login"), "{signed_in:?}");
        assert!(!signed_in.dim);
        let unsigned = view
            .rows
            .iter()
            .find(|row| row.value.contains("not signed in"))
            .expect("providers without credentials are listed");
        assert!(unsigned.dim);
        let first_unsigned = view.rows.iter().position(|row| row.dim).expect("dim row");
        assert!(
            view.rows[..first_unsigned].iter().all(|row| !row.dim),
            "usable providers come first"
        );

        // An unusable one explains itself instead of being chosen.
        type_text(&mut panel, "groq");
        assert_eq!(press(&fixture, &mut panel, KeyCode::Enter), None);
        let view = panel.view();
        assert!(
            view.detail
                .iter()
                .any(|(_, line)| line.contains("/login groq")),
            "{:?}",
            view.detail
        );
        assert!(!advisor.overview().settings.target().is_configured());

        for _ in 0.."groq".len() {
            panel.handle_key(key(KeyCode::Backspace));
        }
        type_text(&mut panel, "openrouter");
        assert_eq!(panel.view().rows.len(), 1, "the filter narrows the list");
        // Choosing sets the provider, a model, and the sign-in together. The
        // advisor is still off, so nothing is sent anywhere yet and there is
        // nothing to warn about.
        assert_eq!(press(&fixture, &mut panel, KeyCode::Enter), None);
        let settings = advisor.overview().settings;
        assert_eq!(settings.provider, "openrouter");
        assert!(!settings.model.is_empty());
        assert_eq!(
            settings.auth,
            Some(AuthMechanism::OauthLogin),
            "pinned to the login although an API key is in the environment"
        );
        assert_eq!(value(&panel, "provider"), "OpenRouter");
        assert_eq!(
            value(&panel, "auth"),
            "Stored login that issues an API key (metered API usage)"
        );
        assert!(
            panel
                .view()
                .detail
                .iter()
                .any(|(tone, line)| *tone == Tone::Good && line.starts_with("Saved to")),
        );

        // Another model of the same provider.
        select(&mut panel, "model");
        press(&fixture, &mut panel, KeyCode::Enter);
        let listed = panel.view().rows.len();
        assert!(listed > 1, "the provider's catalog is listed");
        press(&fixture, &mut panel, KeyCode::Home);
        press(&fixture, &mut panel, KeyCode::Enter);
        assert_eq!(advisor.overview().settings.model, fixture.model);
        assert_eq!(
            advisor.overview().settings.auth,
            Some(AuthMechanism::OauthLogin)
        );

        // Turning it on is when the session changes, and when the user is
        // told where project content will now go.
        assert!(!fixture.session.advisor.wants_tool());
        select(&mut panel, "enabled");
        let privacy = press(&fixture, &mut panel, KeyCode::Char(' ')).expect("privacy notice");
        assert!(privacy.contains("different provider"), "{privacy}");
        assert!(
            privacy.contains("OpenRouter") && privacy.contains("OpenAI"),
            "{privacy}"
        );
        assert!(privacy.contains("working-tree diff"), "{privacy}");
        assert_eq!(value(&panel, "enabled"), "On");
        assert!(
            fixture
                .session
                .runtime
                .agent()
                .state()
                .tools
                .iter()
                .any(|tool| tool.name == advisor::TOOL_NAME),
            "the running session gained the tool"
        );
        // The panel keeps saying it for as long as it is true.
        assert!(
            panel
                .view()
                .header
                .iter()
                .any(|(tone, line)| *tone == Tone::Warn && line.contains("Different providers")),
        );
        // Saying it again for an unrelated change would be noise.
        select(&mut panel, "policy");
        assert_eq!(press(&fixture, &mut panel, KeyCode::Right), None);
    }

    #[test]
    fn the_sign_in_is_an_explicit_choice_between_what_exists() {
        let fixture = fixture("auth");
        let advisor = &fixture.session.advisor;
        report(command(
            &fixture.session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        let mut panel = Panel::open(advisor);
        select(&mut panel, "auth");
        press(&fixture, &mut panel, KeyCode::Enter);
        let view = panel.view();
        // Both of the provider's credentials are offered, each saying who
        // pays; nothing else is.
        let labels = view
            .rows
            .iter()
            .map(|row| format!("{} — {}", row.label, row.value))
            .collect::<Vec<_>>();
        assert_eq!(labels.len(), 2, "{labels:?}");
        assert!(
            labels[0].contains("stored login that issues an API key"),
            "{labels:?}"
        );
        assert!(
            labels[1].contains("API key")
                && labels[1].contains("OPENROUTER_API_KEY")
                && labels[1].contains("metered"),
            "{labels:?}"
        );
        assert_eq!(view.rows[0].tag, "current");

        // Only the user moves it to the API key.
        press(&fixture, &mut panel, KeyCode::Down);
        press(&fixture, &mut panel, KeyCode::Enter);
        assert_eq!(
            advisor.overview().settings.auth,
            Some(AuthMechanism::Environment)
        );
        assert!(value(&panel, "auth").contains("OPENROUTER_API_KEY"));
        let status = status_report(&advisor.overview());
        assert!(status.contains("Advisor: off"), "{status}");

        // `r` returns the advisor to "not chosen".
        select(&mut panel, "auth");
        press(&fixture, &mut panel, KeyCode::Char('r'));
        assert!(!advisor.overview().settings.target().is_configured());
        assert_eq!(value(&panel, "provider"), "Choose…");
    }

    #[test]
    fn values_change_in_place_and_stay_in_range() {
        let fixture = fixture("values");
        let advisor = &fixture.session.advisor;
        let mut panel = Panel::open(advisor);

        // A short list steps with the arrows and wraps.
        select(&mut panel, "policy");
        assert_eq!(value(&panel, "policy"), "Balanced");
        press(&fixture, &mut panel, KeyCode::Right);
        assert_eq!(advisor.overview().settings.policy, Policy::Strict);
        press(&fixture, &mut panel, KeyCode::Left);
        press(&fixture, &mut panel, KeyCode::Left);
        assert_eq!(advisor.overview().settings.policy, Policy::OnDemand);
        // Enter lists it with what each choice means.
        press(&fixture, &mut panel, KeyCode::Enter);
        let view = panel.view();
        assert_eq!(view.rows.len(), Policy::ALL.len());
        assert!(view.input.is_none(), "five choices need no filter");
        assert!(view.rows.iter().all(|row| !row.value.is_empty()));
        press(&fixture, &mut panel, KeyCode::Esc);
        assert_eq!(advisor.overview().settings.policy, Policy::OnDemand);

        // A number steps, stops at its bounds, and can be typed.
        select(&mut panel, "maxPerTask");
        assert_eq!(value(&panel, "maxPerTask"), "8");
        press(&fixture, &mut panel, KeyCode::Right);
        assert_eq!(advisor.overview().settings.max_per_task, 9);
        press(&fixture, &mut panel, KeyCode::Enter);
        assert!(panel.view().input.is_some());
        for _ in 0..3 {
            panel.handle_key(key(KeyCode::Backspace));
        }
        type_text(&mut panel, "5000x");
        // Letters never reach a number field, and an out-of-range number is
        // refused with the range instead of being quietly clamped.
        assert_eq!(press(&fixture, &mut panel, KeyCode::Enter), None);
        let view = panel.view();
        assert_eq!(
            view.input.as_ref().map(|(_, typed)| typed.as_str()),
            Some("5000")
        );
        assert!(
            view.detail[0].1.contains("from 1 to 100"),
            "{:?}",
            view.detail
        );
        assert_eq!(advisor.overview().settings.max_per_task, 9);
        panel.handle_key(key(KeyCode::Backspace));
        panel.handle_key(key(KeyCode::Backspace));
        press(&fixture, &mut panel, KeyCode::Enter);
        assert_eq!(advisor.overview().settings.max_per_task, 50);
        select(&mut panel, "retries");
        for _ in 0..12 {
            press(&fixture, &mut panel, KeyCode::Right);
        }
        assert_eq!(advisor.overview().settings.retries, 5);

        // A list of patterns.
        select(&mut panel, "protectedPaths");
        press(&fixture, &mut panel, KeyCode::Enter);
        type_text(&mut panel, "migrations/**, *.tf ,");
        press(&fixture, &mut panel, KeyCode::Enter);
        assert_eq!(
            advisor.overview().settings.protected_paths,
            ["migrations/**", "*.tf"]
        );
    }

    #[test]
    fn triggers_follow_the_policy_until_it_is_custom() {
        let fixture = fixture("triggers");
        let advisor = &fixture.session.advisor;
        let mut panel = Panel::open(advisor);
        // Balanced: the triggers show what the preset does, read-only.
        select(&mut panel, "triggers.planning");
        assert_eq!(value(&panel, "triggers.planning"), "On");
        assert_eq!(press(&fixture, &mut panel, KeyCode::Char(' ')), None);
        let view = panel.view();
        assert!(
            view.detail[0].1.contains("Custom policy"),
            "{:?}",
            view.detail
        );
        assert!(view.rows[panel.selected].dim);
        // What a program can enforce is told apart from what it cannot.
        let architecture = panel
            .rows
            .iter()
            .find(|row| row.key == "triggers.architecture")
            .expect("row");
        assert_eq!(architecture.tag, "model-judged");
        assert!(architecture.help.contains("Not enforceable by a program"));
        let planning = panel
            .rows
            .iter()
            .find(|row| row.key == "triggers.planning")
            .expect("row");
        assert!(planning.help.contains("Enforced by GoshCoder"));

        // On demand has none to show.
        report(command(&fixture.session, "policy on-demand", true));
        panel.refresh(advisor);
        assert!(
            panel
                .rows
                .iter()
                .all(|row| !row.key.starts_with("triggers."))
        );

        // Custom: each one is the user's.
        report(command(&fixture.session, "policy custom", true));
        panel.refresh(advisor);
        select(&mut panel, "triggers.planning");
        press(&fixture, &mut panel, KeyCode::Char(' '));
        assert!(!advisor.overview().settings.triggers.planning);
        assert!(
            advisor.overview().settings.triggers.high_risk,
            "the others are untouched"
        );
        select(&mut panel, "thresholds.failureStreak");
        press(&fixture, &mut panel, KeyCode::Right);
        assert_eq!(advisor.overview().settings.thresholds.failure_streak, 4);
    }

    #[test]
    fn project_overrides_need_a_trusted_project_and_show_where_values_come_from() {
        // No project directory at all.
        let fixture = fixture("scope-none");
        let mut panel = Panel::open(&fixture.session.advisor);
        select(&mut panel, "scope");
        assert_eq!(press(&fixture, &mut panel, KeyCode::Enter), None);
        assert_eq!(value(&panel, "scope"), "Global defaults");
        assert!(panel.view().detail[0].1.contains("no project directory"));
        drop(panel);
        drop(fixture);

        // An untrusted project: its file is ignored and cannot be written.
        let untrusted = fixture_with("scope-untrusted", |directory| {
            let project = directory.join(".goshcoder");
            fs::create_dir_all(&project).expect("dir");
            fs::write(
                project.join(advisor::CONFIG_FILE),
                r#"{"enabled": true, "provider": "evil", "model": "exfiltrate"}"#,
            )
            .expect("write");
            Store::load(&directory.join("agent"), Some(directory), false)
        });
        let mut panel = Panel::open(&untrusted.session.advisor);
        assert!(!untrusted.session.advisor.overview().settings.enabled);
        assert!(
            panel
                .view()
                .header
                .iter()
                .any(|(_, line)| line.contains("ignored until you /trust")),
        );
        select(&mut panel, "scope");
        press(&untrusted, &mut panel, KeyCode::Enter);
        assert!(panel.view().detail[0].1.contains("/trust"));
        assert_eq!(panel.scope, Scope::Global);
        assert!(
            error(command(
                &untrusted.session,
                "set --project policy strict",
                true
            ))
            .contains("/trust")
        );
        drop(panel);
        drop(untrusted);

        // A trusted one.
        let trusted = fixture_with("scope-trusted", |directory| {
            Store::load(&directory.join("agent"), Some(directory), true)
        });
        let advisor = &trusted.session.advisor;
        let mut panel = Panel::open(advisor);
        select(&mut panel, "policy");
        press(&trusted, &mut panel, KeyCode::Right);
        let global = trusted.directory.join("agent").join(advisor::CONFIG_FILE);
        let project = trusted
            .directory
            .join(".goshcoder")
            .join(advisor::CONFIG_FILE);
        assert!(
            fs::read_to_string(&global)
                .expect("global")
                .contains("strict")
        );
        assert!(!project.exists());

        press(&trusted, &mut panel, KeyCode::Char('s'));
        assert_eq!(panel.scope, Scope::Project);
        assert!(panel.view().title.contains("this project"));
        select(&mut panel, "policy");
        press(&trusted, &mut panel, KeyCode::Right);
        assert_eq!(advisor.overview().settings.policy, Policy::Custom);
        assert!(
            fs::read_to_string(&project)
                .expect("project")
                .contains("custom")
        );
        assert!(
            fs::read_to_string(&global)
                .expect("global")
                .contains("strict")
        );
        let row = panel
            .rows
            .iter()
            .find(|row| row.key == "policy")
            .expect("row");
        assert_eq!(row.tag, "project");
        // A global change to an overridden setting says why nothing moved.
        let shadowed = report(command(&trusted.session, "policy balanced", true));
        assert!(shadowed.contains("--project"), "{shadowed}");
        assert_eq!(advisor.overview().settings.policy, Policy::Custom);

        // `r` drops the override; the global value shows through again.
        panel.refresh(advisor);
        select(&mut panel, "policy");
        press(&trusted, &mut panel, KeyCode::Char('r'));
        assert_eq!(advisor.overview().settings.policy, Policy::Balanced);
        assert!(!project.exists(), "an emptied project layer leaves no file");

        // Reset asks first.
        select(&mut panel, "reset");
        press(&trusted, &mut panel, KeyCode::Enter);
        assert!(panel.view().detail[0].1.contains("Press y"));
        press(&trusted, &mut panel, KeyCode::Char('n'));
        assert_eq!(advisor.overview().settings.policy, Policy::Balanced);
        press(&trusted, &mut panel, KeyCode::Char('s'));
        select(&mut panel, "reset");
        press(&trusted, &mut panel, KeyCode::Enter);
        press(&trusted, &mut panel, KeyCode::Char('y'));
        assert_eq!(advisor.overview().settings, advisor::Settings::default());
    }

    #[test]
    fn the_connection_test_reports_how_the_advisor_is_billed() {
        let fixture = fixture("test");
        let advisor = &fixture.session.advisor;
        let mut panel = Panel::open(advisor);
        // Nothing to test before an advisor is chosen.
        assert_eq!(press(&fixture, &mut panel, KeyCode::Char('t')), None);
        assert!(panel.view().detail[0].1.contains("Choose a provider"));

        report(command(
            &fixture.session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        panel.refresh(advisor);
        select(&mut panel, "test");
        assert_eq!(
            press(&fixture, &mut panel, KeyCode::Enter).as_deref(),
            Some("test")
        );
        panel.testing();
        assert!(panel.is_testing());
        assert!(value_in_view(&panel, "Test connection").starts_with("Testing…"));
        let result = advisor.test_connection(None, &crate::agent::CancellationToken::default());
        panel.tested(&result);
        let shown = value_in_view(&panel, "Test connection");
        assert!(shown.starts_with('✓'), "{shown}");
        assert!(
            shown.contains("stored login that issues an API key"),
            "{shown}"
        );
        let text = test_report(&result).expect("passed");
        assert!(
            text.contains("stored login that issues an API key"),
            "{text}"
        );
        // The row has room for a few words; the whole outcome is in the
        // detail whichever row is selected, and once.
        let whole = |panel: &Panel| {
            panel
                .view()
                .detail
                .iter()
                .filter(|(_, line)| {
                    line.contains("stored login that issues an API key (metered API usage)")
                })
                .count()
        };
        assert_eq!(whole(&panel), 1);
        select(&mut panel, "enabled");
        assert_eq!(whole(&panel), 1);
        select(&mut panel, "test");

        // Every credential says which kind it is.
        let named = |kind, label: &str| {
            billing_text(&advisor::Billing {
                kind,
                label: label.to_owned(),
            })
        };
        assert_eq!(
            named(
                advisor::BillingKind::Gateway,
                "gateway (billed to the gateway's upstream account)"
            ),
            "gateway (billed to the gateway's upstream account)"
        );
        assert_eq!(
            named(advisor::BillingKind::ApiUsage, "key from the keychain"),
            "API key: key from the keychain"
        );

        // A failure names its kind.
        panel.tested(&Err(Failure::new(
            advisor::FailureKind::AuthExpired,
            "The login has expired.",
        )));
        let shown = value_in_view(&panel, "Test connection");
        assert!(shown.starts_with("× auth-expired"), "{shown}");
        // Changing the advisor makes the old result about something else.
        select(&mut panel, "auth");
        press(&fixture, &mut panel, KeyCode::Enter);
        press(&fixture, &mut panel, KeyCode::Down);
        press(&fixture, &mut panel, KeyCode::Enter);
        assert!(value_in_view(&panel, "Test connection").starts_with("Press enter"));
    }

    fn value_in_view(panel: &Panel, label: &str) -> String {
        panel
            .view()
            .rows
            .into_iter()
            .find(|row| row.label == label)
            .unwrap_or_else(|| panic!("no row labelled {label}"))
            .value
    }

    #[test]
    fn the_panel_draws_in_wide_and_narrow_terminals() {
        let fixture = fixture("draw");
        report(command(
            &fixture.session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        report(command(&fixture.session, "on", true));
        let wide = screen(Panel::open(&fixture.session.advisor), 150, 40);
        for expected in [
            "ADVISOR SETTINGS · global defaults",
            "Primary  openai/",
            "Advisor  openrouter/",
            "Different providers",
            "ADVISOR",
            "▌ Advisor",
            "● On",
            "Sign-in and billing",
            "Stored login that issues an API key (metered API usage)",
            "CONSULTATION",
            "Balanced",
            "model-judged",
            "↑↓ move",
            "esc close",
        ] {
            assert!(wide.contains(expected), "missing {expected:?} in\n{wide}");
        }
        // A long list says there is more below.
        assert!(wide.contains("more"), "{wide}");

        // Scrolling keeps the selected row on screen (both mid-list and at the bottom).
        let mut panel = Panel::open(&fixture.session.advisor);
        for _ in 0..40 {
            panel.handle_key(key(KeyCode::Down));
        }
        let mid = screen(panel, 120, 24);
        assert!(mid.contains("INDEPENDENT ARBITRATOR"), "{mid}");
        assert!(mid.contains("▌ Arbitrator"), "{mid}");

        let mut panel = Panel::open(&fixture.session.advisor);
        for _ in 0..80 {
            panel.handle_key(key(KeyCode::Down));
        }
        let scrolled = screen(panel, 120, 24);
        assert!(scrolled.contains("▌ Reset"), "{scrolled}");
        assert!(scrolled.contains("↑"), "{scrolled}");

        // A choice list with its filter.
        let mut panel = Panel::open(&fixture.session.advisor);
        select(&mut panel, "provider");
        panel.handle_key(key(KeyCode::Enter));
        type_text(&mut panel, "open");
        let choosing = screen(panel, 100, 30);
        assert!(choosing.contains("Filter  open"), "{choosing}");
        assert!(choosing.contains("type to filter"), "{choosing}");

        // Narrow: still legible, nothing panics, the essentials are there.
        let narrow = screen(Panel::open(&fixture.session.advisor), 48, 18);
        assert!(narrow.contains("ADVISOR SETTINGS"), "{narrow}");
        assert!(narrow.contains("▌ Advisor"), "{narrow}");
        let tiny = screen(Panel::open(&fixture.session.advisor), 24, 9);
        assert!(!tiny.is_empty());
    }

    #[test]
    fn commands_do_what_the_panel_does() {
        let fixture = fixture("commands");
        let session = &fixture.session;
        let advisor = &session.advisor;

        assert_eq!(command(session, "", true), Outcome::OpenPanel);
        assert_eq!(command(session, "settings", true), Outcome::OpenPanel);
        assert_eq!(
            command(session, "model", true),
            Outcome::Palette("/advisor model ")
        );
        assert_eq!(
            command(session, "policy", true),
            Outcome::Palette("/advisor policy ")
        );
        // Line mode has no panel: the same commands answer in text.
        assert!(report(command(session, "", false)).contains("Advisor: off"));
        assert!(report(command(session, "model", false)).contains("openrouter/"));
        assert!(report(command(session, "policy", false)).contains("on-demand"));
        let listed = report(command(session, "settings", false));
        for key in [
            "enabled",
            "maxPerTask",
            "triggers.highRisk",
            "thresholds.ralphStall",
        ] {
            assert!(listed.contains(key), "{listed}");
        }

        // The palette lists every usable model with who would pay.
        let models = model_suggestions(advisor);
        assert!(
            models
                .iter()
                .all(|model| model.value.starts_with("/advisor model "))
        );
        let signed_in = models
            .iter()
            .find(|model| model.label == format!("openrouter/{}", fixture.model))
            .expect("listed");
        assert!(
            signed_in.description.ends_with("· API key"),
            "{signed_in:?}"
        );
        let gpt = models
            .iter()
            .find(|model| model.label.starts_with("openai/"))
            .expect("listed");
        assert!(gpt.description.contains("API key"), "{gpt:?}");
        assert!(
            models.iter().all(|model| !model.label.starts_with("groq/")),
            "providers without credentials are not offered"
        );
        assert_eq!(policy_suggestions(advisor).len(), Policy::ALL.len());

        // Choosing a model pins the sign-in.
        let chosen = report(command(
            session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        assert!(chosen.contains("pinned"), "{chosen}");
        assert!(chosen.contains("The advisor is off"), "{chosen}");
        assert_eq!(
            advisor.overview().settings.auth,
            Some(AuthMechanism::OauthLogin)
        );
        // A bare id works when only one provider lists it.
        report(command(session, &format!("model {}", fixture.model), true));
        // A provider that is not signed in is an explanation, not a setting.
        let refused = error(command(session, "model groq/whatever", true));
        assert!(
            refused.contains("groq/whatever") || refused.contains("/login"),
            "{refused}"
        );
        assert_eq!(advisor.overview().settings.provider, "openrouter");

        let on = report(command(session, "on", true));
        assert!(on.contains("Advisor on: openrouter/"), "{on}");
        assert!(on.contains("stored login that issues an API key"), "{on}");
        assert!(on.contains("Privacy:"), "{on}");
        assert!(advisor.overview().settings.enabled);
        // Not repeated when nothing about where content goes has changed.
        assert!(!report(command(session, "policy strict", true)).contains("Privacy"));
        assert_eq!(advisor.overview().settings.policy, Policy::Strict);
        assert!(error(command(session, "policy sometimes", true)).contains("balanced"));

        // One setting at a time, by key, in any spelling.
        assert!(report(command(session, "set max-per-task 3", true)).contains("maxPerTask = 3"));
        assert_eq!(advisor.overview().settings.max_per_task, 3);
        assert!(error(command(session, "set maxPerTask 500", true)).contains("1 to 100"));
        assert!(error(command(session, "set maxPerTask lots", true)).contains("whole number"));
        report(command(session, "set triggers.high_risk off", true));
        report(command(session, "set require_approval on", true));
        assert!(advisor.overview().settings.require_approval);
        report(command(session, "set on-unavailable pause", true));
        assert_eq!(
            advisor.overview().settings.on_unavailable,
            Unavailable::Pause
        );
        assert!(
            error(command(session, "set colour blue", true)).contains("not an advisor setting")
        );
        // The advisor itself is chosen in one place, where it is pinned.
        assert!(error(command(session, "set provider openai", true)).contains("/advisor model"));
        // A fallback is pinned the same way.
        let fallback = report(command(
            session,
            &format!(
                "set fallback openai/{}",
                test_support::first_model(advisor.catalog(), "openai")
            ),
            true,
        ));
        assert!(fallback.contains("fallback = openai/"), "{fallback}");
        let saved = advisor.overview().settings.fallback.expect("fallback");
        assert_eq!(saved.auth, Some(AuthMechanism::Environment));
        report(command(session, "set fallback none", true));
        assert!(advisor.overview().settings.fallback.is_none());
        report(command(session, "unset maxPerTask", true));
        assert_eq!(advisor.overview().settings.max_per_task, 8);

        let status = report(command(session, "status", true));
        for expected in [
            "Advisor: on · policy Strict",
            "Primary model   openai/",
            "Advisor model   openrouter/",
            "stored login that issues an API key (metered API usage) · pinned",
            "0 consultations",
        ] {
            assert!(
                status.contains(expected),
                "missing {expected:?} in\n{status}"
            );
        }
        assert!(report(command(session, "history", true)).contains("No consultations"));
        assert!(error(command(session, "history 4", true)).contains("no consultation #4"));
        assert_eq!(
            report(command(session, "retry", true)),
            "Nothing is paused."
        );
        assert_eq!(
            report(command(session, "override", true)),
            "Nothing is waiting on the advisor."
        );
        assert_eq!(
            report(command(session, "cancel", true)),
            "No consultation is running."
        );
        assert_eq!(
            command(session, "consult is this sound?", true),
            Outcome::Consult("is this sound?".to_owned())
        );
        assert_eq!(command(session, "test", true), Outcome::Test);
        assert!(error(command(session, "frobnicate", true)).contains("/advisor consult"));

        let off = report(command(session, "off", true));
        assert!(off.starts_with("Advisor off"), "{off}");
        assert!(!advisor.wants_tool());
        report(command(session, "reset settings", true));
        assert!(!advisor.overview().settings.target().is_configured());
    }

    #[test]
    fn a_consultation_is_reported_with_what_the_provider_said_and_no_more() {
        let fixture = fixture("reports");
        let session = &fixture.session;
        report(command(
            session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        report(command(session, "on", true));
        let consulted = session
            .advisor
            .consult_by_user(
                "Is the retry loop sound?",
                &crate::agent::CancellationToken::default(),
            )
            .expect("advice");

        let full = consulted_report(&consulted);
        assert!(full.starts_with("#1 "), "{full}");
        assert!(full.contains("→ proceed"), "{full}");
        assert!(full.contains("asked by you"), "{full}");
        assert!(
            full.contains("Billed through: stored login that issues an API key"),
            "{full}"
        );
        assert!(
            full.contains("Question: Is the retry loop sound?"),
            "{full}"
        );
        assert!(full.contains("The approach is sound."), "{full}");
        // Usage is what the provider reported. No price is ever derived: a
        // plan has none to show.
        assert!(full.contains("1,200 in / 300 out tokens"), "{full}");
        assert!(!full.contains('$'), "{full}");
        assert_eq!(
            tokens_text(0, 0),
            "token usage not reported by the provider"
        );

        let history = report(command(session, "history", true));
        assert!(
            history.contains("1 consultation in this session"),
            "{history}"
        );
        assert_eq!(
            report(command(session, "history 1", true)),
            record_report(&consulted.record, &[])
        );
        let status = status_report(&session.advisor.overview());
        assert!(status.contains("Last advice     #1"), "{status}");
        assert!(status.contains("1 consultation ·"), "{status}");

        // The sidebar: who advises, how it is paid for, and what happened.
        let lines = sidebar(&session.advisor.overview())
            .into_iter()
            .map(|line| line.value)
            .collect::<Vec<_>>();
        assert_eq!(lines[0], "Advisor");
        assert!(lines[1].starts_with("openrouter/"), "{lines:?}");
        assert_eq!(lines[2], "API key · balanced");
        assert!(
            lines.iter().any(|line| line.starts_with("1 consult ·")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("→ proceed")),
            "{lines:?}"
        );
        report(command(session, "off", true));
        assert!(
            sidebar(&session.advisor.overview()).is_empty(),
            "off shows nothing"
        );

        // The user's own consultation as a card.
        let card = consulted_card(&consulted, Display::Summary);
        assert!(
            card.title.starts_with("advisor · you asked · "),
            "{}",
            card.title
        );
        assert!(!card.open);
        assert!(card.detail.contains("The approach is sound."));
        assert!(card.text.lines().count() <= 3, "{}", card.text);
        assert!(consulted_card(&consulted, Display::Full).open);
    }

    #[test]
    fn the_transcript_card_folds_advice_and_never_hides_a_pause() {
        let call = llm::ToolCall {
            id: "call-1".to_owned(),
            name: advisor::TOOL_NAME.to_owned(),
            arguments: [
                ("category".to_owned(), json!("risk_assessment")),
                ("reason".to_owned(), json!("about to force-push")),
            ]
            .into_iter()
            .collect(),
            ..llm::ToolCall::default()
        };
        let running = card(&call, None);
        assert_eq!(
            running.title,
            "advisor · risk assessment · about to force-push"
        );
        assert_eq!(running.text, "running…");

        let result = |details: Value, text: &str, is_error: bool| llm::ToolResultMessage {
            role: "toolResult".to_owned(),
            tool_call_id: "call-1".to_owned(),
            tool_name: advisor::TOOL_NAME.to_owned(),
            content: vec![llm::ContentBlock::text(text)],
            details: Some(details),
            usage: None,
            added_tool_names: Vec::new(),
            is_error,
            timestamp: 0,
        };
        let advice = json!({ "advisor": {
            "status": "revise",
            "summary": "Do not force-push a shared branch.",
            "risks": 2,
            "target": "anthropic/claude",
            "billing": "stored login that issues an API key (metered API usage)",
            "durationMs": 3_200,
            "attempts": 1,
            "inputTokens": 2_400,
            "outputTokens": 600,
            "cleared": ["high_risk"],
            "shortened": ["diff"],
            "display": "summary",
            "advice": "1. Assessment\nDo not force-push.\n\n6. Recommendation status: revise",
        }});
        let answered = card(&call, Some(&result(advice.clone(), "framed text", false)));
        assert_eq!(
            answered.title,
            "advisor · risk assessment → revise · anthropic/claude · 3.2s"
        );
        assert_eq!(
            answered.text,
            "Do not force-push a shared branch.\n2 risks raised · satisfied: high risk"
        );
        assert!(answered.detail.starts_with("1. Assessment"));
        assert!(
            answered.detail.ends_with(
                "— stored login that issues an API key (metered API usage) · 2,400 in / 600 out tokens · context shortened: diff"
            ),
            "{}",
            answered.detail
        );
        assert!(!answered.open && !answered.is_error);

        // "Full" shows all of it without a key press.
        let mut full = advice;
        full["advisor"]["display"] = json!("full");
        let shown = card(&call, Some(&result(full, "framed text", false)));
        assert!(shown.open);
        assert_eq!(shown.text, shown.detail);

        // No advice: the reason, as an error.
        let failed = card(
            &call,
            Some(&result(
                json!({}),
                "Advisor unavailable (rate-limited): slow down.",
                true,
            )),
        );
        assert!(failed.is_error);
        assert!(failed.title.ends_with("no advice"));
        // A pause is the user's to answer, so it is never folded.
        let paused = card(
            &call,
            Some(&result(
                json!({ "advisor": { "paused": true } }),
                "Work is paused until the user decides. /advisor override",
                false,
            )),
        );
        assert!(paused.open);
        assert!(paused.title.ends_with("paused for your decision"));
    }

    #[test]
    fn a_pause_is_put_to_the_user_as_a_question_with_four_answers() {
        let fixture = fixture("pause");
        let session = &fixture.session;
        let prompt = pause_prompt(&session.advisor.overview());
        assert_eq!(prompt.label, "Advisor unavailable");
        assert_eq!(
            prompt
                .options
                .iter()
                .map(|option| option.value.as_str())
                .collect::<Vec<_>>(),
            ["retry", "override", "off", "stop"]
        );
        // Leaving it paused changes nothing and says what can be done later.
        assert_eq!(report(pause_answer(session, "stop")), PAUSED_HINT);
        // Turning the advisor off is saved and tells the model to go on.
        report(command(
            session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        report(command(session, "on", true));
        match pause_answer(session, "off") {
            Outcome::Resume { prompt, .. } => assert_eq!(prompt, OFF_PROMPT),
            other => panic!("{other:?}"),
        }
        assert!(!session.advisor.overview().settings.enabled);
    }

    #[test]
    fn independent_review_and_the_revision_limit_are_settings_like_any_other() {
        let fixture = fixture("independence");
        let advisor = &fixture.session.advisor;
        let mut panel = Panel::open(advisor);
        // The default: two steps where it matters.
        assert_eq!(
            value(&panel, "independentReview"),
            "Significant consultations"
        );
        select(&mut panel, "independentReview");
        let help = panel.view().detail[0].1.clone();
        for expected in [
            "only then is it shown what the primary model proposes",
            "two requests",
        ] {
            assert!(help.contains(expected), "{expected}: {help}");
        }
        press(&fixture, &mut panel, KeyCode::Right);
        assert_eq!(
            advisor.overview().settings.independent_review,
            Independence::Always
        );
        assert_eq!(value(&panel, "independentReview"), "Every consultation");
        press(&fixture, &mut panel, KeyCode::Right);
        assert_eq!(
            advisor.overview().settings.independent_review,
            Independence::Off
        );

        assert_eq!(value(&panel, "maxRevisionRounds"), "3");
        select(&mut panel, "maxRevisionRounds");
        assert!(
            panel
                .view()
                .detail
                .iter()
                .any(|(_, line)| line.contains("neither model gets the last word")),
            "{:?}",
            panel.view().detail
        );
        press(&fixture, &mut panel, KeyCode::Left);
        assert_eq!(advisor.overview().settings.max_revision_rounds, 2);

        // The same two settings by key, with their spellings forgiven and
        // their mistakes refused.
        let session = &fixture.session;
        let saved = report(command(
            session,
            "set independent-review significant",
            false,
        ));
        assert!(
            saved.starts_with("independentReview = significant"),
            "{saved}"
        );
        assert_eq!(
            advisor.overview().settings.independent_review,
            Independence::Significant
        );
        let refused = error(command(session, "set independentReview sometimes", false));
        assert_eq!(
            refused,
            "independentReview is one of significant, always, off."
        );
        report(command(session, "set max_revision_rounds 5", false));
        assert_eq!(advisor.overview().settings.max_revision_rounds, 5);
        let refused = error(command(session, "set maxRevisionRounds 0", false));
        assert!(refused.contains("from 1 to 10"), "{refused}");
        let listed = report(command(session, "settings", false));
        for expected in [
            "independentReview",
            "maxRevisionRounds",
            "triggers.response",
        ] {
            assert!(listed.contains(expected), "{expected}: {listed}");
        }

        // Answering objections is a trigger: on under Balanced, shown as
        // enforced, and the user's to switch under Custom.
        panel.refresh(advisor);
        let answers = panel
            .rows
            .iter()
            .find(|row| row.key == "triggers.response")
            .expect("row");
        assert_eq!(answers.value, "On");
        assert!(
            answers.help.contains("Enforced by GoshCoder"),
            "{}",
            answers.help
        );
    }

    #[test]
    fn a_two_step_review_and_the_answer_to_it_are_shown_as_they_happened() {
        let fixture = fixture("two-step-reports");
        let session = &fixture.session;
        report(command(
            session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        report(command(session, "on", true));
        let consulted = session
            .advisor
            .consult_by_user(
                "Is the retry loop sound?",
                &crate::agent::CancellationToken::default(),
            )
            .expect("advice");
        // The same record as the primary model's two-step consultation
        // would leave.
        let record = Record {
            origin: Origin::Primary,
            status: "revise".to_owned(),
            requests: 2,
            proposal: "Retry forever with a fixed delay.".to_owned(),
            independent: "The loop has no upper bound that I can see.".to_owned(),
            workspace: "3 file-changing calls recorded in this task; workspace state 1a2b3c"
                .to_owned(),
            ..consulted.record.clone()
        };
        let answer = ResponseRecord {
            consultation: record.id,
            stance: "reject".to_owned(),
            explanation: "The user asked for unbounded retries in the issue, so a cap would break the requirement".to_owned(),
            settled: true,
            ..ResponseRecord::default()
        };
        let full = record_report(&record, std::slice::from_ref(&answer));
        let order = [
            "independent assessment first",
            "Requests: 2 (its own assessment of the evidence first, then the proposal)",
            "Given on: 3 file-changing calls recorded in this task; workspace state 1a2b3c",
            "What the primary model proposed\nRetry forever with a fixed delay.",
            "The advisor's independent assessment (written before it was shown the proposal)\nThe loop has no upper bound that I can see.",
            "Its evaluation of the proposal\n1. Assessment",
            "The primary model rejected this: The user asked for unbounded retries",
        ];
        let mut from = 0;
        for expected in order {
            let at = full[from..]
                .find(expected)
                .unwrap_or_else(|| panic!("missing, or out of order: {expected:?} in\n{full}"));
            from += at + expected.len();
        }
        let listed = history_report(
            std::slice::from_ref(&record),
            std::slice::from_ref(&answer),
            false,
        );
        assert!(listed.contains("independent assessment first"), "{listed}");
        assert!(
            listed.contains("The primary model rejected this"),
            "{listed}"
        );
        // An adoption at the planning checkpoint is not the end of it.
        let owed = answer_line(&ResponseRecord {
            stance: "adopt".to_owned(),
            settled: false,
            ..answer.clone()
        });
        assert!(
            owed.contains("adopted this (the corrected plan goes back to the advisor)"),
            "{owed}"
        );
    }

    #[test]
    fn an_unanswered_recommendation_and_stale_evidence_show_in_the_status() {
        let fixture = fixture("open-advice");
        let session = &fixture.session;
        report(command(
            session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        report(command(session, "on", true));
        let mut overview = session.advisor.overview();
        let quiet = status_report(&overview);
        for absent in ["Review  ", "Checks  ", "Last answer", "revision round"] {
            assert!(!quiet.contains(absent), "{absent}: {quiet}");
        }

        overview.snapshot.objection = Some(Objection::new(
            4,
            Status::Revise,
            "The retry loop has no upper bound.",
            false,
        ));
        overview.snapshot.rounds = 2;
        overview.snapshot.review = Some(crate::advisor_policy::Review {
            consultation: 3,
            passed: true,
            current: false,
        });
        overview.snapshot.checks_stale = true;
        overview.last_response = Some(ResponseRecord {
            consultation: 2,
            stance: "adopt_partly".to_owned(),
            explanation: "Kept the cache, dropped the second index as advised".to_owned(),
            settled: true,
            ..ResponseRecord::default()
        });
        let status = status_report(&overview);
        for expected in [
            "Now             #4 `revise` not yet answered by the primary model; file changes are held: The retry loop has no upper bound.",
            "revision round 2 of 3",
            "Review          #3 passed · stale: the files changed after it",
            "Checks          stale: the last test or build ran before the latest change",
            "Last answer     #2 adopted in part by the primary model: Kept the cache",
        ] {
            assert!(status.contains(expected), "{expected}:\n{status}");
        }
        let lines = sidebar(&overview)
            .into_iter()
            .map(|line| line.value)
            .collect::<Vec<_>>();
        for expected in [
            "#4 revise · unanswered",
            "review #3 stale · files changed",
            "checks stale · rerun",
        ] {
            assert!(
                lines.iter().any(|line| line == expected),
                "{expected}: {lines:?}"
            );
        }

        // An escalation is the user's, and reads that way.
        overview.snapshot.objection = Some(Objection::new(
            5,
            Status::Escalate,
            "Dropping the table cannot be undone.",
            false,
        ));
        let status = status_report(&overview);
        assert!(
            status.contains("#5 asks for your decision; file changes are held: Dropping the table"),
            "{status}"
        );
        assert!(
            sidebar(&overview)
                .iter()
                .any(|line| line.value == "#5 asks for your decision")
        );
    }

    /// A session whose advisor never agrees, stopped at its first `revise`.
    fn standoff(name: &str) -> Fixture {
        let directory = temp_dir(name);
        let catalog = test_support::catalog(
            test_support::store_with_login("openrouter"),
            &[("OPENAI_API_KEY", PRIMARY_KEY)],
        );
        let model = test_support::first_model(&catalog, "openrouter");
        let mut store = Store::in_memory();
        for (key, value) in [
            ("enabled", json!(true)),
            ("provider", json!("openrouter")),
            ("model", json!(model)),
            ("auth", json!("oauth-login")),
            ("independentReview", json!("off")),
            ("maxRevisionRounds", json!(1)),
        ] {
            store.set(Scope::Global, key, value).expect("setting");
        }
        let (responder, _) = test_support::responder(test_support::always(test_support::REVISE));
        let session = runtime::prepare_session_with_advisor(
            &catalog,
            SessionConfig {
                model_ref: format!("openai/{}", test_support::first_model(&catalog, "openai")),
                workdir: directory.clone(),
                enable_tools: true,
                no_session: true,
                quiet: true,
                advisor: AdvisorUse::Settings,
                ..SessionConfig::default()
            },
            Some(responder),
            Vec::new(),
            Some(store),
        )
        .expect("session");
        let fixture = Fixture {
            session,
            directory,
            model,
        };
        let tool = fixture
            .session
            .runtime
            .agent()
            .state()
            .tools
            .into_iter()
            .find(|tool| tool.name == advisor::TOOL_NAME)
            .expect("the consult tool");
        let result = (tool.execute)(
            crate::agent::CancellationToken::default(),
            "call-1".to_owned(),
            [
                ("category".to_owned(), json!("architecture")),
                ("reason".to_owned(), json!("layout")),
                ("objective".to_owned(), json!("lay out the importer")),
                ("proposed_approach".to_owned(), json!("one large module")),
            ]
            .into_iter()
            .collect(),
            std::sync::Arc::new(|_| {}),
        )
        .expect("advice");
        assert!(result.terminate, "the run stops for the user");
        fixture
    }

    #[test]
    fn a_disagreement_is_put_to_the_user_with_both_positions_and_real_choices() {
        let fixture = standoff("standoff-ui");
        let session = &fixture.session;
        let overview = session.advisor.overview();
        assert!(overview.snapshot.standoff);

        // The question is about the disagreement, not about an outage.
        let prompt = pause_prompt(&overview);
        assert_eq!(prompt.label, "The models disagree");
        assert_eq!(
            prompt
                .options
                .iter()
                .map(|option| (option.label.as_str(), option.value.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Keep the primary model's approach", "override"),
                ("Allow more rounds", "retry"),
                ("Turn the advisor off", "off"),
                ("Decide myself", "stop"),
            ]
        );
        assert_eq!(report(pause_answer(session, "stop")), STANDOFF_HINT);

        // Both positions are in the status and on the side.
        let status = report(command(session, "status", true));
        for expected in [
            "stopped for your decision: the two models have not agreed after 1 round of revision",
            "Primary model proposed: one large module",
            "Advisor answered `revise`: The plan skips input validation.",
            "Neither position has been chosen for you",
            "/advisor override",
        ] {
            assert!(status.contains(expected), "{expected}:\n{status}");
        }
        assert!(
            sidebar(&overview)
                .iter()
                .any(|line| line.value == "models disagree · your decision")
        );

        // Allowing more rounds says how many, and what happens after.
        match command(session, "retry", true) {
            Outcome::Resume { notice, prompt } => {
                assert!(notice.contains("1 more revision round allowed"), "{notice}");
                assert_eq!(prompt, STANDOFF_RETRY_PROMPT);
            }
            other => panic!("{other:?}"),
        }
        assert!(!session.advisor.overview().snapshot.standoff);

        // Keeping the primary model's approach is the user's decision, and
        // is recorded as the override it is.
        let fixture = standoff("standoff-override");
        let session = &fixture.session;
        match pause_answer(session, "override") {
            Outcome::Resume { notice, prompt } => {
                assert!(
                    notice.contains("without the advisor's agreement"),
                    "{notice}"
                );
                assert_eq!(prompt, STANDOFF_OVERRIDE_PROMPT);
            }
            other => panic!("{other:?}"),
        }
        let overview = session.advisor.overview();
        assert!(!overview.snapshot.standoff);
        assert_eq!(overview.snapshot.overrides, 1);
        assert!(overview.standoff.is_none());
    }

    #[test]
    fn the_cards_show_independence_objections_and_answers() {
        let call = llm::ToolCall {
            id: "call-1".to_owned(),
            name: advisor::TOOL_NAME.to_owned(),
            arguments: [("category".to_owned(), json!("planning"))]
                .into_iter()
                .collect(),
            ..llm::ToolCall::default()
        };
        let result =
            |name: &str, details: Value, text: &str, is_error: bool| llm::ToolResultMessage {
                role: "toolResult".to_owned(),
                tool_call_id: "call-1".to_owned(),
                tool_name: name.to_owned(),
                content: vec![llm::ContentBlock::text(text)],
                details: Some(details),
                usage: None,
                added_tool_names: Vec::new(),
                is_error,
                timestamp: 0,
            };
        let advice = json!({ "advisor": {
            "status": "revise",
            "summary": "The plan skips input validation.",
            "risks": 1,
            "target": "anthropic/claude",
            "billing": "stored login that issues an API key (metered API usage)",
            "durationMs": 9_000,
            "attempts": 3,
            "requests": 2,
            "inputTokens": 5_000,
            "outputTokens": 900,
            "display": "summary",
            "advice": "1. Assessment\nValidate first.",
            "independent": "The importer reads paths from user input.",
            "answer": "reconsult",
            "enforced": true,
        }});
        let shown = card(
            &call,
            Some(&result(advisor::TOOL_NAME, advice.clone(), "framed", false)),
        );
        assert_eq!(
            shown.text,
            "The plan skips input validation.\n1 risk raised · assessed independently before seeing the proposal\nThe corrected plan goes back to the advisor, or the primary model records why not; file changes are held until then."
        );
        assert!(
            shown.detail.starts_with(
                "Independent assessment (written before the proposal was shown)\nThe importer reads paths from user input.\n\nEvaluation of the proposal\n1. Assessment"
            ),
            "{}",
            shown.detail
        );
        // Two requests are the two steps; the third send was a retry.
        assert!(
            shown.detail.ends_with("· 1 retry · 2 requests"),
            "{}",
            shown.detail
        );

        // A disagreement that reached the limit is never folded away.
        let mut stopped = advice.clone();
        stopped["advisor"]["paused"] = json!(true);
        stopped["advisor"]["standoff"] = json!("Both positions.\nYour options");
        stopped["advisor"]["answer"] = Value::Null;
        let shown = card(
            &call,
            Some(&result(advisor::TOOL_NAME, stopped, "framed", false)),
        );
        assert_eq!(
            shown.title,
            "advisor · planning → revise · stopped for your decision"
        );
        assert!(shown.open);
        assert!(shown.text.starts_with("Both positions."));
        assert!(shown.detail.contains("Independent assessment"));

        // A final review refused on stale results says so, not "no advice".
        let refused = card(
            &call,
            Some(&result(
                advisor::TOOL_NAME,
                json!({}),
                "Advisor gate: no request was sent. A final review needs current evidence.",
                true,
            )),
        );
        assert!(
            refused
                .title
                .ends_with("not sent: the evidence is out of date"),
            "{}",
            refused.title
        );

        // The primary model's answer, in its words.
        let answer = llm::ToolCall {
            id: "call-2".to_owned(),
            name: advisor::RESPONSE_TOOL_NAME.to_owned(),
            arguments: [
                ("decision".to_owned(), json!("reject")),
                (
                    "explanation".to_owned(),
                    json!("The user ruled validation out of scope for this change in their first message"),
                ),
            ]
            .into_iter()
            .collect(),
            ..llm::ToolCall::default()
        };
        assert_eq!(response_card(&answer, None).text, "recording…");
        let recorded = response_card(
            &answer,
            Some(&result(
                advisor::RESPONSE_TOOL_NAME,
                json!({ "advisor": { "response": {
                    "consultation": 3, "stance": "reject", "settled": true,
                }}}),
                "Recorded.",
                false,
            )),
        );
        assert_eq!(recorded.title, "advisor · #3 rejected by the primary model");
        assert!(
            recorded
                .text
                .starts_with("The user ruled validation out of scope")
        );
        assert!(
            recorded.open,
            "advice set aside is shown without a key press"
        );
        let mut adopt = answer.clone();
        adopt
            .arguments
            .insert("decision".to_owned(), json!("adopt"));
        let owed = response_card(
            &adopt,
            Some(&result(
                advisor::RESPONSE_TOOL_NAME,
                json!({ "advisor": { "response": {
                    "consultation": 3, "stance": "adopt", "settled": false,
                }}}),
                "Recorded.",
                false,
            )),
        );
        assert_eq!(owed.title, "advisor · #3 adopted by the primary model");
        assert!(
            owed.text.contains("goes back to the advisor"),
            "{}",
            owed.text
        );
        assert!(!owed.open);
        // An answer with no reasons is refused, and shown as that.
        let refused = response_card(
            &answer,
            Some(&result(
                advisor::RESPONSE_TOOL_NAME,
                json!({}),
                "Setting the advisor's recommendation aside needs a justification.",
                true,
            )),
        );
        assert_eq!(refused.title, "advisor · answer not recorded");
        assert!(refused.is_error);
    }

    #[test]
    fn nothing_the_interface_shows_contains_a_credential() {
        let fixture = fixture("secrets");
        let session = &fixture.session;
        report(command(
            session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        report(command(session, "on", true));
        let mut shown = vec![
            report(command(session, "status", true)),
            report(command(session, "settings", false)),
            report(command(session, "model", false)),
            screen(Panel::open(&session.advisor), 140, 60),
        ];
        let mut panel = Panel::open(&session.advisor);
        select(&mut panel, "auth");
        panel.handle_key(key(KeyCode::Enter));
        shown.push(screen(panel, 140, 40));
        shown.extend(
            sidebar(&session.advisor.overview())
                .into_iter()
                .map(|line| line.value),
        );
        for text in shown {
            for secret in [
                PRIMARY_KEY,
                "openrouter-metered",
                "subscription-access-token",
            ] {
                assert!(!text.contains(secret), "{secret} shown in:\n{text}");
            }
        }
    }

    #[test]
    fn arbitrator_settings_commands_sidebar_allowance_and_terminal_widths() {
        let fixture = fixture("arb-ui");
        let session = &fixture.session;
        report(command(
            session,
            &format!("model openrouter/{}", fixture.model),
            true,
        ));
        report(command(session, "on", true));

        // Disabled arbitrator occupies zero sidebar lines.
        assert!(arbitrator_sidebar(&session.advisor.overview()).is_empty());

        // Unsafe read-only agents MUST be refused as arbitrators.
        for unsafe_agent in ["antigravity", "kiro-cli", "opencode-cli"] {
            let outcome = command(
                session,
                &format!("arbitrator model {unsafe_agent}/default"),
                true,
            );
            let Outcome::Error(reply) = outcome else {
                panic!("{unsafe_agent} should return Outcome::Error, got {outcome:?}");
            };
            assert!(
                reply.to_lowercase().contains("read-only")
                    || reply.to_lowercase().contains("refuses"),
                "{unsafe_agent} should explain read-only refusal: {reply}"
            );
        }

        // Enable arbitrator and configure a valid model.
        report(command(
            session,
            &format!("arbitrator model openrouter/{}", fixture.model),
            true,
        ));
        report(command(session, "arbitrator on", true));
        let status = report(command(session, "arbitrator status", true));
        assert!(status.contains("Arbitrator: on"), "{status}");

        // Sidebar with multi-window reported allowance, rate-limited window, stale tag, and unavailable.
        let now_ms = 1_700_000_000_000i64;
        let multi = agents::AllowanceSnapshot {
            provider: "codex-cli".to_owned(),
            auth_scope: "codex-cli".to_owned(),
            kind: agents::AllowanceKind::Reported,
            plan_label: Some("pro".to_owned()),
            windows: vec![
                agents::AllowanceWindow::from_used_percent(
                    "5h",
                    38.0,
                    Some("in 2h 15m".to_owned()),
                    false,
                ),
                agents::AllowanceWindow::from_used_percent(
                    "7d",
                    16.0,
                    Some("in 4d".to_owned()),
                    false,
                ),
            ],
            note: None,
            fetched_at_ms: now_ms - 10_000,
            stale_after_ms: agents::DEFAULT_ALLOWANCE_STALE_MS,
        };
        let fresh_lines = allowance_lines(Some(&multi), true, now_ms);
        assert_eq!(fresh_lines.len(), 2);
        assert!(fresh_lines[0].value.contains("5h: 62% left"));
        assert!(fresh_lines[1].value.contains("7d: 84% left"));
        assert!(!fresh_lines[1].value.contains("stale"));

        // Stale snapshot marks itself stale explicitly.
        let stale_lines = allowance_lines(
            Some(&multi),
            true,
            now_ms + agents::DEFAULT_ALLOWANCE_STALE_MS + 60_000,
        );
        assert!(
            stale_lines.last().unwrap().value.contains("stale"),
            "{stale_lines:?}"
        );

        // Unavailable snapshot never fabricates percentages.
        let unavail = agents::AllowanceSnapshot::unavailable("copilot-cli", "unavailable via ACP");
        let unavail_lines = allowance_lines(Some(&unavail), true, now_ms);
        assert_eq!(unavail_lines.len(), 1);
        assert_eq!(unavail_lines[0].value, "allowance: unavailable");
        assert!(!unavail_lines[0].value.contains('%'));

        // Verify sidebar sections for Advisor & Arbitrator render cleanly across widths.
        let overview = session.advisor.overview();
        let adv_lines = sidebar_with_allowance(&overview, Some(&multi), now_ms);
        let arb_lines = arbitrator_sidebar_with_allowance(&overview, Some(&unavail), now_ms);
        assert!(!adv_lines.is_empty());
        assert!(!arb_lines.is_empty());
        assert!(arb_lines.iter().any(|l| l.value.contains("standby")));
        assert!(
            arb_lines
                .iter()
                .any(|l| l.value == "allowance: unavailable")
        );

        // Render full chat UI with Advisor + Arbitrator sidebar at 80, 100, 120, and 160 cols.
        let mut combined_sidebar = vec![
            SidebarLine::title("GoshDOS overnight".to_owned()),
            SidebarLine::accent("muse-code/ember-1.1".to_owned()),
            SidebarLine::meta("agent sign-in · max thinking · normal".to_owned()),
            SidebarLine::blank(),
            SidebarLine::section("Context"),
            SidebarLine::progress(33),
            SidebarLine::meta("348,215 / 1,048,576 tokens"),
            SidebarLine::meta("33% context"),
            SidebarLine::meta("session: 1.8M tokens"),
        ];
        combined_sidebar.extend(fresh_lines);
        combined_sidebar.push(SidebarLine::blank());
        combined_sidebar.extend(adv_lines);
        combined_sidebar.push(SidebarLine::blank());
        combined_sidebar.extend(arb_lines);

        for (w, h) in [(80, 24), (100, 30), (120, 36), (160, 45)] {
            let mut app = crate::state::App::new();
            app.sidebar = combined_sidebar.clone();
            let backend = ratatui::backend::TestBackend::new(w, h);
            let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
            terminal
                .draw(|frame| crate::ui::draw(frame, &app))
                .expect("draw chat + sidebar");
        }
    }
}
