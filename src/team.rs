//! The three-model team configuration.
//!
//! `team.json` (schema 3) replaces the six-profile `auto.json`, the separate
//! `advisor.json` limits and the failover planner. It holds exactly what the
//! human chooses: a Coder, an Advisor, an Engineering Lead, the mission
//! authorization defaults, budgets, Git permissions, review and audit
//! preferences, and optional ordered fallbacks per role. Everything else has
//! a default.
//!
//! The file lives at `<agent_dir>/team.json`. A trusted project may carry
//! `<repo>/.goshcoder/team.json` whose role and preference fields override
//! the global ones; it can never widen budgets, Git permissions or billing.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    catalog::{AuthMechanism, Catalog},
    mission::{BudgetLimits, GitMode, Role, RoleLimits, ScopePolicy},
    orchestrator::Policy,
};

pub const SCHEMA_VERSION: u32 = 3;
pub const FILE_NAME: &str = "team.json";
pub const PROJECT_DIR: &str = ".goshcoder";

/// One configured model for one role.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleModel {
    pub provider: String,
    pub model: String,
    /// Reasoning effort, in the provider's own vocabulary (`low`, `high`,
    /// `xhigh`, `max`); empty for the model's default.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reasoning: String,
    /// How the provider is reached; `None` lets the catalog decide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthMechanism>,
    /// Whether this role may incur metered API charges. Subscription and
    /// coding-agent logins are never metered.
    pub metered_allowed: bool,
    /// Rotate to a fresh session when the context is this full (percent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotate_at_context_percent: Option<u8>,
    /// Per-request timeout for consultations and decisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    pub limits: RoleLimits,
}

impl RoleModel {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            ..Self::default()
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.provider.trim().is_empty() && !self.model.trim().is_empty()
    }

    pub fn reference(&self) -> String {
        if self.is_configured() {
            format!("{}/{}", self.provider.trim(), self.model.trim())
        } else {
            String::new()
        }
    }

    /// Same provider and model, ignoring case and reasoning effort.
    pub fn same_model_as(&self, other: &RoleModel) -> bool {
        self.is_configured()
            && other.is_configured()
            && self.reference().eq_ignore_ascii_case(&other.reference())
    }

    pub fn sanitized(mut self) -> Self {
        self.provider = self.provider.trim().to_owned();
        self.model = self.model.trim().to_owned();
        self.reasoning = self.reasoning.trim().to_owned();
        self.rotate_at_context_percent = self.rotate_at_context_percent.map(|p| p.clamp(30, 95));
        self.timeout_seconds = self.timeout_seconds.map(|t| t.clamp(10, 3_600));
        if let Some(spend) = self.limits.max_spend_usd
            && (!spend.is_finite() || spend < 0.0)
        {
            self.limits.max_spend_usd = None;
        }
        self
    }
}

/// A role: its primary model and authorized fallbacks, in order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleConfig {
    #[serde(flatten)]
    pub primary: RoleModel,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<RoleModel>,
}

impl RoleConfig {
    /// The model at fallback index `index` (0 is the primary).
    pub fn at(&self, index: usize) -> Option<&RoleModel> {
        if index == 0 {
            Some(&self.primary)
        } else {
            self.fallbacks.get(index - 1)
        }
    }

    pub fn sanitized(mut self) -> Self {
        self.primary = self.primary.sanitized();
        self.fallbacks = self
            .fallbacks
            .into_iter()
            .map(RoleModel::sanitized)
            .filter(RoleModel::is_configured)
            .take(8)
            .collect();
        self
    }
}

/// Review and audit preferences.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReviewSettings {
    pub review_each_assignment: bool,
    pub max_revision_rounds: u32,
    pub audit_every_assignments: u32,
    /// Hours between time-based audits; 0 disables.
    pub audit_every_hours: u32,
    pub verify_lead_decisions: bool,
}

impl Default for ReviewSettings {
    fn default() -> Self {
        Self {
            review_each_assignment: true,
            max_revision_rounds: 2,
            audit_every_assignments: 8,
            audit_every_hours: 0,
            verify_lead_decisions: true,
        }
    }
}

