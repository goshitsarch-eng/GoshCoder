//! Auto Mode configuration, engineering profiles, classification rubrics,
//! policies, budgets, validation, and two-layer persistence.
//!
//! Configuration follows GoshCoder's established trust and persistence model:
//! - Global configuration lives in `<agent_dir>/auto.json` (`0o600`, atomic write).
//! - Optional project overrides live in `<project_root>/.goshcoder/auto.json`
//!   (`0o644`) and are **only** loaded or written when `config::is_project_trusted`
//!   is true.
//! - Operating mode defaults to [`OperatingMode::Manual`] (disabled) for both
//!   new and upgraded installations.
//! - Portable profile/rubric bundles strip all credential/auth metadata on
//!   export and strictly reject any embedded secrets on import.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    advisor::{self, Scope},
    agents,
    catalog::{AuthMechanism, Catalog},
    config,
    decision::{
        DEFAULT_MAX_INPUT_BYTES, DecisionProvider, MAX_API_BODY_BYTES, MAX_DECISION_RETRIES,
        OPENROUTER_DEFAULT_MODEL, OpenRouterSurface, TYPESAFE_DEFAULT_MODEL, is_jev_router_model,
        resolve_endpoint,
    },
    providers, stream,
};

/// Settings filename in `<agent_dir>/` and `<project>/.goshcoder/`.
pub const CONFIG_FILE: &str = "auto.json";
/// Current Auto Mode configuration schema version (v2 in GoshCoder 2.4.0;
/// migrates v0 and v1 2.3.x configurations seamlessly without losing settings).
pub const SCHEMA_VERSION: u32 = 2;
/// Hard cap on configuration file size (512 KiB).
pub const MAX_CONFIG_BYTES: usize = 512 * 1024;
/// Upper bound on profiles per configuration to keep UI and Jev Choice sets bounded.
pub const MAX_PROFILES: usize = 64;
/// Upper bound on custom rubric rules.
pub const MAX_RUBRIC_RULES: usize = 128;

// ---------------------------------------------------------------------------
// Operating Modes & Enums

/// Top-level Auto Mode operating mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperatingMode {
    /// Existing GoshCoder behavior: no automatic classification or lifecycle transitions.
    #[default]
    Manual,
    /// Jev evaluates and recommends; user approves consequential orchestration changes.
    Assisted,
    /// Jev evaluates and GoshCoder automatically applies permitted transitions within policy.
    Full,
}

impl OperatingMode {
    pub const ALL: [Self; 3] = [Self::Manual, Self::Assisted, Self::Full];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Assisted => "assisted",
            Self::Full => "full",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Assisted => "Assisted Auto",
            Self::Full => "Full Auto",
        }
    }

    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Manual)
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "manual" | "off" | "disabled" => Some(Self::Manual),
            "assisted" | "assisted-auto" | "assist" => Some(Self::Assisted),
            "full" | "full-auto" | "auto" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Supported initial & lifecycle task categories (15 categories).
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TaskCategory {
    #[default]
    GeneralQuestion,
    SimpleModification,
    RoutineImplementation,
    NewApplication,
    ProjectContinuation,
    BugInvestigation,
    ComplexDebugging,
    ArchitecturePlanning,
    Refactoring,
    PerformanceOptimization,
    TestingVerification,
    Documentation,
    IndependentAudit,
    FeatureFreezeHardening,
    ReleasePreparation,
}

impl TaskCategory {
    pub const ALL: [Self; 15] = [
        Self::GeneralQuestion,
        Self::SimpleModification,
        Self::RoutineImplementation,
        Self::NewApplication,
        Self::ProjectContinuation,
        Self::BugInvestigation,
        Self::ComplexDebugging,
        Self::ArchitecturePlanning,
        Self::Refactoring,
        Self::PerformanceOptimization,
        Self::TestingVerification,
        Self::Documentation,
        Self::IndependentAudit,
        Self::FeatureFreezeHardening,
        Self::ReleasePreparation,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GeneralQuestion => "general_question",
            Self::SimpleModification => "simple_modification",
            Self::RoutineImplementation => "routine_implementation",
            Self::NewApplication => "new_application",
            Self::ProjectContinuation => "project_continuation",
            Self::BugInvestigation => "bug_investigation",
            Self::ComplexDebugging => "complex_debugging",
            Self::ArchitecturePlanning => "architecture_planning",
            Self::Refactoring => "refactoring",
            Self::PerformanceOptimization => "performance_optimization",
            Self::TestingVerification => "testing_verification",
            Self::Documentation => "documentation",
            Self::IndependentAudit => "independent_audit",
            Self::FeatureFreezeHardening => "feature_freeze_hardening",
            Self::ReleasePreparation => "release_preparation",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::GeneralQuestion => "General question",
            Self::SimpleModification => "Simple code modification",
            Self::RoutineImplementation => "Routine implementation",
            Self::NewApplication => "New application development",
            Self::ProjectContinuation => "Existing project continuation",
            Self::BugInvestigation => "Bug investigation",
            Self::ComplexDebugging => "Complex debugging",
            Self::ArchitecturePlanning => "Architecture and planning",
            Self::Refactoring => "Refactoring",
            Self::PerformanceOptimization => "Performance optimization",
            Self::TestingVerification => "Testing and verification",
            Self::Documentation => "Documentation",
            Self::IndependentAudit => "Independent engineering audit",
            Self::FeatureFreezeHardening => "Feature-freeze hardening",
            Self::ReleasePreparation => "Release preparation",
        }
    }

    pub const fn default_description(self) -> &'static str {
        match self {
            Self::GeneralQuestion => {
                "Explaining code, answering technical questions, or providing guidance without modifying project files"
            }
            Self::SimpleModification => {
                "Small isolated edit, typo fix, config tweak, or single-function adjustment with low risk"
            }
            Self::RoutineImplementation => {
                "Ordinary feature or component implementation with clear requirements and standard tests"
            }
            Self::NewApplication => {
                "Designing and building a new application, subsystem, or multi-component service from scratch"
            }
            Self::ProjectContinuation => {
                "Advancing a multi-stage roadmap or continuing substantial ongoing development in an existing repository"
            }
            Self::BugInvestigation => {
                "Diagnosing and fixing a localized, reproducible defect with straightforward root cause"
            }
            Self::ComplexDebugging => {
                "Investigating concurrency, memory, distributed, flaky, or deep cross-module failures"
            }
            Self::ArchitecturePlanning => {
                "System design, API contracts, major migrations, tradeoffs, or architectural blueprints"
            }
            Self::Refactoring => {
                "Restructuring modules, interfaces, or abstractions while preserving external behavior"
            }
            Self::PerformanceOptimization => {
                "Profiling, benchmarking, reducing latency/CPU/memory overhead, or fixing scalability bottlenecks"
            }
            Self::TestingVerification => {
                "Writing comprehensive automated, integration, stress, soak, or regression test suites"
            }
            Self::Documentation => {
                "Writing or updating READMEs, architecture guides, references, changelogs, or worked examples"
            }
            Self::IndependentAudit => {
                "Fresh independent engineering review of architecture, correctness, security, tests, and evidence"
            }
            Self::FeatureFreezeHardening => {
                "Fixing confirmed audit defects, eliminating edge-case bugs, and locking down reliability without adding features"
            }
            Self::ReleasePreparation => {
                "Version bumping, final verification gates, changelog, packaging checks, and release readiness"
            }
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace([' ', '-'], "_");
        Self::ALL
            .into_iter()
            .find(|category| category.as_str() == normalized)
    }

    /// Whether a category normally requires substantive engineering work rather
    /// than a quick answer.
    pub const fn is_substantive_engineering(self) -> bool {
        !matches!(self, Self::GeneralQuestion)
    }
}

/// Risk level for classification and confidence thresholds.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum RiskLevel {
    #[default]
    Low,
    Moderate,
    High,
    Critical,
}

impl RiskLevel {
    pub const ALL: [Self; 4] = [Self::Low, Self::Moderate, Self::High, Self::Critical];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Moderate => "moderate",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }

    pub const fn from_score(score: f64) -> Self {
        if score >= 2.5 {
            Self::Critical
        } else if score >= 1.5 {
            Self::High
        } else if score >= 0.5 {
            Self::Moderate
        } else {
            Self::Low
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "moderate" | "medium" => Some(Self::Moderate),
            "high" => Some(Self::High),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// How context is handled at a transition checkpoint.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextStrategy {
    #[default]
    Continue,
    Compact,
    FreshSession,
}

impl ContextStrategy {
    pub const ALL: [Self; 3] = [Self::Continue, Self::Compact, Self::FreshSession];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Compact => "compact",
            Self::FreshSession => "fresh_session",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Continue => "Continue",
            Self::Compact => "Compact",
            Self::FreshSession => "Fresh session",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-'], "_")
            .as_str()
        {
            "continue" | "keep" => Some(Self::Continue),
            "compact" | "summarize" => Some(Self::Compact),
            "fresh_session" | "fresh" | "rotate" => Some(Self::FreshSession),
            _ => None,
        }
    }
}

/// Functional role of an engineering profile in the lifecycle.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileRole {
    Simple,
    #[default]
    Sustained,
    Architecture,
    Specialist,
    Audit,
    Hardening,
    Custom,
}

impl ProfileRole {
    pub const ALL: [Self; 7] = [
        Self::Simple,
        Self::Sustained,
        Self::Architecture,
        Self::Specialist,
        Self::Audit,
        Self::Hardening,
        Self::Custom,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Sustained => "sustained",
            Self::Architecture => "architecture",
            Self::Specialist => "specialist",
            Self::Audit => "audit",
            Self::Hardening => "hardening",
            Self::Custom => "custom",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "simple" => Some(Self::Simple),
            "sustained" | "development" | "dev" => Some(Self::Sustained),
            "architecture" | "planning" => Some(Self::Architecture),
            "specialist" | "escalation" => Some(Self::Specialist),
            "audit" | "independent-audit" => Some(Self::Audit),
            "hardening" | "optimization" => Some(Self::Hardening),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// Completion bar enforced for a profile.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompletionPolicy {
    #[default]
    Standard,
    VerifiedEvidence,
    AuditRequired,
}

impl CompletionPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::VerifiedEvidence => "verified-evidence",
            Self::AuditRequired => "audit-required",
        }
    }
}

/// What happens if the Jev decision engine fails or returns low confidence.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DecisionFailurePolicy {
    #[default]
    RetainCurrent,
    ConservativeFallback,
    Pause,
}

impl DecisionFailurePolicy {
    pub const ALL: [Self; 3] = [Self::RetainCurrent, Self::ConservativeFallback, Self::Pause];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RetainCurrent => "retain-current",
            Self::ConservativeFallback => "conservative-fallback",
            Self::Pause => "pause",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "retain-current" | "retain" => Some(Self::RetainCurrent),
            "conservative-fallback" | "fallback" => Some(Self::ConservativeFallback),
            "pause" => Some(Self::Pause),
            _ => None,
        }
    }
}

/// What happens if the independent context summarizer fails.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SummarizerFailurePolicy {
    #[default]
    Pause,
    AbortTransition,
    AuthoritativeStateOnly,
}

impl SummarizerFailurePolicy {
    pub const ALL: [Self; 3] = [
        Self::Pause,
        Self::AbortTransition,
        Self::AuthoritativeStateOnly,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::AbortTransition => "abort-transition",
            Self::AuthoritativeStateOnly => "authoritative-state-only",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "pause" => Some(Self::Pause),
            "abort-transition" | "abort" => Some(Self::AbortTransition),
            "authoritative-state-only" | "state-only" => Some(Self::AuthoritativeStateOnly),
            _ => None,
        }
    }
}

/// What happens when a configured usage budget is exhausted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BudgetExhaustedAction {
    #[default]
    Pause,
    ApplyAuthorizedFallback,
}

impl BudgetExhaustedAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::ApplyAuthorizedFallback => "apply-authorized-fallback",
        }
    }
}

// ---------------------------------------------------------------------------
// Configuration Structs

/// A pinned `(provider, model, thinking, auth)` target for any role.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleTarget {
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub thinking: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthMechanism>,
}

impl RoleTarget {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        thinking: impl Into<String>,
        auth: Option<AuthMechanism>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            thinking: thinking.into(),
            auth,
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

    /// Strips pinned auth when exporting portable templates without credentials.
    pub fn portable(&self) -> Self {
        Self {
            provider: self.provider.clone(),
            model: self.model.clone(),
            thinking: self.thinking.clone(),
            auth: None,
        }
    }
}

/// Per-role or per-profile resource budget limits.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleBudget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Metered API spend limit in USD. Never applied to or fabricated for
    /// subscription/coding-agent sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_spend_usd: Option<f64>,
}

impl RoleBudget {
    pub fn sanitized(mut self) -> Self {
        if let Some(spend) = self.max_spend_usd
            && (!spend.is_finite() || spend < 0.0)
        {
            self.max_spend_usd = None;
        }
        self
    }
}

/// Jev decision-engine settings (Section 6).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionSettings {
    pub provider: DecisionProvider,
    pub openrouter_surface: OpenRouterSurface,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthMechanism>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub long_context: bool,
    pub timeout_seconds: u64,
    pub max_retries: u32,
    pub confidence_threshold: f64,
    pub high_impact_confidence_threshold: f64,
    pub noul_yes_threshold: f64,
    pub noul_no_threshold: f64,
    pub max_decisions_per_task: u32,
    pub max_decisions_per_session: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_decision_spend_usd: Option<f64>,
    pub min_interval_seconds: u64,
    pub max_input_bytes: usize,
    pub on_failure: DecisionFailurePolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conservative_fallback_profile: Option<String>,
    pub cache_enabled: bool,
    /// Must be explicitly true before shadow evaluation sends historical session
    /// content to an external provider.
    pub allow_shadow_external: bool,
}

impl Default for DecisionSettings {
    fn default() -> Self {
        Self {
            provider: DecisionProvider::TypeSafe,
            openrouter_surface: OpenRouterSurface::Decisions,
            model: TYPESAFE_DEFAULT_MODEL.to_owned(),
            auth: None,
            endpoint: None,
            long_context: false,
            timeout_seconds: 15,
            max_retries: 2,
            confidence_threshold: 0.65,
            high_impact_confidence_threshold: 0.80,
            noul_yes_threshold: 0.70,
            noul_no_threshold: 0.30,
            max_decisions_per_task: 24,
            max_decisions_per_session: 120,
            max_decision_spend_usd: None,
            min_interval_seconds: 5,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            on_failure: DecisionFailurePolicy::RetainCurrent,
            conservative_fallback_profile: None,
            cache_enabled: true,
            allow_shadow_external: false,
        }
    }
}

impl DecisionSettings {
    pub fn sanitized(mut self) -> Self {
        self.model = self.model.trim().to_owned();
        if self.model.is_empty() {
            self.model = match self.provider {
                DecisionProvider::TypeSafe => TYPESAFE_DEFAULT_MODEL.to_owned(),
                DecisionProvider::OpenRouter => OPENROUTER_DEFAULT_MODEL.to_owned(),
            };
        }
        self.endpoint = self
            .endpoint
            .map(|e| e.trim().to_owned())
            .filter(|e| !e.is_empty());
        self.timeout_seconds = self.timeout_seconds.clamp(2, 120);
        self.max_retries = self.max_retries.min(MAX_DECISION_RETRIES);
        self.confidence_threshold = if self.confidence_threshold.is_finite() {
            self.confidence_threshold.clamp(0.10, 0.99)
        } else {
            0.65
        };
        self.high_impact_confidence_threshold = if self.high_impact_confidence_threshold.is_finite()
        {
            self.high_impact_confidence_threshold
                .clamp(self.confidence_threshold, 0.99)
        } else {
            0.80_f64.max(self.confidence_threshold)
        };
        self.noul_yes_threshold = if self.noul_yes_threshold.is_finite() {
            self.noul_yes_threshold.clamp(0.51, 0.99)
        } else {
            0.70
        };
        self.noul_no_threshold = if self.noul_no_threshold.is_finite() {
            self.noul_no_threshold.clamp(0.01, 0.49)
        } else {
            0.30
        };
        self.max_decisions_per_task = self.max_decisions_per_task.min(500);
        self.max_decisions_per_session = self.max_decisions_per_session.min(2000);
        if self.max_decisions_per_task > 0 && self.max_decisions_per_session > 0 {
            self.max_decisions_per_session = self
                .max_decisions_per_session
                .max(self.max_decisions_per_task);
        }
        if let Some(spend) = self.max_decision_spend_usd
            && (!spend.is_finite() || spend < 0.0)
        {
            self.max_decision_spend_usd = None;
        }
        self.min_interval_seconds = self.min_interval_seconds.min(3600);
        self.max_input_bytes = self
            .max_input_bytes
            .clamp(4 * 1024, MAX_API_BODY_BYTES.min(512 * 1024));
        self.conservative_fallback_profile = self
            .conservative_fallback_profile
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self
    }

    pub fn to_http_config(&self) -> crate::decision::HttpJevConfig {
        crate::decision::HttpJevConfig {
            provider: self.provider,
            surface: self.openrouter_surface,
            model: self.model.clone(),
            endpoint: self.endpoint.clone(),
            required_auth: self.auth,
            long_context: self.long_context,
            timeout: std::time::Duration::from_secs(self.timeout_seconds),
            max_retries: self.max_retries,
            max_input_bytes: self.max_input_bytes,
        }
    }
}

/// Independently configurable context summarization role settings (Section 12).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SummarizerSettings {
    pub enabled: bool,
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthMechanism>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub thinking: String,
    pub max_input_bytes: usize,
    pub target_summary_tokens: u32,
    pub timeout_seconds: u64,
    pub max_retries: u32,
    pub on_failure: SummarizerFailurePolicy,
    pub max_calls_per_task: u32,
    pub max_calls_per_session: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_spend_usd: Option<f64>,
    /// External coding-agent summarization is off by default; native API models
    /// are preferred so the summarizer never receives shell/file/MCP tools.
    pub allow_agent_bridge: bool,
}

