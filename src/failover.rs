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
use sha2::{Digest, Sha256};

use crate::{
    advisor::{self, BillingKind},
    agent::CancellationToken,
    agents::{self, FailureKind},
    auto_config::{AutoSettings, EngineeringProfile, ProfileRole, RoleTarget},
    auto_lifecycle::{DecisionAuthority, LifecyclePhase, check_total_budget},
    catalog::{AuthMechanism, Catalog},
    decision::{
        Answer, DecisionBackend, DecisionProvider, DecisionRequest, OPENROUTER_DEFAULT_MODEL,
        Question, TYPESAFE_DEFAULT_MODEL, is_jev_router_model,
    },
    discovery::is_jev_model,
    providers, stream,
    summarizer::BudgetSnapshot,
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
    /// Authentication mechanism bound to this failure record when known so success on
    /// authentication B can NEVER falsely clear a failure recorded on authentication A (R8-18).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mechanism: Option<AuthMechanism>,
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
    /// R5-06/S12: Timestamps of positively observed provider recovery events
    /// (succeeded live provider call or explicit recovery probe) so automatic
    /// restoration NEVER fires from elapsed timers, `note_probe`, or record eviction.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub last_confirmed_recovery_ms: BTreeMap<String, i64>,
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

    /// R9-10: Auth-scoped storage key (`provider[::model][@auth]`) so concurrent failures
    /// on distinct authentication mechanisms (e.g. `OauthLogin` vs `Environment`) NEVER
    /// overwrite each other and legacy unscoped (`None`) records stay cleanly separate!
    fn record_key(
        provider_id: &str,
        model_id: Option<&str>,
        auth: Option<AuthMechanism>,
    ) -> String {
        let base = Self::key(provider_id, model_id);
        match auth {
            Some(a) => format!("{base}@{}", a.as_str()),
            None => base,
        }
    }

    /// Records a classified provider failure and computes a bounded cooldown so
    /// GoshCoder never repeatedly hammers an exhausted provider.
    pub fn record_failure(&mut self, report: &ProviderFailureReport, now_ms: i64) {
        self.record_failure_with_auth(report, None, now_ms);
    }

    /// Authentication-bound variant of [`Self::record_failure`] (R8-18, R9-10).
    pub fn record_failure_with_auth(
        &mut self,
        report: &ProviderFailureReport,
        auth_mechanism: Option<AuthMechanism>,
        now_ms: i64,
    ) {
        let model_scope = report
            .class
            .is_model_scoped()
            .then_some(report.model_id.as_str());
        let key = Self::record_key(&report.provider_id, model_scope, auth_mechanism);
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
                auth_mechanism,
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

    /// Marks a provider (or exact `(provider, model)` target) healthy again after a
    /// positively observed recovery event at `now_ms` (R5-06/S12/R6-17).
    ///
    /// When `model_id` is `Some(m)`, records target-specific recovery ONLY for `(provider, m)`
    /// (never marking unrelated models on the same provider recovered!).
    pub fn mark_recovered_at(&mut self, provider_id: &str, model_id: Option<&str>, now_ms: i64) {
        self.mark_recovered_with_auth_at(provider_id, model_id, None, now_ms);
    }

    /// Authentication-bound recovery recording (R8-18, R9-10): removes ONLY the exact
    /// `(provider, model, auth)` failure record matching `auth_mechanism` so a positive
    /// terminal response on authentication B NEVER clears or credits authentication A's
    /// failure record, and NEVER mutates unrelated legacy unscoped records!
    pub fn mark_recovered_with_auth_at(
        &mut self,
        provider_id: &str,
        model_id: Option<&str>,
        auth_mechanism: Option<AuthMechanism>,
        now_ms: i64,
    ) {
        let m_opt = model_id.map(str::trim).filter(|m| !m.is_empty());
        let exact_key = Self::record_key(provider_id, m_opt, auth_mechanism);
        // Legacy compatibility: if an older persisted record stored under the bare key carries
        // a DIFFERENT auth_mechanism, refuse to overwrite/clear it!
        if auth_mechanism.is_none()
            && let Some(existing) = self.records.get(&exact_key)
            && existing.auth_mechanism.is_some()
        {
            return;
        }
        self.records.remove(&exact_key);
        // R10-10: Temporary rate limits are tracked at provider scope (`provider::auth`).
        // Once a model succeeds on that same `(provider, auth)`, clear the matching
        // provider-level `TemporaryRateLimit` streak so a later independent 429 episode
        // starts fresh (without clearing distinct auths or non-rate-limit outages!).
        if m_opt.is_some() {
            let prov_key = Self::record_key(provider_id, None, auth_mechanism);
            let clear_rl = self.records.get(&prov_key).is_some_and(|rec| {
                rec.failure_class == ProviderFailureClass::TemporaryRateLimit
                    && (auth_mechanism.is_some() || rec.auth_mechanism.is_none())
            });
            if clear_rl {
                self.records.remove(&prov_key);
            }
        }
        let recovery_key = exact_key;
        if self.last_confirmed_recovery_ms.len() >= 64
            && !self.last_confirmed_recovery_ms.contains_key(&recovery_key)
            && let Some(oldest) = self
                .last_confirmed_recovery_ms
                .iter()
                .min_by_key(|(_, ts)| *ts)
                .map(|(k, _)| k.clone())
        {
            self.last_confirmed_recovery_ms.remove(&oldest);
        }
        self.last_confirmed_recovery_ms.insert(recovery_key, now_ms);
    }

    /// Marks a provider (or exact `(provider, model)` target) healthy again after confirmed recovery.
    pub fn mark_recovered(&mut self, provider_id: &str, model_id: Option<&str>) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(1);
        self.mark_recovered_at(provider_id, model_id, now_ms);
    }

    /// Returns true ONLY when a positive recovery event was recorded for the EXACT target
    /// `(provider_id, model_id)` at or after `since_ms` AND no newer unresolved failure record
    /// remains active (R5-06/S12/R6-17).
    ///
    /// When `model_id` is non-empty, requires model-specific recovery evidence (so a different
    /// model succeeding on the same provider can NEVER satisfy model-specific restoration!),
    /// while allowing an exact model's confirmed success AT OR AFTER a provider-wide failure
    /// timestamp to confirm recovery for that exact model without clearing unrelated models.
    pub fn has_confirmed_recovery_since(
        &self,
        provider_id: &str,
        model_id: &str,
        since_ms: i64,
    ) -> bool {
        self.has_confirmed_recovery_with_auth_since(provider_id, model_id, None, since_ms)
    }

    /// Authentication-bound positive recovery query (R8-18, R9-10): when `expected_auth` is
    /// `Some(a)`, ONLY a confirmed recovery recorded under that EXACT authentication
    /// mechanism `a` satisfies the query AND any active failure under `a` (model-scoped OR
    /// provider-wide) blocks recovery!
    pub fn has_confirmed_recovery_with_auth_since(
        &self,
        provider_id: &str,
        model_id: &str,
        expected_auth: Option<AuthMechanism>,
        since_ms: i64,
    ) -> bool {
        let m_trim = model_id.trim();
        let p_exact = Self::record_key(provider_id, None, expected_auth);
        let p_bare = Self::key(provider_id, None);
        let lookup_ts = |base_key: &str| -> Option<i64> {
            match expected_auth {
                Some(a) => self
                    .last_confirmed_recovery_ms
                    .get(&format!("{base_key}@{}", a.as_str()))
                    .copied(),
                None => {
                    let prefix = format!("{base_key}@");
                    self.last_confirmed_recovery_ms
                        .get(base_key)
                        .copied()
                        .into_iter()
                        .chain(
                            self.last_confirmed_recovery_ms
                                .iter()
                                .filter(|(k, _)| k.starts_with(&prefix))
                                .map(|(_, &ts)| ts),
                        )
                        .max()
                }
            }
        };
        let has_blocking_provider_rec_after = |rec_ts: i64| -> bool {
            if let Some(p_rec) = self.records.get(&p_exact)
                && p_rec.detected_at_ms > rec_ts
            {
                return true;
            }
            if expected_auth.is_some()
                && let Some(p_rec) = self.records.get(&p_bare)
                && p_rec.auth_mechanism.is_none()
                && p_rec.detected_at_ms > rec_ts
            {
                return true;
            }
            if expected_auth.is_none() {
                let p_pref = format!("{p_bare}@");
                if self
                    .records
                    .iter()
                    .any(|(k, r)| k.starts_with(&p_pref) && r.detected_at_ms > rec_ts)
                {
                    return true;
                }
            }
            false
        };
        if !m_trim.is_empty() {
            let m_bare = Self::key(provider_id, Some(m_trim));
            let m_exact = Self::record_key(provider_id, Some(m_trim), expected_auth);
            if self.records.contains_key(&m_exact) {
                return false;
            }
            if expected_auth.is_some()
                && let Some(legacy_m) = self.records.get(&m_bare)
                && legacy_m.auth_mechanism == expected_auth
            {
                return false;
            }
            if expected_auth.is_none() {
                let m_pref = format!("{m_bare}@");
                if self.records.keys().any(|k| k.starts_with(&m_pref)) {
                    return false;
                }
            }
            let Some(rec_ts) = lookup_ts(&m_bare) else {
                return false;
            };
            if rec_ts < since_ms {
                return false;
            }
            if has_blocking_provider_rec_after(rec_ts) {
                return false;
            }
            return true;
        }
        if self.records.contains_key(&p_exact) {
            return false;
        }
        if expected_auth.is_none() {
            let p_pref = format!("{p_bare}@");
            if self.records.keys().any(|k| k.starts_with(&p_pref)) {
                return false;
            }
        }
        lookup_ts(&p_bare).is_some_and(|ts| ts >= since_ms)
    }

    /// R10-10: Auth-aware consecutive rate-limit failure count lookup so auth-scoped
    /// rate-limit records (`provider@auth`) increment exponential backoff and exhaust
    /// retry caps accurately instead of restarting from 0 on bare-key lookup!
    pub fn consecutive_rate_limit_failures(
        &self,
        provider_id: &str,
        auth: Option<AuthMechanism>,
    ) -> u32 {
        let exact_key = Self::record_key(provider_id, None, auth);
        if let Some(rec) = self.records.get(&exact_key)
            && rec.failure_class == ProviderFailureClass::TemporaryRateLimit
        {
            return rec.consecutive_failures;
        }
        if auth.is_none() {
            let bare = Self::key(provider_id, None);
            let pref = format!("{bare}@");
            if let Some(max_rl) = self
                .records
                .iter()
                .filter(|(k, r)| {
                    (k.as_str() == bare || k.starts_with(&pref))
                        && r.failure_class == ProviderFailureClass::TemporaryRateLimit
                })
                .map(|(_, r)| r.consecutive_failures)
                .max()
            {
                return max_rl;
            }
        }
        0
    }

    /// Returns the active unavailability record if `(provider_id, model_id)` is
    /// currently in cooldown or exhausted at `now_ms` (checking unscoped records and,
    /// when `expected_auth` is specified via [`Self::unavailable_record_with_auth`],
    /// strictly honoring auth isolation; R9-10).
    pub fn unavailable_record(
        &self,
        provider_id: &str,
        model_id: &str,
        now_ms: i64,
    ) -> Option<&ProviderAvailabilityRecord> {
        self.unavailable_record_with_auth(provider_id, model_id, None, now_ms)
    }

    /// Auth-aware unavailability lookup (R9-10): checks model-scoped and provider-wide
    /// cooldowns matching `expected_auth` (or any active cooldown when `expected_auth` is `None`).
    pub fn unavailable_record_with_auth(
        &self,
        provider_id: &str,
        model_id: &str,
        expected_auth: Option<AuthMechanism>,
        now_ms: i64,
    ) -> Option<&ProviderAvailabilityRecord> {
        let m_trim = model_id.trim();
        let m_opt = (!m_trim.is_empty()).then_some(m_trim);
        let auth_matches = |rec: &ProviderAvailabilityRecord| -> bool {
            match (expected_auth, rec.auth_mechanism) {
                (Some(exp), Some(actual)) => exp == actual,
                _ => true,
            }
        };
        let is_unrecovered_provider_rec = |rec: &ProviderAvailabilityRecord| -> bool {
            if now_ms >= rec.cooldown_until_ms || !auth_matches(rec) {
                return false;
            }
            if let Some(m) = m_opt
                && self.has_confirmed_recovery_with_auth_since(
                    provider_id,
                    m,
                    rec.auth_mechanism,
                    rec.detected_at_ms,
                )
            {
                return false;
            }
            true
        };
        // 1. Check model-scoped block first (exact auth key, then bare key, then any auth if None).
        if let Some(m) = m_opt {
            if let Some(a) = expected_auth {
                if let Some(rec) =
                    self.records
                        .get(&Self::record_key(provider_id, Some(m), Some(a)))
                    && now_ms < rec.cooldown_until_ms
                {
                    return Some(rec);
                }
                if let Some(rec) = self
                    .records
                    .get(&Self::record_key(provider_id, Some(m), None))
                    && now_ms < rec.cooldown_until_ms
                    && auth_matches(rec)
                {
                    return Some(rec);
                }
            } else {
                let m_bare = Self::key(provider_id, Some(m));
                let m_prefix = format!("{m_bare}@");
                if let Some(rec) = self.records.get(&m_bare)
                    && now_ms < rec.cooldown_until_ms
                {
                    return Some(rec);
                }
                if let Some((_, rec)) = self
                    .records
                    .iter()
                    .find(|(k, r)| k.starts_with(&m_prefix) && now_ms < r.cooldown_until_ms)
                {
                    return Some(rec);
                }
            }
        }
        // 2. Check provider-wide block.
        if let Some(a) = expected_auth {
            if let Some(rec) = self
                .records
                .get(&Self::record_key(provider_id, None, Some(a)))
                && is_unrecovered_provider_rec(rec)
            {
                return Some(rec);
            }
            if let Some(rec) = self.records.get(&Self::record_key(provider_id, None, None))
                && is_unrecovered_provider_rec(rec)
            {
                return Some(rec);
            }
        } else {
            let p_bare = Self::key(provider_id, None);
            let p_prefix = format!("{p_bare}@");
            if let Some(rec) = self.records.get(&p_bare)
                && is_unrecovered_provider_rec(rec)
            {
                return Some(rec);
            }
            if let Some((_, rec)) = self
                .records
                .iter()
                .find(|(k, r)| k.starts_with(&p_prefix) && is_unrecovered_provider_rec(r))
            {
                return Some(rec);
            }
        }
        None
    }

    /// Returns true if enough time has elapsed to probe a previously unavailable provider,
    /// OR if THIS exact `(provider_id, model_id, auth)` target already confirmed positive
    /// recovery at or after the failure record was detected (R6-17, R9-10).
    pub fn ready_for_probe(
        &self,
        provider_id: &str,
        model_id: &str,
        now_ms: i64,
        probe_interval_secs: u64,
    ) -> bool {
        self.ready_for_probe_with_auth(provider_id, model_id, None, now_ms, probe_interval_secs)
    }

    pub fn ready_for_probe_with_auth(
        &self,
        provider_id: &str,
        model_id: &str,
        expected_auth: Option<AuthMechanism>,
        now_ms: i64,
        probe_interval_secs: u64,
    ) -> bool {
        let m_trim = model_id.trim();
        let m_opt = (!m_trim.is_empty()).then_some(m_trim);
        let rec = if let Some(a) = expected_auth {
            m_opt
                .and_then(|m| {
                    self.records
                        .get(&Self::record_key(provider_id, Some(m), Some(a)))
                })
                .or_else(|| {
                    self.records
                        .get(&Self::record_key(provider_id, None, Some(a)))
                })
                .or_else(|| {
                    m_opt.and_then(|m| {
                        self.records
                            .get(&Self::record_key(provider_id, Some(m), None))
                    })
                })
                .or_else(|| self.records.get(&Self::record_key(provider_id, None, None)))
        } else {
            let m_bare = m_opt.map(|m| Self::key(provider_id, Some(m)));
            let p_bare = Self::key(provider_id, None);
            m_bare
                .as_deref()
                .and_then(|k| {
                    let pref = format!("{k}@");
                    self.records.get(k).or_else(|| {
                        self.records
                            .iter()
                            .find(|(rk, _)| rk.starts_with(&pref))
                            .map(|(_, r)| r)
                    })
                })
                .or_else(|| {
                    let pref = format!("{p_bare}@");
                    self.records.get(&p_bare).or_else(|| {
                        self.records
                            .iter()
                            .find(|(rk, _)| rk.starts_with(&pref))
                            .map(|(_, r)| r)
                    })
                })
        };
        let Some(rec) = rec else {
            return true;
        };
        if self.has_confirmed_recovery_with_auth_since(
            provider_id,
            model_id,
            rec.auth_mechanism,
            rec.detected_at_ms,
        ) {
            return true;
        }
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
        self.note_probe_with_auth(provider_id, model_id, None, now_ms);
    }

    pub fn note_probe_with_auth(
        &mut self,
        provider_id: &str,
        model_id: &str,
        expected_auth: Option<AuthMechanism>,
        now_ms: i64,
    ) {
        let m_trim = model_id.trim();
        let m_opt = (!m_trim.is_empty()).then_some(m_trim);
        if let Some(a) = expected_auth {
            if let Some(m) = m_opt
                && let Some(rec) =
                    self.records
                        .get_mut(&Self::record_key(provider_id, Some(m), Some(a)))
            {
                rec.last_probe_at_ms = now_ms;
            }
            if let Some(rec) = self
                .records
                .get_mut(&Self::record_key(provider_id, None, Some(a)))
            {
                rec.last_probe_at_ms = now_ms;
            }
        } else {
            let m_bare = m_opt.map(|m| Self::key(provider_id, Some(m)));
            let p_bare = Self::key(provider_id, None);
            for (k, rec) in &mut self.records {
                let is_m = m_bare
                    .as_deref()
                    .is_some_and(|mb| k == mb || k.starts_with(&format!("{mb}@")));
                let is_p = k == &p_bare || k.starts_with(&format!("{p_bare}@"));
                if is_m || is_p {
                    rec.last_probe_at_ms = now_ms;
                }
            }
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
/// R26-P1-09: Planning-time snapshot of the live installed primary team, failed role
/// authentication mechanism, active failover identity, and task failover attempt count.
/// Revalidated under `transition_lock` before installing a freshly planned primary failover
/// so concurrent plans prepared from Team A cannot overwrite Team B or consume another attempt.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PrimaryPredecessorBinding {
    /// Fingerprint of the live installed `(session, advisor, arbitrator)` bindings in-process.
    pub team_fingerprint: String,
    /// Durable fingerprint of the committed primary team (active failover or configured profile),
    /// stable across process restarts for persisted `RequestUserApproval` proposals.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub committed_team_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_role_auth: Option<AuthMechanism>,
    /// Effective authentication mechanism resolved for the failed role on the committed team.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_failed_role_auth: Option<AuthMechanism>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_failover_id: Option<String>,
    pub attempts_in_task: u32,
    /// R27-P1-07: Unique `AutoRuntime` process-instance ID recorded when staging a proposal so
    /// same-process approvals enforce exact live `(session, advisor)` predecessor equality while
    /// genuine post-restart approvals validate durable committed team + startup executor identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_runtime_instance_id: Option<String>,
    /// R43A-2-04: Exact undispatched, non-indeterminate `pending_stage_dispatch.dispatch_id` that
    /// failed before tool execution and triggered this proposal so explicit operator approval can
    /// atomically supersede ONLY that exact failed predecessor instead of rejecting its own
    /// recovery dispatch!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_dispatch_id: Option<String>,
}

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
    /// R9-13: Frozen authentication mechanism of the failed predecessor captured once at
    /// planning time (NEVER reconstructed against the current catalog at commit time!).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_auth: Option<AuthMechanism>,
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
    /// Task ID this temporary team is scoped to (retires cleanly on new task — S13).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task_id: String,
    /// Lifecycle phase this temporary team is scoped to (never restored across phase changes — B11).
    #[serde(default)]
    pub phase: LifecyclePhase,
    /// Configuration generation hash/counter when planned (revalidated on approval/restart — S11).
    #[serde(default)]
    pub config_generation: u64,
    /// Durable SHA-256 fingerprint of the active `AutoSettings` when planned (S11).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_fingerprint: String,
    /// R10-07 (Round 14): Immutable canonical arbitration dispute snapshot bound when
    /// staging/applying an Arbitrator replacement proposal so approval can NEVER validate
    /// dispute A and later invoke a concurrently installed dispute B.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_arbitration_dispute: Option<serde_json::Value>,
    /// R26-P1-09: Planning-time predecessor team/auth/active-failover/attempt snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor_binding: Option<PrimaryPredecessorBinding>,
}

/// Independent workspace-wide auxiliary role failover record (`DecisionEngine` / `Summarizer`)
/// stored separately from primary engineering team failover so chained auxiliary
/// failovers NEVER overwrite primary-team state or fresh-review obligations (N03).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuxiliaryRoleFailover {
    pub failover_id: String,
    pub role: FailoverRole,
    pub original_target: RoleTarget,
    pub effective_target: RoleTarget,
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_fingerprint: String,
}