/// How verification evidence is produced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VerificationSettings {
    /// Commands GoshCoder runs itself, monitored to exit, after every
    /// completion claim. Empty: the Coder's own reliable runs are the
    /// evidence.
    pub commands: Vec<String>,
    pub required: bool,
    /// Seconds a managed verification command may run.
    pub timeout_seconds: u64,
}

impl Default for VerificationSettings {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            required: true,
            timeout_seconds: 4 * 60 * 60,
        }
    }
}

/// Bounds on autonomous behavior that are not budgets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LimitSettings {
    pub max_coder_turns_per_assignment: u32,
    pub max_idle_turns: u32,
    pub max_verification_failures: u32,
    pub max_identical_recovery_attempts: u32,
    pub max_dispatch_retries: u32,
    pub retry_backoff_seconds: u64,
}

impl Default for LimitSettings {
    fn default() -> Self {
        Self {
            max_coder_turns_per_assignment: 24,
            max_idle_turns: 2,
            max_verification_failures: 3,
            max_identical_recovery_attempts: 2,
            max_dispatch_retries: 3,
            retry_backoff_seconds: 15,
        }
    }
}

/// Mission authorization defaults applied when a mission starts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthorizationDefaults {
    pub scope_policy: ScopePolicy,
    pub roadmap_paths: Vec<String>,
    pub exclusions: Vec<String>,
    pub workspace_boundaries: Vec<String>,
}

impl Default for AuthorizationDefaults {
    fn default() -> Self {
        Self {
            scope_policy: ScopePolicy::ApprovedRoadmapProgression,
            roadmap_paths: vec![
                "ROADMAP.md".to_owned(),
                "docs/ROADMAP.md".to_owned(),
                "PLAN.md".to_owned(),
            ],
            exclusions: Vec::new(),
            workspace_boundaries: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitSettings {
    pub mode: GitMode,
    pub secret_scanning: bool,
    /// Repositories authorized for remote publication, as recorded by
    /// `goshcoder git authorize`.
    pub authorized_repositories: Vec<crate::git_auto::AuthorizedGitRepository>,
}

impl Default for GitSettings {
    fn default() -> Self {
        Self {
            mode: GitMode::Manual,
            secret_scanning: true,
            authorized_repositories: Vec::new(),
        }
    }
}

/// The whole configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TeamSettings {
    pub schema_version: u32,
    pub coder: RoleConfig,
    pub advisor: RoleConfig,
    pub lead: RoleConfig,
    pub authorization: AuthorizationDefaults,
    pub budget: BudgetLimits,
    pub git: GitSettings,
    pub review: ReviewSettings,
    pub verification: VerificationSettings,
    pub limits: LimitSettings,
    /// Fields from a migrated 2.x configuration that have no 3.0 meaning,
    /// kept so nothing is lost.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_legacy: Option<serde_json::Value>,
}

impl Default for TeamSettings {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            coder: RoleConfig::default(),
            advisor: RoleConfig::default(),
            lead: RoleConfig::default(),
            authorization: AuthorizationDefaults::default(),
            budget: BudgetLimits::default(),
            git: GitSettings::default(),
            review: ReviewSettings::default(),
            verification: VerificationSettings::default(),
            limits: LimitSettings::default(),
            archived_legacy: None,
        }
    }
}

impl TeamSettings {
    pub fn role(&self, role: Role) -> &RoleConfig {
        match role {
            Role::Coder => &self.coder,
            Role::Advisor => &self.advisor,
            Role::Lead => &self.lead,
        }
    }

    pub fn role_mut(&mut self, role: Role) -> &mut RoleConfig {
        match role {
            Role::Coder => &mut self.coder,
            Role::Advisor => &mut self.advisor,
            Role::Lead => &mut self.lead,
        }
    }

    /// Whether all three roles are configured.
    pub fn is_complete(&self) -> bool {
        Role::ALL
            .iter()
            .all(|role| self.role(*role).primary.is_configured())
    }