impl Default for SummarizerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: String::new(),
            model: String::new(),
            auth: None,
            thinking: "off".to_owned(),
            max_input_bytes: 256 * 1024,
            target_summary_tokens: 1_500,
            timeout_seconds: 90,
            max_retries: 2,
            on_failure: SummarizerFailurePolicy::Pause,
            max_calls_per_task: 12,
            max_calls_per_session: 60,
            max_spend_usd: None,
            allow_agent_bridge: false,
        }
    }
}

impl SummarizerSettings {
    pub fn is_configured(&self) -> bool {
        !self.provider.trim().is_empty() && !self.model.trim().is_empty()
    }

    pub fn target(&self) -> RoleTarget {
        RoleTarget {
            provider: self.provider.clone(),
            model: self.model.clone(),
            thinking: self.thinking.clone(),
            auth: self.auth,
        }
    }

    pub fn sanitized(mut self) -> Self {
        self.provider = self.provider.trim().to_owned();
        self.model = self.model.trim().to_owned();
        self.thinking = self.thinking.trim().to_owned();
        self.max_input_bytes = self.max_input_bytes.clamp(8 * 1024, 2 * 1024 * 1024);
        self.target_summary_tokens = self.target_summary_tokens.clamp(300, 8_000);
        self.timeout_seconds = self.timeout_seconds.clamp(10, 300);
        self.max_retries = self.max_retries.min(5);
        self.max_calls_per_task = self.max_calls_per_task.min(200);
        self.max_calls_per_session = self.max_calls_per_session.min(1_000);
        if self.max_calls_per_task > 0 && self.max_calls_per_session > 0 {
            self.max_calls_per_session = self.max_calls_per_session.max(self.max_calls_per_task);
        }
        if let Some(spend) = self.max_spend_usd
            && (!spend.is_finite() || spend < 0.0)
        {
            self.max_spend_usd = None;
        }
        self
    }
}

/// Reusable user-configured engineering profile (Section 8).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EngineeringProfile {
    pub name: String,
    pub description: String,
    pub role: ProfileRole,
    pub categories: Vec<TaskCategory>,
    pub min_complexity: u8,
    pub max_complexity: u8,
    pub executor: RoleTarget,
    pub advisor_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisor: Option<RoleTarget>,
    pub advisor_policy: advisor::Policy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisor_max_per_task: Option<u32>,
    /// Optional explicit fallback advisor used if the primary advisor is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_fallback: Option<RoleTarget>,
    /// Explicit opt-in permitting the configured arbitrator to act as a temporary
    /// substitute advisor on primary advisor unavailability (barred from
    /// self-arbitrating its own disputed verdicts). Default: `false`.
    #[serde(default)]
    pub allow_arbitrator_as_substitute_advisor: bool,
    /// Optional per-profile advisor timeout in seconds (10..=1800).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_timeout_seconds: Option<u32>,
    /// Optional per-profile bounded retry count on retryable advisor failures (0..=5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_retries: Option<u32>,
    /// Explicit opt-in allowing bounded retries on advisor request timeouts.
    #[serde(default)]
    pub advisor_retry_on_timeout: bool,
    /// Optional per-profile behavior when the advisor is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_on_unavailable: Option<advisor::Unavailable>,
    pub arbitrator_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arbitrator: Option<RoleTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arbitrator_max_per_task: Option<u32>,
    pub ralph_enabled: bool,
    pub ralph_max_iterations: i64,
    pub ralph_reflect_every: i64,
    pub ralph_items_per_iteration: i64,
    pub context_policy: ContextStrategy,
    pub verification_required: bool,
    pub audit_eligible: bool,
    pub completion_policy: CompletionPolicy,
    pub budget: RoleBudget,
    /// Explicitly authorized fallback profile names (ordered by preference).
    pub fallback_profiles: Vec<String>,
    /// Must be explicitly true to permit falling back to a profile with a
    /// different billing arrangement (e.g. subscription -> metered API).
    pub allow_billing_change_on_fallback: bool,
}

impl Default for EngineeringProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            role: ProfileRole::Sustained,
            categories: Vec::new(),
            min_complexity: 1,
            max_complexity: 5,
            executor: RoleTarget::default(),
            advisor_enabled: false,
            advisor: None,
            advisor_policy: advisor::Policy::Balanced,
            advisor_max_per_task: None,
            advisor_fallback: None,
            allow_arbitrator_as_substitute_advisor: false,
            advisor_timeout_seconds: None,
            advisor_retries: None,
            advisor_retry_on_timeout: false,
            advisor_on_unavailable: None,
            arbitrator_enabled: false,
            arbitrator: None,
            arbitrator_max_per_task: None,
            ralph_enabled: false,
            ralph_max_iterations: 50,
            ralph_reflect_every: 5,
            ralph_items_per_iteration: 1,
            context_policy: ContextStrategy::Continue,
            verification_required: true,
            audit_eligible: true,
            completion_policy: CompletionPolicy::Standard,
            budget: RoleBudget::default(),
            fallback_profiles: Vec::new(),
            allow_billing_change_on_fallback: false,
        }
    }
}

impl EngineeringProfile {
    pub fn sanitized(mut self) -> Self {
        self.name = sanitize_profile_name(&self.name);
        self.description = self.description.trim().to_owned();
        self.min_complexity = self.min_complexity.clamp(1, 5);
        self.max_complexity = self.max_complexity.clamp(self.min_complexity, 5);
        self.advisor_timeout_seconds = self.advisor_timeout_seconds.map(|s| s.clamp(10, 1_800));
        self.advisor_retries = self.advisor_retries.map(|r| r.min(5));
        self.ralph_max_iterations = self.ralph_max_iterations.clamp(0, 10_000);
        self.ralph_reflect_every = self.ralph_reflect_every.clamp(0, 500);
        self.ralph_items_per_iteration = self.ralph_items_per_iteration.clamp(0, 100);
        self.budget = self.budget.sanitized();
        self.fallback_profiles = self
            .fallback_profiles
            .into_iter()
            .map(|name| sanitize_profile_name(&name))
            .filter(|name| !name.is_empty() && name != &self.name)
            .collect();
        self
    }

    pub fn portable(&self) -> Self {
        let mut copy = self.clone();
        copy.executor = copy.executor.portable();
        copy.advisor = copy.advisor.as_ref().map(RoleTarget::portable);
        copy.advisor_fallback = copy.advisor_fallback.as_ref().map(RoleTarget::portable);
        copy.arbitrator = copy.arbitrator.as_ref().map(RoleTarget::portable);
        copy
    }
}

/// Validates and normalizes a profile identifier to `[a-z0-9_-]{1,48}`.
pub fn sanitize_profile_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().to_ascii_lowercase().chars() {
        let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            ch
        } else if ch.is_whitespace() {
            '-'
        } else {
            continue;
        };
        if out.len() >= 48 {
            break;
        }
        out.push(mapped);
    }
    out.trim_matches(['-', '_']).to_owned()
}

/// Complexity rubric level entry (1..=5).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ComplexityRubricLevel {
    pub level: u8,
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
}

impl Default for ComplexityRubricLevel {
    fn default() -> Self {
        Self {
            level: 1,
            name: "Trivial".to_owned(),
            description: String::new(),
            default_profile: None,
        }
    }
}

/// One user-defined classification rubric mapping rule (Section 9).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RubricRule {
    pub name: String,
    pub categories: Vec<TaskCategory>,
    pub min_complexity: u8,
    pub max_complexity: u8,
    pub min_risk: RiskLevel,
    pub max_risk: RiskLevel,
    /// Optional project type tags (e.g. `"rust"`, `"os"`, `"web"`, `"cli"`). Empty = any.
    pub project_types: Vec<String>,
    pub target_profile: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_advisor: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_ralph: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_strategy: Option<ContextStrategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_audit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escalation_profile: Option<String>,
}

impl RubricRule {
    pub fn matches(
        &self,
        category: TaskCategory,
        complexity: u8,
        risk: RiskLevel,
        project_type: &str,
    ) -> bool {
        if !self.categories.is_empty() && !self.categories.contains(&category) {
            return false;
        }
        let min_c = self.min_complexity.clamp(1, 5);
        let max_c = if self.max_complexity == 0 {
            5
        } else {
            self.max_complexity.clamp(min_c, 5)
        };
        if complexity < min_c || complexity > max_c {
            return false;
        }
        if risk < self.min_risk || risk > self.max_risk {
            return false;
        }
        if !self.project_types.is_empty() {
            let pt = project_type.trim().to_ascii_lowercase();
            if !self
                .project_types
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&pt))
            {
                return false;
            }
        }
        true
    }
}

/// Complete customizable classification rubric (Section 9).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ClassificationRubric {
    pub category_descriptions: BTreeMap<TaskCategory, String>,
    pub complexity_levels: Vec<ComplexityRubricLevel>,
    pub risk_descriptions: BTreeMap<RiskLevel, String>,
    pub rules: Vec<RubricRule>,
}

impl Default for ClassificationRubric {
    fn default() -> Self {
        let category_descriptions = TaskCategory::ALL
            .into_iter()
            .map(|c| (c, c.default_description().to_owned()))
            .collect();
        let complexity_levels = vec![
            ComplexityRubricLevel {
                level: 1,
                name: "Trivial".to_owned(),
                description: "Small, well-understood changes or direct questions with limited consequences".to_owned(),
                default_profile: None,
            },
            ComplexityRubricLevel {
                level: 2,
                name: "Routine".to_owned(),
                description: "Ordinary implementation, localized debugging, documentation, and standard tests".to_owned(),
                default_profile: None,
            },
            ComplexityRubricLevel {
                level: 3,
                name: "Substantial".to_owned(),
                description: "Multiple components, extended iterative implementation, or meaningful system integration".to_owned(),
                default_profile: None,
            },
            ComplexityRubricLevel {
                level: 4,
                name: "Advanced".to_owned(),
                description: "Complex architecture, concurrency, difficult debugging, or strict correctness requirements".to_owned(),
                default_profile: None,
            },
            ComplexityRubricLevel {
                level: 5,
                name: "Specialist".to_owned(),
                description: "High-consequence engineering problems requiring premium reasoning and independent review".to_owned(),
                default_profile: None,
            },
        ];
        let mut risk_descriptions = BTreeMap::new();
        risk_descriptions.insert(
            RiskLevel::Low,
            "Read-only, documentation, or easily reversible isolated edits".to_owned(),
        );
        risk_descriptions.insert(
            RiskLevel::Moderate,
            "Standard feature or bug fix affecting internal modules with test coverage".to_owned(),
        );
        risk_descriptions.insert(
            RiskLevel::High,
            "Cross-subsystem changes, persistence/schema, concurrency, auth, or public API contracts".to_owned(),
        );
        risk_descriptions.insert(
            RiskLevel::Critical,
            "Security boundaries, destructive migrations, release artifacts, or unrecoverable state".to_owned(),
        );
        Self {
            category_descriptions,
            complexity_levels,
            risk_descriptions,
            rules: Vec::new(),
        }
    }
}

impl ClassificationRubric {
    pub fn sanitized(mut self) -> Self {
        for cat in TaskCategory::ALL {
            self.category_descriptions
                .entry(cat)
                .or_insert_with(|| cat.default_description().to_owned());
        }
        if self.complexity_levels.len() != 5 {
            self.complexity_levels = Self::default().complexity_levels;
        }
        for (idx, level) in self.complexity_levels.iter_mut().enumerate() {
            level.level = (idx + 1) as u8;
            if level.description.trim().is_empty() {
                level.description = Self::default().complexity_levels[idx].description.clone();
            }
        }
        if self.rules.len() > MAX_RUBRIC_RULES {
            self.rules.truncate(MAX_RUBRIC_RULES);
        }
        for rule in &mut self.rules {
            rule.min_complexity = rule.min_complexity.clamp(1, 5);
            rule.max_complexity = rule.max_complexity.clamp(rule.min_complexity, 5);
            if rule.max_risk < rule.min_risk {
                rule.max_risk = rule.min_risk;
            }
            rule.target_profile = sanitize_profile_name(&rule.target_profile);
            rule.escalation_profile = rule
                .escalation_profile
                .as_deref()
                .map(sanitize_profile_name)
                .filter(|s| !s.is_empty());
        }
        self
    }

    /// Returns the first matching rubric rule, if any.
    pub fn match_rule(
        &self,
        category: TaskCategory,
        complexity: u8,
        risk: RiskLevel,
        project_type: &str,
    ) -> Option<&RubricRule> {
        self.rules
            .iter()
            .find(|rule| rule.matches(category, complexity, risk, project_type))
    }
}

/// Automatic context rotation policy with hysteresis and cooldowns (Section 16).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextRotationPolicy {
    pub enabled: bool,
    /// Active context occupancy percent triggering `Compact`.
    pub compact_at_percent: u8,
    /// Active context occupancy percent triggering `FreshSession`.
    pub fresh_session_at_percent: u8,
    /// Hysteresis drop percent required before re-triggering on occupancy.
    pub hysteresis_percent: u8,
    /// Minimum turns between automatic context rotations.
    pub cooldown_turns: u32,
    /// Minimum wall-clock seconds between automatic context rotations.
    pub cooldown_seconds: u64,
    /// Hard cap on automatic context rotations per task.
    pub max_rotations_per_task: u32,
    pub rotate_on_phase_change: bool,
    pub rotate_on_profile_change: bool,
    /// Obsolete debugging turns before recommending context cleanup.
    pub stale_debugging_turns: u32,
}

impl Default for ContextRotationPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            compact_at_percent: 70,
            fresh_session_at_percent: 85,
            hysteresis_percent: 10,
            cooldown_turns: 3,
            cooldown_seconds: 120,
            max_rotations_per_task: 8,
            rotate_on_phase_change: true,
            rotate_on_profile_change: false,
            stale_debugging_turns: 6,
        }
    }
}

impl ContextRotationPolicy {
    pub fn sanitized(mut self) -> Self {
        self.compact_at_percent = self.compact_at_percent.clamp(30, 95);
        self.fresh_session_at_percent = self
            .fresh_session_at_percent
            .clamp(self.compact_at_percent.saturating_add(5).min(98), 99);
        self.hysteresis_percent = self.hysteresis_percent.clamp(2, 30);
        self.cooldown_turns = self.cooldown_turns.clamp(1, 100);
        self.cooldown_seconds = self.cooldown_seconds.min(86_400);
        self.max_rotations_per_task = self.max_rotations_per_task.clamp(1, 200);
        self.stale_debugging_turns = self.stale_debugging_turns.clamp(2, 100);
        self
    }
}

/// Periodic independent engineering audit policy (Section 18).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuditPolicy {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardening_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_profile: Option<String>,
    /// Trigger an independent audit after this many completed Ralph iterations (0 = off).
    pub every_n_ralph_iterations: u64,
    /// Trigger an independent audit after this many elapsed development minutes (0 = off).
    pub every_n_minutes: u64,
    /// Trigger when at least this many verified substantive code files changed since
    /// the last completed audit/hardening checkpoint (0 = off).
    pub min_verified_changed_files: usize,
    /// Minimum substantive development turns required between routine independent audits
    /// (bypassed only by critical findings or explicit user requests).
    #[serde(default = "default_min_development_turns_between_audits")]
    pub min_development_turns_between_audits: u32,
    /// Minimum elapsed development minutes required between routine independent audits
    /// after a prior audit/hardening cycle (bypassed only by critical findings or explicit
    /// user requests). 0 disables the time-based cooldown.
    #[serde(default = "default_min_development_minutes_between_audits")]
    pub min_development_minutes_between_audits: u64,
    pub on_major_milestone: bool,
    pub on_release_readiness: bool,
    pub two_stage_independent: bool,
    pub suspend_feature_development: bool,
    pub max_audits_per_task: u32,
    pub max_hardening_cycles: u32,
}

fn default_min_development_turns_between_audits() -> u32 {
    4
}

fn default_min_development_minutes_between_audits() -> u64 {
    30
}

impl Default for AuditPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            audit_profile: None,
            hardening_profile: None,
            return_profile: None,
            every_n_ralph_iterations: 10,
            every_n_minutes: 0,
            min_verified_changed_files: 6,
            min_development_turns_between_audits: default_min_development_turns_between_audits(),
            min_development_minutes_between_audits: default_min_development_minutes_between_audits(
            ),
            on_major_milestone: true,
            on_release_readiness: true,
            two_stage_independent: true,
            suspend_feature_development: true,
            max_audits_per_task: 5,
            max_hardening_cycles: 3,
        }
    }
}

impl AuditPolicy {
    pub fn sanitized(mut self) -> Self {
        self.audit_profile = self
            .audit_profile
            .as_deref()
            .map(sanitize_profile_name)
            .filter(|s| !s.is_empty());
        self.hardening_profile = self
            .hardening_profile
            .as_deref()
            .map(sanitize_profile_name)
            .filter(|s| !s.is_empty());
        self.return_profile = self
            .return_profile
            .as_deref()
            .map(sanitize_profile_name)
            .filter(|s| !s.is_empty());
        self.min_development_turns_between_audits =
            self.min_development_turns_between_audits.min(500);
        self.min_development_minutes_between_audits =
            self.min_development_minutes_between_audits.min(1_440);
        self.max_audits_per_task = self.max_audits_per_task.min(50);
        self.max_hardening_cycles = self.max_hardening_cycles.min(20);
        self
    }
}

/// Configurable provider rate-limit recovery policy with bounded backoff,
/// `Retry-After` respect, visible countdowns, and strict billing isolation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RateLimitRecoveryPolicy {
    pub enabled: bool,
    /// Maximum bounded retry attempts on temporary provider rate limits / overloads.
    pub max_retries: u32,
    /// Initial exponential backoff delay in seconds when no `Retry-After` hint is present.
    pub initial_backoff_seconds: u64,
    /// Maximum delay in seconds for any single backoff wait.
    pub max_backoff_seconds: u64,
    /// Honor official `Retry-After` / `Retry-After-Ms` headers and provider reset hints
    /// (clamped to `max_backoff_seconds`).
    pub respect_retry_after: bool,
    /// Maximum cumulative wait time in seconds across retries of a single turn.
    pub max_total_wait_seconds: u64,
    /// Automatically continue the interrupted turn on the same provider after waiting.
    pub auto_continue_after_wait: bool,
    /// Never silently fall back to a previous provider or metered API billing when rate-limited.
    pub never_fallback_to_metered: bool,
}

