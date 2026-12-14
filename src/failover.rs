//! Intelligent subscription exhaustion detection, provider availability
//! classification, team-level failover planning, Jev-assisted validation, and
//! anti-flapping restoration for GoshCoder 2.4.0.
//!
//! Design invariants:
//! - Original configured profiles in `auto.json` are NEVER silently overwritten;
//!   temporary failover assignments live separately in [`ActiveFailoverState`].
//! - Temporary HTTP 429 rate limits are NEVER misclassified as confirmed
//!   subscription exhaustion and trigger bounded retry/cooldown rather than
//!   immediate team switching.
//! - Every Jev recommendation is validated deterministically in Rust against
//!   billing authorization, budgets, catalog capabilities, reasoning effort,
//!   anti-self-review rules, provider-family diversity, and audit quality floors.
//! - When Jev itself fails over, deterministic fallback or safe pause is used
//!   with zero recursive self-approval dependency.
//! - A provider outage is NEVER treated as an engineering disagreement and
//!   NEVER triggers arbitration.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    advisor::{self, BillingKind},
    agent::CancellationToken,
    agents::{self, FailureKind},
    auto_config::{AutoSettings, EngineeringProfile, ProfileRole, RoleTarget},
    auto_lifecycle::{DecisionAuthority, LifecyclePhase},
    catalog::Catalog,
    decision::{
        Answer, DecisionBackend, DecisionProvider, DecisionRequest, OPENROUTER_DEFAULT_MODEL,
        Question, TYPESAFE_DEFAULT_MODEL, is_jev_router_model,
    },
    discovery::is_jev_model,
    providers, stream,
};

/// Default anti-flapping hold window in seconds (5 minutes).
pub const DEFAULT_ANTI_FLAPPING_HOLD_SECS: u64 = 300;
/// Default bounded availability probe interval in seconds (2 minutes).
pub const DEFAULT_PROBE_INTERVAL_SECS: u64 = 120;
/// Default bounded failover attempts per task.
pub const DEFAULT_MAX_FAILOVER_ATTEMPTS: u32 = 6;

// ---------------------------------------------------------------------------
// Configuration Enums & Structs

/// Engineering role eligible for failover.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum FailoverRole {
    #[default]
    Executor,
    Advisor,
    Arbitrator,
    Summarizer,
    DecisionEngine,
}

impl FailoverRole {
    pub const ALL: [Self; 5] = [
        Self::Executor,
        Self::Advisor,
        Self::Arbitrator,
        Self::Summarizer,
        Self::DecisionEngine,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Executor => "executor",
            Self::Advisor => "advisor",
            Self::Arbitrator => "arbitrator",
            Self::Summarizer => "summarizer",
            Self::DecisionEngine => "decision-engine",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Executor => "Executor",
            Self::Advisor => "Advisor",
            Self::Arbitrator => "Arbitrator",
            Self::Summarizer => "Summarizer",
            Self::DecisionEngine => "Decision Engine",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "executor" | "exec" => Some(Self::Executor),
            "advisor" | "adv" => Some(Self::Advisor),
            "arbitrator" | "arb" => Some(Self::Arbitrator),
            "summarizer" | "sum" => Some(Self::Summarizer),
            "decision" | "decision-engine" | "jev" => Some(Self::DecisionEngine),
            _ => None,
        }
    }
}

/// Strategy governing how GoshCoder reacts when a provider becomes unavailable.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailoverStrategy {
    /// Failover disabled (pause/error using existing behavior).
    #[default]
    Disabled,
    /// Deterministic ordered fallback through approved candidates & eligible providers.
    OrderedDeterministic,
    /// Ask Jev to recommend among validated candidates; Rust validates & applies.
    IntelligentRecommendation,
    /// Ask Jev to recommend among validated candidates; require user approval before switching.
    RecommendationWithApproval,
}

impl FailoverStrategy {
    pub const ALL: [Self; 4] = [
        Self::Disabled,
        Self::OrderedDeterministic,
        Self::IntelligentRecommendation,
        Self::RecommendationWithApproval,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::OrderedDeterministic => "ordered-deterministic",
            Self::IntelligentRecommendation => "intelligent-recommendation",
            Self::RecommendationWithApproval => "recommendation-with-approval",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Disabled => "Disabled",
            Self::OrderedDeterministic => "Ordered deterministic fallback",
            Self::IntelligentRecommendation => "Intelligent recommendation (Jev)",
            Self::RecommendationWithApproval => "Recommendation with user approval",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "disabled" | "off" | "none" => Some(Self::Disabled),
            "ordered" | "deterministic" | "ordered-deterministic" => {
                Some(Self::OrderedDeterministic)
            }
            "intelligent" | "intelligent-recommendation" | "jev" | "auto" => {
                Some(Self::IntelligentRecommendation)
            }
            "approval" | "recommendation-with-approval" | "assisted" => {
                Some(Self::RecommendationWithApproval)
            }
            _ => None,
        }
    }
}

/// Billing authorization policy during failover.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailoverBillingPolicy {
    /// Strictly stay within subscription/coding-agent providers (default).
    #[default]
    SubscriptionOnly,
    /// Prefer subscription providers, allowing metered API fallback ONLY on
    /// explicitly authorized providers within configured budgets.
    PreferSubscriptionWithAuthorizedMetered,
    /// Allow any explicitly authorized provider (subscription or metered) within budget.
    AnyAuthorizedWithinBudget,
}

impl FailoverBillingPolicy {
    pub const ALL: [Self; 3] = [
        Self::SubscriptionOnly,
        Self::PreferSubscriptionWithAuthorizedMetered,
        Self::AnyAuthorizedWithinBudget,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubscriptionOnly => "subscription-only",
            Self::PreferSubscriptionWithAuthorizedMetered => {
                "prefer-subscription-authorized-metered"
            }
            Self::AnyAuthorizedWithinBudget => "any-authorized-within-budget",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::SubscriptionOnly => "Subscription providers only",
            Self::PreferSubscriptionWithAuthorizedMetered => {
                "Prefer subscriptions (authorized metered fallback)"
            }
            Self::AnyAuthorizedWithinBudget => "Any authorized provider within budget",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "subscription" | "subscription-only" | "sub-only" => Some(Self::SubscriptionOnly),
            "prefer-subscription"
            | "prefer-subscription-authorized-metered"
            | "authorized-metered" => Some(Self::PreferSubscriptionWithAuthorizedMetered),
            "any" | "any-authorized" | "any-authorized-within-budget" => {
                Some(Self::AnyAuthorizedWithinBudget)
            }
            _ => None,
        }
    }
}

/// Policy controlling when an original provider is restored after failover.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailoverRestorationPolicy {
    /// Restore original team at the next safe execution checkpoint after reset/hold.
    #[default]
    NextSafeCheckpoint,
    /// Restore original team after the active milestone completes.
    AfterCurrentMilestone,
    /// Retain the temporary replacement until explicitly restored by the user.
    ManualOnly,
}

impl FailoverRestorationPolicy {
    pub const ALL: [Self; 3] = [
        Self::NextSafeCheckpoint,
        Self::AfterCurrentMilestone,
        Self::ManualOnly,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NextSafeCheckpoint => "next-safe-checkpoint",
            Self::AfterCurrentMilestone => "after-current-milestone",
            Self::ManualOnly => "manual-only",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::NextSafeCheckpoint => "Restore at next safe checkpoint",
            Self::AfterCurrentMilestone => "Restore after current milestone",
            Self::ManualOnly => "Retain until manually restored",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "checkpoint" | "next-safe-checkpoint" | "next" => Some(Self::NextSafeCheckpoint),
            "milestone" | "after-current-milestone" => Some(Self::AfterCurrentMilestone),
            "manual" | "manual-only" | "retain" => Some(Self::ManualOnly),
            _ => None,
        }
    }
}

/// Behavior when Jev itself is unavailable during an intelligent failover decision.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JevFailoverFallback {
    /// Fall back to deterministic priority ordering without consulting Jev.
    #[default]
    DeterministicFallback,
    /// Pause safely for human action when Jev is unavailable.
    Pause,
}

impl JevFailoverFallback {
    pub const ALL: [Self; 2] = [Self::DeterministicFallback, Self::Pause];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeterministicFallback => "deterministic-fallback",
            Self::Pause => "pause",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::DeterministicFallback => "Use deterministic fallback",
            Self::Pause => "Pause for user",
        }
    }
}

/// Coarse model capability tier used to prevent silently downgrading critical roles.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum CapabilityTier {
    /// Fast / lightweight utility models (e.g., Haiku, Flash-Lite, Nano, Mini).
    Basic,
    /// Solid everyday coding models (e.g., Ember, Flash, Spark, Sol).
    #[default]
    Standard,
    /// Strong reasoning models suitable for architecture, sustained review, and hardening.
    Advanced,
    /// Frontier flagship reasoning models (e.g., Opus, Astra, Wonder Full, Neon, Mythos).
    Frontier,
}

impl CapabilityTier {
    pub const ALL: [Self; 4] = [Self::Basic, Self::Standard, Self::Advanced, Self::Frontier];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Standard => "standard",
            Self::Advanced => "advanced",
            Self::Frontier => "frontier",
        }
    }
}

/// Optional per-role failover override.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleFailoverOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<FailoverStrategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_policy: Option<FailoverBillingPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_capability_tier: Option<CapabilityTier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_fallbacks: Vec<RoleTarget>,
}

impl RoleFailoverOverride {
    pub fn portable(&self) -> Self {
        Self {
            strategy: self.strategy,
            billing_policy: self
                .billing_policy
                .map(|_| FailoverBillingPolicy::SubscriptionOnly),
            min_capability_tier: self.min_capability_tier,
            approved_fallbacks: self
                .approved_fallbacks
                .iter()
                .map(RoleTarget::portable)
                .collect(),
        }
    }
}

/// Optional per-profile failover override.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProfileFailoverOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<FailoverStrategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_policy: Option<FailoverBillingPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_provider_family_diversity: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_capability_tier: Option<CapabilityTier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_executor_fallbacks: Vec<RoleTarget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_advisor_fallbacks: Vec<RoleTarget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_arbitrator_fallbacks: Vec<RoleTarget>,
}

impl ProfileFailoverOverride {
    pub fn portable(&self) -> Self {
        Self {
            strategy: self.strategy,
            billing_policy: self
                .billing_policy
                .map(|_| FailoverBillingPolicy::SubscriptionOnly),
            require_provider_family_diversity: self.require_provider_family_diversity,
            min_capability_tier: self.min_capability_tier,
            approved_executor_fallbacks: self
                .approved_executor_fallbacks
                .iter()
                .map(RoleTarget::portable)
                .collect(),
            approved_advisor_fallbacks: self
                .approved_advisor_fallbacks
                .iter()
                .map(RoleTarget::portable)
                .collect(),
            approved_arbitrator_fallbacks: self
                .approved_arbitrator_fallbacks
                .iter()
                .map(RoleTarget::portable)
                .collect(),
        }
    }
}