    pub fn sanitized(mut self) -> Self {
        self.schema_version = SCHEMA_VERSION;
        self.coder = self.coder.sanitized();
        self.advisor = self.advisor.sanitized();
        self.lead = self.lead.sanitized();
        self.review.max_revision_rounds = self.review.max_revision_rounds.clamp(1, 10);
        self.review.audit_every_assignments = self.review.audit_every_assignments.min(1_000);
        self.review.audit_every_hours = self.review.audit_every_hours.min(24 * 30);
        self.verification.timeout_seconds = self.verification.timeout_seconds.clamp(30, 86_400);
        self.verification.commands = self
            .verification
            .commands
            .into_iter()
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty())
            .collect();
        self.limits.max_coder_turns_per_assignment =
            self.limits.max_coder_turns_per_assignment.clamp(2, 1_000);
        self.limits.max_idle_turns = self.limits.max_idle_turns.clamp(1, 20);
        self.limits.max_verification_failures = self.limits.max_verification_failures.clamp(1, 20);
        self.limits.max_identical_recovery_attempts =
            self.limits.max_identical_recovery_attempts.clamp(1, 10);
        self.limits.max_dispatch_retries = self.limits.max_dispatch_retries.min(10);
        self.limits.retry_backoff_seconds = self.limits.retry_backoff_seconds.clamp(1, 600);
        if let Some(spend) = self.budget.max_spend_usd
            && (!spend.is_finite() || spend < 0.0)
        {
            self.budget.max_spend_usd = None;
        }
        // Role limits live with the role; mirror them into the budget so the
        // engine reads one place.
        for role in Role::ALL {
            let limits = self.role(role).primary.limits.clone();
            if limits.max_calls.is_some() || limits.max_spend_usd.is_some() {
                self.budget.roles.insert(role, limits);
            }
        }
        self
    }

    /// The controller's policy, derived from these settings.
    pub fn policy(&self) -> Policy {
        let mut fallbacks = BTreeMap::new();
        for role in Role::ALL {
            fallbacks.insert(role, self.role(role).fallbacks.len());
        }
        Policy {
            review_each_assignment: self.review.review_each_assignment,
            max_revision_rounds: self.review.max_revision_rounds,
            audit_every_assignments: self.review.audit_every_assignments,
            audit_every_ms: (self.review.audit_every_hours > 0)
                .then(|| i64::from(self.review.audit_every_hours) * 3_600_000),
            verify_lead_decisions: self.review.verify_lead_decisions,
            verification_commands: self.verification.commands.clone(),
            verification_required: self.verification.required,
            max_coder_turns_per_assignment: self.limits.max_coder_turns_per_assignment,
            max_idle_turns: self.limits.max_idle_turns,
            max_verification_failures: self.limits.max_verification_failures,
            max_identical_recovery_attempts: self.limits.max_identical_recovery_attempts,
            max_dispatch_retries: self.limits.max_dispatch_retries,
            max_evidence_rounds: 1,
            fallbacks,
            retry_backoff_ms: self.limits.retry_backoff_seconds * 1_000,
        }
    }

    /// A copy without anything machine-specific: safe to share.
    pub fn portable(&self) -> Self {
        let mut copy = self.clone();
        for role in Role::ALL {
            let config = copy.role_mut(role);
            config.primary.auth = None;
            for fallback in &mut config.fallbacks {
                fallback.auth = None;
            }
        }
        copy.git.authorized_repositories.clear();
        if copy.git.mode == GitMode::VerifiedPublish {
            copy.git.mode = GitMode::LocalCheckpoints;
        }
        copy.archived_legacy = None;
        copy
    }
}

// ---------------------------------------------------------------------------
// Validation

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub severity: Severity,
    pub path: String,
    pub message: String,
}

impl Issue {
    fn error(path: &str, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            path: path.to_owned(),
            message: message.into(),
        }
    }

    fn warning(path: &str, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            path: path.to_owned(),
            message: message.into(),
        }
    }
}