impl Default for RateLimitRecoveryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 6,
            initial_backoff_seconds: 5,
            max_backoff_seconds: 300,
            respect_retry_after: true,
            max_total_wait_seconds: 900,
            auto_continue_after_wait: true,
            never_fallback_to_metered: true,
        }
    }
}

impl RateLimitRecoveryPolicy {
    pub fn sanitized(mut self) -> Self {
        self.max_retries = self.max_retries.min(20);
        self.initial_backoff_seconds = self.initial_backoff_seconds.clamp(1, 300);
        self.max_backoff_seconds = self
            .max_backoff_seconds
            .clamp(self.initial_backoff_seconds, 1_800);
        self.max_total_wait_seconds = self
            .max_total_wait_seconds
            .clamp(self.max_backoff_seconds, 7_200);
        self
    }
}

/// Specialist escalation policy (Section 19).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EscalationPolicy {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub specialist_profile: Option<String>,
    pub consecutive_failures_threshold: u32,
    pub unproductive_turns_threshold: u32,
    pub max_escalations_per_task: u32,
    pub cooldown_turns: u32,
    pub return_after_resolved: bool,
}

impl Default for EscalationPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            specialist_profile: None,
            consecutive_failures_threshold: 3,
            unproductive_turns_threshold: 4,
            max_escalations_per_task: 3,
            cooldown_turns: 3,
            return_after_resolved: true,
        }
    }
}

impl EscalationPolicy {
    pub fn sanitized(mut self) -> Self {
        self.specialist_profile = self
            .specialist_profile
            .as_deref()
            .map(sanitize_profile_name)
            .filter(|s| !s.is_empty());
        self.consecutive_failures_threshold = self.consecutive_failures_threshold.clamp(2, 20);
        self.unproductive_turns_threshold = self.unproductive_turns_threshold.clamp(2, 30);
        self.max_escalations_per_task = self.max_escalations_per_task.min(20);
        self.cooldown_turns = self.cooldown_turns.clamp(1, 50);
        self
    }
}

/// Independent budgets across all orchestration roles (Section 23).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BudgetPolicy {
    pub executor: RoleBudget,
    pub advisor: RoleBudget,
    pub arbitrator: RoleBudget,
    pub decision_engine: RoleBudget,
    pub summarizer: RoleBudget,
    pub specialist: RoleBudget,
    pub audits: RoleBudget,
    pub total_task: RoleBudget,
    pub on_exhausted: BudgetExhaustedAction,
}

impl BudgetPolicy {
    pub fn sanitized(mut self) -> Self {
        self.executor = self.executor.sanitized();
        self.advisor = self.advisor.sanitized();
        self.arbitrator = self.arbitrator.sanitized();
        self.decision_engine = self.decision_engine.sanitized();
        self.summarizer = self.summarizer.sanitized();
        self.specialist = self.specialist.sanitized();
        self.audits = self.audits.sanitized();
        self.total_task = self.total_task.sanitized();
        self
    }
}

/// Root Auto Mode configuration document (`auto.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AutoSettings {
    pub version: u32,
    pub mode: OperatingMode,
    pub decision: DecisionSettings,
    pub summarizer: SummarizerSettings,
    pub profiles: BTreeMap<String, EngineeringProfile>,
    pub rubric: ClassificationRubric,
    pub rotation: ContextRotationPolicy,
    pub audit: AuditPolicy,
    pub escalation: EscalationPolicy,
    pub budgets: BudgetPolicy,
    /// Configurable provider rate-limit recovery policy (bounded backoff, Retry-After,
    /// visible countdowns, and safe same-provider continuation).
    #[serde(default)]
    pub rate_limit_recovery: RateLimitRecoveryPolicy,
    /// Optional default profile name when a task starts and no specific rule matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// Allow Auto Mode to operate in non-interactive `goshcoder run` when enabled.
    pub non_interactive: bool,
    /// Maximum wait duration (in seconds) for long-running background jobs /
    /// QEMU / sanitizer suites before recording an unconfirmed timeout (default 4h).
    #[serde(default = "default_background_max_wait_seconds")]
    pub background_max_wait_seconds: u64,
    /// Optional selected preset identifier (e.g. `"tiered-ai-engineering"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Deterministic automated Git checkpointing and remote publication policy (2.4.0).
    #[serde(default)]
    pub git: crate::git_auto::GitAutomationSettings,
    /// Intelligent subscription exhaustion and provider failover policy (2.4.0).
    #[serde(default)]
    pub failover: crate::failover::FailoverSettings,
    /// Persistent mission scope & roadmap authorization defaults (2.4.0).
    #[serde(default)]
    pub mission_scope: crate::mission_scope::MissionScopeSettings,
    /// Bounded autonomous continuation turns allowed within a single hardening
    /// cycle before explicitly pausing (default 32).
    #[serde(default = "default_max_hardening_continuation_turns")]
    pub max_hardening_continuation_turns: u32,
}

fn default_background_max_wait_seconds() -> u64 {
    crate::background::DEFAULT_BACKGROUND_JOB_TIMEOUT_SECS
}

fn default_max_hardening_continuation_turns() -> u32 {
    32
}

impl Default for AutoSettings {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            mode: OperatingMode::Manual,
            decision: DecisionSettings::default(),
            summarizer: SummarizerSettings::default(),
            profiles: BTreeMap::new(),
            rubric: ClassificationRubric::default(),
            rotation: ContextRotationPolicy::default(),
            audit: AuditPolicy::default(),
            escalation: EscalationPolicy::default(),
            budgets: BudgetPolicy::default(),
            rate_limit_recovery: RateLimitRecoveryPolicy::default(),
            default_profile: None,
            non_interactive: false,
            background_max_wait_seconds: default_background_max_wait_seconds(),
            preset: None,
            git: crate::git_auto::GitAutomationSettings::default(),
            failover: crate::failover::FailoverSettings::default(),
            mission_scope: crate::mission_scope::MissionScopeSettings::default(),
            max_hardening_continuation_turns: default_max_hardening_continuation_turns(),
        }
    }
}

impl AutoSettings {
    pub fn sanitized(mut self) -> Self {
        self.version = SCHEMA_VERSION;
        self.decision = self.decision.sanitized();
        self.summarizer = self.summarizer.sanitized();
        let mut cleaned_profiles = BTreeMap::new();
        for (key, mut profile) in self.profiles {
            if cleaned_profiles.len() >= MAX_PROFILES {
                break;
            }
            if profile.name.trim().is_empty() {
                profile.name = key;
            }
            profile = profile.sanitized();
            if !profile.name.is_empty() {
                cleaned_profiles.insert(profile.name.clone(), profile);
            }
        }
        self.profiles = cleaned_profiles;
        self.rubric = self.rubric.sanitized();
        self.rotation = self.rotation.sanitized();
        self.audit = self.audit.sanitized();
        self.escalation = self.escalation.sanitized();
        self.budgets = self.budgets.sanitized();
        self.rate_limit_recovery = self.rate_limit_recovery.sanitized();
        self.preset = self
            .preset
            .as_deref()
            .map(sanitize_profile_name)
            .filter(|s| !s.is_empty());
        self.git = self.git.sanitized();
        self.failover = self.failover.sanitized();
        self.mission_scope = self.mission_scope.sanitized();
        self.background_max_wait_seconds = self.background_max_wait_seconds.clamp(10, 86_400);
        self.max_hardening_continuation_turns = self.max_hardening_continuation_turns.clamp(1, 200);
        self.default_profile = self
            .default_profile
            .as_deref()
            .map(sanitize_profile_name)
            .filter(|name| !name.is_empty() && self.profiles.contains_key(name));
        self
    }

    pub fn profile(&self, name: &str) -> Option<&EngineeringProfile> {
        self.profiles.get(&sanitize_profile_name(name))
    }

    /// Finds the first profile matching a given `ProfileRole`.
    pub fn profile_for_role(&self, role: ProfileRole) -> Option<&EngineeringProfile> {
        self.profiles.values().find(|p| p.role == role)
    }

    /// Resolves the configured audit profile name.
    pub fn resolved_audit_profile(&self) -> Option<&str> {
        self.audit
            .audit_profile
            .as_deref()
            .filter(|name| self.profiles.contains_key(*name))
            .or_else(|| {
                self.profile_for_role(ProfileRole::Audit)
                    .map(|p| p.name.as_str())
            })
    }

    /// Resolves the configured hardening profile name.
    pub fn resolved_hardening_profile(&self) -> Option<&str> {
        self.audit
            .hardening_profile
            .as_deref()
            .filter(|name| self.profiles.contains_key(*name))
            .or_else(|| {
                self.profile_for_role(ProfileRole::Hardening)
                    .map(|p| p.name.as_str())
            })
    }

    /// Resolves the configured specialist escalation profile name.
    pub fn resolved_specialist_profile(&self) -> Option<&str> {
        self.escalation
            .specialist_profile
            .as_deref()
            .filter(|name| self.profiles.contains_key(*name))
            .or_else(|| {
                self.profile_for_role(ProfileRole::Specialist)
                    .map(|p| p.name.as_str())
            })
    }

    /// Resolves the sustained-development return profile name.
    pub fn resolved_return_profile(&self) -> Option<&str> {
        self.audit
            .return_profile
            .as_deref()
            .filter(|name| self.profiles.contains_key(*name))
            .or_else(|| {
                self.profile_for_role(ProfileRole::Sustained)
                    .map(|p| p.name.as_str())
            })
            .or(self.default_profile.as_deref())
    }
}

// ---------------------------------------------------------------------------
// Portable Import / Export (No Credentials!)

/// Portable, credential-free bundle for sharing profiles and rubrics across machines.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableAutoBundle {
    pub format: String,
    pub version: u32,
    pub profiles: BTreeMap<String, EngineeringProfile>,
    pub rubric: ClassificationRubric,
    #[serde(default)]
    pub rotation: ContextRotationPolicy,
    #[serde(default)]
    pub audit: AuditPolicy,
    #[serde(default)]
    pub escalation: EscalationPolicy,
}

pub const PORTABLE_BUNDLE_FORMAT: &str = "goshcoder-auto-bundle";

impl PortableAutoBundle {
    pub fn from_settings(settings: &AutoSettings) -> Self {
        let profiles = settings
            .profiles
            .iter()
            .map(|(k, v)| (k.clone(), v.portable()))
            .collect();
        Self {
            format: PORTABLE_BUNDLE_FORMAT.to_owned(),
            version: SCHEMA_VERSION,
            profiles,
            rubric: settings.rubric.clone(),
            rotation: settings.rotation.clone(),
            audit: settings.audit.clone(),
            escalation: settings.escalation.clone(),
        }
    }

    pub fn to_json_pretty(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("serialize bundle: {e}"))
    }

    /// Parses and validates an imported portable bundle, rejecting embedded
    /// secret keys or tokens.
    pub fn from_json(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "bundle exceeds maximum size of {MAX_CONFIG_BYTES} bytes"
            ));
        }
        let value: Value =
            serde_json::from_str(raw).map_err(|e| format!("invalid bundle JSON: {e}"))?;
        if contains_forbidden_secret_fields(&value) {
            return Err(
                "refusing to import bundle containing credential/secret keys (apiKey, token, secret, auth)"
                    .to_owned(),
            );
        }
        let mut bundle: Self =
            serde_json::from_value(value).map_err(|e| format!("invalid bundle schema: {e}"))?;
        if bundle.format != PORTABLE_BUNDLE_FORMAT {
            return Err(format!(
                "unsupported bundle format {:?} (expected {PORTABLE_BUNDLE_FORMAT:?})",
                bundle.format
            ));
        }
        if bundle.version > SCHEMA_VERSION {
            return Err(format!(
                "bundle version {} is newer than supported version {SCHEMA_VERSION}",
                bundle.version
            ));
        }
        // Sanitize all imported profiles & strip any auth pin.
        let mut clean = BTreeMap::new();
        for (k, mut p) in bundle.profiles {
            if clean.len() >= MAX_PROFILES {
                break;
            }
            if p.name.is_empty() {
                p.name = k;
            }
            p = p.sanitized().portable();
            if !p.name.is_empty() {
                clean.insert(p.name.clone(), p);
            }
        }
        bundle.profiles = clean;
        bundle.rubric = bundle.rubric.sanitized();
        bundle.rotation = bundle.rotation.sanitized();
        bundle.audit = bundle.audit.sanitized();
        bundle.escalation = bundle.escalation.sanitized();
        Ok(bundle)
    }
}

pub(crate) fn contains_forbidden_secret_fields(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let lower = k.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "apikey"
                        | "api_key"
                        | "x-api-key"
                        | "x_api_key"
                        | "secret"
                        | "client_secret"
                        | "clientsecret"
                        | "token"
                        | "access_token"
                        | "accesstoken"
                        | "refresh_token"
                        | "refreshtoken"
                        | "auth_token"
                        | "authtoken"
                        | "session_token"
                        | "authorization"
                        | "bearer"
                        | "private_key"
                        | "privatekey"
                        | "password"
                        | "credentials"
                        | "cookie"
                ) {
                    return true;
                }
                if contains_forbidden_secret_fields(v) {
                    return true;
                }
            }
            false
        }
        Value::Array(items) => items.iter().any(contains_forbidden_secret_fields),
        Value::String(text) => {
            // Also block obvious raw API key prefixes, bearer headers, and private key blocks.
            let prefixes = [
                "sk-ant-",
                "sk-proj-",
                "sk-or-v1-",
                "ghp_",
                "gho_",
                "github_pat_",
                "AIza",
                "ts-",
                "gsk_",
                "xai-",
                "AKIA",
                "Bearer ",
                "BEGIN PRIVATE KEY",
                "BEGIN RSA PRIVATE KEY",
                "BEGIN OPENSSH PRIVATE KEY",
            ];
            if prefixes.iter().any(|prefix| text.contains(prefix)) {
                return true;
            }
            // R11-01: Also catch URL query/fragment credentials (`?token=...`, `&api_key=...`,
            // `?key=...`, `?secret=...`, `?auth=...`, `?password=...`, `?access_token=...`)
            // and embedded URL userinfo (`://user:pass@`).
            let lower = text.to_ascii_lowercase();
            let query_secret_markers = [
                "?token=",
                "&token=",
                "?api_key=",
                "&api_key=",
                "?apikey=",
                "&apikey=",
                "?access_token=",
                "&access_token=",
                "?secret=",
                "&secret=",
                "?auth=",
                "&auth=",
                "?key=",
                "&key=",
                "?password=",
                "&password=",
            ];
            if query_secret_markers.iter().any(|m| lower.contains(m)) {
                return true;
            }
            if let Some(pos) = lower.find("://") {
                let after = &lower[pos + 3..];
                let authority = after.split(['/', '?', '#']).next().unwrap_or("");
                if authority.contains('@') && authority.contains(':') {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn is_jev_model_target(target: &RoleTarget) -> bool {
    let prov = target.provider.trim().to_ascii_lowercase();
    let model = target.model.trim().to_ascii_lowercase();
    prov == "typesafe"
        || model.contains("typesafe/jev")
        || model.starts_with("jev-")
        || is_jev_router_model(&model)
}

fn detect_fallback_cycle(
    start: &str,
    profiles: &BTreeMap<String, EngineeringProfile>,
) -> Option<Vec<String>> {
    fn dfs(
        current: &str,
        profiles: &BTreeMap<String, EngineeringProfile>,
        stack: &mut Vec<String>,
        visited: &mut BTreeSet<String>,
    ) -> Option<Vec<String>> {
        if let Some(pos) = stack.iter().position(|n| n == current) {
            let mut cycle = stack[pos..].to_vec();
            cycle.push(current.to_owned());
            return Some(cycle);
        }
        if !visited.insert(current.to_owned()) {
            return None;
        }
        stack.push(current.to_owned());
        if let Some(profile) = profiles.get(current) {
            for fb in &profile.fallback_profiles {
                if let Some(cycle) = dfs(fb, profiles, stack, visited) {
                    return Some(cycle);
                }
            }
        }
        stack.pop();
        None
    }
    let mut stack = Vec::new();
    let mut visited = BTreeSet::new();
    dfs(start, profiles, &mut stack, &mut visited)
}

// ---------------------------------------------------------------------------
// Validation Against Catalog & Capabilities

/// Severity of a validation finding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationSeverity {
    Warning,
    Error,
}

/// One configuration validation diagnostic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidationIssue {
    pub severity: ValidationSeverity,
    pub path: String,
    pub message: String,
}

impl fmt::Display for ValidationIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tag = match self.severity {
            ValidationSeverity::Error => "error",
            ValidationSeverity::Warning => "warning",
        };
        write!(formatter, "[{tag}] {}: {}", self.path, self.message)
    }
}