/// Complete failover configuration embedded in [`crate::auto_config::AutoSettings`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FailoverSettings {
    pub strategy: FailoverStrategy,
    pub billing_policy: FailoverBillingPolicy,
    pub restoration_policy: FailoverRestorationPolicy,
    pub require_provider_family_diversity: bool,
    pub min_audit_capability_tier: CapabilityTier,
    /// Metered API providers explicitly authorized by the user for fallback when
    /// `billing_policy` allows metered fallback (stripped on portable export).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authorized_metered_providers: Vec<String>,
    /// Globally approved ordered fallback models across roles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_fallback_models: Vec<RoleTarget>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_overrides: BTreeMap<FailoverRole, RoleFailoverOverride>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_overrides: BTreeMap<String, ProfileFailoverOverride>,
    pub max_failover_attempts_per_task: u32,
    pub anti_flapping_min_hold_seconds: u64,
    pub availability_probe_interval_seconds: u64,
    pub jev_unavailable_policy: JevFailoverFallback,
}

impl Default for FailoverSettings {
    fn default() -> Self {
        Self {
            strategy: FailoverStrategy::Disabled,
            billing_policy: FailoverBillingPolicy::SubscriptionOnly,
            restoration_policy: FailoverRestorationPolicy::NextSafeCheckpoint,
            require_provider_family_diversity: true,
            min_audit_capability_tier: CapabilityTier::Advanced,
            authorized_metered_providers: Vec::new(),
            approved_fallback_models: Vec::new(),
            role_overrides: BTreeMap::new(),
            profile_overrides: BTreeMap::new(),
            max_failover_attempts_per_task: DEFAULT_MAX_FAILOVER_ATTEMPTS,
            anti_flapping_min_hold_seconds: DEFAULT_ANTI_FLAPPING_HOLD_SECS,
            availability_probe_interval_seconds: DEFAULT_PROBE_INTERVAL_SECS,
            jev_unavailable_policy: JevFailoverFallback::DeterministicFallback,
        }
    }
}

impl FailoverSettings {
    pub fn sanitized(mut self) -> Self {
        self.max_failover_attempts_per_task = self.max_failover_attempts_per_task.clamp(1, 50);
        self.anti_flapping_min_hold_seconds = self.anti_flapping_min_hold_seconds.clamp(10, 86_400);
        self.availability_probe_interval_seconds =
            self.availability_probe_interval_seconds.clamp(10, 3_600);
        self.authorized_metered_providers = self
            .authorized_metered_providers
            .into_iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.approved_fallback_models.truncate(32);
        self
    }

    /// Strips metered billing authorizations and auth pins so portable imports
    /// never silently authorize new billing arrangements.
    pub fn portable(&self) -> Self {
        Self {
            strategy: self.strategy,
            billing_policy: FailoverBillingPolicy::SubscriptionOnly,
            restoration_policy: self.restoration_policy,
            require_provider_family_diversity: self.require_provider_family_diversity,
            min_audit_capability_tier: self.min_audit_capability_tier,
            authorized_metered_providers: Vec::new(),
            approved_fallback_models: self
                .approved_fallback_models
                .iter()
                .map(RoleTarget::portable)
                .collect(),
            role_overrides: self
                .role_overrides
                .iter()
                .map(|(k, v)| (*k, v.portable()))
                .collect(),
            profile_overrides: self
                .profile_overrides
                .iter()
                .map(|(k, v)| (k.clone(), v.portable()))
                .collect(),
            max_failover_attempts_per_task: self.max_failover_attempts_per_task,
            anti_flapping_min_hold_seconds: self.anti_flapping_min_hold_seconds,
            availability_probe_interval_seconds: self.availability_probe_interval_seconds,
            jev_unavailable_policy: self.jev_unavailable_policy,
        }
    }

    pub fn effective_strategy(&self, profile_name: &str, role: FailoverRole) -> FailoverStrategy {
        self.profile_overrides
            .get(profile_name)
            .and_then(|o| o.strategy)
            .or_else(|| self.role_overrides.get(&role).and_then(|o| o.strategy))
            .unwrap_or(self.strategy)
    }

    pub fn effective_billing_policy(
        &self,
        profile_name: &str,
        role: FailoverRole,
    ) -> FailoverBillingPolicy {
        self.profile_overrides
            .get(profile_name)
            .and_then(|o| o.billing_policy)
            .or_else(|| {
                self.role_overrides
                    .get(&role)
                    .and_then(|o| o.billing_policy)
            })
            .unwrap_or(self.billing_policy)
    }

    pub fn effective_family_diversity(&self, profile_name: &str) -> bool {
        self.profile_overrides
            .get(profile_name)
            .and_then(|o| o.require_provider_family_diversity)
            .unwrap_or(self.require_provider_family_diversity)
    }
}

// ---------------------------------------------------------------------------
// Provider Availability Classification (Section 17)

/// Explicit 10-way classification of provider unavailability.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderFailureClass {
    ConfirmedSubscriptionExhaustion,
    TemporaryRateLimit,
    ProviderServiceOutage,
    ExpiredAuthentication,
    RevokedAuthorization,
    UnsupportedModel,
    ProviderModelLimit,
    NetworkFailure,
    MeteredApiBudgetExhaustion,
    #[default]
    UnknownAvailability,
}

impl ProviderFailureClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfirmedSubscriptionExhaustion => "confirmed-subscription-exhaustion",
            Self::TemporaryRateLimit => "temporary-rate-limit",
            Self::ProviderServiceOutage => "provider-service-outage",
            Self::ExpiredAuthentication => "expired-authentication",
            Self::RevokedAuthorization => "revoked-authorization",
            Self::UnsupportedModel => "unsupported-model",
            Self::ProviderModelLimit => "provider-model-limit",
            Self::NetworkFailure => "network-failure",
            Self::MeteredApiBudgetExhaustion => "metered-api-budget-exhaustion",
            Self::UnknownAvailability => "unknown-availability",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::ConfirmedSubscriptionExhaustion => "subscription exhausted",
            Self::TemporaryRateLimit => "temporary rate limit",
            Self::ProviderServiceOutage => "provider outage",
            Self::ExpiredAuthentication => "expired authentication",
            Self::RevokedAuthorization => "revoked authorization",
            Self::UnsupportedModel => "unsupported model",
            Self::ProviderModelLimit => "model-specific quota limit",
            Self::NetworkFailure => "network failure",
            Self::MeteredApiBudgetExhaustion => "metered API budget exhausted",
            Self::UnknownAvailability => "availability unknown",
        }
    }

    /// Whether this failure affects only one model pool rather than the entire provider.
    pub const fn is_model_scoped(self) -> bool {
        matches!(self, Self::ProviderModelLimit | Self::UnsupportedModel)
    }

    /// Whether failover should be evaluated immediately (as opposed to bounded same-provider retry).
    pub const fn warrants_immediate_failover(self) -> bool {
        matches!(
            self,
            Self::ConfirmedSubscriptionExhaustion
                | Self::ProviderModelLimit
                | Self::ExpiredAuthentication
                | Self::RevokedAuthorization
                | Self::UnsupportedModel
                | Self::MeteredApiBudgetExhaustion
        )
    }
}

impl fmt::Display for ProviderFailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Structured output of classifying a provider failure signal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderFailureReport {
    pub provider_id: String,
    pub model_id: String,
    pub class: ProviderFailureClass,
    pub retry_after_ms: Option<u64>,
    pub reset_at_ms: Option<i64>,
    pub detail: String,
}

/// Classifies a provider error truthfully using HTTP status, coding-agent
/// [`FailureKind`], error payload text, `Retry-After`, and official quota telemetry.
///
/// Never infers [`ProviderFailureClass::ConfirmedSubscriptionExhaustion`] from
/// a single HTTP 429 rate-limit response.
#[allow(clippy::too_many_arguments)]
pub fn classify_provider_failure(
    provider_id: &str,
    model_id: &str,
    http_status: Option<u16>,
    agent_failure: Option<FailureKind>,
    error_text: &str,
    retry_after_ms: Option<u64>,
    allowance_remaining_pct: Option<f64>,
    known_reset_at_ms: Option<i64>,
) -> ProviderFailureReport {
    let lower = error_text.to_ascii_lowercase();
    let is_agent = agents::is_agent_provider(provider_id);

    // 1. Authentication / authorization failures
    if agent_failure == Some(FailureKind::SignedOut)
        || http_status == Some(401)
        || [
            "token expired",
            "session expired",
            "oauth session expired",
            "not logged in",
            "please run /login",
            "authentication_failed",
            "invalid_api_key",
            "expired authentication",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class: ProviderFailureClass::ExpiredAuthentication,
            retry_after_ms: None,
            reset_at_ms: None,
            detail: truncate_detail(error_text),
        };
    }

    if http_status == Some(403)
        || [
            "revoked",
            "account suspended",
            "permission denied",
            "access_denied",
            "forbidden",
            "organization disabled",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class: ProviderFailureClass::RevokedAuthorization,
            retry_after_ms: None,
            reset_at_ms: None,
            detail: truncate_detail(error_text),
        };
    }

    // 2. Unsupported / retired model
    if http_status == Some(404)
        || [
            "model_not_found",
            "model not found",
            "does not exist",
            "unsupported model",
            "model has been retired",
            "not a valid model id",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class: ProviderFailureClass::UnsupportedModel,
            retry_after_ms: None,
            reset_at_ms: None,
            detail: truncate_detail(error_text),
        };
    }

    // 3. Metered API budget exhaustion (HTTP 402 unless OpenRouter transient in-flight budget)
    if (http_status == Some(402) && !lower.contains("openrouter_in_flight_budget"))
        || [
            "insufficient credits",
            "insufficient_quota",
            "credit balance is too low",
            "out of budget",
            "available balance",
            "billing limit",
            "spend limit exceeded",
            "local budget exhausted",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        let class = if is_agent {
            ProviderFailureClass::ConfirmedSubscriptionExhaustion
        } else {
            ProviderFailureClass::MeteredApiBudgetExhaustion
        };
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class,
            retry_after_ms: None,
            reset_at_ms: known_reset_at_ms,
            detail: truncate_detail(error_text),
        };
    }

    // 4. Model-specific quota pool exhaustion (e.g. Opus pool exhausted while Sonnet ok)
    let mentions_model_pool = [
        "seven_day_opus",
        "seven_day_sonnet",
        "model quota",
        "model limit reached",
        "opus limit",
        "sonnet limit",
        "per-model limit",
    ]
    .iter()
    .any(|p| lower.contains(p));
    if mentions_model_pool {
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class: ProviderFailureClass::ProviderModelLimit,
            retry_after_ms,
            reset_at_ms: known_reset_at_ms,
            detail: truncate_detail(error_text),
        };
    }

    // 5. Confirmed subscription exhaustion (explicit quota telemetry <= 0.5% OR explicit exhaustion signal)
    let explicit_sub_exhaustion = [
        "usagelimitexceeded",
        "usage_limit_exceeded",
        "usage limit reached",
        "monthly usage limit reached",
        "weekly usage limit reached",
        "5-hour limit reached",
        "you've hit your",
        "subscription exhausted",
        "subscription limit reached",
        "quota exhausted",
        "subscription_sharing_usage_limit_exceeded",
    ]
    .iter()
    .any(|p| lower.contains(p));
    let zero_remaining = allowance_remaining_pct.is_some_and(|pct| pct <= 0.5);
    if explicit_sub_exhaustion
        || zero_remaining
        || (agent_failure == Some(FailureKind::Quota)
            && !lower.contains("429")
            && !lower.contains("too many requests"))
    {
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
            retry_after_ms,
            reset_at_ms: known_reset_at_ms,
            detail: truncate_detail(error_text),
        };
    }

    // 6. Temporary rate limiting (HTTP 429 / RPM / TPM / openrouter in-flight budget)
    if http_status == Some(429)
        || lower.contains("openrouter_in_flight_budget")
        || [
            "too many requests",
            "rate limit",
            "rate_limit",
            "ratelimitexceeded",
            "requests per minute",
            "tokens per minute",
            "retry-after",
            "throttl",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        let reset = known_reset_at_ms.or_else(|| {
            retry_after_ms.map(|ms| now_epoch_ms().saturating_add(ms.min(i64::MAX as u64) as i64))
        });
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class: ProviderFailureClass::TemporaryRateLimit,
            retry_after_ms,
            reset_at_ms: reset,
            detail: truncate_detail(error_text),
        };
    }

    // 7. Provider service outage (5xx / overloaded)
    if http_status.is_some_and(|s| s >= 500)
        || [
            "service unavailable",
            "bad gateway",
            "gateway timeout",
            "internal server error",
            "overloaded",
            "server_error",
            "503",
            "502",
            "504",
            "529",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class: ProviderFailureClass::ProviderServiceOutage,
            retry_after_ms,
            reset_at_ms: known_reset_at_ms,
            detail: truncate_detail(error_text),
        };
    }

    // 8. Network / transport failure
    if [
        "connection refused",
        "connection reset",
        "timed out",
        "timeout",
        "dns",
        "failed to lookup",
        "broken pipe",
        "tls",
        "unexpected eof",
        "network unreachable",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        return ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class: ProviderFailureClass::NetworkFailure,
            retry_after_ms,
            reset_at_ms: None,
            detail: truncate_detail(error_text),
        };
    }

    ProviderFailureReport {
        provider_id: provider_id.to_owned(),
        model_id: model_id.to_owned(),
        class: ProviderFailureClass::UnknownAvailability,
        retry_after_ms,
        reset_at_ms: known_reset_at_ms,
        detail: truncate_detail(error_text),
    }
}