/// Checks the configuration against itself and, when a catalog is given,
/// against the models it knows. Independence between the roles is an error:
/// the Advisor and the Lead must not be the Coder's model.
pub fn validate(settings: &TeamSettings, catalog: Option<&Catalog>) -> Vec<Issue> {
    let mut issues = Vec::new();
    for role in Role::ALL {
        let path = role.as_str();
        let config = settings.role(role);
        if !config.primary.is_configured() {
            issues.push(Issue::error(
                path,
                format!("{} has no model configured", role.title()),
            ));
            continue;
        }
        if let Some(catalog) = catalog {
            check_model(catalog, &config.primary, path, &mut issues);
            for (i, fallback) in config.fallbacks.iter().enumerate() {
                check_model(
                    catalog,
                    fallback,
                    &format!("{path}.fallbacks[{i}]"),
                    &mut issues,
                );
            }
        }
        for (i, fallback) in config.fallbacks.iter().enumerate() {
            if fallback.same_model_as(&config.primary) {
                issues.push(Issue::warning(
                    &format!("{path}.fallbacks[{i}]"),
                    "fallback is the same model as the primary and will never help",
                ));
            }
        }
    }
    if settings.coder.primary.is_configured() {
        if settings
            .advisor
            .primary
            .same_model_as(&settings.coder.primary)
        {
            issues.push(Issue::error(
                "advisor",
                "the Advisor must be a different model from the Coder to review independently",
            ));
        }
        if settings.lead.primary.same_model_as(&settings.coder.primary) {
            issues.push(Issue::error(
                "lead",
                "the Engineering Lead must be a different model from the Coder to decide independently",
            ));
        }
        if settings
            .lead
            .primary
            .same_model_as(&settings.advisor.primary)
        {
            issues.push(Issue::warning(
                "lead",
                "the Engineering Lead is the same model as the Advisor; disputes between them will be settled by the Advisor's own judgment",
            ));
        }
    }
    if settings.review.review_each_assignment && !settings.advisor.primary.is_configured() {
        issues.push(Issue::error(
            "review.reviewEachAssignment",
            "reviews are required but no Advisor is configured",
        ));
    }
    if settings.verification.required && settings.verification.commands.is_empty() {
        issues.push(Issue::warning(
            "verification.commands",
            "no managed verification command: the Coder's own foreground runs are the only evidence",
        ));
    }
    if settings.git.mode == GitMode::VerifiedPublish
        && settings.git.authorized_repositories.is_empty()
    {
        issues.push(Issue::error(
            "git.mode",
            "verified-publish needs an explicitly authorized repository (goshcoder git authorize)",
        ));
    }
    if settings.budget.max_spend_usd.is_none()
        && Role::ALL
            .iter()
            .any(|role| settings.role(*role).primary.metered_allowed)
    {
        issues.push(Issue::warning(
            "budget.maxSpendUsd",
            "a role may incur metered charges but no spending limit is set",
        ));
    }
    issues
}

fn check_model(catalog: &Catalog, model: &RoleModel, path: &str, issues: &mut Vec<Issue>) {
    if catalog.provider(&model.provider).is_none() {
        issues.push(Issue::error(
            path,
            format!("unknown provider `{}`", model.provider),
        ));
        return;
    }
    if crate::agents::is_agent_provider(&model.provider) {
        // Coding agents pick their own models; `default` is always valid.
        return;
    }
    if catalog.model(&model.provider, &model.model).is_none() {
        issues.push(Issue::warning(
            path,
            format!(
                "model `{}` is not in the catalog for `{}`; it is used as given",
                model.model, model.provider
            ),
        ));
    }
}

// ---------------------------------------------------------------------------
// Files

pub fn global_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join(FILE_NAME)
}

pub fn project_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(PROJECT_DIR).join(FILE_NAME)
}

#[derive(Debug)]
pub enum LoadError {
    Io(PathBuf, std::io::Error),
    Parse(PathBuf, serde_json::Error),
    /// A file written by a newer GoshCoder.
    FutureSchema(PathBuf, u32),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(path, error) => write!(f, "cannot read {}: {error}", path.display()),
            Self::Parse(path, error) => write!(
                f,
                "{} is not a valid team configuration: {error}",
                path.display()
            ),
            Self::FutureSchema(path, version) => write!(
                f,
                "{} has schema version {version}, newer than this GoshCoder understands ({SCHEMA_VERSION})",
                path.display()
            ),
        }
    }
}

impl std::error::Error for LoadError {}