/// Validates a single [`RoleTarget`] against the live [`Catalog`].
pub fn validate_role_target(
    catalog: &Catalog,
    path: &str,
    target: &RoleTarget,
    require_read_only_safe: bool,
    allow_agent_bridge: bool,
    issues: &mut Vec<ValidationIssue>,
) {
    if !target.is_configured() {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            path: path.to_owned(),
            message: "provider and model must be configured".to_owned(),
        });
        return;
    }
    if !allow_agent_bridge && agents::is_agent_provider(&target.provider) {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            path: path.to_owned(),
            message: format!(
                "external coding agent {:?} is not enabled for this role (prefer a native API model)",
                target.provider
            ),
        });
        return;
    }
    if require_read_only_safe
        && let Some(limitation) = advisor::arbitrator_read_only_limitation(&target.provider)
    {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            path: path.to_owned(),
            message: limitation.to_owned(),
        });
        return;
    }
    let Some(model) = catalog.model(&target.provider, &target.model) else {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            path: path.to_owned(),
            message: format!(
                "{}/{} is not present in the model catalog",
                target.provider, target.model
            ),
        });
        return;
    };
    if !providers::supports_api(&model.api) {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            path: path.to_owned(),
            message: format!(
                "{}/{} uses unsupported protocol {:?}",
                target.provider, target.model, model.api
            ),
        });
        return;
    }
    if !target.thinking.trim().is_empty() {
        let supported = stream::supported_thinking_levels(&model);
        if !supported.iter().any(|lvl| lvl == target.thinking.trim()) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: format!("{path}.thinking"),
                message: format!(
                    "reasoning effort {:?} is not supported by {}/{} (supported: {})",
                    target.thinking,
                    target.provider,
                    target.model,
                    supported.join(", ")
                ),
            });
        }
    }
    let auth_overview = catalog.auth_overview(&target.provider);
    match (target.auth, auth_overview.active) {
        (_, None) => {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: format!("{path}.auth"),
                message: format!("provider {:?} has no active credentials", target.provider),
            });
        }
        (Some(pinned), Some(active)) if pinned != active => {
            // Allow explicitly pinned Environment when auth_overview shows environment_shadowed.
            let resolved_ok = catalog
                .resolve_auth_requiring(&target.provider, pinned)
                .is_ok();
            if !resolved_ok {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    path: format!("{path}.auth"),
                    message: format!(
                        "pinned auth mechanism {:?} is unavailable for {:?} (active: {:?})",
                        pinned.as_str(),
                        target.provider,
                        active.as_str()
                    ),
                });
            }
        }
        _ => {}
    }
}

/// Validates an entire [`AutoSettings`] document against the live [`Catalog`].
pub fn validate_settings(settings: &AutoSettings, catalog: &Catalog) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();

    // 1. Decision engine validation
    if is_jev_router_model(&settings.decision.model) {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            path: "decision.model".to_owned(),
            message: "Jev Router is not permitted as the structured decision engine; configure a Jev structured decision model such as jev-latest or ~typesafe/jev-latest".to_owned(),
        });
    }
    if let Err(err) = resolve_endpoint(
        settings.decision.provider,
        settings.decision.openrouter_surface,
        settings.decision.endpoint.as_deref(),
    ) {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            path: "decision.endpoint".to_owned(),
            message: err.to_string(),
        });
    }
    let dec_provider = settings.decision.provider.catalog_provider_id();
    let dec_auth_ok = match settings.decision.auth {
        Some(pinned) => catalog.resolve_auth_requiring(dec_provider, pinned).is_ok(),
        None => catalog.auth_overview(dec_provider).active.is_some(),
    };
    if !dec_auth_ok && settings.mode.is_active() {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            path: "decision.auth".to_owned(),
            message: format!(
                "decision provider {:?} has no configured credentials; run /login {dec_provider} or export the provider API key",
                dec_provider
            ),
        });
    }

    // 2. Summarizer validation (never allow Jev for free-form summarization!)
    if settings.summarizer.enabled || settings.summarizer.is_configured() {
        if is_jev_model_target(&settings.summarizer.target()) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: "summarizer.model".to_owned(),
                message: "Jev is a structured decision model and cannot generate free-form context summaries; choose an inexpensive generative model".to_owned(),
            });
        } else {
            validate_role_target(
                catalog,
                "summarizer",
                &settings.summarizer.target(),
                true,
                settings.summarizer.allow_agent_bridge,
                &mut issues,
            );
        }
    }

    // 3. Profiles validation
    if settings.mode.is_active() && settings.profiles.is_empty() {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Warning,
            path: "profiles".to_owned(),
            message: "no engineering profiles are configured; Auto Mode will classify tasks but retain the active session model until profiles are added".to_owned(),
        });
    }
    let mut sanitized_seen = BTreeMap::<String, String>::new();
    for (name, profile) in &settings.profiles {
        let prefix = format!("profiles.{name}");
        let canonical = sanitize_profile_name(name);
        if canonical.is_empty() {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: prefix.clone(),
                message: format!("profile key {name:?} has no valid identifier characters"),
            });
        } else if let Some(prev) = sanitized_seen.insert(canonical.clone(), name.clone()) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: prefix.clone(),
                message: format!(
                    "duplicate profile name after sanitization: {name:?} collides with {prev:?} ({canonical:?})"
                ),
            });
        }
        if is_jev_model_target(&profile.executor) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: format!("{prefix}.executor"),
                message: "Jev is a structured decision model and cannot be configured as an engineering executor".to_owned(),
            });
        } else {
            validate_role_target(
                catalog,
                &format!("{prefix}.executor"),
                &profile.executor,
                false,
                true,
                &mut issues,
            );
        }
        if profile.advisor_enabled {
            match profile.advisor.as_ref() {
                Some(adv) => {
                    validate_role_target(
                        catalog,
                        &format!("{prefix}.advisor"),
                        adv,
                        false,
                        true,
                        &mut issues,
                    );
                    if profile.executor.is_configured()
                        && adv
                            .provider
                            .eq_ignore_ascii_case(&profile.executor.provider)
                        && adv.model.eq_ignore_ascii_case(&profile.executor.model)
                    {
                        issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            path: format!("{prefix}.advisor"),
                            message: format!(
                                "advisor ({}) cannot be the same model as executor ({}): self-review violates TAIE independence",
                                adv.reference(),
                                profile.executor.reference()
                            ),
                        });
                    }
                }
                None => issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    path: format!("{prefix}.advisor"),
                    message:
                        "advisor is enabled on this profile but no advisor model is configured"
                            .to_owned(),
                }),
            }
            if let Some(fb) = profile.advisor_fallback.as_ref() {
                validate_role_target(
                    catalog,
                    &format!("{prefix}.advisorFallback"),
                    fb,
                    false,
                    true,
                    &mut issues,
                );
            }
        }
        if profile.arbitrator_enabled {
            match profile.arbitrator.as_ref() {
                Some(arb) => validate_role_target(
                    catalog,
                    &format!("{prefix}.arbitrator"),
                    arb,
                    true,
                    true,
                    &mut issues,
                ),
                None => issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    path: format!("{prefix}.arbitrator"),
                    message: "arbitration is enabled on this profile but no arbitrator model is configured".to_owned(),
                }),
            }
        }
        if profile.advisor_enabled
            && profile.arbitrator_enabled
            && let (Some(adv), Some(arb)) = (profile.advisor.as_ref(), profile.arbitrator.as_ref())
            && adv.provider == arb.provider
            && adv.model == arb.model
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Warning,
                path: format!("{prefix}.arbitrator"),
                message: format!(
                    "advisor and arbitrator use the same model ({}); configure an independent arbitrator model so arbitration remains impartial",
                    arb.reference()
                ),
            });
        }
        if profile.allow_arbitrator_as_substitute_advisor
            && (!profile.arbitrator_enabled || profile.arbitrator.is_none())
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Warning,
                path: format!("{prefix}.allowArbitratorAsSubstituteAdvisor"),
                message: "arbitrator-as-substitute-advisor is enabled but no arbitrator is configured on this profile".to_owned(),
            });
        }
        for fb in &profile.fallback_profiles {
            if fb == name {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    path: format!("{prefix}.fallbackProfiles"),
                    message: format!("profile {name:?} cannot reference itself as a fallback"),
                });
            } else if !settings.profiles.contains_key(fb) {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    path: format!("{prefix}.fallbackProfiles"),
                    message: format!("fallback profile {fb:?} does not exist"),
                });
            }
        }
        if let Some(cycle) = detect_fallback_cycle(name, &settings.profiles) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: format!("{prefix}.fallbackProfiles"),
                message: format!(
                    "circular fallback profile chain detected: {}",
                    cycle.join(" -> ")
                ),
            });
        }
    }

    // 4. Cross-references in rubric, audit, escalation, decision fallback
    for (idx, rule) in settings.rubric.rules.iter().enumerate() {
        if !rule.target_profile.is_empty() && !settings.profiles.contains_key(&rule.target_profile)
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: format!("rubric.rules.{}", rule.name),
                message: format!("references unknown profile {:?}", rule.target_profile),
            });
        }
        if let Some(esc) = rule.escalation_profile.as_deref()
            && !settings.profiles.contains_key(esc)
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: format!("rubric.rules.{}.escalationProfile", rule.name),
                message: format!("references unknown escalation profile {esc:?}"),
            });
        }
        // Warn on overlapping rules that map the same category/complexity/risk slice to different profiles.
        for other in &settings.rubric.rules[idx + 1..] {
            if rule.target_profile == other.target_profile {
                continue;
            }
            let cats_overlap = rule.categories.is_empty()
                || other.categories.is_empty()
                || rule.categories.iter().any(|c| other.categories.contains(c));
            let comp_overlap = rule.min_complexity <= other.max_complexity
                && other.min_complexity <= rule.max_complexity;
            let risk_overlap = rule.min_risk <= other.max_risk && other.min_risk <= rule.max_risk;
            let proj_overlap = rule.project_types.is_empty()
                || other.project_types.is_empty()
                || rule.project_types.iter().any(|p| {
                    other
                        .project_types
                        .iter()
                        .any(|q| q.eq_ignore_ascii_case(p))
                });
            if cats_overlap && comp_overlap && risk_overlap && proj_overlap {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Warning,
                    path: format!("rubric.rules.{}", other.name),
                    message: format!(
                        "conflicting rubric rule {:?} (profile {:?}) overlaps earlier rule {:?} (profile {:?}); earlier rule wins",
                        other.name, other.target_profile, rule.name, rule.target_profile
                    ),
                });
            }
        }
    }
    for (field, opt) in [
        (
            "audit.auditProfile",
            settings.audit.audit_profile.as_deref(),
        ),
        (
            "audit.hardeningProfile",
            settings.audit.hardening_profile.as_deref(),
        ),
        (
            "audit.returnProfile",
            settings.audit.return_profile.as_deref(),
        ),
        (
            "escalation.specialistProfile",
            settings.escalation.specialist_profile.as_deref(),
        ),
        (
            "decision.conservativeFallbackProfile",
            settings.decision.conservative_fallback_profile.as_deref(),
        ),
    ] {
        if let Some(name) = opt
            && !settings.profiles.contains_key(name)
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Warning,
                path: field.to_owned(),
                message: format!("references profile {name:?} which is not defined"),
            });
        }
    }

    // 5. Git automation validation
    if settings.git.mode == crate::git_auto::GitAutomationMode::VerifiedPublish
        && settings.git.authorized_repositories.is_empty()
    {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Warning,
            path: "git.authorizedRepositories".to_owned(),
            message: "git.mode is verified-publish but no repository destination is authorized yet; automatic pushes will remain paused until authorized".to_owned(),
        });
    }
    for (idx, repo) in settings.git.authorized_repositories.iter().enumerate() {
        if repo.allow_publish
            && (repo.remote_name.trim().is_empty()
                || repo.remote_url.trim().is_empty()
                || repo.destination_branch.trim().is_empty())
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: format!("git.authorizedRepositories[{idx}]"),
                message: "authorized Git repository with allowPublish=true must specify remoteName, remoteUrl, and destinationBranch".to_owned(),
            });
        }
    }

    // 6. Failover validation
    for (idx, target) in settings
        .failover
        .approved_fallback_models
        .iter()
        .enumerate()
    {
        if is_jev_model_target(target) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                path: format!("failover.approvedFallbackModels[{idx}]"),
                message: "Jev is a structured decision model and cannot be an approved execution/review fallback model".to_owned(),
            });
        } else {
            validate_role_target(
                catalog,
                &format!("failover.approvedFallbackModels[{idx}]"),
                target,
                false,
                true,
                &mut issues,
            );
        }
    }

    issues
}