/// Persisted availability entry for one provider or `(provider, model)` pool.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProviderAvailabilityRecord {
    pub provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub failure_class: ProviderFailureClass,
    pub detected_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
    pub cooldown_until_ms: i64,
    pub consecutive_failures: u32,
    pub last_probe_at_ms: i64,
    pub detail: String,
}

/// Bounded per-provider availability & cooldown tracker persisted across restarts.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProviderAvailabilityTracker {
    pub records: BTreeMap<String, ProviderAvailabilityRecord>,
}

impl ProviderAvailabilityTracker {
    fn key(provider_id: &str, model_id: Option<&str>) -> String {
        match model_id {
            Some(m) if !m.is_empty() => {
                format!(
                    "{}::{}",
                    provider_id.to_ascii_lowercase(),
                    m.to_ascii_lowercase()
                )
            }
            _ => provider_id.to_ascii_lowercase(),
        }
    }

    /// Records a classified provider failure and computes a bounded cooldown so
    /// GoshCoder never repeatedly hammers an exhausted provider.
    pub fn record_failure(&mut self, report: &ProviderFailureReport, now_ms: i64) {
        let model_scope = report
            .class
            .is_model_scoped()
            .then_some(report.model_id.as_str());
        let key = Self::key(&report.provider_id, model_scope);
        let prev_failures = self.records.get(&key).map_or(0, |r| r.consecutive_failures);
        let next_failures = prev_failures.saturating_add(1);

        let default_cooldown_ms: i64 = match report.class {
            ProviderFailureClass::ConfirmedSubscriptionExhaustion
            | ProviderFailureClass::ProviderModelLimit => 30 * 60 * 1000, // 30m default if reset time unknown
            ProviderFailureClass::ExpiredAuthentication
            | ProviderFailureClass::RevokedAuthorization
            | ProviderFailureClass::UnsupportedModel
            | ProviderFailureClass::MeteredApiBudgetExhaustion => 60 * 60 * 1000, // 1h until fixed
            ProviderFailureClass::TemporaryRateLimit => {
                report.retry_after_ms.unwrap_or(15_000).min(300_000) as i64
            }
            ProviderFailureClass::ProviderServiceOutage => {
                (30_000i64 * i64::from(next_failures.min(10))).min(5 * 60 * 1000)
            }
            ProviderFailureClass::NetworkFailure | ProviderFailureClass::UnknownAvailability => {
                (15_000i64 * i64::from(next_failures.min(8))).min(2 * 60 * 1000)
            }
        };

        let cooldown_until_ms = match report.reset_at_ms {
            Some(reset) if reset > now_ms => reset,
            _ => now_ms.saturating_add(default_cooldown_ms),
        };

        if self.records.len() >= 64 && !self.records.contains_key(&key) {
            // Evict oldest entry to keep persisted state strictly bounded.
            if let Some(oldest_key) = self
                .records
                .iter()
                .min_by_key(|(_, rec)| rec.detected_at_ms)
                .map(|(k, _)| k.clone())
            {
                self.records.remove(&oldest_key);
            }
        }

        self.records.insert(
            key,
            ProviderAvailabilityRecord {
                provider_id: report.provider_id.clone(),
                model_id: model_scope.map(str::to_owned),
                failure_class: report.class,
                detected_at_ms: now_ms,
                reset_at_ms: report.reset_at_ms,
                cooldown_until_ms,
                consecutive_failures: next_failures,
                last_probe_at_ms: now_ms,
                detail: report.detail.clone(),
            },
        );
    }

    /// Marks a provider (and optional model pool) healthy again after recovery.
    pub fn mark_recovered(&mut self, provider_id: &str, model_id: Option<&str>) {
        self.records.remove(&Self::key(provider_id, None));
        if let Some(m) = model_id {
            self.records.remove(&Self::key(provider_id, Some(m)));
        }
    }

    /// Returns the active unavailability record if `(provider_id, model_id)` is
    /// currently in cooldown or exhausted at `now_ms`.
    pub fn unavailable_record(
        &self,
        provider_id: &str,
        model_id: &str,
        now_ms: i64,
    ) -> Option<&ProviderAvailabilityRecord> {
        // Check model-scoped block first, then provider-wide block.
        if let Some(rec) = self.records.get(&Self::key(provider_id, Some(model_id)))
            && now_ms < rec.cooldown_until_ms
        {
            return Some(rec);
        }
        if let Some(rec) = self.records.get(&Self::key(provider_id, None))
            && now_ms < rec.cooldown_until_ms
        {
            return Some(rec);
        }
        None
    }

    /// Returns true if enough time has elapsed to probe a previously unavailable provider.
    pub fn ready_for_probe(
        &self,
        provider_id: &str,
        model_id: &str,
        now_ms: i64,
        probe_interval_secs: u64,
    ) -> bool {
        let Some(rec) = self
            .records
            .get(&Self::key(provider_id, Some(model_id)))
            .or_else(|| self.records.get(&Self::key(provider_id, None)))
        else {
            return true;
        };
        if let Some(reset) = rec.reset_at_ms
            && now_ms < reset
        {
            return false;
        }
        if now_ms < rec.cooldown_until_ms {
            return false;
        }
        let interval_ms = (probe_interval_secs.max(10) * 1000) as i64;
        now_ms.saturating_sub(rec.last_probe_at_ms) >= interval_ms
    }

    pub fn note_probe(&mut self, provider_id: &str, model_id: &str, now_ms: i64) {
        if let Some(rec) = self
            .records
            .get_mut(&Self::key(provider_id, Some(model_id)))
        {
            rec.last_probe_at_ms = now_ms;
        }
        if let Some(rec) = self.records.get_mut(&Self::key(provider_id, None)) {
            rec.last_probe_at_ms = now_ms;
        }
    }
}

// ---------------------------------------------------------------------------
// Temporary Team & Active Failover State (Sections 16, 19, 21, 22)

/// Complete role assignment for one engineering team (original or temporary failover).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TeamAssignment {
    pub executor: RoleTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisor: Option<RoleTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arbitrator: Option<RoleTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summarizer: Option<RoleTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_engine: Option<RoleTarget>,
}

impl TeamAssignment {
    pub fn from_profile(profile: &EngineeringProfile, settings: &AutoSettings) -> Self {
        Self {
            executor: profile.executor.clone(),
            advisor: profile
                .advisor_enabled
                .then(|| profile.advisor.clone())
                .flatten(),
            arbitrator: profile
                .arbitrator_enabled
                .then(|| profile.arbitrator.clone())
                .flatten(),
            summarizer: (settings.summarizer.enabled && settings.summarizer.is_configured())
                .then(|| settings.summarizer.target()),
            decision_engine: Some(RoleTarget::new(
                settings.decision.provider.catalog_provider_id(),
                settings.decision.model.clone(),
                String::new(),
                settings.decision.auth,
            )),
        }
    }

    pub fn role_target(&self, role: FailoverRole) -> Option<&RoleTarget> {
        match role {
            FailoverRole::Executor => self.executor.is_configured().then_some(&self.executor),
            FailoverRole::Advisor => self.advisor.as_ref().filter(|t| t.is_configured()),
            FailoverRole::Arbitrator => self.arbitrator.as_ref().filter(|t| t.is_configured()),
            FailoverRole::Summarizer => self.summarizer.as_ref().filter(|t| t.is_configured()),
            FailoverRole::DecisionEngine => {
                self.decision_engine.as_ref().filter(|t| t.is_configured())
            }
        }
    }

    pub fn summary(&self) -> String {
        let mut parts = vec![format!("exec={}", self.executor.reference())];
        if let Some(adv) = self.advisor.as_ref().filter(|t| t.is_configured()) {
            parts.push(format!("adv={}", adv.reference()));
        }
        if let Some(arb) = self.arbitrator.as_ref().filter(|t| t.is_configured()) {
            parts.push(format!("arb={}", arb.reference()));
        }
        parts.join(" · ")
    }

    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.executor.reference(),
            self.advisor.as_ref().map_or("", |t| t.model.as_str()),
            self.arbitrator.as_ref().map_or("", |t| t.model.as_str()),
            self.summarizer.as_ref().map_or("", |t| t.model.as_str()),
            self.decision_engine
                .as_ref()
                .map_or("", |t| t.model.as_str())
        )
    }
}

/// Active temporary team replacement state persisted separately from permanent config.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ActiveFailoverState {
    pub failover_id: String,
    pub original_profile: String,
    pub original_team: TeamAssignment,
    pub effective_team: TeamAssignment,
    pub failed_role: FailoverRole,
    pub failed_provider: String,
    pub failed_model: String,
    pub failure_class: ProviderFailureClass,
    pub reason: String,
    pub authority: DecisionAuthority,
    pub activated_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known_reset_at_ms: Option<i64>,
    pub restoration_eligible_after_ms: i64,
    pub restoration_pending: bool,
    pub awaiting_user_approval: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visited_chain: Vec<String>,
    pub attempt_count: u32,
    /// True when the advisor model changed and fresh independent review is owed
    /// (existing approvals are NEVER transferred to a different model!).
    pub requires_fresh_independent_review: bool,
}