/// Computes a durable SHA-256 fingerprint of an `AutoSettings` configuration for
/// restart-safe failover and approval revalidation (S11).
pub fn settings_config_fingerprint(settings: &AutoSettings) -> String {
    let bytes = serde_json::to_vec(settings).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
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

/// Pins an unpinned [`RoleTarget`]'s `auth` field to the provider's currently active
/// catalog mechanism so transport resolution can NEVER drift to a different credential
/// after failover validation (B07).
pub fn pin_target_auth(catalog: &Catalog, target: &mut RoleTarget) {
    if target.auth.is_none() && !target.provider.trim().is_empty() {
        target.auth = catalog.auth_overview(&target.provider).active;
    }
}

/// Pins resolved auth mechanisms across every populated role of a [`TeamAssignment`] (B07).
pub fn pin_team_auth(catalog: &Catalog, team: &mut TeamAssignment) {
    pin_target_auth(catalog, &mut team.executor);
    if let Some(ref mut a) = team.advisor {
        pin_target_auth(catalog, a);
    }
    if let Some(ref mut a) = team.arbitrator {
        pin_target_auth(catalog, a);
    }
    if let Some(ref mut a) = team.summarizer {
        pin_target_auth(catalog, a);
    }
    if let Some(ref mut a) = team.decision_engine {
        pin_target_auth(catalog, a);
    }
}

/// Returns whether `target` uses a verified subscription / coding-agent sign-in
/// rather than a metered API key (S14: never falls back to assuming an agent
/// provider is subscription-backed when no active auth mechanism is resolved).
pub fn target_is_subscription_or_agent(catalog: &Catalog, target: &RoleTarget) -> bool {
    let overview = catalog.auth_overview(&target.provider);
    let Some(mech) = target.auth.or(overview.active) else {
        return false;
    };
    matches!(
        advisor::billing(&target.provider, mech, &overview.environment).kind,
        BillingKind::Subscription | BillingKind::AgentSignIn
    )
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
    /// Full live per-role and total budget counters (B07: enforces role call/token/USD
    /// and per-profile budgets in addition to remaining task monetary spend!).
    pub budgets: Option<&'a BudgetSnapshot>,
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

/// Revalidates an existing or pending [`ActiveFailoverState`] against the current
/// live policy, strategy, original baseline team, phase, profile, billing rules,
/// complete role/task budgets, and attempt allowance (B11/S11).
#[allow(clippy::too_many_arguments)]
pub fn revalidate_active_failover_team(
    catalog: &Catalog,
    settings: &AutoSettings,
    tracker: &ProviderAvailabilityTracker,
    phase: LifecyclePhase,
    profile_name: &str,
    profile: &EngineeringProfile,
    active: &ActiveFailoverState,
    current_installed_team: &TeamAssignment,
    remaining_task_budget_usd: Option<f64>,
    budgets: Option<&BudgetSnapshot>,
    attempts_in_task: u32,
    active_standoff: bool,
    now_ms: i64,
) -> Result<(), String> {
    // S11: Enforce current failover strategy (if user disabled failover, reject!).
    if settings
        .failover
        .effective_strategy(profile_name, active.failed_role)
        == FailoverStrategy::Disabled
    {
        return Err("failover strategy is now disabled by configuration".to_owned());
    }
    // S11: Verify durable configuration fingerprint matches if recorded.
    let current_fp = settings_config_fingerprint(settings);
    if !active.config_fingerprint.is_empty() && active.config_fingerprint != current_fp {
        return Err("active configuration changed since failover was planned".to_owned());
    }
    // S11: Verify the configured profile's baseline team still matches `original_team`
    // for primary engineering roles.
    let expected_orig = TeamAssignment::from_profile(profile, settings);
    if !matches!(
        active.failed_role,
        FailoverRole::DecisionEngine | FailoverRole::Summarizer
    ) && (expected_orig.executor != active.original_team.executor
        || expected_orig.advisor != active.original_team.advisor
        || expected_orig.arbitrator != active.original_team.arbitrator)
    {
        return Err(
            "configured profile team changed since failover was planned; re-plan required"
                .to_owned(),
        );
    }
    // B09/S11: Enforce attempt budget whenever installing/approving a new failover
    // (including right after approval clears `awaiting_user_approval`, where
    // `active.attempt_count > attempts_in_task`), while still allowing already-installed
    // persisted failovers (`active.attempt_count <= attempts_in_task`) to revalidate on restart.
    let is_new_installation =
        active.awaiting_user_approval || active.attempt_count > attempts_in_task;
    if is_new_installation && attempts_in_task >= settings.failover.max_failover_attempts_per_task {
        return Err(format!(
            "failover attempt budget ({}) already reached for this task",
            settings.failover.max_failover_attempts_per_task
        ));
    }

    let dummy_failure = ProviderFailureReport {
        provider_id: active.failed_provider.clone(),
        model_id: active.failed_model.clone(),
        class: active.failure_class,
        retry_after_ms: None,
        reset_at_ms: active.known_reset_at_ms,
        detail: active.reason.clone(),
    };
    // Exclude the candidate's own fingerprint from `visited_chain` during self-revalidation.
    let cand_fp = active.effective_team.fingerprint();
    let prior_chain: Vec<String> = active
        .visited_chain
        .iter()
        .filter(|fp| fp.as_str() != cand_fp.as_str())
        .cloned()
        .collect();
    let req = FailoverRequest {
        phase,
        profile_name,
        profile,
        current_team: current_installed_team,
        failed_role: active.failed_role,
        failure: &dummy_failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd,
        budgets,
        attempts_in_task,
        active_standoff,
        retry_budget_remaining: false,
        visited_chain: &prior_chain,
        now_ms,
    };
    validate_candidate_team_with_failed_logical(
        catalog,
        settings,
        tracker,
        &req,
        &active.effective_team,
        failed_role_target(&active.original_team, active.failed_role),
    )
}

fn failed_role_target(team: &TeamAssignment, role: FailoverRole) -> Option<&RoleTarget> {
    match role {
        FailoverRole::Executor => Some(&team.executor),
        FailoverRole::Advisor => team.advisor.as_ref(),
        FailoverRole::Arbitrator => team.arbitrator.as_ref(),
        FailoverRole::Summarizer => team.summarizer.as_ref(),
        FailoverRole::DecisionEngine => team.decision_engine.as_ref(),
    }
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
    validate_candidate_team_with_failed_logical(
        catalog,
        settings,
        tracker,
        req,
        candidate,
        failed_role_target(req.current_team, req.failed_role),
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_candidate_team_with_failed_logical(
    catalog: &Catalog,
    settings: &AutoSettings,
    tracker: &ProviderAvailabilityTracker,
    req: &FailoverRequest<'_>,
    candidate: &TeamAssignment,
    failed_role_logical: Option<&RoleTarget>,
) -> Result<(), String> {
    let failover = &settings.failover;
    let require_diversity = failover.effective_family_diversity(req.profile_name);
    let in_audit = req.phase.is_audit() || req.profile.role == ProfileRole::Audit;

    // 1. Prevent circular replacement chains.
    let fp = candidate.fingerprint();
    if req.visited_chain.iter().any(|seen| seen == &fp) {
        return Err(format!("circular failover chain detected for team {fp}"));
    }

    // 1b. R25-P1-05: Explicitly exclude the actively failing logical target for the failed
    //     role (matching EITHER `req.failure.{provider_id,model_id}` OR, for model-scoped
    //     failures, the failing role's configured logical `(provider, model)` even if a
    //     gateway rewrote the wire model name!). When revalidating an already-installed
    //     failover on restart, `failed_role_logical` comes from `active.original_team` so the
    //     installed replacement is NOT falsely compared against itself.
    let failed_role_cand = failed_role_target(candidate, req.failed_role);
    if let Some(cand_t) = failed_role_cand {
        let same_as_reported = cand_t
            .provider
            .eq_ignore_ascii_case(&req.failure.provider_id)
            && (cand_t.model.eq_ignore_ascii_case(&req.failure.model_id)
                || !req.failure.class.is_model_scoped());
        let same_as_failed_logical = req.failure.class.is_model_scoped()
            && failed_role_logical.is_some_and(|cur| {
                cand_t.provider.eq_ignore_ascii_case(&cur.provider)
                    && cand_t.model.eq_ignore_ascii_case(&cur.model)
            });
        if same_as_reported || same_as_failed_logical {
            return Err(format!(
                "{} is the currently failing {} target and cannot be selected as its own replacement",
                cand_t.reference(),
                req.failed_role.title()
            ));
        }
    }

    // 2. Role-specific validation for the replaced role + all active team roles.
    // B07: Resolve billing policy INDEPENDENTLY for EVERY changed role — NEVER reuse
    // the failed role's more permissive billing policy on another rebalanced role!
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
        let dec_auth = dec
            .auth
            .or_else(|| catalog.auth_overview(&dec.provider).active);
        if tracker
            .unavailable_record_with_auth(&dec.provider, &dec.model, dec_auth, req.now_ms)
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
        let dec_billing =
            failover.effective_billing_policy(req.profile_name, FailoverRole::DecisionEngine);
        check_billing_and_budget(
            catalog,
            settings,
            dec_billing,
            req.profile,
            FailoverRole::DecisionEngine,
            req.failed_role,
            req.current_team.decision_engine.as_ref(),
            dec,
            req.remaining_task_budget_usd,
            req.budgets,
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
        let sum_billing =
            failover.effective_billing_policy(req.profile_name, FailoverRole::Summarizer);
        check_billing_and_budget(
            catalog,
            settings,
            sum_billing,
            req.profile,
            FailoverRole::Summarizer,
            req.failed_role,
            req.current_team.summarizer.as_ref(),
            sum,
            req.remaining_task_budget_usd,
            req.budgets,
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
    let exec_billing = failover.effective_billing_policy(req.profile_name, FailoverRole::Executor);
    check_billing_and_budget(
        catalog,
        settings,
        exec_billing,
        req.profile,
        FailoverRole::Executor,
        req.failed_role,
        Some(&req.current_team.executor),
        &candidate.executor,
        req.remaining_task_budget_usd,
        req.budgets,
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
        let adv_billing =
            failover.effective_billing_policy(req.profile_name, FailoverRole::Advisor);
        check_billing_and_budget(
            catalog,
            settings,
            adv_billing,
            req.profile,
            FailoverRole::Advisor,
            req.failed_role,
            req.current_team.advisor.as_ref(),
            adv,
            req.remaining_task_budget_usd,
            req.budgets,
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

    // S07: When failing over Arbitrator during an active standoff, an actual
    // validated replacement arbitrator is REQUIRED (never silently drop to None!).
    if req.failed_role == FailoverRole::Arbitrator
        && req.active_standoff
        && candidate
            .arbitrator
            .as_ref()
            .is_none_or(|t| !t.is_configured())
    {
        return Err(
            "active standoff requires an eligible replacement arbitrator (cannot drop arbitrator)"
                .to_owned(),
        );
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
        let arb_billing =
            failover.effective_billing_policy(req.profile_name, FailoverRole::Arbitrator);
        check_billing_and_budget(
            catalog,
            settings,
            arb_billing,
            req.profile,
            FailoverRole::Arbitrator,
            req.failed_role,
            req.current_team.arbitrator.as_ref(),
            arb,
            req.remaining_task_budget_usd,
            req.budgets,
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
    let effective_auth = target
        .auth
        .or_else(|| catalog.auth_overview(&target.provider).active);
    if tracker
        .unavailable_record_with_auth(&target.provider, &target.model, effective_auth, now_ms)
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

#[allow(clippy::too_many_arguments)]
fn check_billing_and_budget(
    catalog: &Catalog,
    settings: &AutoSettings,
    billing_policy: FailoverBillingPolicy,
    profile: &EngineeringProfile,
    role: FailoverRole,
    failed_role: FailoverRole,
    original: Option<&RoleTarget>,
    candidate: &RoleTarget,
    remaining_task_budget_usd: Option<f64>,
    budgets: Option<&BudgetSnapshot>,
) -> Result<(), String> {
    let failover = &settings.failover;
    let cand_is_sub = target_is_subscription_or_agent(catalog, candidate);

    // B07: Always enforce role-specific call/token/USD budgets and per-profile budgets
    // when budget telemetry is available — passing `cand_is_sub` so accumulated metered
    // spend is ALWAYS enforced against a metered candidate even if a previous turn used
    // a subscription!
    if let Some(b) = budgets {
        if let Some(err) = check_total_budget(b, &settings.budgets.total_task) {
            return Err(err);
        }
        let role_err = match role {
            FailoverRole::Executor => {
                let (label, counter, limit) = match profile.role {
                    ProfileRole::Audit => ("audits", &b.audits, &settings.budgets.audits),
                    ProfileRole::Specialist => {
                        ("specialist", &b.specialist, &settings.budgets.specialist)
                    }
                    _ => ("executor", &b.executor, &settings.budgets.executor),
                };
                crate::auto_lifecycle::check_budget_for_billing(label, counter, limit, cand_is_sub)
                    .or_else(|| {
                        crate::auto_lifecycle::check_budget_for_billing(
                            &format!("profile:{}", profile.name),
                            counter,
                            &profile.budget,
                            cand_is_sub,
                        )
                    })
            }
            FailoverRole::Advisor => crate::auto_lifecycle::check_budget_for_billing(
                "advisor",
                &b.advisor,
                &settings.budgets.advisor,
                cand_is_sub,
            ),
            FailoverRole::Arbitrator => crate::auto_lifecycle::check_budget_for_billing(
                "arbitrator",
                &b.arbitrator,
                &settings.budgets.arbitrator,
                cand_is_sub,
            ),
            FailoverRole::Summarizer => crate::auto_lifecycle::check_budget_for_billing(
                "summarizer",
                &b.summarizer,
                &settings.budgets.summarizer,
                cand_is_sub,
            ),
            FailoverRole::DecisionEngine => crate::auto_lifecycle::check_budget_for_billing(
                "decisionEngine",
                &b.decision_engine,
                &settings.budgets.decision_engine,
                cand_is_sub,
            ),
        };
        if let Some(err) = role_err {
            return Err(err);
        }
    }

    // No change on this role relative to EITHER the live installed team OR the user's
    // permanently configured profile target -> allowed ONLY if provider, model, AND
    // effective auth mechanism match! (B07)
    let cand_eff_auth = candidate
        .auth
        .or_else(|| catalog.auth_overview(&candidate.provider).active);
    let matches_target = |orig: &RoleTarget| {
        let orig_eff_auth = orig
            .auth
            .or_else(|| catalog.auth_overview(&orig.provider).active);
        orig.provider == candidate.provider
            && orig.model == candidate.model
            && orig_eff_auth == cand_eff_auth
    };
    if original.is_some_and(matches_target) {
        return Ok(());
    }
    // For a non-failed auxiliary/companion role whose live binding has not yet been
    // installed (`original.is_none()`), retaining the user's permanently configured
    // profile target (with exact matching auth) is not a new metered failover!
    // NEVER bypass billing policy for the failed role itself or for any live role change!
    if role != failed_role && original.is_none() {
        let profile_baseline = match role {
            FailoverRole::Executor => Some(profile.executor.clone()),
            FailoverRole::Advisor => profile.advisor.clone().filter(|_| profile.advisor_enabled),
            FailoverRole::Arbitrator => profile
                .arbitrator
                .clone()
                .filter(|_| profile.arbitrator_enabled),
            FailoverRole::Summarizer => Some(RoleTarget::new(
                settings.summarizer.provider.clone(),
                settings.summarizer.model.clone(),
                settings.summarizer.thinking.clone(),
                settings.summarizer.auth,
            )),
            FailoverRole::DecisionEngine => Some(RoleTarget::new(
                settings.decision.provider.catalog_provider_id(),
                settings.decision.model.clone(),
                String::new(),
                settings.decision.auth,
            )),
        };
        if profile_baseline.as_ref().is_some_and(matches_target) {
            return Ok(());
        }
    }

    if cand_is_sub {
        return Ok(());
    }

    // Candidate is metered API! Enforce explicit billing authorization strictly
    // on EVERY changed metered role — including same-provider model or auth switches! (B07)
    match billing_policy {
        FailoverBillingPolicy::SubscriptionOnly => {
            return Err(format!(
                "billing policy SubscriptionOnly rejects metered fallback to {}",
                candidate.reference()
            ));
        }
        FailoverBillingPolicy::PreferSubscriptionWithAuthorizedMetered
        | FailoverBillingPolicy::AnyAuthorizedWithinBudget => {
            // B07: Require EXPLICIT provider authorization in `authorizedMeteredProviders`
            // (empty list ALWAYS rejects metered fallback — ZERO silent metered bypass!).
            let explicitly_authorized = failover
                .authorized_metered_providers
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&candidate.provider));
            if !explicitly_authorized {
                return Err(format!(
                    "metered provider {:?} is not explicitly authorized in authorizedMeteredProviders for failover",
                    candidate.provider
                ));
            }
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
        for mut cand in candidates {
            if cand.provider == req.failure.provider_id {
                continue;
            }
            // B07: Resolve and pin the authorized credential mechanism BEFORE billing
            // validation; reject any candidate whose mechanism cannot be resolved.
            pin_target_auth(catalog, &mut cand);
            let Some(mech) = cand.auth else {
                diagnostics.push(format!(
                    "decision engine candidate {} has no resolvable active auth mechanism",
                    cand.reference()
                ));
                continue;
            };
            if catalog
                .resolve_auth_requiring(&cand.provider, mech)
                .is_err()
            {
                diagnostics.push(format!(
                    "decision engine candidate {} failed pinned auth {:?} resolution",
                    cand.reference(),
                    mech.as_str()
                ));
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
        for mut cand in pool {
            // B07: Pin and verify credential mechanism BEFORE billing/budget validation.
            pin_target_auth(catalog, &mut cand);
            let Some(mech) = cand.auth else {
                continue;
            };
            if catalog
                .resolve_auth_requiring(&cand.provider, mech)
                .is_err()
            {
                continue;
            }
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
            let cand_auth = cand
                .auth
                .or_else(|| catalog.auth_overview(&cand.provider).active);
            if tracker
                .unavailable_record_with_auth(&cand.provider, &cand.model, cand_auth, now_ms)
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
        // B07: Pin authorized credential mechanism during candidate planning so
        // transport time can NEVER drift to a different credential source!
        pin_target_auth(catalog, &mut target);
        let key = format!(
            "{}|{}|{:?}",
            target.reference().to_ascii_lowercase(),
            target.thinking,
            target.auth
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
            ("openrouter", "google/gemini-3.8-flash", "low"),
            ("anthropic", "claude-haiku-5-5", "off"),
            ("openai", "gpt-4.1-mini", "off"),
            ("google", "gemini-3.8-flash", "low"),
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
    plan_failover_with_usage(catalog, settings, tracker, req, jev_backend, cancel).0
}

/// Same as [`plan_failover`], also returning any live Jev [`crate::decision::DecisionResponse`]
/// so [`crate::auto_runtime::AutoRuntime`] can enforce decision budgets and record
/// exact usage/cost accounting (B08).
pub fn plan_failover_with_usage(
    catalog: &Catalog,
    settings: &AutoSettings,
    tracker: &mut ProviderAvailabilityTracker,
    req: &FailoverRequest<'_>,
    jev_backend: Option<&dyn DecisionBackend>,
    cancel: &CancellationToken,
) -> (FailoverOutcome, Option<crate::decision::DecisionResponse>) {
    if cancel.is_cancelled() {
        return (
            FailoverOutcome::PauseSafe {
                reason: "failover cancelled before applying replacement".to_owned(),
                diagnostics: Vec::new(),
            },
            None,
        );
    }

    // S09: Never auto-failover on unclassified/ambiguous errors (`UnknownAvailability`),
    // which may represent non-provider engineering failures or user escalations.
    if req.failure.class == ProviderFailureClass::UnknownAvailability {
        return (
            FailoverOutcome::PauseSafe {
                reason: format!(
                    "provider availability failure for {}/{} is unclassified; pausing safely instead of replacing team",
                    req.failure.provider_id, req.failure.model_id
                ),
                diagnostics: vec![req.failure.detail.clone()],
            },
            None,
        );
    }

    // Record availability signal first (prevents hammering exhausted providers),
    // pinned to the failed role's exact authentication mechanism — or resolved catalog
    // active mechanism when unpinned — so failure & recovery share identical auth identity (R8-18, R10-10).
    let failed_auth = req
        .current_team
        .role_target(req.failed_role)
        .and_then(|t| t.auth)
        .or_else(|| catalog.auth_overview(&req.failure.provider_id).active);
    tracker.record_failure_with_auth(req.failure, failed_auth, req.now_ms);

    // 1. Temporary rate limiting retries on the SAME provider without unnecessary team switch!
    if req.failure.class == ProviderFailureClass::TemporaryRateLimit && req.retry_budget_remaining {
        let rl = &settings.rate_limit_recovery;
        let max_backoff_ms = rl.max_backoff_seconds.max(1).saturating_mul(1000);
        let init_ms = rl.initial_backoff_seconds.max(1).saturating_mul(1000);
        let consecutive = tracker
            .consecutive_rate_limit_failures(&req.failure.provider_id, failed_auth)
            .max(1);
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
        return (
            FailoverOutcome::RetrySameProvider {
                wait_ms,
                reason: format!(
                    "{} temporarily rate-limited; waiting {}ms before same-provider retry (attempt {}/{})",
                    req.failure.provider_id, wait_ms, consecutive, rl.max_retries
                ),
            },
            None,
        );
    }

    // 2. Arbitrator unavailability without an active disagreement NEVER triggers arbitration!
    if req.failed_role == FailoverRole::Arbitrator && !req.active_standoff {
        return (
            FailoverOutcome::DeferOptionalRole {
                role: FailoverRole::Arbitrator,
                reason: format!(
                    "optional arbitrator {}/{} unavailable ({}); continuing without invoking arbitration",
                    req.failure.provider_id, req.failure.model_id, req.failure.class
                ),
            },
            None,
        );
    }

    let strategy = settings
        .failover
        .effective_strategy(req.profile_name, req.failed_role);
    if strategy == FailoverStrategy::Disabled {
        return (FailoverOutcome::Disabled, None);
    }

    if req.attempts_in_task >= settings.failover.max_failover_attempts_per_task {
        return (
            FailoverOutcome::PauseSafe {
                reason: format!(
                    "bounded failover attempt limit ({}) reached for this task",
                    settings.failover.max_failover_attempts_per_task
                ),
                diagnostics: Vec::new(),
            },
            None,
        );
    }

    if req.failed_role == FailoverRole::DecisionEngine
        && settings.failover.jev_unavailable_policy == JevFailoverFallback::Pause
    {
        return (
            FailoverOutcome::PauseSafe {
                reason:
                    "decision engine unavailable and jevUnavailablePolicy=pause (non-recursive)"
                        .to_owned(),
                diagnostics: Vec::new(),
            },
            None,
        );
    }

    let (candidates, mut diagnostics) = generate_eligible_teams(catalog, settings, tracker, req);
    if candidates.is_empty() {
        return (
            FailoverOutcome::PauseSafe {
                reason: format!(
                    "no eligible replacement team available for {} after {} ({})",
                    req.failed_role.title(),
                    req.failure.provider_id,
                    req.failure.class
                ),
                diagnostics,
            },
            None,
        );
    }

    let mut chosen: Option<(TeamAssignment, DecisionAuthority, String)> = None;
    let mut jev_response_record: Option<crate::decision::DecisionResponse> = None;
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
                    jev_response_record = Some(resp);
                }
                Err(crate::decision::DecisionError::AccountingPersistence(msg)) => {
                    // R10-04 D: Durable decision-accounting persistence failures MUST pause
                    // immediately ahead of cancellation classification AND deterministic
                    // fallback selection!
                    diagnostics.push(format!(
                        "Jev recommendation failed accounting persistence: {msg}"
                    ));
                    return (
                        FailoverOutcome::PauseSafe {
                            reason: format!(
                                "Recovery required: failed persisting decision-engine accounting during intelligent failover recommendation ({msg})"
                            ),
                            diagnostics,
                        },
                        None,
                    );
                }
                Err(err) => {
                    diagnostics.push(format!("Jev recommendation unavailable: {err}"));
                }
            }
        } else {
            diagnostics.push("Jev backend not configured/available for failover".to_owned());
        }

        if cancel.is_cancelled() {
            return (
                FailoverOutcome::PauseSafe {
                    reason: "failover cancelled during recommendation".to_owned(),
                    diagnostics,
                },
                jev_response_record,
            );
        }

        if chosen.is_none()
            && settings.failover.jev_unavailable_policy == JevFailoverFallback::Pause
        {
            return (
                FailoverOutcome::PauseSafe {
                    reason: "Jev failover recommendation failed and jevUnavailablePolicy=pause"
                        .to_owned(),
                    diagnostics,
                },
                jev_response_record,
            );
        }
    }

    // Deterministic fallback (also used directly for DecisionEngine failover so
    // Jev never recursively approves its own recovery!).
    let (mut effective_team, authority, reason) = chosen.unwrap_or_else(|| {
        (
            candidates[0].clone(),
            DecisionAuthority::DeterministicFallback,
            format!(
                "deterministic failover after {} ({})",
                req.failure.provider_id, req.failure.class
            ),
        )
    });
    // B07: Pin the authorized credential mechanism on the active failover role(s) so
    // transport & accounting use the exact planned credential without mutating untouched
    // primary role targets during auxiliary-only failovers (`DecisionEngine` / `Summarizer`)!
    match req.failed_role {
        FailoverRole::DecisionEngine => {
            if let Some(ref mut de) = effective_team.decision_engine {
                pin_target_auth(catalog, de);
            }
        }
        FailoverRole::Summarizer => {
            if let Some(ref mut sum) = effective_team.summarizer {
                pin_target_auth(catalog, sum);
            }
        }
        _ => pin_team_auth(catalog, &mut effective_team),
    }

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
        failed_auth: req
            .current_team
            .role_target(req.failed_role)
            .and_then(|t| t.auth),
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
        task_id: String::new(),
        phase: req.phase,
        config_generation: 0,
        config_fingerprint: settings_config_fingerprint(settings),
        bound_arbitration_dispute: None,
        predecessor_binding: None,
    };

    let summary = format!(
        "Failover [{}]: {} -> {} ({})",
        req.profile_name,
        req.current_team.summary(),
        effective_team.summary(),
        reason
    );

    let outcome = if awaiting_approval {
        FailoverOutcome::RequestUserApproval { state, summary }
    } else {
        FailoverOutcome::ApplyTemporaryTeam { state, summary }
    };
    (outcome, jev_response_record)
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

        let expected_auth = active.failed_auth.or_else(|| {
            active
                .original_team
                .role_target(active.failed_role)
                .and_then(|t| t.auth)
        });
        if !tracker.ready_for_probe_with_auth(
            &active.failed_provider,
            &active.failed_model,
            expected_auth,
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
        tracker.note_probe_with_auth(
            &active.failed_provider,
            &active.failed_model,
            expected_auth,
            now_ms,
        );

        // R5-06/S12/R9-10: NEVER infer automatic recovery from elapsed reset windows,
        // `note_probe`, missing/evicted failure records, or temporary rate-limit timers!
        // Automatic restoration REQUIRES a positively observed recovery event recorded
        // via `tracker.mark_recovered_with_auth_at(...)` at or after `active.activated_at_ms`
        // matching `expected_auth` (with no unresolved failure record remaining).
        if !tracker.has_confirmed_recovery_with_auth_since(
            &active.failed_provider,
            &active.failed_model,
            expected_auth,
            active.activated_at_ms,
        ) {
            return RestorationDecision::OriginalStillUnavailable {
                reason: format!(
                    "{} ({}) has no confirmed post-failure recovery signal yet (verify provider recovery or run `/failover restore`)",
                    active.failed_provider,
                    active.failure_class.label()
                ),
            };
        }
    }

    // S12: Verify original failed provider still has active credentials BEFORE restoring
    // (and NEVER mutate `tracker` to look "recovered" before validation succeeds!).
    if catalog
        .auth_overview(&active.failed_provider)
        .active
        .is_none()
    {
        return RestorationDecision::OriginalStillUnavailable {
            reason: format!("{} has no active credentials", active.failed_provider),
        };
    }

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
        settings.failover.authorized_metered_providers = vec![
            "anthropic".to_owned(),
            "openai".to_owned(),
            "google".to_owned(),
            "openrouter".to_owned(),
        ];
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
            budgets: None,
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
            budgets: None,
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
        // R5-06/S12: Elapsed reset + hold WITHOUT positive observed recovery evidence
        // MUST NOT restore automatically!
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
            RestorationDecision::OriginalStillUnavailable { .. }
        ));
        // After hold + reset + positively observed recovery event -> restores cleanly!
        tracker.mark_recovered_at("openai", Some("gpt-6.2-astra"), 1_500_000);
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