/// Checks whether switching from `from_profile` to `to_profile` changes billing
/// arrangement (e.g. subscription / coding agent to metered API usage).
pub fn is_billing_change(
    catalog: &Catalog,
    from_target: &RoleTarget,
    to_target: &RoleTarget,
) -> bool {
    if !from_target.is_configured() || !to_target.is_configured() {
        return false;
    }
    let kind_of = |target: &RoleTarget| {
        let overview = catalog.auth_overview(&target.provider);
        let mech = target.auth.or(overview.active)?;
        Some(advisor::billing(&target.provider, mech, &overview.environment).kind)
    };
    match (kind_of(from_target), kind_of(to_target)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Two-Layer Store (Global + Trusted Project Overrides)

/// Persistent two-layer store for Auto Mode configuration (`auto.json`).
#[derive(Clone, Debug)]
pub struct AutoStore {
    global_path: PathBuf,
    project_path: Option<PathBuf>,
    project_trusted: bool,
    global: Map<String, Value>,
    project: Map<String, Value>,
    /// R42A-06: Exact UTF-8 file bytes observed when each layer was originally loaded or last
    /// persisted through this `AutoStore` (`None` = file was absent), so standalone checked
    /// commits compare against the original preview baseline rather than re-reading live disk!
    loaded_global_raw: Option<String>,
    loaded_project_raw: Option<String>,
    warnings: Vec<String>,
    /// Fatal layer parse/schema/version load errors tracked per scope (S04).
    global_load_errors: Vec<String>,
    project_load_errors: Vec<String>,
    merge_load_errors: Vec<String>,
}

impl AutoStore {
    /// Loads global `<agent_dir>/auto.json` and, when `project_trusted` is true,
    /// `<project_root>/.goshcoder/auto.json`.
    pub fn load(agent_dir: &Path, project_root: Option<&Path>, project_trusted: bool) -> Self {
        let global_path = agent_dir.join(CONFIG_FILE);
        let project_path = project_root.map(|root| root.join(config::DIR_NAME).join(CONFIG_FILE));
        let mut warnings = Vec::new();
        let mut global_load_errors = Vec::new();
        let mut project_load_errors = Vec::new();
        let (global, loaded_global_raw) =
            read_layer_with_raw(&global_path, &mut warnings, &mut global_load_errors);
        let (project, loaded_project_raw) = match (&project_path, project_trusted) {
            (Some(path), true) => {
                read_layer_with_raw(path, &mut warnings, &mut project_load_errors)
            }
            _ => (Map::new(), None),
        };
        let mut store = Self {
            global_path,
            project_path,
            project_trusted,
            global,
            project,
            loaded_global_raw,
            loaded_project_raw,
            warnings,
            global_load_errors,
            project_load_errors,
            merge_load_errors: Vec::new(),
        };
        if let Err(err) = store.try_settings() {
            let msg = format!(
                "merged Auto Mode configuration failed schema validation ({err}); falling back safely to Manual defaults"
            );
            store.warnings.push(msg.clone());
            store.merge_load_errors.push(msg);
        }
        store
    }

    /// R24-P1-06: Fallible authoritative load for transactional edits — refuses to allow
    /// incremental edits over an existing global or trusted project layer that failed to load
    /// cleanly (e.g., oversized JSON > MAX_CONFIG_BYTES, unreadable I/O error, or corrupt JSON)!
    pub fn load_strict(
        agent_dir: &Path,
        project_root: Option<&Path>,
        project_trusted: bool,
    ) -> Result<Self, String> {
        let store = Self::load(agent_dir, project_root, project_trusted);
        let mut errs = Vec::new();
        errs.extend(store.global_load_errors.iter().cloned());
        errs.extend(store.project_load_errors.iter().cloned());
        errs.extend(store.merge_load_errors.iter().cloned());
        if !errs.is_empty() {
            return Err(format!(
                "refusing to edit Auto Mode configuration because existing layer(s) could not be loaded safely: {}",
                errs.join("; ")
            ));
        }
        Ok(store)
    }

    /// Constructs an [`AutoStore`] strictly from already-read, cryptographically verified
    /// layer byte buffers WITHOUT re-reading either layer from disk (R10-05).
    ///
    /// Pass `None` for a layer that is legitimately absent (or untrusted project layer).
    pub fn load_from_verified_layers(
        agent_dir: &Path,
        project_root: Option<&Path>,
        project_trusted: bool,
        global_bytes: Option<&[u8]>,
        project_bytes: Option<&[u8]>,
    ) -> Self {
        let global_path = agent_dir.join(CONFIG_FILE);
        let project_path = project_root.map(|root| root.join(config::DIR_NAME).join(CONFIG_FILE));
        let mut warnings = Vec::new();
        let mut global_load_errors = Vec::new();
        let mut project_load_errors = Vec::new();
        let global = match global_bytes {
            Some(bytes) => {
                parse_layer_bytes(&global_path, bytes, &mut warnings, &mut global_load_errors)
            }
            None => Map::new(),
        };
        let project = match (&project_path, project_trusted, project_bytes) {
            (Some(path), true, Some(bytes)) => {
                parse_layer_bytes(path, bytes, &mut warnings, &mut project_load_errors)
            }
            _ => Map::new(),
        };
        let loaded_global_raw = global_bytes
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(str::to_owned);
        let loaded_project_raw = if project_trusted {
            project_bytes
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(str::to_owned)
        } else {
            None
        };
        let mut store = Self {
            global_path,
            project_path,
            project_trusted,
            global,
            project,
            loaded_global_raw,
            loaded_project_raw,
            warnings,
            global_load_errors,
            project_load_errors,
            merge_load_errors: Vec::new(),
        };
        if let Err(err) = store.try_settings() {
            let msg = format!(
                "merged Auto Mode configuration failed schema validation ({err}); falling back safely to Manual defaults"
            );
            store.warnings.push(msg.clone());
            store.merge_load_errors.push(msg);
        }
        store
    }

    pub fn global_path(&self) -> &Path {
        &self.global_path
    }

    pub fn project_path(&self) -> Option<&Path> {
        self.project_path.as_deref()
    }

    pub fn project_trusted(&self) -> bool {
        self.project_trusted
    }

    /// R42A-06: Returns the exact UTF-8 layer contents observed when this `AutoStore` was loaded
    /// or last durably updated (`None` when the layer file did not exist).
    pub fn loaded_layer_raw(&self, scope: Scope) -> Option<&str> {
        match scope {
            Scope::Global => self.loaded_global_raw.as_deref(),
            Scope::Project => self.loaded_project_raw.as_deref(),
        }
    }

    fn set_loaded_layer_raw(&mut self, scope: Scope, raw: Option<String>) {
        match scope {
            Scope::Global => self.loaded_global_raw = raw,
            Scope::Project => self.loaded_project_raw = raw,
        }
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Fatal layer loading/parsing/schema errors across all loaded scopes (S04).
    pub fn load_errors(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(
            self.global_load_errors.len()
                + self.project_load_errors.len()
                + self.merge_load_errors.len(),
        );
        out.extend(self.global_load_errors.iter().cloned());
        out.extend(self.project_load_errors.iter().cloned());
        out.extend(self.merge_load_errors.iter().cloned());
        out
    }

    /// Fatal layer loading errors strictly for `scope` (S04).
    pub fn load_errors_for_scope(&self, scope: Scope) -> &[String] {
        match scope {
            Scope::Global => &self.global_load_errors,
            Scope::Project => &self.project_load_errors,
        }
    }

    /// Returns settings for the requested scope WITHOUT cross-polluting global
    /// with project overrides (S02). For `Scope::Global`, returns global-only
    /// settings; for `Scope::Project`, returns merged effective settings (and
    /// saving back to `Scope::Project` writes only the project-specific delta).
    pub fn layer_settings(&self, scope: Scope) -> AutoSettings {
        match scope {
            Scope::Global => merge_layers_to_settings(&self.global, None).unwrap_or_default(),
            Scope::Project => self.settings(),
        }
    }

    pub fn has_project_overrides(&self) -> bool {
        !self.project.is_empty()
    }

    /// R31-P0-04: True when the trusted project layer explicitly sets `mode`.
    pub fn project_sets_mode(&self) -> bool {
        self.project_trusted && self.project.contains_key("mode")
    }

    /// Computes effective [`AutoSettings`] by merging defaults -> global -> project,
    /// returning an explicit error when the merged object fails schema validation.
    pub fn try_settings(&self) -> Result<AutoSettings, String> {
        merge_layers_to_settings(&self.global, self.project_trusted.then_some(&self.project))
    }

    /// Computes effective [`AutoSettings`] by merging defaults -> global -> project.
    /// Falls back safely to Manual defaults if persisted JSON contains an invalid value.
    pub fn settings(&self) -> AutoSettings {
        self.try_settings().unwrap_or_default()
    }

    /// Saves a complete [`AutoSettings`] into the requested scope while
    /// recursively preserving genuinely unknown forward-compatible fields
    /// (without resurrecting intentionally cleared optional schema keys; S03)
    /// and writing a minimal delta when targeting `Scope::Project` (S02).
    pub fn save_settings(&mut self, scope: Scope, settings: &AutoSettings) -> Result<(), String> {
        self.save_settings_preserving_unknown(scope, settings, &BTreeMap::new())
    }

    /// Builds a single frozen `(layer_object, serialized_json)` pair for `scope`
    /// without mutating `self` or touching the filesystem so preview, transaction
    /// recording, and atomic commit operate on ONE byte-identical payload (R7-10).
    pub fn prepare_frozen_candidate(
        &self,
        scope: Scope,
        settings: &AutoSettings,
        extra_unknown: &BTreeMap<String, Value>,
    ) -> Result<(Map<String, Value>, String), String> {
        let target_obj = self.build_validated_target_layer(scope, settings, extra_unknown)?;
        let raw_json = if scope == Scope::Project && target_obj.is_empty() {
            String::new()
        } else {
            serde_json::to_string_pretty(&Value::Object(target_obj.clone()))
                .map_err(|e| format!("serialize candidate Auto Mode settings: {e}"))?
        };
        if raw_json.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "refusing to prepare configuration: encoded size is {} bytes (exceeds {MAX_CONFIG_BYTES}-byte limit)",
                raw_json.len()
            ));
        }
        Ok((target_obj, raw_json))
    }

    /// Commits a previously frozen `(target_obj, candidate_raw_json)` to `scope` ONLY
    /// if the file currently on disk still equals `expected_prior_raw` (preventing
    /// silent overwrite of concurrent external edits and eliminating preview/save
    /// divergence; R7-10).
    pub fn commit_frozen_candidate_checked(
        &mut self,
        scope: Scope,
        target_obj: Map<String, Value>,
        candidate_raw_json: &str,
        expected_prior_raw: Option<&str>,
    ) -> Result<(), String> {
        self.commit_frozen_candidate_checked_detailed(
            scope,
            target_obj,
            candidate_raw_json,
            expected_prior_raw,
        )
        .map_err(ConfigCommitError::into_message)
    }

    /// R39-P0-06: Detailed ownership-checked frozen candidate commit preserving typed
    /// `BeforePublish` vs `PublishedButDirSyncFailed` publication outcomes.
    pub fn commit_frozen_candidate_checked_detailed(
        &mut self,
        scope: Scope,
        target_obj: Map<String, Value>,
        candidate_raw_json: &str,
        expected_prior_raw: Option<&str>,
    ) -> Result<(), ConfigCommitError> {
        let (path, mode) = match scope {
            Scope::Global => (self.global_path.clone(), 0o600),
            Scope::Project => {
                let path = self.project_path.clone().ok_or_else(|| {
                    ConfigCommitError::BeforePublish("no project workspace is open".to_owned())
                })?;
                if !self.project_trusted {
                    return Err(ConfigCommitError::BeforePublish(
                        "project is not trusted; run /trust before saving project Auto Mode settings"
                            .to_owned(),
                    ));
                }
                (path, 0o644)
            }
        };
        let current_disk = match fs::read_to_string(&path) {
            Ok(raw) => Some(raw),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(ConfigCommitError::BeforePublish(format!(
                    "failed verifying current `{}` before atomic install: {err}",
                    path.display()
                )));
            }
        };
        if current_disk.as_deref() != expected_prior_raw {
            return Err(ConfigCommitError::BeforePublish(format!(
                "configuration file `{}` was modified concurrently on disk; refusing to overwrite external changes",
                path.display()
            )));
        }
        if scope == Scope::Project && target_obj.is_empty() {
            if path.exists() {
                fs::remove_file(&path).map_err(|e| {
                    ConfigCommitError::BeforePublish(format!(
                        "remove empty {}: {e}",
                        path.display()
                    ))
                })?;
                if let Err(first_err) = config::sync_parent_dir_for_path(&path)
                    && let Err(retry_err) = config::sync_parent_dir_for_path(&path)
                {
                    *self
                        .layer_mut(scope)
                        .map_err(ConfigCommitError::BeforePublish)? = target_obj;
                    self.set_loaded_layer_raw(scope, None);
                    self.project_load_errors.clear();
                    self.merge_load_errors.clear();
                    return Err(ConfigCommitError::PublishedButDirSyncFailed(format!(
                        "removed empty configuration {} on disk but parent directory durability sync failed ({first_err}; retry: {retry_err})",
                        path.display()
                    )));
                }
            }
            *self
                .layer_mut(scope)
                .map_err(ConfigCommitError::BeforePublish)? = target_obj;
            self.set_loaded_layer_raw(scope, None);
            self.project_load_errors.clear();
            self.merge_load_errors.clear();
            return Ok(());
        } else {
            if scope == Scope::Global
                && let Some(parent) = path.parent()
            {
                ensure_private_dir(parent).map_err(|e| {
                    ConfigCommitError::BeforePublish(format!(
                        "create directory {}: {e}",
                        parent.display()
                    ))
                })?;
            }
            if candidate_raw_json.len() > MAX_CONFIG_BYTES {
                return Err(ConfigCommitError::BeforePublish(format!(
                    "refusing to write {}: encoded configuration is {} bytes (exceeds {MAX_CONFIG_BYTES}-byte limit)",
                    path.display(),
                    candidate_raw_json.len()
                )));
            }
            match config::atomic_write_checked(&path, candidate_raw_json.as_bytes(), mode) {
                Ok(()) => {}
                Err(config::AtomicWriteError::BeforePublish(e)) => {
                    return Err(ConfigCommitError::BeforePublish(format!(
                        "write {}: {e}",
                        path.display()
                    )));
                }
                Err(config::AtomicWriteError::AfterPublishDirSync(first_err)) => {
                    if let Err(retry_err) = config::sync_parent_dir_for_path(&path) {
                        *self
                            .layer_mut(scope)
                            .map_err(ConfigCommitError::BeforePublish)? = target_obj;
                        self.set_loaded_layer_raw(scope, Some(candidate_raw_json.to_owned()));
                        match scope {
                            Scope::Global => self.global_load_errors.clear(),
                            Scope::Project => self.project_load_errors.clear(),
                        }
                        self.merge_load_errors.clear();
                        return Err(ConfigCommitError::PublishedButDirSyncFailed(format!(
                            "configuration {} published on disk but parent directory durability sync failed ({first_err}; retry: {retry_err})",
                            path.display()
                        )));
                    }
                }
            }
        }
        *self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)? = target_obj;
        self.set_loaded_layer_raw(scope, Some(candidate_raw_json.to_owned()));
        match scope {
            Scope::Global => self.global_load_errors.clear(),
            Scope::Project => self.project_load_errors.clear(),
        }
        self.merge_load_errors.clear();
        Ok(())
    }
}

/// R39-P0-06: Separates pre-publication configuration commit failures (disk file untouched)
/// from post-rename parent-directory sync failures (candidate config IS already published on
/// disk, so callers MUST preserve recovery markers and fence progression instead of discarding
/// the transaction marker!).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigCommitError {
    BeforePublish(String),
    PublishedButDirSyncFailed(String),
}

impl ConfigCommitError {
    pub fn into_message(self) -> String {
        match self {
            Self::BeforePublish(msg) | Self::PublishedButDirSyncFailed(msg) => msg,
        }
    }
}

impl AutoStore {
    /// Computes the exact validated serialized JSON bytes that
    /// [`Self::save_settings_preserving_unknown`] will write to disk WITHOUT
    /// mutating `self` or touching the filesystem (R6-13).
    pub fn preview_serialized_settings_json(
        &self,
        scope: Scope,
        settings: &AutoSettings,
        extra_unknown: &BTreeMap<String, Value>,
    ) -> Result<String, String> {
        let (_, raw_json) = self.prepare_frozen_candidate(scope, settings, extra_unknown)?;
        Ok(raw_json)
    }

    fn build_validated_target_layer(
        &self,
        scope: Scope,
        settings: &AutoSettings,
        extra_unknown: &BTreeMap<String, Value>,
    ) -> Result<Map<String, Value>, String> {
        let clean = settings.clone().sanitized();
        let encoded = serde_json::to_value(&clean)
            .map_err(|e| format!("serialize Auto Mode settings: {e}"))?;
        let Some(obj) = encoded.as_object().cloned() else {
            return Err("Auto Mode settings did not serialize to an object".to_owned());
        };
        let mut target_obj = match scope {
            Scope::Global => obj,
            Scope::Project => {
                // Compute a minimal project delta against the effective global
                // settings so unmodified global budgets/profiles are NOT frozen
                // into `.goshcoder/auto.json` (S02).
                let global_effective =
                    merge_layers_to_settings(&self.global, None).unwrap_or_default();
                let global_val = serde_json::to_value(&global_effective)
                    .map_err(|e| format!("serialize global baseline: {e}"))?;
                let empty_map = Map::new();
                let global_obj = global_val.as_object().unwrap_or(&empty_map);
                let mut delta = compute_project_delta_object(&obj, global_obj, "");
                delta.insert("version".to_owned(), Value::from(SCHEMA_VERSION));
                delta
            }
        };
        let existing_layer = match scope {
            Scope::Global => self.global.clone(),
            Scope::Project => {
                if self.project_path.is_none() {
                    return Err("no project workspace is open".to_owned());
                }
                if !self.project_trusted {
                    return Err(
                        "project is not trusted; run /trust before saving project Auto Mode settings"
                            .to_owned(),
                    );
                }
                self.project.clone()
            }
        };
        preserve_unknown_fields_recursive(&mut target_obj, &existing_layer, "");
        for (k, v) in extra_unknown {
            if !target_obj.contains_key(k)
                && !is_known_schema_key("", k)
                && !contains_forbidden_secret_fields(v)
            {
                target_obj.insert(k.clone(), v.clone());
            }
        }
        // Validate merged result BEFORE mutating in-memory layers or writing disk.
        let (cand_global, cand_project) = match scope {
            Scope::Global => (&target_obj, self.project_trusted.then_some(&self.project)),
            Scope::Project => (&self.global, Some(&target_obj)),
        };
        merge_layers_to_settings(cand_global, cand_project)
            .map_err(|e| format!("updated Auto Mode settings failed validation: {e}"))?;
        Ok(target_obj)
    }

    /// Saves [`AutoSettings`] into `scope`, recursively preserving both existing
    /// unknown fields in that layer and any validated `extra_unknown` fields,
    /// without resurrecting cleared known optional fields (S03) or materializing
    /// unmodified global settings into a project override file (S02).
    pub fn save_settings_preserving_unknown(
        &mut self,
        scope: Scope,
        settings: &AutoSettings,
        extra_unknown: &BTreeMap<String, Value>,
    ) -> Result<(), String> {
        let target_obj = self.build_validated_target_layer(scope, settings, extra_unknown)?;
        *self.layer_mut(scope)? = target_obj;
        // S04: Clear ONLY the saved scope's loader errors (NEVER erase another scope's errors!).
        match scope {
            Scope::Global => self.global_load_errors.clear(),
            Scope::Project => self.project_load_errors.clear(),
        }
        self.merge_load_errors.clear();
        self.persist(scope)
    }

    /// Validates a candidate raw layer object against `scope` **100% IN MEMORY**
    /// (zero disk writes, zero mutations to `self`), returning the merged
    /// effective [`AutoSettings`] if valid (S06).
    pub fn validate_layer_candidate_in_memory(
        &self,
        scope: Scope,
        raw: &Map<String, Value>,
    ) -> Result<AutoSettings, String> {
        if scope == Scope::Project {
            if self.project_path.is_none() {
                return Err("no project workspace is open".to_owned());
            }
            if !self.project_trusted {
                return Err(
                    "project is not trusted; run /trust before modifying project Auto Mode settings"
                        .to_owned(),
                );
            }
        }
        if let Some(v) = raw.get("version") {
            let Some(ver) = v.as_u64() else {
                return Err(format!("invalid non-integer schema version {v}"));
            };
            if ver > u64::from(SCHEMA_VERSION) {
                return Err(format!(
                    "unsupported schema version {ver} (maximum supported is {SCHEMA_VERSION})"
                ));
            }
        }
        let (cand_global, cand_project) = match scope {
            Scope::Global => (raw, self.project_trusted.then_some(&self.project)),
            Scope::Project => (&self.global, Some(raw)),
        };
        merge_layers_to_settings(cand_global, cand_project)
            .map_err(|e| format!("candidate layer failed merged validation: {e}"))
    }