impl ActiveFailoverState {
    /// Applies the temporary team overlay to a cloned [`EngineeringProfile`]
    /// without mutating the user's permanent configured profile.
    pub fn apply_to_profile(&self, base: &EngineeringProfile) -> EngineeringProfile {
        let mut effective = base.clone();
        if self.effective_team.executor.is_configured() {
            effective.executor = self.effective_team.executor.clone();
        }
        if base.advisor_enabled {
            effective.advisor = self.effective_team.advisor.clone();
        }
        if base.arbitrator_enabled {
            effective.arbitrator = self.effective_team.arbitrator.clone();
            effective.arbitrator_enabled = effective.arbitrator.is_some();
        }
        effective
    }
}

// ---------------------------------------------------------------------------
// Provider Family & Capability Tier Inference

/// Returns the canonical AI model family for independence & diversity checks.
pub fn model_family(provider_id: &str, model_id: &str) -> String {
    let prov = provider_id.trim().to_ascii_lowercase();
    let model = model_id.trim().trim_start_matches('~').to_ascii_lowercase();

    if prov == "claude-code"
        || prov == "anthropic"
        || model.contains("claude")
        || model.starts_with("anthropic/")
    {
        return "anthropic".to_owned();
    }
    if prov == "codex-cli"
        || prov == "openai"
        || prov == "azure-openai-responses"
        || model.starts_with("openai/")
        || model.contains("gpt-")
        || model.contains("astra")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
    {
        return "openai".to_owned();
    }
    if prov == "muse-code"
        || prov == "meta"
        || model.starts_with("meta/")
        || model.contains("muse-")
        || model.contains("ember")
        || model.contains("wonder")
        || model.contains("llama")
    {
        return "meta".to_owned();
    }
    if prov == "google"
        || prov == "google-vertex"
        || prov == "antigravity"
        || model.starts_with("google/")
        || model.contains("gemini")
    {
        return "google".to_owned();
    }
    if prov == "xai" || prov == "grok-build" || model.starts_with("x-ai/") || model.contains("grok")
    {
        return "xai".to_owned();
    }
    if prov == "deepseek" || model.contains("deepseek") {
        return "deepseek".to_owned();
    }
    if prov == "mistral"
        || prov == "mistral-vibe"
        || model.contains("mistral")
        || model.contains("codestral")
    {
        return "mistral".to_owned();
    }
    if prov == "moonshotai"
        || prov == "moonshotai-cn"
        || prov == "kimi-coding"
        || prov == "kimi-cli"
        || model.contains("kimi")
    {
        return "moonshot".to_owned();
    }
    if prov == "zai" || prov == "zai-coding-cn" || model.contains("glm") {
        return "zai".to_owned();
    }
    prov
}

/// Estimates capability tier from catalog metadata + model identifier.
pub fn infer_capability_tier(catalog: &Catalog, target: &RoleTarget) -> CapabilityTier {
    let lower = target.model.trim().to_ascii_lowercase();
    if [
        "opus",
        "mythos",
        "astra",
        "wonder-full",
        "gemini-4-neon",
        "gemini-neon",
        "o3",
        "fable",
        "gpt-6.3",
        "gpt-6.2-sol",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return CapabilityTier::Frontier;
    }
    if [
        "sonnet",
        "wonder",
        "gemini-4-carbon",
        "gemini-4-argon",
        "gemini-pro",
        "gpt-6",
        "gpt-5.5",
        "gpt-5.4",
        "deepseek-v4-pro",
        "grok-4",
        "kimi-k3",
        "glm-5.4",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return CapabilityTier::Advanced;
    }
    if ["haiku", "flash-lite", "nano", "mini", "spark-1.2", "small"]
        .iter()
        .any(|k| lower.contains(k))
    {
        return CapabilityTier::Basic;
    }
    if let Some(model) = catalog.model(&target.provider, &target.model) {
        if model.reasoning && model.context_window >= 200_000 {
            return CapabilityTier::Advanced;
        }
        if model.reasoning {
            return CapabilityTier::Standard;
        }
    }
    CapabilityTier::Standard
}

/// Returns whether `target` uses a subscription / coding-agent sign-in rather than metered API.
pub fn target_is_subscription_or_agent(catalog: &Catalog, target: &RoleTarget) -> bool {
    let overview = catalog.auth_overview(&target.provider);
    let mech = target.auth.or(overview.active);
    match mech {
        Some(m) => matches!(
            advisor::billing(&target.provider, m, &overview.environment).kind,
            BillingKind::Subscription | BillingKind::AgentSignIn
        ),
        None => agents::is_agent_provider(&target.provider),
    }
}

// ---------------------------------------------------------------------------
// Candidate Team Validation & Planning (Sections 18, 19, 20, 22)

/// Context supplied to [`plan_failover`].
#[derive(Clone, Debug)]
pub struct FailoverRequest<'a> {
    pub phase: LifecyclePhase,
    pub profile_name: &'a str,
    pub profile: &'a EngineeringProfile,
    pub current_team: &'a TeamAssignment,
    pub failed_role: FailoverRole,
    pub failure: &'a ProviderFailureReport,
    pub task_complexity: u8,
    pub risk_level: &'a str,
    pub remaining_task_budget_usd: Option<f64>,
    pub attempts_in_task: u32,
    pub active_standoff: bool,
    pub retry_budget_remaining: bool,
    pub visited_chain: &'a [String],
    pub now_ms: i64,
}

/// Deterministic decision returned by [`plan_failover`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FailoverOutcome {
    /// Failover disabled by configuration.
    Disabled,
    /// Temporary rate limit — retry on the same provider without switching teams.
    RetrySameProvider { wait_ms: u64, reason: String },
    /// Optional arbitrator is unavailable while no standoff exists — continue without arbitration!
    DeferOptionalRole { role: FailoverRole, reason: String },
    /// Validated replacement team ready for immediate atomic activation.
    ApplyTemporaryTeam {
        state: ActiveFailoverState,
        summary: String,
    },
    /// Validated replacement team awaiting explicit user approval (`RecommendationWithApproval`).
    RequestUserApproval {
        state: ActiveFailoverState,
        summary: String,
    },
    /// No eligible team exists (or strategy/attempts require pausing safely).
    PauseSafe {
        reason: String,
        diagnostics: Vec<String>,
    },
}