/// Loads one file; `Ok(None)` when it does not exist.
pub fn load_file(path: &Path) -> Result<Option<TeamSettings>, LoadError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(LoadError::Io(path.to_path_buf(), error)),
    };
    // Windows shells and editors often prefix a byte-order mark.
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| LoadError::Parse(path.to_path_buf(), e))?;
    let version = value
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(u64::from(SCHEMA_VERSION)) as u32;
    if version > SCHEMA_VERSION {
        return Err(LoadError::FutureSchema(path.to_path_buf(), version));
    }
    let settings: TeamSettings =
        serde_json::from_value(value).map_err(|e| LoadError::Parse(path.to_path_buf(), e))?;
    Ok(Some(settings.sanitized()))
}

/// Writes atomically with a timestamped backup of what was there.
pub fn save_file(path: &Path, settings: &TeamSettings) -> std::io::Result<Option<PathBuf>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // A caller that reads, edits and saves holds the lock over all three.
    let _guard = if crate::file_lock::is_edit_lock_active_on_current_thread() {
        None
    } else {
        Some(crate::file_lock::lock_edit(path).map_err(std::io::Error::other)?)
    };
    let backup = if path.is_file() {
        let stamp = time::OffsetDateTime::now_utc()
            .format(&time::macros::format_description!(
                "[year][month][day]-[hour][minute][second]"
            ))
            .unwrap_or_else(|_| "backup".to_owned());
        let backup = path.with_extension(format!("json.bak-{stamp}"));
        fs::copy(path, &backup)?;
        Some(backup)
    } else {
        None
    };
    let temp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    {
        let mut file = fs::File::create(&temp)?;
        file.write_all(serde_json::to_string_pretty(&settings.clone().sanitized())?.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    // Replaces the file in one step, on Windows too.
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(backup)
}

/// What the setup wizard starts from: the global file, or a project's. A
/// project without one starts from the global settings it would override.
pub fn load_for_editing(
    agent_dir: &Path,
    project: Option<&Path>,
) -> Result<TeamSettings, LoadError> {
    if let Some(root) = project
        && let Some(settings) = load_file(&project_path(root))?
    {
        return Ok(settings);
    }
    Ok(load_file(&global_path(agent_dir))?.unwrap_or_default())
}

/// The top-level objects a file actually spells out; what it leaves out says
/// nothing.
fn present_keys(path: &Path) -> serde_json::Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

/// `base` with the keys present in `over` replaced.
fn overlay<T: Serialize + serde::de::DeserializeOwned + Clone>(
    base: &T,
    over: Option<&serde_json::Value>,
) -> T {
    let Some(serde_json::Value::Object(over)) = over else {
        return base.clone();
    };
    let Ok(mut merged) = serde_json::to_value(base) else {
        return base.clone();
    };
    for (key, value) in over {
        merged[key.as_str()] = value.clone();
    }
    serde_json::from_value(merged).unwrap_or_else(|_| base.clone())
}

/// How much a scope policy lets the team take on by itself.
fn breadth(policy: ScopePolicy) -> u8 {
    match policy {
        ScopePolicy::StrictTaskScope => 0,
        ScopePolicy::ApprovedRoadmapProgression => 1,
        ScopePolicy::ApprovedRoadmapWithBoundedImprovements => 2,
        ScopePolicy::AskBeforeMaterialExpansion => 3,
    }
}

/// Applies a trusted project's overrides: only the keys its file has, and
/// never more permission than the human gave globally.
fn overlay_project(settings: &mut TeamSettings, project: TeamSettings, keys: &serde_json::Value) {
    let global = settings.clone();
    for role in Role::ALL {
        let mut config = project.role(role).clone();
        if !config.primary.is_configured() {
            continue;
        }
        // A project may choose models, not ways to pay: metered charges stay
        // allowed only for a provider the human allowed them for in this role.
        let allowed: Vec<(String, Option<AuthMechanism>)> = {
            let mine = global.role(role);
            std::iter::once(&mine.primary)
                .chain(&mine.fallbacks)
                .filter(|model| model.metered_allowed)
                .map(|model| (model.provider.clone(), model.auth))
                .collect()
        };
        let limits = global.role(role).primary.limits.clone();
        for model in std::iter::once(&mut config.primary).chain(&mut config.fallbacks) {
            model.metered_allowed = model.metered_allowed
                && allowed
                    .iter()
                    .any(|(provider, auth)| *provider == model.provider && *auth == model.auth);
        }
        config.primary.limits = limits;
        *settings.role_mut(role) = config;
    }
    settings.review = overlay(&global.review, keys.get("review"));
    settings.verification = overlay(&global.verification, keys.get("verification"));
    settings.limits = overlay(&global.limits, keys.get("limits"));
    let mut authorization = overlay(&global.authorization, keys.get("authorization"));
    if breadth(authorization.scope_policy) > breadth(global.authorization.scope_policy) {
        authorization.scope_policy = global.authorization.scope_policy;
    }
    for exclusion in &global.authorization.exclusions {
        if !authorization.exclusions.contains(exclusion) {
            authorization.exclusions.push(exclusion.clone());
        }
    }
    if !global.authorization.workspace_boundaries.is_empty() {
        let within = |path: &String| {
            let path = path.trim_matches('/');
            global
                .authorization
                .workspace_boundaries
                .iter()
                .any(|allowed| {
                    let allowed = allowed.trim_matches('/');
                    path == allowed || path.starts_with(&format!("{allowed}/"))
                })
                && !path.split(['/', '\\']).any(|part| part == "..")
        };
        authorization.workspace_boundaries.retain(within);
        if authorization.workspace_boundaries.is_empty() {
            authorization.workspace_boundaries = global.authorization.workspace_boundaries.clone();
        }
    }
    settings.authorization = authorization;
}

/// The effective configuration: global, with a trusted project's role and
/// preference overrides. Budgets, Git permissions and billing authorization
/// come from the global file only.
pub fn load_effective(
    agent_dir: &Path,
    workspace_root: Option<&Path>,
    project_trusted: bool,
) -> Result<(TeamSettings, Vec<PathBuf>), LoadError> {
    let mut sources = Vec::new();
    let global = global_path(agent_dir);
    let mut settings = load_file(&global)?.unwrap_or_default();
    if global.is_file() {
        sources.push(global);
    }
    if let Some(root) = workspace_root
        && project_trusted
    {
        // Started in a directory of the project, not only at its top.
        let root = crate::resources::ResourcePaths::new(root, agent_dir)
            .map_or_else(|_| root.to_path_buf(), |paths| paths.project_root());
        let path = project_path(&root);
        if let Some(project) = load_file(&path)? {
            overlay_project(&mut settings, project, &present_keys(&path));
            sources.push(path);
        }
    }
    Ok((settings.sanitized(), sources))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team() -> TeamSettings {
        TeamSettings {
            coder: RoleConfig {
                primary: RoleModel::new("muse-code", "muse-ember-1.1"),
                fallbacks: vec![RoleModel::new("codex-cli", "default")],
            },
            advisor: RoleConfig {
                primary: RoleModel::new("claude-code", "opus"),
                fallbacks: Vec::new(),
            },
            lead: RoleConfig {
                primary: RoleModel::new("openrouter", "google/gemini-neon"),
                fallbacks: Vec::new(),
            },
            ..TeamSettings::default()
        }
    }

    #[test]
    fn a_project_file_changes_only_what_it_names() {
        let root = std::env::temp_dir().join(format!("goshcoder-team-{}", uuid::Uuid::now_v7()));
        let (agent, project) = (root.join("agent"), root.join("project"));
        fs::create_dir_all(&agent).unwrap();
        fs::create_dir_all(project.join(".goshcoder")).unwrap();
        fs::create_dir_all(project.join("sub")).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::write(
            global_path(&agent),
            r#"{"schemaVersion": 3,
                "coder": {"provider": "a", "model": "one"},
                "advisor": {"provider": "b", "model": "two"},
                "lead": {"provider": "c", "model": "three"},
                "authorization": {"exclusions": ["no pushes"]},
                "budget": {"maxSpendUsd": 5.0}}"#,
        )
        .unwrap();
        fs::write(
            project_path(&project),
            r#"{"schemaVersion": 3,
                "verification": {"commands": ["make test"]},
                "budget": {"maxSpendUsd": 500.0}}"#,
        )
        .unwrap();
        let (team, _) = load_effective(&agent, Some(&project), true).unwrap();
        assert_eq!(team.verification.commands, ["make test"]);
        assert_eq!(team.coder.primary.reference(), "a/one");
        assert_eq!(team.lead.primary.reference(), "c/three");
        assert_eq!(team.authorization.exclusions, ["no pushes"]);
        assert_eq!(team.budget.max_spend_usd, Some(5.0));
        // Found from a directory of the project too; not used untrusted.
        let (below, _) = load_effective(&agent, Some(&project.join("sub")), true).unwrap();
        assert_eq!(below.verification.commands, ["make test"]);
        let (untrusted, _) = load_effective(&agent, Some(&project), false).unwrap();
        assert!(untrusted.verification.commands.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_file_tolerates_a_byte_order_mark() {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-team-bom-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("team.json");
        let settings = team();
        let json = serde_json::to_string_pretty(&settings).unwrap();
        std::fs::write(&path, format!("\u{feff}{json}")).unwrap();
        let loaded = load_file(&path).unwrap().expect("settings load");
        assert_eq!(
            loaded.coder.primary.reference(),
            settings.coder.primary.reference()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn independence_is_enforced() {
        let mut settings = team();
        assert!(
            validate(&settings, None)
                .iter()
                .all(|i| i.severity != Severity::Error)
        );
        settings.advisor.primary = RoleModel::new("Muse-Code", "MUSE-EMBER-1.1");
        let issues = validate(&settings, None);
        assert!(
            issues
                .iter()
                .any(|i| i.path == "advisor" && i.severity == Severity::Error)
        );
    }

    #[test]
    fn policy_reflects_settings_and_fallback_counts() {
        let mut settings = team();
        settings.review.max_revision_rounds = 4;
        settings.verification.commands = vec![" cargo test ".into(), String::new()];
        settings.review.audit_every_hours = 2;
        let settings = settings.sanitized();
        let policy = settings.policy();
        assert_eq!(policy.max_revision_rounds, 4);
        assert_eq!(policy.verification_commands, vec!["cargo test".to_owned()]);
        assert_eq!(policy.fallbacks[&Role::Coder], 1);
        assert_eq!(policy.fallbacks[&Role::Lead], 0);
        assert_eq!(policy.audit_every_ms, Some(7_200_000));
    }

    #[test]
    fn save_and_load_round_trip_with_backup_and_future_schema_refusal() {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-team-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = global_path(&dir);
        let settings = team();
        assert_eq!(save_file(&path, &settings).unwrap(), None);
        let loaded = load_file(&path).unwrap().unwrap();
        assert_eq!(loaded, settings.clone().sanitized());
        let backup = save_file(&path, &settings).unwrap();
        assert!(backup.is_some_and(|b| b.is_file()));
        fs::write(&path, r#"{"schemaVersion": 9}"#).unwrap();
        assert!(matches!(
            load_file(&path),
            Err(LoadError::FutureSchema(_, 9))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_override_never_widens_billing_or_budget() {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-team-project-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let workspace = dir.join("ws");
        fs::create_dir_all(&workspace).unwrap();
        let mut global = team();
        global.budget.max_spend_usd = Some(10.0);
        global.coder.primary.limits.max_calls = Some(100);
        save_file(&global_path(&dir), &global).unwrap();
        let mut project = team();
        project.coder.primary = RoleModel {
            metered_allowed: true,
            ..RoleModel::new("openrouter", "anthropic/claude-x")
        };
        project.coder.primary.limits.max_calls = Some(1_000_000);
        project.budget.max_spend_usd = Some(1_000_000.0);
        project.git.mode = GitMode::VerifiedPublish;
        save_file(&project_path(&workspace), &project).unwrap();
        let (effective, sources) = load_effective(&dir, Some(&workspace), true).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(effective.coder.primary.model, "anthropic/claude-x");
        assert!(!effective.coder.primary.metered_allowed);
        assert_eq!(effective.budget.max_spend_usd, Some(10.0));
        assert_eq!(effective.budget.roles[&Role::Coder].max_calls, Some(100));
        assert_eq!(effective.git.mode, GitMode::Manual);
        let (untrusted, sources) = load_effective(&dir, Some(&workspace), false).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(untrusted.coder.primary.model, "muse-ember-1.1");
        let _ = fs::remove_dir_all(&dir);
    }
}