    /// Scoped mutation of ONLY the `git` section in the requested layer (`Global`
    /// or `Project`) without touching profiles, budgets, or copying unmodified
    /// global Git settings into project scope (S02).
    pub fn edit_git_settings(
        &mut self,
        scope: Scope,
        edit: impl FnOnce(&mut crate::git_auto::GitAutomationSettings) -> Result<(), String>,
    ) -> Result<crate::git_auto::GitAutomationSettings, String> {
        self.edit_git_settings_detailed(scope, edit)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::edit_git_settings`].
    pub fn edit_git_settings_detailed(
        &mut self,
        scope: Scope,
        edit: impl FnOnce(&mut crate::git_auto::GitAutomationSettings) -> Result<(), String>,
    ) -> Result<crate::git_auto::GitAutomationSettings, ConfigCommitError> {
        let mut git = self.layer_settings(scope).git;
        edit(&mut git).map_err(ConfigCommitError::BeforePublish)?;
        let clean_git = git.sanitized();
        let encoded = serde_json::to_value(&clean_git).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize Git automation settings: {e}"))
        })?;
        let Some(mut git_obj) = encoded.as_object().cloned() else {
            return Err(ConfigCommitError::BeforePublish(
                "Git settings did not serialize to an object".to_owned(),
            ));
        };
        let mut candidate_layer = match scope {
            Scope::Global => self.global.clone(),
            Scope::Project => {
                if self.project_path.is_none() {
                    return Err(ConfigCommitError::BeforePublish(
                        "no project workspace is open".to_owned(),
                    ));
                }
                if !self.project_trusted {
                    return Err(ConfigCommitError::BeforePublish(
                        "project is not trusted; run /trust before saving project Auto Mode settings"
                            .to_owned(),
                    ));
                }
                // S02: Compute a minimal delta relative to global Git settings so
                // global repository authorizations and defaults are NEVER materialized
                // into `.goshcoder/auto.json`!
                let global_git = self.layer_settings(Scope::Global).git;
                let global_git_val = serde_json::to_value(&global_git).map_err(|e| {
                    ConfigCommitError::BeforePublish(format!("serialize global Git baseline: {e}"))
                })?;
                let empty_map = Map::new();
                let global_git_obj = global_git_val.as_object().unwrap_or(&empty_map);
                git_obj = compute_project_delta_object(&git_obj, global_git_obj, "git");
                self.project.clone()
            }
        };
        if let Some(existing_git) = candidate_layer.get("git").and_then(Value::as_object) {
            preserve_unknown_fields_recursive(&mut git_obj, existing_git, "git");
        }
        candidate_layer.insert("version".to_owned(), Value::from(SCHEMA_VERSION));
        if git_obj.is_empty() && scope == Scope::Project {
            candidate_layer.remove("git");
        } else {
            candidate_layer.insert("git".to_owned(), Value::Object(git_obj));
        }
        self.validate_layer_candidate_in_memory(scope, &candidate_layer)
            .map_err(ConfigCommitError::BeforePublish)?;
        *self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)? = candidate_layer;
        match scope {
            Scope::Global => self.global_load_errors.clear(),
            Scope::Project => self.project_load_errors.clear(),
        }
        self.merge_load_errors.clear();
        self.persist_detailed(scope)?;
        Ok(clean_git)
    }

    /// Replaces the raw JSON object for `scope` (used by validated backup rollback).
    pub fn replace_raw_layer(
        &mut self,
        scope: Scope,
        raw: Map<String, Value>,
    ) -> Result<(), String> {
        self.validate_layer_candidate_in_memory(scope, &raw)?;
        *self.layer_mut(scope)? = raw;
        match scope {
            Scope::Global => self.global_load_errors.clear(),
            Scope::Project => self.project_load_errors.clear(),
        }
        self.merge_load_errors.clear();
        self.persist(scope)
    }

    /// Sets one dotted key (e.g. `"mode"`, `"decision.model"`, `"audit.everyNRalphIterations"`)
    /// in the requested scope layer and persists atomically.
    /// Rejects invalid values BEFORE mutating in-memory layers or writing to disk.
    pub fn set(&mut self, scope: Scope, key: &str, value: Value) -> Result<(), String> {
        self.set_detailed(scope, key, value)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::set`] preserving `BeforePublish` vs
    /// `PublishedButDirSyncFailed`.
    pub fn set_detailed(
        &mut self,
        scope: Scope,
        key: &str,
        value: Value,
    ) -> Result<(), ConfigCommitError> {
        match scope {
            Scope::Global if !self.global_load_errors.is_empty() => {
                return Err(ConfigCommitError::BeforePublish(format!(
                    "refusing to update global Auto Mode setting {key:?} over unreadable/oversized global layer: {}",
                    self.global_load_errors.join("; ")
                )));
            }
            Scope::Project if !self.project_load_errors.is_empty() => {
                return Err(ConfigCommitError::BeforePublish(format!(
                    "refusing to update project Auto Mode setting {key:?} over unreadable/oversized project layer: {}",
                    self.project_load_errors.join("; ")
                )));
            }
            _ => {}
        }
        let mut candidate_layer = match scope {
            Scope::Global => self.global.clone(),
            Scope::Project => {
                if self.project_path.is_none() {
                    return Err(ConfigCommitError::BeforePublish(
                        "no project workspace is open".to_owned(),
                    ));
                }
                if !self.project_trusted {
                    return Err(ConfigCommitError::BeforePublish(
                        "project is not trusted; run /trust before saving project Auto Mode settings"
                            .to_owned(),
                    ));
                }
                self.project.clone()
            }
        };
        set_dotted(&mut candidate_layer, key, value).map_err(ConfigCommitError::BeforePublish)?;
        // Validate merged result BEFORE mutating self or writing to disk.
        let (cand_global, cand_project) = match scope {
            Scope::Global => (
                &candidate_layer,
                self.project_trusted.then_some(&self.project),
            ),
            Scope::Project => (&self.global, Some(&candidate_layer)),
        };
        merge_layers_to_settings(cand_global, cand_project).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("invalid Auto Mode setting {key:?}: {e}"))
        })?;
        *self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)? = candidate_layer;
        self.persist_detailed(scope)
    }

    /// R41A-P1-01: Prepares and validates a single dotted-key mutation in memory without mutating
    /// `self` or writing to disk, returning the exact target layer map and frozen canonical JSON
    /// bytes for [`Self::commit_frozen_candidate_checked_detailed`].
    pub fn prepare_set_frozen_candidate(
        &self,
        scope: Scope,
        key: &str,
        value: Value,
    ) -> Result<(Map<String, Value>, String), String> {
        match scope {
            Scope::Global if !self.global_load_errors.is_empty() => {
                return Err(format!(
                    "refusing to update global Auto Mode setting {key:?} over unreadable/oversized global layer: {}",
                    self.global_load_errors.join("; ")
                ));
            }
            Scope::Project if !self.project_load_errors.is_empty() => {
                return Err(format!(
                    "refusing to update project Auto Mode setting {key:?} over unreadable/oversized project layer: {}",
                    self.project_load_errors.join("; ")
                ));
            }
            _ => {}
        }
        let mut candidate_layer = match scope {
            Scope::Global => self.global.clone(),
            Scope::Project => {
                if self.project_path.is_none() {
                    return Err("no project workspace is open".to_owned());
                }
                if !self.project_trusted {
                    return Err(
                        "project is not trusted; run /trust before saving project Auto Mode settings"
                            .to_owned(),
                    );
                }
                self.project.clone()
            }
        };
        set_dotted(&mut candidate_layer, key, value)?;
        let (cand_global, cand_project) = match scope {
            Scope::Global => (
                &candidate_layer,
                self.project_trusted.then_some(&self.project),
            ),
            Scope::Project => (&self.global, Some(&candidate_layer)),
        };
        merge_layers_to_settings(cand_global, cand_project)
            .map_err(|e| format!("invalid Auto Mode setting {key:?}: {e}"))?;
        let raw_json = serde_json::to_string_pretty(&Value::Object(candidate_layer.clone()))
            .map_err(|e| format!("serialize Auto Mode setting {key:?}: {e}"))?;
        if raw_json.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "updated Auto Mode configuration ({} bytes) exceeds {MAX_CONFIG_BYTES}-byte limit",
                raw_json.len()
            ));
        }
        Ok((candidate_layer, raw_json))
    }

    /// Removes one dotted key from the requested scope layer.
    pub fn unset(&mut self, scope: Scope, key: &str) -> Result<(), String> {
        self.unset_detailed(scope, key)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::unset`].
    pub fn unset_detailed(&mut self, scope: Scope, key: &str) -> Result<(), ConfigCommitError> {
        let layer = self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        unset_dotted(layer, key);
        self.persist_detailed(scope)
    }

    /// Inserts or updates one named engineering profile in the requested scope.
    pub fn upsert_profile(
        &mut self,
        scope: Scope,
        profile: EngineeringProfile,
    ) -> Result<EngineeringProfile, String> {
        self.upsert_profile_detailed(scope, profile)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::upsert_profile`].
    pub fn upsert_profile_detailed(
        &mut self,
        scope: Scope,
        profile: EngineeringProfile,
    ) -> Result<EngineeringProfile, ConfigCommitError> {
        let clean = profile.sanitized();
        if clean.name.is_empty() {
            return Err(ConfigCommitError::BeforePublish(
                "profile name must contain ASCII letters, digits, '-' or '_'".to_owned(),
            ));
        }
        let val = serde_json::to_value(&clean).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize profile {:?}: {e}", clean.name))
        })?;
        let layer = self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        let profiles = layer
            .entry("profiles".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !profiles.is_object() {
            *profiles = Value::Object(Map::new());
        }
        if let Some(map) = profiles.as_object_mut() {
            if !map.contains_key(&clean.name) && map.len() >= MAX_PROFILES {
                return Err(ConfigCommitError::BeforePublish(format!(
                    "maximum of {MAX_PROFILES} profiles reached"
                )));
            }
            map.insert(clean.name.clone(), val);
        }
        self.persist_detailed(scope)?;
        Ok(clean)
    }

    /// Removes a named engineering profile from the requested scope.
    pub fn remove_profile(&mut self, scope: Scope, name: &str) -> Result<bool, String> {
        self.remove_profile_detailed(scope, name)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::remove_profile`].
    pub fn remove_profile_detailed(
        &mut self,
        scope: Scope,
        name: &str,
    ) -> Result<bool, ConfigCommitError> {
        let key = sanitize_profile_name(name);
        let layer = self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        let removed = layer
            .get_mut("profiles")
            .and_then(Value::as_object_mut)
            .is_some_and(|map| map.remove(&key).is_some());
        if removed {
            self.persist_detailed(scope)?;
        }
        Ok(removed)
    }

    /// Adds a rubric mapping rule strictly inside the target scope layer
    /// without copying settings across Global and Project scopes.
    pub fn add_rubric_rule(&mut self, scope: Scope, rule: RubricRule) -> Result<(), String> {
        self.add_rubric_rule_detailed(scope, rule)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::add_rubric_rule`].
    pub fn add_rubric_rule_detailed(
        &mut self,
        scope: Scope,
        rule: RubricRule,
    ) -> Result<(), ConfigCommitError> {
        let mut scope_settings = self
            .scope_only_settings(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        scope_settings.rubric.rules.push(rule);
        scope_settings.rubric = scope_settings.rubric.sanitized();
        let rules_val = serde_json::to_value(&scope_settings.rubric.rules).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize rubric rules: {e}"))
        })?;
        let layer = self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        set_dotted(layer, "rubric.rules", rules_val).map_err(ConfigCommitError::BeforePublish)?;
        self.persist_detailed(scope)
    }

    /// Removes a rubric mapping rule by name strictly from the target scope layer.
    pub fn remove_rubric_rule(&mut self, scope: Scope, name: &str) -> Result<bool, String> {
        self.remove_rubric_rule_detailed(scope, name)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::remove_rubric_rule`].
    pub fn remove_rubric_rule_detailed(
        &mut self,
        scope: Scope,
        name: &str,
    ) -> Result<bool, ConfigCommitError> {
        let mut scope_settings = self
            .scope_only_settings(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        let before = scope_settings.rubric.rules.len();
        scope_settings.rubric.rules.retain(|r| r.name != name);
        if scope_settings.rubric.rules.len() == before {
            return Ok(false);
        }
        let rules_val = serde_json::to_value(&scope_settings.rubric.rules).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize rubric rules: {e}"))
        })?;
        let layer = self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        set_dotted(layer, "rubric.rules", rules_val).map_err(ConfigCommitError::BeforePublish)?;
        self.persist_detailed(scope)?;
        Ok(true)
    }

    /// Imports a validated [`PortableAutoBundle`] strictly into the requested scope,
    /// merging profiles and updating rubric/rotation/audit/escalation policies
    /// without leaking overrides between Global and Project scopes.
    pub fn import_bundle(
        &mut self,
        scope: Scope,
        bundle: &PortableAutoBundle,
    ) -> Result<usize, String> {
        self.import_bundle_detailed(scope, bundle)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::import_bundle`].
    pub fn import_bundle_detailed(
        &mut self,
        scope: Scope,
        bundle: &PortableAutoBundle,
    ) -> Result<usize, ConfigCommitError> {
        let mut scoped = self
            .scope_only_settings(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        let mut count = 0usize;
        for (name, profile) in &bundle.profiles {
            if scoped.profiles.len() >= MAX_PROFILES && !scoped.profiles.contains_key(name) {
                break;
            }
            scoped.profiles.insert(name.clone(), profile.portable());
            count += 1;
        }
        scoped.rubric = bundle.rubric.clone().sanitized();
        scoped.rotation = bundle.rotation.clone().sanitized();
        scoped.audit = bundle.audit.clone().sanitized();
        scoped.escalation = bundle.escalation.clone().sanitized();

        let profiles_val = serde_json::to_value(&scoped.profiles).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize imported profiles: {e}"))
        })?;
        let rubric_val = serde_json::to_value(&scoped.rubric).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize imported rubric: {e}"))
        })?;
        let rotation_val = serde_json::to_value(&scoped.rotation).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize imported rotation: {e}"))
        })?;
        let audit_val = serde_json::to_value(&scoped.audit).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize imported audit: {e}"))
        })?;
        let escalation_val = serde_json::to_value(&scoped.escalation).map_err(|e| {
            ConfigCommitError::BeforePublish(format!("serialize imported escalation: {e}"))
        })?;

        let layer = self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        layer.insert("version".to_owned(), json!(SCHEMA_VERSION));
        layer.insert("profiles".to_owned(), profiles_val);
        layer.insert("rubric".to_owned(), rubric_val);
        layer.insert("rotation".to_owned(), rotation_val);
        layer.insert("audit".to_owned(), audit_val);
        layer.insert("escalation".to_owned(), escalation_val);
        self.persist_detailed(scope)?;
        Ok(count)
    }

    fn scope_only_settings(&self, scope: Scope) -> Result<AutoSettings, String> {
        match scope {
            Scope::Global => Ok(merge_layers_to_settings(&self.global, None).unwrap_or_default()),
            Scope::Project => {
                if self.project_path.is_none() {
                    return Err("no project workspace is open".to_owned());
                }
                if !self.project_trusted {
                    return Err(
                        "project is not trusted; run /trust before saving project Auto Mode settings"
                            .to_owned(),
                    );
                }
                Ok(merge_layers_to_settings(&self.project, None).unwrap_or_default())
            }
        }
    }

    /// Clears all overrides in the requested scope (deleting the file if Project).
    pub fn clear(&mut self, scope: Scope) -> Result<(), String> {
        self.clear_detailed(scope)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed-publication variant of [`Self::clear`].
    pub fn clear_detailed(&mut self, scope: Scope) -> Result<(), ConfigCommitError> {
        let layer = self
            .layer_mut(scope)
            .map_err(ConfigCommitError::BeforePublish)?;
        layer.clear();
        self.persist_detailed(scope)
    }

    /// Lists all keys present in the project layer for UI origin hints.
    pub fn project_keys(&self) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        collect_dotted_keys("", &self.project, &mut keys);
        keys
    }

    fn layer_mut(&mut self, scope: Scope) -> Result<&mut Map<String, Value>, String> {
        match scope {
            Scope::Global => Ok(&mut self.global),
            Scope::Project => {
                if self.project_path.is_none() {
                    return Err("no project workspace is open".to_owned());
                }
                if !self.project_trusted {
                    return Err(
                        "project is not trusted; run /trust before saving project Auto Mode settings"
                            .to_owned(),
                    );
                }
                Ok(&mut self.project)
            }
        }
    }

    fn persist(&mut self, scope: Scope) -> Result<(), String> {
        self.persist_detailed(scope)
            .map_err(ConfigCommitError::into_message)
    }

    /// R42A-07: Typed configuration persistence preserving `BeforePublish` vs
    /// `PublishedButDirSyncFailed` across BOTH atomic writes AND empty project-file removal,
    /// while updating `loaded_*_raw` on published disk bytes.
    pub fn persist_detailed(&mut self, scope: Scope) -> Result<(), ConfigCommitError> {
        let (path, encoded_opt, mode) = match scope {
            Scope::Global => {
                let encoded = serde_json::to_string_pretty(&Value::Object(self.global.clone()))
                    .map_err(|e| {
                        ConfigCommitError::BeforePublish(format!(
                            "encode {}: {e}",
                            self.global_path.display()
                        ))
                    })?;
                (self.global_path.clone(), Some(encoded), 0o600)
            }
            Scope::Project => {
                let path = self.project_path.clone().ok_or_else(|| {
                    ConfigCommitError::BeforePublish("no project workspace is open".to_owned())
                })?;
                if self.project.is_empty() {
                    (path, None, 0o644)
                } else {
                    let encoded =
                        serde_json::to_string_pretty(&Value::Object(self.project.clone()))
                            .map_err(|e| {
                                ConfigCommitError::BeforePublish(format!(
                                    "encode {}: {e}",
                                    path.display()
                                ))
                            })?;
                    (path, Some(encoded), 0o644)
                }
            }
        };
        let Some(encoded) = encoded_opt else {
            if path.exists() {
                fs::remove_file(&path).map_err(|e| {
                    ConfigCommitError::BeforePublish(format!(
                        "remove empty {}: {e}",
                        path.display()
                    ))
                })?;
                if let Err(first_err) = config::sync_parent_dir_for_path(&path)
                    && let Err(retry_err) = config::sync_parent_dir_for_path(&path)
                {
                    self.set_loaded_layer_raw(scope, None);
                    return Err(ConfigCommitError::PublishedButDirSyncFailed(format!(
                        "removed empty configuration {} on disk but parent directory durability sync failed ({first_err}; retry: {retry_err})",
                        path.display()
                    )));
                }
            }
            self.set_loaded_layer_raw(scope, None);
            return Ok(());
        };
        if scope == Scope::Global
            && let Some(parent) = path.parent()
        {
            ensure_private_dir(parent).map_err(|e| {
                ConfigCommitError::BeforePublish(format!(
                    "create directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
        // R3-03: Enforce the reader's 512 KiB limit BEFORE replacing the existing file!
        if encoded.len() > MAX_CONFIG_BYTES {
            return Err(ConfigCommitError::BeforePublish(format!(
                "refusing to write {}: encoded configuration is {} bytes (exceeds {MAX_CONFIG_BYTES}-byte limit)",
                path.display(),
                encoded.len()
            )));
        }
        match config::atomic_write_checked(&path, encoded.as_bytes(), mode) {
            Ok(()) => {
                self.set_loaded_layer_raw(scope, Some(encoded));
                Ok(())
            }
            Err(config::AtomicWriteError::BeforePublish(e)) => Err(
                ConfigCommitError::BeforePublish(format!("write {}: {e}", path.display())),
            ),
            Err(config::AtomicWriteError::AfterPublishDirSync(first_err)) => {
                if let Err(retry_err) = config::sync_parent_dir_for_path(&path) {
                    self.set_loaded_layer_raw(scope, Some(encoded));
                    return Err(ConfigCommitError::PublishedButDirSyncFailed(format!(
                        "configuration {} published on disk but parent directory durability sync failed ({first_err}; retry: {retry_err})",
                        path.display()
                    )));
                }
                self.set_loaded_layer_raw(scope, Some(encoded));
                Ok(())
            }
        }
    }
}

/// Creates `dir` (and parents) and ensures `0o700` permissions on Unix when newly created.
pub(crate) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let existed = dir.exists();
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(())
}

fn merge_layers_to_settings(
    global: &Map<String, Value>,
    project: Option<&Map<String, Value>>,
) -> Result<AutoSettings, String> {
    let mut merged = serde_json::to_value(AutoSettings::default())
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    merge_layer(&mut merged, global);
    if let Some(proj) = project {
        merge_layer(&mut merged, proj);
    }
    let migrated = migrate_config_object(merged);
    serde_json::from_value::<AutoSettings>(Value::Object(migrated))
        .map(AutoSettings::sanitized)
        .map_err(|e| e.to_string())
}

fn read_layer_with_raw(
    path: &Path,
    warnings: &mut Vec<String>,
    load_errors: &mut Vec<String>,
) -> (Map<String, Value>, Option<String>) {
    // S04: Distinguish truly absent files (`NotFound`) from permission / IO errors!
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (Map::new(), None),
        Err(err) => {
            let msg = format!("could not inspect {}: {err}", path.display());
            warnings.push(msg.clone());
            load_errors.push(msg);
            return (Map::new(), None);
        }
    };
    if meta.len() > MAX_CONFIG_BYTES as u64 {
        let msg = format!(
            "ignored {}: exceeds {MAX_CONFIG_BYTES} bytes",
            path.display()
        );
        warnings.push(msg.clone());
        load_errors.push(msg);
        return (Map::new(), None);
    }
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) => {
            let msg = format!("could not read {}: {err}", path.display());
            warnings.push(msg.clone());
            load_errors.push(msg);
            return (Map::new(), None);
        }
    };
    let raw_utf8 = std::str::from_utf8(&bytes).ok().map(str::to_owned);
    (
        parse_layer_bytes(path, &bytes, warnings, load_errors),
        raw_utf8,
    )
}