/// Strictly validates a candidate replacement team against EVERY safety,
/// billing, budget, capability, independence, and anti-cycle invariant.
#[allow(clippy::too_many_arguments)]
pub fn validate_candidate_team(
    catalog: &Catalog,
    settings: &AutoSettings,
    tracker: &ProviderAvailabilityTracker,
    req: &FailoverRequest<'_>,
    candidate: &TeamAssignment,
) -> Result<(), String> {
    let failover = &settings.failover;
    let billing_policy = failover.effective_billing_policy(req.profile_name, req.failed_role);
    let require_diversity = failover.effective_family_diversity(req.profile_name);
    let in_audit = req.phase.is_audit() || req.profile.role == ProfileRole::Audit;

    // 1. Prevent circular replacement chains.
    let fp = candidate.fingerprint();
    if req.visited_chain.iter().any(|seen| seen == &fp) {
        return Err(format!("circular failover chain detected for team {fp}"));
    }

    // 2. Role-specific validation for the replaced role + all active team roles.
    if req.failed_role == FailoverRole::DecisionEngine {
        let Some(dec) = candidate.decision_engine.as_ref() else {
            return Err("missing decision engine replacement".to_owned());
        };
        if is_jev_router_model(&dec.model) {
            return Err("jev-router is forbidden as decision engine".to_owned());
        }
        let valid_provider = dec.provider == DecisionProvider::TypeSafe.catalog_provider_id()
            || dec.provider == DecisionProvider::OpenRouter.catalog_provider_id();
        if !valid_provider {
            return Err(format!(
                "unsupported decision engine provider {:?}",
                dec.provider
            ));
        }
        if tracker
            .unavailable_record(&dec.provider, &dec.model, req.now_ms)
            .is_some()
        {
            return Err(format!(
                "decision provider {} is currently unavailable",
                dec.provider
            ));
        }
        if catalog.auth_overview(&dec.provider).active.is_none() {
            return Err(format!(
                "decision provider {} has no active credentials",
                dec.provider
            ));
        }
        check_billing_and_budget(
            catalog,
            failover,
            billing_policy,
            req.profile,
            req.current_team.decision_engine.as_ref(),
            dec,
            req.remaining_task_budget_usd,
        )?;
        return Ok(());
    }

    if req.failed_role == FailoverRole::Summarizer {
        let Some(sum) = candidate.summarizer.as_ref() else {
            return Err("missing summarizer replacement".to_owned());
        };
        validate_single_role_model(
            catalog,
            tracker,
            sum,
            FailoverRole::Summarizer,
            false,
            settings.summarizer.allow_agent_bridge,
            CapabilityTier::Basic,
            req.now_ms,
        )?;
        check_billing_and_budget(
            catalog,
            failover,
            billing_policy,
            req.profile,
            req.current_team.summarizer.as_ref(),
            sum,
            req.remaining_task_budget_usd,
        )?;
        return Ok(());
    }

    // Validate Executor
    let min_exec_tier = if in_audit {
        failover.min_audit_capability_tier
    } else {
        failover
            .profile_overrides
            .get(req.profile_name)
            .and_then(|o| o.min_capability_tier)
            .or_else(|| {
                failover
                    .role_overrides
                    .get(&FailoverRole::Executor)
                    .and_then(|o| o.min_capability_tier)
            })
            .unwrap_or(if req.profile.role == ProfileRole::Simple {
                CapabilityTier::Basic
            } else {
                CapabilityTier::Standard
            })
    };
    validate_single_role_model(
        catalog,
        tracker,
        &candidate.executor,
        FailoverRole::Executor,
        in_audit,
        true,
        min_exec_tier,
        req.now_ms,
    )?;
    check_billing_and_budget(
        catalog,
        failover,
        billing_policy,
        req.profile,
        Some(&req.current_team.executor),
        &candidate.executor,
        req.remaining_task_budget_usd,
    )?;

    // Validate Advisor when profile enables advisor
    if req.profile.advisor_enabled {
        let Some(adv) = candidate.advisor.as_ref() else {
            return Err(
                "profile requires an independent advisor, but candidate has none".to_owned(),
            );
        };
        let min_adv_tier = if in_audit || req.profile.role == ProfileRole::Hardening {
            failover.min_audit_capability_tier
        } else {
            failover
                .role_overrides
                .get(&FailoverRole::Advisor)
                .and_then(|o| o.min_capability_tier)
                .unwrap_or(CapabilityTier::Standard)
        };
        validate_single_role_model(
            catalog,
            tracker,
            adv,
            FailoverRole::Advisor,
            false,
            true,
            min_adv_tier,
            req.now_ms,
        )?;
        check_billing_and_budget(
            catalog,
            failover,
            billing_policy,
            req.profile,
            req.current_team.advisor.as_ref(),
            adv,
            req.remaining_task_budget_usd,
        )?;

        // HARD INVARIANT: Never permit an executor to review its own work!
        if candidate
            .executor
            .reference()
            .eq_ignore_ascii_case(&adv.reference())
        {
            return Err(format!(
                "self-review forbidden: executor and advisor cannot both be {}",
                adv.reference()
            ));
        }
        if require_diversity
            && model_family(&candidate.executor.provider, &candidate.executor.model)
                == model_family(&adv.provider, &adv.model)
        {
            return Err(format!(
                "provider-family diversity required: executor ({}) and advisor ({}) share family {:?}",
                candidate.executor.reference(),
                adv.reference(),
                model_family(&adv.provider, &adv.model)
            ));
        }
    }

    // Validate optional Arbitrator when present
    if let Some(arb) = candidate.arbitrator.as_ref().filter(|t| t.is_configured()) {
        validate_single_role_model(
            catalog,
            tracker,
            arb,
            FailoverRole::Arbitrator,
            false,
            true,
            CapabilityTier::Standard,
            req.now_ms,
        )?;
        check_billing_and_budget(
            catalog,
            failover,
            billing_policy,
            req.profile,
            req.current_team.arbitrator.as_ref(),
            arb,
            req.remaining_task_budget_usd,
        )?;
        if arb
            .reference()
            .eq_ignore_ascii_case(&candidate.executor.reference())
        {
            return Err("arbitrator cannot match executor".to_owned());
        }
        if let Some(adv) = candidate.advisor.as_ref()
            && arb.reference().eq_ignore_ascii_case(&adv.reference())
        {
            return Err("arbitrator cannot match advisor".to_owned());
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_single_role_model(
    catalog: &Catalog,
    tracker: &ProviderAvailabilityTracker,
    target: &RoleTarget,
    role: FailoverRole,
    require_read_only_audit: bool,
    allow_agent_bridge: bool,
    min_tier: CapabilityTier,
    now_ms: i64,
) -> Result<(), String> {
    if !target.is_configured() {
        return Err(format!("{} target is empty", role.title()));
    }
    if is_jev_model(&target.provider, &target.model) {
        return Err(format!("Jev cannot be assigned to {}", role.title()));
    }
    if tracker
        .unavailable_record(&target.provider, &target.model, now_ms)
        .is_some()
    {
        return Err(format!(
            "{} is currently marked unavailable/exhausted",
            target.reference()
        ));
    }
    let is_agent = agents::is_agent_provider(&target.provider);
    if !allow_agent_bridge && is_agent {
        return Err(format!(
            "coding agent {} is not permitted for {}",
            target.provider,
            role.title()
        ));
    }
    if matches!(role, FailoverRole::Arbitrator | FailoverRole::Summarizer)
        && let Some(limit) = advisor::arbitrator_read_only_limitation(&target.provider)
    {
        return Err(limit.to_owned());
    }
    if require_read_only_audit
        && is_agent
        && !agents::audit_read_only_enforcement(&target.provider).uses_read_only_permission()
    {
        return Err(format!(
            "{} cannot enforce read-only independent audit",
            target.provider
        ));
    }
    let Some(model) = catalog.model(&target.provider, &target.model) else {
        return Err(format!("{} not found in catalog", target.reference()));
    };
    if !providers::supports_api(&model.api) {
        return Err(format!("unsupported protocol {:?}", model.api));
    }
    if !target.thinking.trim().is_empty() {
        let supported = stream::supported_thinking_levels(&model);
        if !supported.iter().any(|l| l == target.thinking.trim()) {
            return Err(format!(
                "reasoning {:?} unsupported by {}",
                target.thinking,
                target.reference()
            ));
        }
    }
    let auth_ok = match target.auth {
        Some(pinned) => catalog
            .resolve_auth_requiring(&target.provider, pinned)
            .is_ok(),
        None => catalog.auth_overview(&target.provider).active.is_some(),
    };
    if !auth_ok {
        return Err(format!("no active credentials for {}", target.provider));
    }
    let tier = infer_capability_tier(catalog, target);
    if tier < min_tier {
        return Err(format!(
            "{} capability tier ({}) is below required minimum ({})",
            target.reference(),
            tier.as_str(),
            min_tier.as_str()
        ));
    }
    Ok(())
}

fn check_billing_and_budget(
    catalog: &Catalog,
    failover: &FailoverSettings,
    billing_policy: FailoverBillingPolicy,
    profile: &EngineeringProfile,
    original: Option<&RoleTarget>,
    candidate: &RoleTarget,
    remaining_task_budget_usd: Option<f64>,
) -> Result<(), String> {
    // No change on this role -> always allowed.
    if let Some(orig) = original
        && orig.provider == candidate.provider
        && orig.model == candidate.model
    {
        return Ok(());
    }

    let cand_is_sub = target_is_subscription_or_agent(catalog, candidate);
    if cand_is_sub {
        return Ok(());
    }

    // Candidate is metered API! Enforce billing authorization strictly!
    match billing_policy {
        FailoverBillingPolicy::SubscriptionOnly => {
            // If original was already metered on the same provider, allow only if budget permits;
            // NEVER allow subscription -> metered under SubscriptionOnly!
            let orig_was_same_metered = original.is_some_and(|o| {
                !target_is_subscription_or_agent(catalog, o)
                    && o.provider.eq_ignore_ascii_case(&candidate.provider)
            });
            if !orig_was_same_metered {
                return Err(format!(
                    "billing policy SubscriptionOnly rejects metered fallback to {}",
                    candidate.reference()
                ));
            }
        }
        FailoverBillingPolicy::PreferSubscriptionWithAuthorizedMetered => {
            let explicitly_authorized = profile.allow_billing_change_on_fallback
                || failover
                    .authorized_metered_providers
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&candidate.provider));
            if !explicitly_authorized {
                return Err(format!(
                    "metered provider {:?} is not explicitly authorized for failover",
                    candidate.provider
                ));
            }
        }
        FailoverBillingPolicy::AnyAuthorizedWithinBudget => {
            // Credentials already verified; budget check below applies.
        }
    }

    if let Some(rem) = remaining_task_budget_usd
        && rem <= 0.0001
    {
        return Err("remaining metered task budget is exhausted ($0.00 remaining)".to_owned());
    }
    Ok(())
}

/// Builds a strictly bounded, redacted, secret-free Jev [`DecisionRequest`] for
/// choosing among pre-validated candidate failover teams.
pub fn build_jev_failover_request(
    req: &FailoverRequest<'_>,
    candidates: &[TeamAssignment],
) -> DecisionRequest {
    let mut options = BTreeMap::new();
    let mut candidate_meta = Vec::new();
    for (idx, team) in candidates.iter().enumerate() {
        let key = format!("team_{}", idx + 1);
        options.insert(key.clone(), team.summary());
        candidate_meta.push(json!({
            "option": key,
            "executor": team.executor.reference(),
            "executorThinking": team.executor.thinking,
            "advisor": team.advisor.as_ref().map(RoleTarget::reference),
            "arbitrator": team.arbitrator.as_ref().map(RoleTarget::reference),
            "summarizer": team.summarizer.as_ref().map(RoleTarget::reference),
            "decisionEngine": team.decision_engine.as_ref().map(RoleTarget::reference),
        }));
    }

    let state = json!({
        "event": "provider_failover_recommendation",
        "currentPhase": req.phase.as_str(),
        "activeProfile": req.profile_name,
        "profileRole": req.profile.role.as_str(),
        "failedRole": req.failed_role.as_str(),
        "failedProvider": req.failure.provider_id,
        "failedModel": req.failure.model_id,
        "failureClass": req.failure.class.as_str(),
        "taskComplexity": req.task_complexity,
        "riskLevel": req.risk_level,
        "remainingBudgetUsd": req.remaining_task_budget_usd,
        "requiresIndependentAdvisor": req.profile.advisor_enabled,
        "candidates": candidate_meta,
    });

    let mut questions = BTreeMap::new();
    questions.insert(
        "replacement_team".to_owned(),
        Question::choice(
            "Select the best eligible replacement team preserving engineering quality, role independence, and context continuity.",
            options,
        ),
    );
    DecisionRequest::new(state, questions)
}

/// Computes an ordered list of validated replacement teams for [`FailoverRequest`].
pub fn generate_eligible_teams(
    catalog: &Catalog,
    settings: &AutoSettings,
    tracker: &ProviderAvailabilityTracker,
    req: &FailoverRequest<'_>,
) -> (Vec<TeamAssignment>, Vec<String>) {
    let mut diagnostics = Vec::new();
    let mut valid_teams = Vec::new();
    let mut seen_fingerprints = BTreeSet::new();

    if req.failed_role == FailoverRole::DecisionEngine {
        let candidates = [
            RoleTarget::new(
                DecisionProvider::TypeSafe.catalog_provider_id(),
                TYPESAFE_DEFAULT_MODEL,
                "",
                None,
            ),
            RoleTarget::new(
                DecisionProvider::OpenRouter.catalog_provider_id(),
                OPENROUTER_DEFAULT_MODEL,
                "",
                None,
            ),
        ];
        for cand in candidates {
            if cand.provider == req.failure.provider_id {
                continue;
            }
            let mut team = req.current_team.clone();
            team.decision_engine = Some(cand);
            match validate_candidate_team(catalog, settings, tracker, req, &team) {
                Ok(()) => {
                    if seen_fingerprints.insert(team.fingerprint()) {
                        valid_teams.push(team);
                    }
                }
                Err(e) => {
                    if diagnostics.len() < 24 && !diagnostics.contains(&e) {
                        diagnostics.push(e);
                    }
                }
            }
        }
        return (valid_teams, diagnostics);
    }

    if req.failed_role == FailoverRole::Summarizer {
        let pool = collect_candidate_pool(catalog, settings, req, FailoverRole::Summarizer);
        for cand in pool {
            let mut team = req.current_team.clone();
            team.summarizer = Some(cand);
            match validate_candidate_team(catalog, settings, tracker, req, &team) {
                Ok(()) => {
                    if seen_fingerprints.insert(team.fingerprint()) {
                        valid_teams.push(team);
                    }
                }
                Err(e) => {
                    if diagnostics.len() < 24 && !diagnostics.contains(&e) {
                        diagnostics.push(e);
                    }
                }
            }
        }
        return (valid_teams, diagnostics);
    }

    let exec_pool = if req.failed_role == FailoverRole::Executor {
        collect_candidate_pool(catalog, settings, req, FailoverRole::Executor)
    } else {
        vec![req.current_team.executor.clone()]
    };
    let adv_pool = if req.profile.advisor_enabled {
        let mut p = Vec::new();
        if req.failed_role != FailoverRole::Advisor
            && let Some(cur) = req.current_team.advisor.clone()
        {
            p.push(cur);
        }
        p.extend(collect_candidate_pool(
            catalog,
            settings,
            req,
            FailoverRole::Advisor,
        ));
        p
    } else {
        Vec::new()
    };
    let arb_pool = if req.profile.arbitrator_enabled {
        let mut p = Vec::new();
        if req.failed_role != FailoverRole::Arbitrator
            && let Some(cur) = req.current_team.arbitrator.clone()
        {
            p.push(cur);
        }
        p.extend(collect_candidate_pool(
            catalog,
            settings,
            req,
            FailoverRole::Arbitrator,
        ));
        p
    } else {
        Vec::new()
    };

    // Build candidate teams, preferring subscription candidates first and
    // rebalancing advisor/arbitrator automatically when executor replacement
    // collides with advisor's provider family!
    for exec in exec_pool.iter().take(12) {
        if !req.profile.advisor_enabled {
            let mut team = req.current_team.clone();
            team.executor = exec.clone();
            if req.profile.arbitrator_enabled {
                team.arbitrator = pick_independent_arbitrator(
                    catalog, tracker, &arb_pool, exec, None, req.now_ms,
                );
            }
            match validate_candidate_team(catalog, settings, tracker, req, &team) {
                Ok(()) => {
                    if seen_fingerprints.insert(team.fingerprint()) {
                        valid_teams.push(team);
                    }
                }
                Err(e) => {
                    if diagnostics.len() < 24 && !diagnostics.contains(&e) {
                        diagnostics.push(e);
                    }
                }
            }
            continue;
        }

        for adv in adv_pool.iter().take(12) {
            let mut team = req.current_team.clone();
            team.executor = exec.clone();
            team.advisor = Some(adv.clone());
            if req.profile.arbitrator_enabled {
                team.arbitrator = pick_independent_arbitrator(
                    catalog,
                    tracker,
                    &arb_pool,
                    exec,
                    Some(adv),
                    req.now_ms,
                );
            }
            match validate_candidate_team(catalog, settings, tracker, req, &team) {
                Ok(()) => {
                    if seen_fingerprints.insert(team.fingerprint()) {
                        valid_teams.push(team);
                    }
                }
                Err(e) => {
                    if diagnostics.len() < 24 && !diagnostics.contains(&e) {
                        diagnostics.push(e);
                    }
                }
            }
            if valid_teams.len() >= 12 {
                break;
            }
        }
        if valid_teams.len() >= 12 {
            break;
        }
    }

    // Rank subscription-preserving teams ahead of metered fallbacks when billing policy prefers subscriptions.
    let billing_policy = settings
        .failover
        .effective_billing_policy(req.profile_name, req.failed_role);
    if billing_policy == FailoverBillingPolicy::PreferSubscriptionWithAuthorizedMetered {
        valid_teams.sort_by_key(|team| {
            let sub_exec = target_is_subscription_or_agent(catalog, &team.executor);
            let sub_adv = team
                .advisor
                .as_ref()
                .is_none_or(|a| target_is_subscription_or_agent(catalog, a));
            match (sub_exec, sub_adv) {
                (true, true) => 0u8,
                (true, false) | (false, true) => 1u8,
                (false, false) => 2u8,
            }
        });
    }

    (valid_teams, diagnostics)
}

fn pick_independent_arbitrator(
    catalog: &Catalog,
    tracker: &ProviderAvailabilityTracker,
    arb_pool: &[RoleTarget],
    exec: &RoleTarget,
    adv: Option<&RoleTarget>,
    now_ms: i64,
) -> Option<RoleTarget> {
    let exec_ref = exec.reference();
    let adv_ref = adv.map(RoleTarget::reference).unwrap_or_default();
    let exec_fam = model_family(&exec.provider, &exec.model);
    let adv_fam = adv.map(|a| model_family(&a.provider, &a.model));

    // Prefer a fully distinct model family first, then any distinct non-colliding model.
    for require_distinct_family in [true, false] {
        for cand in arb_pool {
            if !cand.is_configured() {
                continue;
            }
            let cref = cand.reference();
            if cref.eq_ignore_ascii_case(&exec_ref) || cref.eq_ignore_ascii_case(&adv_ref) {
                continue;
            }
            if tracker
                .unavailable_record(&cand.provider, &cand.model, now_ms)
                .is_some()
            {
                continue;
            }
            if advisor::arbitrator_read_only_limitation(&cand.provider).is_some() {
                continue;
            }
            if catalog.model(&cand.provider, &cand.model).is_none()
                || catalog.auth_overview(&cand.provider).active.is_none()
            {
                continue;
            }
            if require_distinct_family {
                let cfam = model_family(&cand.provider, &cand.model);
                if cfam == exec_fam || adv_fam.as_deref() == Some(cfam.as_str()) {
                    continue;
                }
            }
            return Some(cand.clone());
        }
    }
    None
}

fn collect_candidate_pool(
    catalog: &Catalog,
    settings: &AutoSettings,
    req: &FailoverRequest<'_>,
    role: FailoverRole,
) -> Vec<RoleTarget> {
    let mut pool = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |mut target: RoleTarget| {
        if !target.is_configured() {
            return;
        }
        // Normalize thinking level to something supported by the candidate model!
        if let Some(model) = catalog.model(&target.provider, &target.model) {
            let supported = stream::supported_thinking_levels(&model);
            if !target.thinking.is_empty() && !supported.iter().any(|s| s == &target.thinking) {
                target.thinking = stream::clamp_thinking_level(&model, &target.thinking);
            }
        }
        let key = format!(
            "{}|{}",
            target.reference().to_ascii_lowercase(),
            target.thinking
        );
        if seen.insert(key) {
            pool.push(target);
        }
    };

    // 1. Profile-level explicit failover overrides
    if let Some(po) = settings.failover.profile_overrides.get(req.profile_name) {
        let slice = match role {
            FailoverRole::Executor => &po.approved_executor_fallbacks,
            FailoverRole::Advisor => &po.approved_advisor_fallbacks,
            FailoverRole::Arbitrator => &po.approved_arbitrator_fallbacks,
            _ => &Vec::new(),
        };
        for t in slice {
            push(t.clone());
        }
    }

    // 2. Profile-level explicit fallback_profiles & advisor_fallback
    if role == FailoverRole::Advisor
        && let Some(fb) = req.profile.advisor_fallback.clone()
    {
        push(fb);
    }
    for fb_name in &req.profile.fallback_profiles {
        if let Some(fb_prof) = settings.profiles.get(fb_name) {
            match role {
                FailoverRole::Executor => push(fb_prof.executor.clone()),
                FailoverRole::Advisor => {
                    if let Some(a) = fb_prof.advisor.clone() {
                        push(a);
                    }
                }
                FailoverRole::Arbitrator => {
                    if let Some(a) = fb_prof.arbitrator.clone() {
                        push(a);
                    }
                }
                _ => {}
            }
        }
    }

    // 3. Role-level explicit overrides
    if let Some(ro) = settings.failover.role_overrides.get(&role) {
        for t in &ro.approved_fallbacks {
            push(t.clone());
        }
    }

    // 4. Global approved fallback models
    for t in &settings.failover.approved_fallback_models {
        push(t.clone());
    }

    // 5. Other configured profiles' models (great source of user-trusted models!)
    for prof in settings.profiles.values() {
        push(prof.executor.clone());
        if let Some(a) = prof.advisor.clone() {
            push(a);
        }
        if let Some(a) = prof.arbitrator.clone() {
            push(a);
        }
    }

    // 6. Ready coding-agent subscriptions & authorized metered providers from live catalog
    let preferred_agent_models: [(&str, &str, &str); 6] = [
        ("claude-code", "sonnet", "high"),
        ("claude-code", "opus", "high"),
        ("codex-cli", "default", "xhigh"),
        ("muse-code", "muse-ember-1.1", "max"),
        ("muse-code", "muse-wonder-full-1.0", "max"),
        ("copilot-cli", "default", "high"),
    ];
    for (prov, mid, think) in preferred_agent_models {
        if catalog.auth_overview(prov).active.is_some() && catalog.model(prov, mid).is_some() {
            push(RoleTarget::new(prov, mid, think, None));
        }
    }

    let preferred_metered_models: [(&str, &str, &str); 6] = if role == FailoverRole::Summarizer {
        [
            ("openrouter", "anthropic/claude-haiku-5.5", "off"),
            ("openrouter", "google/gemini-3.8-flash", "off"),
            ("anthropic", "claude-haiku-5-5", "off"),
            ("openai", "gpt-4.1-mini", "off"),
            ("google", "gemini-3.8-flash", "off"),
            ("openrouter", "openai/gpt-4.1-mini", "off"),
        ]
    } else {
        [
            ("openrouter", "google/gemini-4-neon", "xhigh"),
            ("openrouter", "anthropic/claude-sonnet-5.5", "high"),
            ("openrouter", "anthropic/claude-opus-5.5", "high"),
            ("openrouter", "openai/gpt-6.2-astra", "xhigh"),
            ("anthropic", "claude-sonnet-5-5", "high"),
            ("google", "gemini-4-neon", "xhigh"),
        ]
    };
    for (prov, mid, think) in preferred_metered_models {
        if catalog.auth_overview(prov).active.is_some() && catalog.model(prov, mid).is_some() {
            push(RoleTarget::new(prov, mid, think, None));
        }
    }

    pool
}

/// Plans a validated failover response, optionally consulting Jev when configured.
pub fn plan_failover(
    catalog: &Catalog,
    settings: &AutoSettings,
    tracker: &mut ProviderAvailabilityTracker,
    req: &FailoverRequest<'_>,
    jev_backend: Option<&dyn DecisionBackend>,
    cancel: &CancellationToken,
) -> FailoverOutcome {
    if cancel.is_cancelled() {
        return FailoverOutcome::PauseSafe {
            reason: "failover cancelled before applying replacement".to_owned(),
            diagnostics: Vec::new(),
        };
    }

    // Record availability signal first (prevents hammering exhausted providers).
    tracker.record_failure(req.failure, req.now_ms);

    // 1. Temporary rate limiting retries on the SAME provider without unnecessary team switch!
    if req.failure.class == ProviderFailureClass::TemporaryRateLimit && req.retry_budget_remaining {
        let rl = &settings.rate_limit_recovery;
        let max_backoff_ms = rl.max_backoff_seconds.max(1).saturating_mul(1000);
        let init_ms = rl.initial_backoff_seconds.max(1).saturating_mul(1000);
        let consecutive = tracker
            .records
            .get(&req.failure.provider_id.to_ascii_lowercase())
            .map_or(1, |r| r.consecutive_failures.max(1));
        let exp_ms = init_ms
            .saturating_mul(1u64 << (consecutive.saturating_sub(1).min(6)))
            .min(max_backoff_ms);
        let wait_ms = if rl.respect_retry_after {
            req.failure
                .retry_after_ms
                .map(|ra| ra.min(max_backoff_ms))
                .unwrap_or(exp_ms)
        } else {
            exp_ms
        };
        return FailoverOutcome::RetrySameProvider {
            wait_ms,
            reason: format!(
                "{} temporarily rate-limited; waiting {}ms before same-provider retry (attempt {}/{})",
                req.failure.provider_id, wait_ms, consecutive, rl.max_retries
            ),
        };
    }

    // 2. Arbitrator unavailability without an active disagreement NEVER triggers arbitration!
    if req.failed_role == FailoverRole::Arbitrator && !req.active_standoff {
        return FailoverOutcome::DeferOptionalRole {
            role: FailoverRole::Arbitrator,
            reason: format!(
                "optional arbitrator {}/{} unavailable ({}); continuing without invoking arbitration",
                req.failure.provider_id, req.failure.model_id, req.failure.class
            ),
        };
    }

    let strategy = settings
        .failover
        .effective_strategy(req.profile_name, req.failed_role);
    if strategy == FailoverStrategy::Disabled {
        return FailoverOutcome::Disabled;
    }

    if req.attempts_in_task >= settings.failover.max_failover_attempts_per_task {
        return FailoverOutcome::PauseSafe {
            reason: format!(
                "bounded failover attempt limit ({}) reached for this task",
                settings.failover.max_failover_attempts_per_task
            ),
            diagnostics: Vec::new(),
        };
    }

    if req.failed_role == FailoverRole::DecisionEngine
        && settings.failover.jev_unavailable_policy == JevFailoverFallback::Pause
    {
        return FailoverOutcome::PauseSafe {
            reason: "decision engine unavailable and jevUnavailablePolicy=pause (non-recursive)"
                .to_owned(),
            diagnostics: Vec::new(),
        };
    }

    let (candidates, mut diagnostics) = generate_eligible_teams(catalog, settings, tracker, req);
    if candidates.is_empty() {
        return FailoverOutcome::PauseSafe {
            reason: format!(
                "no eligible replacement team available for {} after {} ({})",
                req.failed_role.title(),
                req.failure.provider_id,
                req.failure.class
            ),
            diagnostics,
        };
    }

    let mut chosen: Option<(TeamAssignment, DecisionAuthority, String)> = None;
    let use_jev = matches!(
        strategy,
        FailoverStrategy::IntelligentRecommendation | FailoverStrategy::RecommendationWithApproval
    ) && req.failed_role != FailoverRole::DecisionEngine;

    if use_jev {
        if let Some(backend) = jev_backend {
            let jev_req = build_jev_failover_request(req, &candidates);
            match backend.evaluate(&jev_req, cancel) {
                Ok(resp) => {
                    if let Some(Answer::Choice { choice, .. }) =
                        resp.answers.get("replacement_team")
                        && let Some(idx_str) = choice.strip_prefix("team_")
                        && let Ok(one_based) = idx_str.parse::<usize>()
                        && let Some(team) = one_based.checked_sub(1).and_then(|i| candidates.get(i))
                    {
                        // Independently re-validate Jev's choice in Rust!
                        match validate_candidate_team(catalog, settings, tracker, req, team) {
                            Ok(()) => {
                                chosen = Some((
                                    team.clone(),
                                    DecisionAuthority::JevValidated,
                                    format!(
                                        "Jev-recommended replacement after {} ({})",
                                        req.failure.provider_id, req.failure.class
                                    ),
                                ));
                            }
                            Err(err) => {
                                diagnostics
                                    .push(format!("rejected invalid Jev recommendation: {err}"));
                            }
                        }
                    } else {
                        diagnostics.push(
                            "Jev returned invalid or unrecognized replacement option".to_owned(),
                        );
                    }
                }
                Err(err) => {
                    diagnostics.push(format!("Jev recommendation unavailable: {err}"));
                }
            }
        } else {
            diagnostics.push("Jev backend not configured/available for failover".to_owned());
        }

        if cancel.is_cancelled() {
            return FailoverOutcome::PauseSafe {
                reason: "failover cancelled during recommendation".to_owned(),
                diagnostics,
            };
        }

        if chosen.is_none()
            && settings.failover.jev_unavailable_policy == JevFailoverFallback::Pause
        {
            return FailoverOutcome::PauseSafe {
                reason: "Jev failover recommendation failed and jevUnavailablePolicy=pause"
                    .to_owned(),
                diagnostics,
            };
        }
    }

    // Deterministic fallback (also used directly for DecisionEngine failover so
    // Jev never recursively approves its own recovery!).
    let (effective_team, authority, reason) = chosen.unwrap_or_else(|| {
        (
            candidates[0].clone(),
            DecisionAuthority::DeterministicFallback,
            format!(
                "deterministic failover after {} ({})",
                req.failure.provider_id, req.failure.class
            ),
        )
    });

    let mut visited_chain = req.visited_chain.to_vec();
    let cur_fp = req.current_team.fingerprint();
    if !visited_chain.contains(&cur_fp) {
        visited_chain.push(cur_fp);
    }
    visited_chain.push(effective_team.fingerprint());

    let hold_ms = (settings.failover.anti_flapping_min_hold_seconds * 1000) as i64;
    let requires_fresh_independent_review = req.profile.advisor_enabled
        && req.current_team.advisor.as_ref().map(RoleTarget::reference)
            != effective_team.advisor.as_ref().map(RoleTarget::reference);

    let awaiting_approval = strategy == FailoverStrategy::RecommendationWithApproval;
    let state = ActiveFailoverState {
        failover_id: uuid::Uuid::now_v7().to_string(),
        original_profile: req.profile_name.to_owned(),
        original_team: req.current_team.clone(),
        effective_team: effective_team.clone(),
        failed_role: req.failed_role,
        failed_provider: req.failure.provider_id.clone(),
        failed_model: req.failure.model_id.clone(),
        failure_class: req.failure.class,
        reason: reason.clone(),
        authority,
        activated_at_ms: req.now_ms,
        known_reset_at_ms: req.failure.reset_at_ms,
        restoration_eligible_after_ms: req.now_ms.saturating_add(hold_ms),
        restoration_pending: false,
        awaiting_user_approval: awaiting_approval,
        visited_chain,
        attempt_count: req.attempts_in_task.saturating_add(1),
        requires_fresh_independent_review,
    };

    let summary = format!(
        "Failover [{}]: {} -> {} ({})",
        req.profile_name,
        req.current_team.summary(),
        effective_team.summary(),
        reason
    );

    if awaiting_approval {
        FailoverOutcome::RequestUserApproval { state, summary }
    } else {
        FailoverOutcome::ApplyTemporaryTeam { state, summary }
    }
}

// ---------------------------------------------------------------------------
// Safe Restoration & Anti-Flapping (Section 21)

/// Result of checking whether an active failover should restore the original team.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RestorationDecision {
    NoActiveFailover,
    WaitForSafeBoundary,
    RetainManualPolicy,
    WaitForMilestone,
    HoldAntiFlapping {
        remaining_ms: i64,
    },
    WaitForReset {
        remaining_ms: i64,
    },
    OriginalStillUnavailable {
        reason: String,
    },
    RestoreOriginalTeam {
        original_profile: String,
        original_team: Box<TeamAssignment>,
    },
}

/// Evaluates whether it is safe and timely to restore the original provider team.
///
/// Never interrupts an active tool call, active consultation, or critical transaction.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_restoration(
    catalog: &Catalog,
    settings: &FailoverSettings,
    tracker: &mut ProviderAvailabilityTracker,
    active: Option<&ActiveFailoverState>,
    safe_checkpoint_boundary: bool,
    at_milestone: bool,
    explicit_manual_restore: bool,
    now_ms: i64,
) -> RestorationDecision {
    let Some(active) = active else {
        return RestorationDecision::NoActiveFailover;
    };
    if !safe_checkpoint_boundary {
        return RestorationDecision::WaitForSafeBoundary;
    }

    if !explicit_manual_restore {
        match settings.restoration_policy {
            FailoverRestorationPolicy::ManualOnly => {
                return RestorationDecision::RetainManualPolicy;
            }
            FailoverRestorationPolicy::AfterCurrentMilestone if !at_milestone => {
                return RestorationDecision::WaitForMilestone;
            }
            _ => {}
        }

        if now_ms < active.restoration_eligible_after_ms {
            return RestorationDecision::HoldAntiFlapping {
                remaining_ms: active.restoration_eligible_after_ms - now_ms,
            };
        }

        if let Some(reset_at) = active.known_reset_at_ms
            && now_ms < reset_at
        {
            return RestorationDecision::WaitForReset {
                remaining_ms: reset_at - now_ms,
            };
        }

        if !tracker.ready_for_probe(
            &active.failed_provider,
            &active.failed_model,
            now_ms,
            settings.availability_probe_interval_seconds,
        ) {
            return RestorationDecision::OriginalStillUnavailable {
                reason: format!(
                    "{} still within cooldown/probe interval",
                    active.failed_provider
                ),
            };
        }
        tracker.note_probe(&active.failed_provider, &active.failed_model, now_ms);
    } else {
        tracker.mark_recovered(&active.failed_provider, Some(&active.failed_model));
    }

    // Verify original failed provider still has active credentials & catalog model.
    if catalog
        .auth_overview(&active.failed_provider)
        .active
        .is_none()
    {
        return RestorationDecision::OriginalStillUnavailable {
            reason: format!("{} has no active credentials", active.failed_provider),
        };
    }

    tracker.mark_recovered(&active.failed_provider, Some(&active.failed_model));
    RestorationDecision::RestoreOriginalTeam {
        original_profile: active.original_profile.clone(),
        original_team: Box::new(active.original_team.clone()),
    }
}