fn parse_layer_bytes(
    path: &Path,
    bytes: &[u8],
    warnings: &mut Vec<String>,
    load_errors: &mut Vec<String>,
) -> Map<String, Value> {
    if bytes.len() > MAX_CONFIG_BYTES {
        let msg = format!(
            "ignored {}: exceeds {MAX_CONFIG_BYTES} bytes",
            path.display()
        );
        warnings.push(msg.clone());
        load_errors.push(msg);
        return Map::new();
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        let msg = format!("ignored empty {}", path.display());
        warnings.push(msg.clone());
        load_errors.push(msg);
        return Map::new();
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(map)) => {
            // S04: Validate `version` type strictly BEFORE any migration!
            if let Some(ver_val) = map.get("version") {
                match ver_val.as_u64() {
                    Some(ver) if ver > u64::from(SCHEMA_VERSION) => {
                        let msg = format!(
                            "ignored {}: unsupported schema version {ver} (maximum supported is {SCHEMA_VERSION}); staying safely in Manual defaults",
                            path.display()
                        );
                        warnings.push(msg.clone());
                        load_errors.push(msg);
                        return Map::new();
                    }
                    Some(_) => {}
                    None => {
                        let msg = format!(
                            "ignored {}: invalid non-integer schema version {ver_val}; staying safely in Manual defaults",
                            path.display()
                        );
                        warnings.push(msg.clone());
                        load_errors.push(msg);
                        return Map::new();
                    }
                }
            }
            if let Err(err) = merge_layers_to_settings(&map, None) {
                let msg = format!(
                    "ignored invalid Auto Mode settings in {} ({err}); staying safely in Manual defaults",
                    path.display()
                );
                warnings.push(msg.clone());
                load_errors.push(msg);
                return Map::new();
            }
            map
        }
        Ok(_) => {
            let msg = format!("ignored {}: root must be a JSON object", path.display());
            warnings.push(msg.clone());
            load_errors.push(msg);
            Map::new()
        }
        Err(err) => {
            let msg = format!("ignored malformed {}: {err}", path.display());
            warnings.push(msg.clone());
            load_errors.push(msg);
            Map::new()
        }
    }
}

/// Returns true when `(path, key)` is a known schema field (including optional
/// `skip_serializing_if` keys) so clearing an optional field never resurrects
/// its prior value, while genuinely unknown forward-compatible keys ARE preserved (S03).
fn is_known_schema_key(path: &str, key: &str) -> bool {
    match path {
        "" => matches!(
            key,
            "version"
                | "mode"
                | "decision"
                | "summarizer"
                | "profiles"
                | "rubric"
                | "rotation"
                | "audit"
                | "escalation"
                | "budgets"
                | "rateLimitRecovery"
                | "defaultProfile"
                | "nonInteractive"
                | "backgroundMaxWaitSeconds"
                | "preset"
                | "git"
                | "failover"
                | "missionScope"
                | "maxHardeningContinuationTurns"
        ),
        "missionScope" => matches!(
            key,
            "policy"
                | "onScopeExpansion"
                | "allowRelatedCorrectiveWork"
                | "allowBoundedImprovements"
                | "useJevForAmbiguousScope"
                | "defaultRoadmapPaths"
                | "defaultExclusions"
        ),
        "decision" => matches!(
            key,
            "provider"
                | "surface"
                | "model"
                | "auth"
                | "endpoint"
                | "timeoutSeconds"
                | "maxRetries"
                | "cacheEnabled"
                | "longContext"
                | "maxDecisionsPerTask"
                | "maxDecisionsPerSession"
                | "maxDecisionSpendUsd"
                | "decisionCooldownSeconds"
                | "onFailure"
                | "conservativeFallbackProfile"
                | "minConfidence"
                | "minProfileSwitchConfidence"
                | "minContextRotationConfidence"
                | "minAuditConfidence"
                | "minEscalationConfidence"
        ),
        "summarizer" => matches!(
            key,
            "enabled"
                | "provider"
                | "model"
                | "auth"
                | "thinking"
                | "timeoutSeconds"
                | "maxRetries"
                | "maxInputTokens"
                | "maxOutputTokens"
                | "maxCallsPerTask"
                | "maxCallsPerSession"
                | "maxSpendUsd"
                | "onFailure"
        ),
        "profiles.*" => matches!(
            key,
            "name"
                | "role"
                | "description"
                | "enabled"
                | "executor"
                | "advisorEnabled"
                | "advisorPolicy"
                | "advisor"
                | "advisorMaxPerTask"
                | "advisorFallback"
                | "advisorTimeoutSeconds"
                | "advisorRetries"
                | "advisorRetryOnTimeout"
                | "advisorOnUnavailable"
                | "allowArbitratorAsSubstituteAdvisor"
                | "arbitratorEnabled"
                | "arbitrator"
                | "arbitratorMaxPerTask"
                | "arbitratorMaySubstituteAdvisor"
                | "ralphEnabled"
                | "ralphMaxIterations"
                | "ralphReflectEvery"
                | "contextPolicy"
                | "verificationRequired"
                | "readOnly"
                | "budget"
                | "fallbackProfiles"
                | "allowBillingChangeOnFallback"
        ),
        "profiles.*.budget" => matches!(key, "maxCalls" | "maxTokens" | "maxSpendUsd"),
        "profiles.*.executor"
        | "profiles.*.advisor"
        | "profiles.*.advisorFallback"
        | "profiles.*.arbitrator"
        | "failover.approvedFallbackModels[]"
        | "failover.roleOverrides.*.approvedFallbacks[]"
        | "failover.profileOverrides.*.approvedExecutorFallbacks[]"
        | "failover.profileOverrides.*.approvedAdvisorFallbacks[]"
        | "failover.profileOverrides.*.approvedArbitratorFallbacks[]" => {
            matches!(key, "provider" | "model" | "thinking" | "auth")
        }
        "rotation" => matches!(
            key,
            "enabled"
                | "rotateAtPercent"
                | "hardRotateAtPercent"
                | "minTurnsBetweenRotations"
                | "minMinutesBetweenRotations"
                | "preserveRecentMessages"
                | "includeHandoverSummary"
                | "archiveSession"
        ),
        "rateLimitRecovery" => matches!(
            key,
            "enabled"
                | "maxRetries"
                | "initialBackoffSeconds"
                | "maxBackoffSeconds"
                | "respectRetryAfter"
                | "maxTotalWaitSeconds"
                | "autoContinueAfterWait"
                | "neverFallbackToMetered"
        ),
        "rubric" => matches!(
            key,
            "defaultProfile"
                | "rules"
                | "allowMultiPhase"
                | "allowAutomaticProfileSwitching"
                | "allowAutomaticContextRotation"
                | "allowAutomaticAudit"
                | "allowAutomaticSpecialistEscalation"
                | "allowAutomaticMeteredApiFallback"
                | "allowAutomaticBillingChange"
        ),
        "rubric.rules[]" | "rubric.rules.*" => matches!(
            key,
            "name"
                | "categories"
                | "minComplexity"
                | "maxComplexity"
                | "minRisk"
                | "maxRisk"
                | "projectTypes"
                | "targetProfile"
                | "requireAdvisor"
                | "requireRalph"
                | "contextStrategy"
                | "requireAudit"
                | "escalationProfile"
        ),
        "audit" => matches!(
            key,
            "enabled"
                | "twoStageIndependent"
                | "auditProfile"
                | "hardeningProfile"
                | "returnProfile"
                | "everyNRalphIterations"
                | "everyNSubstantiveTurns"
                | "everyNMinutes"
                | "onMilestoneCompletion"
                | "onReleaseReadiness"
                | "maxAuditsPerTask"
                | "maxHardeningCycles"
                | "minMinutesBetweenAudits"
                | "minChangedFilesForPeriodicAudit"
                | "requireAdvisorReview"
        ),
        "escalation" => matches!(
            key,
            "enabled"
                | "specialistProfile"
                | "consecutiveFailuresThreshold"
                | "unproductiveTurnsThreshold"
                | "maxEscalationsPerTask"
                | "cooldownTurns"
        ),
        "budgets" => matches!(
            key,
            "executor"
                | "advisor"
                | "arbitrator"
                | "decisionEngine"
                | "summarizer"
                | "specialist"
                | "audits"
                | "totalTask"
                | "onExhausted"
        ),
        "budgets.executor"
        | "budgets.advisor"
        | "budgets.arbitrator"
        | "budgets.decisionEngine"
        | "budgets.summarizer"
        | "budgets.specialist"
        | "budgets.audits"
        | "budgets.totalTask" => matches!(key, "maxCalls" | "maxTokens" | "maxSpendUsd"),
        "git" => matches!(
            key,
            "mode"
                | "triggers"
                | "checkpointOnRalphIteration"
                | "checkpointOnVerifiedMilestone"
                | "checkpointOnCorrectiveWork"
                | "checkpointOnHardeningComplete"
                | "checkpointOnContextRotation"
                | "allowUnverifiedLocalCheckpoints"
                | "allowIntermediateLocalCheckpoints"
                | "scanForSecrets"
                | "secretScanning"
                | "preserveDirtyWorktree"
                | "requireCleanUserWorktree"
                | "blockOnAmbiguousOwnership"
                | "publishCadence"
                | "allowHardeningFastForward"
                | "commandTimeoutSeconds"
                | "authorizedRepositories"
        ),
        "git.triggers" => matches!(
            key,
            "ralphIteration"
                | "verifiedMilestone"
                | "correctiveWork"
                | "hardeningComplete"
                | "contextRotation"
        ),
        "git.authorizedRepositories[]" => matches!(
            key,
            "repoId"
                | "repoRoot"
                | "remoteName"
                | "remoteUrl"
                | "destinationBranch"
                | "allowPublish"
                | "allowHardeningFastForward"
                | "requireVerification"
                | "requireAdvisorApproval"
                | "authorizedAtMs"
        ),
        "failover" => matches!(
            key,
            "strategy"
                | "billingPolicy"
                | "restorationPolicy"
                | "requireProviderFamilyDiversity"
                | "minCapabilityTier"
                | "minAuditCapabilityTier"
                | "maxFailoverAttemptsPerTask"
                | "minHoldBeforeRestoreSeconds"
                | "antiFlappingMinHoldSeconds"
                | "availabilityProbeIntervalSeconds"
                | "defaultCooldownSeconds"
                | "jevUnavailablePolicy"
                | "authorizedMeteredProviders"
                | "approvedFallbackModels"
                | "roleOverrides"
                | "profileOverrides"
        ),
        "failover.roleOverrides.*" => matches!(
            key,
            "strategy" | "billingPolicy" | "minCapabilityTier" | "approvedFallbacks"
        ),
        "failover.profileOverrides.*" => matches!(
            key,
            "strategy"
                | "billingPolicy"
                | "requireProviderFamilyDiversity"
                | "minCapabilityTier"
                | "approvedExecutorFallbacks"
                | "approvedAdvisorFallbacks"
                | "approvedArbitratorFallbacks"
        ),
        _ => false,
    }
}

/// True when `path` is a user-editable dynamic map (deleting an entry must NOT
/// resurrect it as an "unknown key").
fn is_dynamic_map_path(path: &str) -> bool {
    matches!(
        path,
        "profiles" | "failover.roleOverrides" | "failover.profileOverrides"
    )
}

fn child_schema_path(parent: &str, key: &str) -> String {
    if parent.is_empty() {
        key.to_owned()
    } else if is_dynamic_map_path(parent) {
        format!("{parent}.*")
    } else {
        format!("{parent}.{key}")
    }
}

/// Recursively preserves genuinely unknown forward-compatible fields from
/// `existing` into `new_obj` (including inside nested objects AND arrays of
/// objects) without resurrecting intentionally cleared optional schema keys or
/// deleted dynamic map entries (S03).
fn preserve_unknown_fields_recursive(
    new_obj: &mut Map<String, Value>,
    existing: &Map<String, Value>,
    path: &str,
) {
    for (k, existing_val) in existing {
        if let Some(new_val) = new_obj.get_mut(k) {
            let child_path = child_schema_path(path, k);
            match (new_val, existing_val) {
                (Value::Object(new_child), Value::Object(existing_child)) => {
                    preserve_unknown_fields_recursive(new_child, existing_child, &child_path);
                }
                (Value::Array(new_arr), Value::Array(existing_arr)) => {
                    let elem_path = format!("{child_path}[]");
                    let new_arr_snapshot = new_arr.clone();
                    for (idx, new_elem) in new_arr.iter_mut().enumerate() {
                        if let Value::Object(new_elem_obj) = new_elem {
                            // S03: Match object arrays strictly by unambiguous composite keys
                            // (never ambiguous single-field `model` or positional fallback that
                            // could attach unknown fields to a reordered/unrelated item!).
                            let matched_existing = if child_path == "git.authorizedRepositories" {
                                existing_arr.iter().filter_map(Value::as_object).find(|ex| {
                                    ["repoId", "remoteName", "destinationBranch"].iter().all(
                                        |id_k| {
                                            new_elem_obj
                                                .get(*id_k)
                                                .is_some_and(|nv| ex.get(*id_k) == Some(nv))
                                        },
                                    )
                                })
                            } else if child_path == "failover.approvedFallbackModels"
                                || child_path.ends_with(".approvedFallbacks")
                                || child_path.ends_with(".approvedExecutorFallbacks")
                                || child_path.ends_with(".approvedAdvisorFallbacks")
                                || child_path.ends_with(".approvedArbitratorFallbacks")
                            {
                                existing_arr.iter().filter_map(Value::as_object).find(|ex| {
                                    new_elem_obj
                                        .get("provider")
                                        .is_some_and(|nv| ex.get("provider") == Some(nv))
                                        && new_elem_obj
                                            .get("model")
                                            .is_some_and(|nv| ex.get("model") == Some(nv))
                                        && new_elem_obj.get("thinking") == ex.get("thinking")
                                        && new_elem_obj.get("auth") == ex.get("auth")
                                })
                            } else if child_path == "rubric.rules" {
                                // R6-22 + R7-23: Require strict 1-to-1 bijection across BOTH
                                // `existing_arr` AND `new_arr` using the ACTUAL serialized
                                // `RubricRule` composite identity fields so two newly duplicated
                                // rules can NEVER both inherit one predecessor's unknown fields!
                                const RUBRIC_ID_KEYS: &[&str] = &[
                                    "name",
                                    "categories",
                                    "minComplexity",
                                    "maxComplexity",
                                    "minRisk",
                                    "maxRisk",
                                    "projectTypes",
                                    "targetProfile",
                                ];
                                let new_same_id_count = new_arr_snapshot
                                    .iter()
                                    .filter_map(Value::as_object)
                                    .filter(|cand| {
                                        RUBRIC_ID_KEYS
                                            .iter()
                                            .all(|id_k| new_elem_obj.get(*id_k) == cand.get(*id_k))
                                    })
                                    .count();
                                let matches: Vec<&Map<String, Value>> = existing_arr
                                    .iter()
                                    .filter_map(Value::as_object)
                                    .filter(|ex| {
                                        RUBRIC_ID_KEYS
                                            .iter()
                                            .all(|id_k| new_elem_obj.get(*id_k) == ex.get(*id_k))
                                    })
                                    .collect();
                                (new_same_id_count == 1 && matches.len() == 1).then(|| matches[0])
                            } else {
                                let matches: Vec<&Map<String, Value>> = existing_arr
                                    .iter()
                                    .filter_map(Value::as_object)
                                    .filter(|ex| {
                                        new_elem_obj
                                            .get("name")
                                            .is_some_and(|nv| ex.get("name") == Some(nv))
                                    })
                                    .collect();
                                (matches.len() == 1).then(|| matches[0])
                            };
                            let _ = idx;
                            if let Some(ex_obj) = matched_existing {
                                preserve_unknown_fields_recursive(new_elem_obj, ex_obj, &elem_path);
                            }
                        }
                    }
                }
                _ => {}
            }
        } else if !is_dynamic_map_path(path)
            && !is_known_schema_key(path, k)
            && !contains_forbidden_secret_fields(existing_val)
        {
            new_obj.insert(k.clone(), existing_val.clone());
        }
    }
}

/// Computes a minimal project-layer delta object relative to `global_obj` so
/// saving project settings never materializes unmodified global budgets,
/// profiles, or policies into `.goshcoder/auto.json` (S02), AND emits explicit
/// `null` overrides when the project intentionally clears an optional property
/// inherited from global scope (S03).
fn compute_project_delta_object(
    desired: &Map<String, Value>,
    global: &Map<String, Value>,
    path: &str,
) -> Map<String, Value> {
    const DEEP_TOP: [&str; 12] = [
        "decision",
        "summarizer",
        "profiles",
        "rubric",
        "rotation",
        "audit",
        "escalation",
        "budgets",
        "rateLimitRecovery",
        "git",
        "failover",
        "missionScope",
    ];
    let mut delta = Map::new();
    for (k, desired_val) in desired {
        if path.is_empty() && k == "version" {
            continue;
        }
        match global.get(k) {
            Some(global_val) if global_val == desired_val => {
                // Identical to global baseline: inherit from global rather than duplicating.
            }
            Some(Value::Object(global_child)) if desired_val.is_object() => {
                // S02/S03: Recurse into BOTH top-level sections AND individual `profiles.<name>`
                // objects so project overrides write minimal per-field deltas and emit explicit
                // `null` markers when clearing inherited optional profile properties (budgets,
                // auth pins, advisor, arbitrator)!
                let can_recurse = if path.is_empty() {
                    DEEP_TOP.contains(&k.as_str())
                } else {
                    true
                };
                if can_recurse {
                    let child_path = child_schema_path(path, k);
                    let child_delta = compute_project_delta_object(
                        desired_val.as_object().expect("checked"),
                        global_child,
                        &child_path,
                    );
                    if !child_delta.is_empty() {
                        delta.insert(k.clone(), Value::Object(child_delta));
                    }
                } else {
                    delta.insert(k.clone(), desired_val.clone());
                }
            }
            _ => {
                delta.insert(k.clone(), desired_val.clone());
            }
        }
    }
    // S03: If a known optional field exists in global (`Some(...)`) and was
    // explicitly cleared (`None` / omitted) in the project draft, record an
    // explicit `null` override so merging clears the inherited global property!
    if !is_dynamic_map_path(path) {
        for (k, global_val) in global {
            if !desired.contains_key(k) && !global_val.is_null() && is_known_schema_key(path, k) {
                delta.insert(k.clone(), Value::Null);
            }
        }
    }
    delta
}