/// Formats a concise failover status report for CLI `goshcoder failover status` and `/failover status`.
pub fn format_failover_status_report(
    settings: &FailoverSettings,
    active: Option<&ActiveFailoverState>,
    tracker: &ProviderAvailabilityTracker,
    now_ms: i64,
) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "Failover strategy: {} ({})",
        settings.strategy.title(),
        settings.strategy.as_str()
    ));
    lines.push(format!(
        "Billing policy: {} ({})",
        settings.billing_policy.title(),
        settings.billing_policy.as_str()
    ));
    lines.push(format!(
        "Restoration policy: {} ({})",
        settings.restoration_policy.title(),
        settings.restoration_policy.as_str()
    ));
    lines.push(format!(
        "Provider-family diversity: {} · Audit floor: {} · Max attempts: {} · Anti-flapping hold: {}s",
        if settings.require_provider_family_diversity {
            "required"
        } else {
            "optional"
        },
        settings.min_audit_capability_tier.as_str(),
        settings.max_failover_attempts_per_task,
        settings.anti_flapping_min_hold_seconds
    ));
    if !settings.authorized_metered_providers.is_empty() {
        lines.push(format!(
            "Authorized metered fallback providers: {}",
            settings.authorized_metered_providers.join(", ")
        ));
    }
    match active {
        Some(af) => {
            lines.push(format!(
                "Active failover: YES (profile={}, failed {} {}/{}, class={})",
                af.original_profile,
                af.failed_role.as_str(),
                af.failed_provider,
                af.failed_model,
                af.failure_class.as_str()
            ));
            lines.push(format!("  Original team:  {}", af.original_team.summary()));
            lines.push(format!("  Effective team: {}", af.effective_team.summary()));
            if let Some(reset) = af.known_reset_at_ms {
                let rem_s = ((reset - now_ms).max(0)) / 1000;
                lines.push(format!("  Known reset: in {rem_s}s"));
            }
            if af.awaiting_user_approval {
                lines.push("  State: awaiting user approval".to_owned());
            } else if af.restoration_pending {
                lines.push("  State: restoration pending next safe checkpoint".to_owned());
            }
            if af.requires_fresh_independent_review {
                lines.push(
                    "  Advisor continuity: replacement advisor requires fresh independent review"
                        .to_owned(),
                );
            }
        }
        None => lines.push("Active failover: none (configured profile active)".to_owned()),
    }
    if tracker.records.is_empty() {
        lines.push("Provider availability issues: none recorded".to_owned());
    } else {
        lines.push("Tracked provider unavailability:".to_owned());
        for rec in tracker.records.values() {
            let rem_s = ((rec.cooldown_until_ms - now_ms).max(0)) / 1000;
            let scope = match rec.model_id.as_deref() {
                Some(m) => format!("{}/{}", rec.provider_id, m),
                None => rec.provider_id.clone(),
            };
            lines.push(format!(
                "  - {scope}: {} (cooldown {rem_s}s, failures={})",
                rec.failure_class.label(),
                rec.consecutive_failures
            ));
        }
    }
    lines.join("\n")
}

fn truncate_detail(raw: &str) -> String {
    raw.trim().chars().take(240).collect()
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(i64::MAX as u128) as i64)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::decision::{DecisionError, DecisionResponse, DecisionUsage};

    struct StubJev {
        choice: Option<String>,
        fail: bool,
    }

    impl DecisionBackend for StubJev {
        fn provider_label(&self) -> String {
            "stub-jev".to_owned()
        }

        fn list_models(
            &self,
            _cancel: &CancellationToken,
        ) -> crate::decision::Result<Vec<crate::decision::DecisionModelInfo>> {
            Ok(Vec::new())
        }

        fn evaluate(
            &self,
            _request: &DecisionRequest,
            _cancel: &CancellationToken,
        ) -> crate::decision::Result<DecisionResponse> {
            if self.fail {
                return Err(DecisionError::Timeout("stub timeout".to_owned()));
            }
            let mut answers = BTreeMap::new();
            if let Some(ch) = &self.choice {
                answers.insert(
                    "replacement_team".to_owned(),
                    Answer::Choice {
                        choice: ch.clone(),
                        probabilities: BTreeMap::from([(ch.clone(), 0.95)]),
                        confidence: Some(0.95),
                    },
                );
            }
            Ok(DecisionResponse {
                id: Some("stub-1".to_owned()),
                model: "jev-test".to_owned(),
                provider: Some("stub-jev".to_owned()),
                answers,
                usage: DecisionUsage::default(),
                duration_ms: 10,
                attempts: 1,
                cached: false,
            })
        }
    }

    fn test_catalog() -> Arc<Catalog> {
        Arc::new(
            Catalog::with_environment(
                None,
                Arc::new(|key| match key {
                    "OPENROUTER_API_KEY" => Some("sk-or-v1-test-failover".to_owned()),
                    "ANTHROPIC_API_KEY" => Some("sk-ant-test-failover".to_owned()),
                    "OPENAI_API_KEY" => Some("sk-proj-test-failover".to_owned()),
                    "GEMINI_API_KEY" => Some("AIzaTestKeyForFailoverUnitTests123456".to_owned()),
                    "TYPESAFE_API_KEY" => Some("ts-test-failover".to_owned()),
                    _ => None,
                }),
            )
            .expect("catalog"),
        )
    }

    #[test]
    fn single_http_429_is_temporary_rate_limit_not_subscription_exhaustion() {
        let rep = classify_provider_failure(
            "claude-code",
            "opus",
            Some(429),
            None,
            "HTTP 429 Too Many Requests: rate limit exceeded",
            Some(30_000),
            None,
            None,
        );
        assert_eq!(rep.class, ProviderFailureClass::TemporaryRateLimit);
        assert!(!rep.class.warrants_immediate_failover());

        let exhausted = classify_provider_failure(
            "muse-code",
            "muse-ember-1.1",
            None,
            Some(FailureKind::Quota),
            "You've hit your weekly usage limit",
            None,
            Some(0.0),
            Some(9_999_999_999_000),
        );
        assert_eq!(
            exhausted.class,
            ProviderFailureClass::ConfirmedSubscriptionExhaustion
        );
        assert!(exhausted.class.warrants_immediate_failover());
    }

    #[test]
    fn team_level_failover_rebalances_advisor_to_preserve_family_diversity() {
        let catalog = test_catalog();
        let mut settings = AutoSettings::default();
        settings.failover.strategy = FailoverStrategy::IntelligentRecommendation;
        settings.failover.billing_policy = FailoverBillingPolicy::AnyAuthorizedWithinBudget;
        settings.failover.require_provider_family_diversity = true;
        settings.failover.approved_fallback_models = vec![
            RoleTarget::new("anthropic", "claude-sonnet-5-5", "high", None),
            RoleTarget::new("openai", "gpt-6.2-astra", "xhigh", None),
            RoleTarget::new("google", "gemini-4-neon", "xhigh", None),
        ];

        let profile = EngineeringProfile {
            name: "sustained".to_owned(),
            role: ProfileRole::Sustained,
            executor: RoleTarget::new("openrouter", "meta/muse-ember", "high", None),
            advisor_enabled: true,
            advisor: Some(RoleTarget::new(
                "anthropic",
                "claude-opus-5-5",
                "high",
                None,
            )),
            arbitrator_enabled: true,
            arbitrator: Some(RoleTarget::new("openai", "gpt-6.2-astra", "xhigh", None)),
            ..Default::default()
        };
        let current_team = TeamAssignment::from_profile(&profile, &settings);
        let failure = classify_provider_failure(
            "openrouter",
            "meta/muse-ember",
            Some(402),
            None,
            "insufficient credits",
            None,
            None,
            None,
        );
        let req = FailoverRequest {
            phase: LifecyclePhase::Implementation,
            profile_name: "sustained",
            profile: &profile,
            current_team: &current_team,
            failed_role: FailoverRole::Executor,
            failure: &failure,
            task_complexity: 3,
            risk_level: "moderate",
            remaining_task_budget_usd: Some(25.0),
            attempts_in_task: 0,
            active_standoff: false,
            retry_budget_remaining: false,
            visited_chain: &[],
            now_ms: 1_000_000,
        };

        let stub_jev = StubJev {
            choice: Some("team_1".to_owned()),
            fail: false,
        };
        let mut tracker = ProviderAvailabilityTracker::default();
        let outcome = plan_failover(
            &catalog,
            &settings,
            &mut tracker,
            &req,
            Some(&stub_jev),
            &CancellationToken::default(),
        );
        match outcome {
            FailoverOutcome::ApplyTemporaryTeam { state, .. } => {
                assert_eq!(state.authority, DecisionAuthority::JevValidated);
                let exec_fam = model_family(
                    &state.effective_team.executor.provider,
                    &state.effective_team.executor.model,
                );
                let adv = state.effective_team.advisor.as_ref().expect("advisor");
                let adv_fam = model_family(&adv.provider, &adv.model);
                assert_ne!(exec_fam, adv_fam, "must never self-review or share family");
                // Original profile was NOT overwritten
                assert_eq!(state.original_team.executor.model, "meta/muse-ember");
            }
            other => panic!("expected ApplyTemporaryTeam, got {other:?}"),
        }
    }

    #[test]
    fn unauthorized_metered_fallback_is_rejected_and_pauses_safely() {
        let catalog = test_catalog();
        let mut settings = AutoSettings::default();
        settings.failover.strategy = FailoverStrategy::OrderedDeterministic;
        settings.failover.billing_policy = FailoverBillingPolicy::SubscriptionOnly;
        settings.failover.approved_fallback_models = vec![RoleTarget::new(
            "openrouter",
            "google/gemini-4-neon",
            "xhigh",
            None,
        )];

        let profile = EngineeringProfile {
            name: "sustained".to_owned(),
            role: ProfileRole::Sustained,
            executor: RoleTarget::new("muse-code", "muse-ember-1.1", "max", None),
            advisor_enabled: false,
            ..Default::default()
        };
        let current_team = TeamAssignment::from_profile(&profile, &settings);
        let failure = classify_provider_failure(
            "muse-code",
            "muse-ember-1.1",
            None,
            Some(FailureKind::Quota),
            "subscription exhausted",
            None,
            Some(0.0),
            None,
        );
        let req = FailoverRequest {
            phase: LifecyclePhase::Implementation,
            profile_name: "sustained",
            profile: &profile,
            current_team: &current_team,
            failed_role: FailoverRole::Executor,
            failure: &failure,
            task_complexity: 3,
            risk_level: "moderate",
            remaining_task_budget_usd: Some(50.0),
            attempts_in_task: 0,
            active_standoff: false,
            retry_budget_remaining: false,
            visited_chain: &[],
            now_ms: 1_000_000,
        };
        let mut tracker = ProviderAvailabilityTracker::default();
        let outcome = plan_failover(
            &catalog,
            &settings,
            &mut tracker,
            &req,
            None,
            &CancellationToken::default(),
        );
        assert!(
            matches!(outcome, FailoverOutcome::PauseSafe { .. }),
            "{outcome:?}"
        );
    }

    #[test]
    fn restoration_enforces_safe_boundary_and_anti_flapping_hold() {
        let catalog = test_catalog();
        let settings = FailoverSettings {
            restoration_policy: FailoverRestorationPolicy::NextSafeCheckpoint,
            anti_flapping_min_hold_seconds: 300,
            availability_probe_interval_seconds: 60,
            ..Default::default()
        };
        let active = ActiveFailoverState {
            original_profile: "sustained".to_owned(),
            original_team: TeamAssignment {
                executor: RoleTarget::new("openai", "gpt-6.2-astra", "xhigh", None),
                ..Default::default()
            },
            failed_provider: "openai".to_owned(),
            failed_model: "gpt-6.2-astra".to_owned(),
            activated_at_ms: 1_000_000,
            known_reset_at_ms: Some(1_200_000),
            restoration_eligible_after_ms: 1_300_000,
            ..Default::default()
        };
        let mut tracker = ProviderAvailabilityTracker::default();

        // Active tool call / unsafe boundary -> must not interrupt!
        assert_eq!(
            evaluate_restoration(
                &catalog,
                &settings,
                &mut tracker,
                Some(&active),
                false,
                false,
                false,
                2_000_000
            ),
            RestorationDecision::WaitForSafeBoundary
        );
        // Inside anti-flapping hold -> must hold!
        assert!(matches!(
            evaluate_restoration(
                &catalog,
                &settings,
                &mut tracker,
                Some(&active),
                true,
                false,
                false,
                1_250_000
            ),
            RestorationDecision::HoldAntiFlapping { .. }
        ));
        // After hold + reset -> restores cleanly!
        assert!(matches!(
            evaluate_restoration(
                &catalog,
                &settings,
                &mut tracker,
                Some(&active),
                true,
                false,
                false,
                1_500_000
            ),
            RestorationDecision::RestoreOriginalTeam { .. }
        ));
    }
}