/// Recursively deep-merges `overlay` onto `base` for nested config sections
/// (`decision`, `summarizer`, `profiles`, `rubric`, `rotation`, `audit`,
/// `escalation`, `budgets`), preserving sibling keys (such as global spend caps
/// when a trusted project overrides only a call limit).
fn merge_layer(base: &mut Map<String, Value>, overlay: &Map<String, Value>) {
    const DEEP_KEYS: [&str; 12] = [
        "decision",
        "summarizer",
        "profiles",
        "rubric",
        "rotation",
        "audit",
        "escalation",
        "budgets",
        "rateLimitRecovery",
        "git",
        "failover",
        "missionScope",
    ];
    for (key, value) in overlay {
        if value.is_null() {
            base.remove(key);
            continue;
        }
        if DEEP_KEYS.contains(&key.as_str())
            && let (Some(Value::Object(base_sub)), Value::Object(overlay_sub)) =
                (base.get_mut(key), value)
        {
            merge_objects_recursive(base_sub, overlay_sub, 8);
            continue;
        }
        base.insert(key.clone(), value.clone());
    }
}

fn merge_objects_recursive(
    base: &mut Map<String, Value>,
    overlay: &Map<String, Value>,
    depth_remaining: usize,
) {
    for (key, value) in overlay {
        if value.is_null() {
            base.remove(key);
            continue;
        }
        if depth_remaining > 0
            && let (Some(Value::Object(base_child)), Value::Object(overlay_child)) =
                (base.get_mut(key), value)
        {
            merge_objects_recursive(base_child, overlay_child, depth_remaining - 1);
            continue;
        }
        base.insert(key.clone(), value.clone());
    }
}

fn migrate_config_object(mut obj: Map<String, Value>) -> Map<String, Value> {
    // S04: Only migrate absent or valid integer versions < SCHEMA_VERSION; never
    // silently overwrite a malformed non-integer `version` value!
    match obj.get("version") {
        None => {
            obj.insert("version".to_owned(), json!(SCHEMA_VERSION));
        }
        Some(v) => {
            if let Some(ver) = v.as_u64()
                && ver < u64::from(SCHEMA_VERSION)
            {
                obj.insert("version".to_owned(), json!(SCHEMA_VERSION));
            }
        }
    }
    obj
}

fn set_dotted(root: &mut Map<String, Value>, key: &str, value: Value) -> Result<(), String> {
    let parts: Vec<&str> = key.split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Err("setting key cannot be empty".to_owned());
    }
    let mut current = root;
    for part in &parts[..parts.len() - 1] {
        let entry = current
            .entry((*part).to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        current = entry
            .as_object_mut()
            .ok_or_else(|| format!("key {part:?} is not an object"))?;
    }
    current.insert(parts[parts.len() - 1].to_owned(), value);
    Ok(())
}

fn unset_dotted(root: &mut Map<String, Value>, key: &str) {
    let parts: Vec<&str> = key.split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return;
    }
    let mut current = root;
    for part in &parts[..parts.len() - 1] {
        let Some(Value::Object(next)) = current.get_mut(*part) else {
            return;
        };
        current = next;
    }
    current.remove(parts[parts.len() - 1]);
}

fn collect_dotted_keys(prefix: &str, map: &Map<String, Value>, out: &mut BTreeSet<String>) {
    for (k, v) in map {
        let full = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        if let Value::Object(sub) = v {
            collect_dotted_keys(&full, sub, out);
        } else {
            out.insert(full);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-auto-cfg-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn default_mode_is_manual_and_preserves_backward_compatibility() {
        let settings = AutoSettings::default();
        assert_eq!(settings.mode, OperatingMode::Manual);
        assert!(!settings.mode.is_active());
        assert_eq!(settings.version, SCHEMA_VERSION);
        assert_eq!(settings.rubric.complexity_levels.len(), 5);
        assert_eq!(settings.rubric.category_descriptions.len(), 15);
    }

    #[test]
    fn two_layer_store_respects_project_trust_boundary() {
        let root = temp_root("trust");
        let agent_dir = root.join("agent");
        let project_dir = root.join("project");
        fs::create_dir_all(project_dir.join(".goshcoder")).unwrap();
        fs::write(
            project_dir.join(".goshcoder/auto.json"),
            r#"{"mode":"full","decision":{"confidenceThreshold":0.42}}"#,
        )
        .unwrap();

        // Untrusted project MUST NOT override global Manual mode!
        let untrusted = AutoStore::load(&agent_dir, Some(&project_dir), false);
        assert_eq!(untrusted.settings().mode, OperatingMode::Manual);
        assert!((untrusted.settings().decision.confidence_threshold - 0.65).abs() < 1e-6);
        assert!(
            untrusted
                .clone()
                .set(Scope::Project, "mode", json!("full"))
                .is_err()
        );

        // Trusted project overrides load cleanly.
        let mut trusted = AutoStore::load(&agent_dir, Some(&project_dir), true);
        assert_eq!(trusted.settings().mode, OperatingMode::Full);
        assert!((trusted.settings().decision.confidence_threshold - 0.42).abs() < 1e-6);

        trusted.clear(Scope::Project).expect("clear project");
        assert!(!project_dir.join(".goshcoder/auto.json").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_bundle_strips_auth_and_rejects_embedded_secrets() {
        let mut settings = AutoSettings::default();
        let mut profile = EngineeringProfile {
            name: "sustained".to_owned(),
            description: "Sustained dev".to_owned(),
            executor: RoleTarget::new(
                "openai",
                "gpt-4o-mini",
                "medium",
                Some(AuthMechanism::Environment),
            ),
            ..EngineeringProfile::default()
        };
        profile = profile.sanitized();
        settings.profiles.insert(profile.name.clone(), profile);

        let bundle = PortableAutoBundle::from_settings(&settings);
        assert!(bundle.profiles["sustained"].executor.auth.is_none());
        let serialized = bundle.to_json_pretty().expect("serialize");
        let parsed = PortableAutoBundle::from_json(&serialized).expect("reimport");
        assert!(parsed.profiles.contains_key("sustained"));

        let poisoned = r#"{"format":"goshcoder-auto-bundle","version":1,"profiles":{},"rubric":{},"apiKey":"sk-proj-secret1234567890"}"#;
        assert!(PortableAutoBundle::from_json(poisoned).is_err());
    }

    #[test]
    fn validation_catches_jev_router_jev_summarizer_and_unsupported_capabilities() {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|key| match key {
                "OPENAI_API_KEY" => Some("sk-test-openai-key-12345678".to_owned()),
                "TYPESAFE_API_KEY" => Some("ts-test-key-12345678".to_owned()),
                _ => None,
            }),
        )
        .expect("catalog");
        let mut settings = AutoSettings {
            mode: OperatingMode::Full,
            ..AutoSettings::default()
        };
        settings.decision.model = "typesafe/jev-router".to_owned();
        settings.summarizer.enabled = true;
        settings.summarizer.provider = "typesafe".to_owned();
        settings.summarizer.model = "jev-latest".to_owned();

        // Pick an actual OpenAI model from the catalog to test unsupported thinking level.
        let mut bad_profile = EngineeringProfile {
            name: "bad".to_owned(),
            executor: RoleTarget::new("openai", "nonexistent-model-xyz", "xhigh", None),
            arbitrator_enabled: true,
            arbitrator: Some(RoleTarget::new("opencode-cli", "default", "", None)),
            ..EngineeringProfile::default()
        };
        bad_profile = bad_profile.sanitized();
        settings.profiles.insert("bad".to_owned(), bad_profile);

        let issues = validate_settings(&settings, &catalog);
        assert!(issues.iter().any(|i| i.path == "decision.model"));
        assert!(issues.iter().any(|i| i.path == "summarizer.model"));
        assert!(issues.iter().any(|i| i.path == "profiles.bad.executor"));
        assert!(issues.iter().any(|i| i.path == "profiles.bad.arbitrator"));
    }

    #[test]
    fn rubric_rule_matching_works_across_category_complexity_risk_and_project_type() {
        let mut rubric = ClassificationRubric::default();
        rubric.rules.push(RubricRule {
            name: "os-arch".to_owned(),
            categories: vec![
                TaskCategory::ArchitecturePlanning,
                TaskCategory::NewApplication,
            ],
            min_complexity: 4,
            max_complexity: 5,
            min_risk: RiskLevel::High,
            max_risk: RiskLevel::Critical,
            project_types: vec!["rust".to_owned(), "os".to_owned()],
            target_profile: "arch".to_owned(),
            require_advisor: Some(true),
            require_ralph: Some(true),
            context_strategy: Some(ContextStrategy::FreshSession),
            require_audit: Some(true),
            escalation_profile: Some("specialist".to_owned()),
        });
        assert!(
            rubric
                .match_rule(TaskCategory::NewApplication, 4, RiskLevel::High, "rust")
                .is_some()
        );
        assert!(
            rubric
                .match_rule(TaskCategory::GeneralQuestion, 1, RiskLevel::Low, "rust")
                .is_none()
        );
        assert!(
            rubric
                .match_rule(TaskCategory::NewApplication, 4, RiskLevel::High, "python")
                .is_none()
        );
    }

    #[test]
    fn store_rejects_invalid_set_before_persisting_and_guards_future_schema_versions() {
        let root = temp_root("validate-set-schema");
        let agent_dir = root.join("agent");
        let project_dir = root.join("project");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(&project_dir).unwrap();

        let mut store = AutoStore::load(&agent_dir, Some(&project_dir), true);
        store
            .set(Scope::Global, "mode", json!("assisted"))
            .expect("valid mode");
        // Attempt invalid enum value: must return Err AND leave previous valid config intact!
        let err = store
            .set(Scope::Global, "mode", json!("totally_bogus_mode"))
            .unwrap_err();
        assert!(err.contains("invalid Auto Mode setting"));
        assert_eq!(store.settings().mode, OperatingMode::Assisted);

        // Reload from disk: previous valid Assisted config still persisted cleanly.
        let reloaded = AutoStore::load(&agent_dir, Some(&project_dir), true);
        assert_eq!(reloaded.settings().mode, OperatingMode::Assisted);
        assert!(reloaded.warnings().is_empty());

        // Unsupported future schema version must warn and fall back safely to Manual!
        fs::write(
            agent_dir.join(CONFIG_FILE),
            r#"{"version": 99, "mode": "full"}"#,
        )
        .unwrap();
        let future = AutoStore::load(&agent_dir, Some(&project_dir), true);
        assert_eq!(future.settings().mode, OperatingMode::Manual);
        assert!(
            future
                .warnings()
                .iter()
                .any(|w| w.contains("unsupported schema version 99"))
        );

        // Empty or truncated JSON must warn and fall back safely to Manual (never Full Auto).
        for raw in ["", "   \n ", "{ \"mode\": \"full\""] {
            fs::write(agent_dir.join(CONFIG_FILE), raw).unwrap();
            let broken = AutoStore::load(&agent_dir, Some(&project_dir), true);
            assert_eq!(broken.settings().mode, OperatingMode::Manual);
            assert!(!broken.warnings().is_empty());
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn deep_merge_preserves_nested_budget_siblings_and_scopes_never_leak() {
        let root = temp_root("deep-merge-scope");
        let agent_dir = root.join("agent");
        let project_dir = root.join("project");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(project_dir.join(".goshcoder")).unwrap();

        let mut store = AutoStore::load(&agent_dir, Some(&project_dir), true);
        store
            .set(Scope::Global, "budgets.executor.maxSpendUsd", json!(12.5))
            .unwrap();
        store.set(Scope::Global, "mode", json!("assisted")).unwrap();
        store
            .set(Scope::Project, "budgets.executor.maxCalls", json!(40))
            .unwrap();
        store.set(Scope::Project, "mode", json!("full")).unwrap();

        // Trusted merge must keep BOTH global maxSpendUsd AND project maxCalls!
        let merged = store.settings();
        assert_eq!(merged.budgets.executor.max_spend_usd, Some(12.5));
        assert_eq!(merged.budgets.executor.max_calls, Some(40));
        assert_eq!(merged.mode, OperatingMode::Full);

        // Adding a rubric rule to Global MUST NOT copy Project's `mode: "full"` into Global!
        store
            .add_rubric_rule(
                Scope::Global,
                RubricRule {
                    name: "r1".to_owned(),
                    categories: vec![TaskCategory::BugInvestigation],
                    min_complexity: 2,
                    max_complexity: 4,
                    min_risk: RiskLevel::Low,
                    max_risk: RiskLevel::High,
                    project_types: Vec::new(),
                    target_profile: "dev".to_owned(),
                    require_advisor: None,
                    require_ralph: None,
                    context_strategy: None,
                    require_audit: None,
                    escalation_profile: None,
                },
            )
            .unwrap();
        let global_only = AutoStore::load(&agent_dir, None, false);
        assert_eq!(
            global_only.settings().mode,
            OperatingMode::Assisted,
            "Project mode must not leak into Global auto.json on rubric add"
        );
        assert_eq!(global_only.settings().rubric.rules.len(), 1);

        // Importing a portable bundle into Global MUST NOT leak Project mode into Global!
        let bundle = PortableAutoBundle::from_settings(&AutoSettings::default());
        store.import_bundle(Scope::Global, &bundle).unwrap();
        let global_after_import = AutoStore::load(&agent_dir, None, false);
        assert_eq!(global_after_import.settings().mode, OperatingMode::Assisted);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn validation_detects_circular_fallbacks_jev_executors_zero_budgets_and_extended_secrets() {
        let catalog = Catalog::with_environment(
            None,
            Arc::new(|key| match key {
                "OPENAI_API_KEY" => Some("sk-test-openai-key-12345678".to_owned()),
                "TYPESAFE_API_KEY" => Some("ts-test-key-12345678".to_owned()),
                _ => None,
            }),
        )
        .expect("catalog");
        let openai_model = catalog
            .provider("openai")
            .unwrap()
            .models()
            .first()
            .unwrap()
            .id
            .clone();

        let mut settings = AutoSettings {
            mode: OperatingMode::Full,
            ..AutoSettings::default()
        };
        // Explicit zero budgets must be preserved by sanitized() (never clamped to 1).
        settings.decision.max_decisions_per_task = 0;
        settings.summarizer.max_calls_per_task = 0;
        settings.audit.max_audits_per_task = 0;
        settings.audit.max_hardening_cycles = 0;
        settings.escalation.max_escalations_per_task = 0;
        let sanitized = settings.clone().sanitized();
        assert_eq!(sanitized.decision.max_decisions_per_task, 0);
        assert_eq!(sanitized.summarizer.max_calls_per_task, 0);
        assert_eq!(sanitized.audit.max_audits_per_task, 0);
        assert_eq!(sanitized.audit.max_hardening_cycles, 0);
        assert_eq!(sanitized.escalation.max_escalations_per_task, 0);

        // Circular fallback chain A -> B -> A + Jev configured as executor.
        settings.profiles.insert(
            "alpha".to_owned(),
            EngineeringProfile {
                name: "alpha".to_owned(),
                executor: RoleTarget::new("openai", &openai_model, "", None),
                fallback_profiles: vec!["beta".to_owned()],
                ..EngineeringProfile::default()
            },
        );
        settings.profiles.insert(
            "beta".to_owned(),
            EngineeringProfile {
                name: "beta".to_owned(),
                executor: RoleTarget::new("openai", &openai_model, "", None),
                fallback_profiles: vec!["alpha".to_owned()],
                ..EngineeringProfile::default()
            },
        );
        settings.profiles.insert(
            "jev-exec".to_owned(),
            EngineeringProfile {
                name: "jev-exec".to_owned(),
                executor: RoleTarget::new("typesafe", "jev-latest", "", None),
                ..EngineeringProfile::default()
            },
        );
        let issues = validate_settings(&settings, &catalog);
        assert!(
            issues
                .iter()
                .any(|i| i.message.contains("circular fallback profile chain")),
            "expected circular fallback error, got: {issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i.path == "profiles.jev-exec.executor"),
            "expected Jev executor rejection, got: {issues:?}"
        );

        // Extended secret detection blocks ts-, AKIA, Bearer, private_key, authorization.
        for bad_json in [
            r#"{"format":"goshcoder-auto-bundle-v1","profiles":{},"authorization":"x"}"#,
            r#"{"format":"goshcoder-auto-bundle-v1","profiles":{},"private_key":"x"}"#,
            r#"{"format":"goshcoder-auto-bundle-v1","profiles":{"a":{"name":"a","description":"ts-live-secret"}}}"#,
            r#"{"format":"goshcoder-auto-bundle-v1","profiles":{"a":{"name":"a","description":"AKIAIOSFODNN7EXAMPLE"}}}"#,
            r#"{"format":"goshcoder-auto-bundle-v1","profiles":{"a":{"name":"a","description":"Bearer eyJhbGciOi"}}}"#,
        ] {
            assert!(
                PortableAutoBundle::from_json(bad_json).is_err(),
                "expected secret rejection for: {bad_json}"
            );
        }
    }
}
