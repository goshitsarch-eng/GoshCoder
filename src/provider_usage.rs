//! Provider Usage & Resource Visibility view model for GoshCoder 2.3.4.
//!
//! Strictly separates **resource consumption** (subscription allowances, reset
//! countdowns, rate-limit states, per-model metered API expenditure, and
//! configured task budget) from the Engineering Team section's **live activity**
//! reporting.
//!
//! Design guarantees:
//! - Pure, lock-free view-model construction suitable for the TUI render path
//!   (zero network requests, zero subprocess spawns, zero blocking I/O).
//! - Subscription models sharing the same verified `(provider, auth_scope)`
//!   account are grouped into a single entry so Ember + Wonder Full (Muse) or
//!   Opus Executor + Advisor (Claude) never duplicate allowance reporting.
//! - Distinct authenticated accounts and model-specific quota pools are kept
//!   strictly separate and never merged.
//! - Missing quota values are never fabricated or rendered as `0%`; temporary
//!   HTTP 429 rate limits are never misrepresented as exhausted subscription
//!   allowances; stale snapshots are always flagged with age.
//! - Configured GoshCoder task budgets (e.g. `$100`) are strictly distinguished
//!   from known task expenditure, current-session expenditure, unknown costs,
//!   and optional official provider account/key balances.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    advisor::BillingKind,
    agents::{self, AllowanceKind, AllowanceSnapshot, AllowanceWindow},
    providers::OpenRouterKeyBalance,
};

/// Truthful freshness / availability state of a provider quota or balance snapshot.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum QuotaFreshness {
    /// Freshly obtained within the live window (`< 5s` old).
    Current,
    /// Valid cached snapshot within its staleness threshold.
    Cached,
    /// Cached snapshot older than its staleness threshold, or whose reset time
    /// has already elapsed without a fresh refresh.
    Stale,
    /// Official provider interface did not expose allowance/balance information.
    #[default]
    Unavailable,
}

impl QuotaFreshness {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Cached => "cached",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Truthful operational quota state.
///
/// Strictly separates temporary rate-limit throttling (such as an HTTP 429 or
/// concurrency hold) from an officially reported exhausted subscription allowance.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum QuotaStatus {
    #[default]
    Normal,
    /// Approaching allowance threshold (`<= 15%` remaining or provider warning).
    Warning,
    /// Temporary provider rate-limiting / throttling (NOT proven exhausted).
    RateLimited,
    /// Provider explicitly reported `0%` remaining / exhausted allowance.
    Exhausted,
    /// Official quota data is unavailable.
    Unavailable,
}

impl QuotaStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "ok",
            Self::Warning => "low",
            Self::RateLimited => "rate limited",
            Self::Exhausted => "exhausted",
            Self::Unavailable => "unavailable",
        }
    }
}

/// One officially reported quota window (short-term, weekly, or model-specific pool).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuotaWindowView {
    /// Concise display label (e.g. `"5-hour"`, `"Weekly"`, `"Window"`, `"Weekly (Opus)"`).
    pub label: String,
    /// Optional model-specific quota pool name when distinct from the shared pool.
    pub pool: Option<String>,
    /// Officially reported remaining percentage in `0.0..=100.0`.
    /// `None` when the provider omitted a percentage — never rendered as `0%`.
    pub remaining_percent: Option<f64>,
    /// Live relative reset countdown computed from `resets_at_ms` relative to `now_ms`
    /// (e.g. `"in 4d 12h"`, `"in 5d 9h"`, `"<1m"`, `"now"`).
    pub reset_in: Option<String>,
    /// True when `resets_at_ms` has already elapsed relative to `now_ms`.
    pub reset_passed: bool,
    /// Operational status for this specific window.
    pub status: QuotaStatus,
}

/// One deduplicated subscription-backed or coding-agent provider account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubscriptionProviderUsage {
    pub provider_id: String,
    /// Short display name (e.g. `"Muse Code"`, `"Claude Code"`, `"Codex"`).
    pub provider_name: String,
    /// Verified auth/account scope key used for strict deduplication & isolation.
    pub auth_scope: String,
    /// Optional discriminator shown only when multiple distinct accounts exist
    /// for the same `provider_id`.
    pub account_tag: Option<String>,
    /// Billing designation: `"Subscription"` or `"Agent sign-in"`.
    pub billing_label: String,
    /// Official plan/tier name when reported by the provider (e.g. `"Pro"`, `"Max"`).
    pub plan_label: Option<String>,
    /// Short names of configured models sharing this account (e.g. `["Ember 1.1", "Wonder Full"]`).
    pub shared_models: Vec<String>,
    /// Engineering roles wired to this account (e.g. `["Executor", "Arbitrator"]`).
    pub shared_roles: Vec<String>,
    /// Officially reported quota windows (empty when unavailable).
    pub windows: Vec<QuotaWindowView>,
    pub freshness: QuotaFreshness,
    /// Concise freshness note (e.g. `"cached 2m ago"`, `"stale 14m"`).
    pub freshness_note: Option<String>,
    pub status: QuotaStatus,
    /// Concise status line when windows are absent or throttled (e.g. `"Allowance unavailable"`).
    pub status_note: Option<String>,
}

/// Known metered API expenditure for one model / engineering component.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelSpendRow {
    pub model_id: String,
    /// Concise readable label for sidebar display (e.g. `"Gemini Neon"`, `"Haiku 5.5"`, `"Jev 1.14"`).
    pub short_label: String,
    /// Accumulated known metered expenditure in USD for the active task across all roles.
    pub task_cost_usd: f64,
    /// Known metered expenditure in USD for the current active session only.
    pub session_cost_usd: f64,
    /// Engineering roles that invoked this model.
    pub roles: Vec<String>,
    /// True when one or more metered calls to this model lacked reliable pricing/cost data.
    pub has_unknown_cost: bool,
}

/// Optional official provider account/key balance (e.g. OpenRouter `GET /api/v1/key`),
/// strictly distinct from GoshCoder's configured task budget.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderBalanceInfo {
    pub label: String,
    pub remaining_usd: Option<f64>,
    pub limit_usd: Option<f64>,
    pub total_usage_usd: Option<f64>,
    pub limit_reset: Option<String>,
    pub freshness: QuotaFreshness,
    pub freshness_note: Option<String>,
}

/// One deduplicated metered API provider section.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MeteredProviderUsage {
    pub provider_id: String,
    /// Short display name (e.g. `"OpenRouter"`, `"Anthropic"`, `"OpenAI"`).
    pub provider_name: String,
    pub auth_scope: String,
    /// Billing designation: `"Metered API"`, `"Gateway"`, or `"Cloud API"`.
    pub billing_label: String,
    /// Per-model / component known expenditure rows.
    pub models: Vec<ModelSpendRow>,
    /// Prior accumulated task expenditure recorded without per-model attribution
    /// (for example, loaded from a pre-2.3.4 workspace state file).
    pub unattributed_task_usd: f64,
    /// Total known metered task expenditure on this provider.
    pub total_task_usd: f64,
    /// Total known metered current-session expenditure on this provider.
    pub total_session_usd: f64,
    /// True when any metered call on this provider lacked reliable pricing/cost data.
    pub has_unknown_cost: bool,
    /// Official HTTP rate-limit status when recently observed.
    pub rate_limit_status: QuotaStatus,
    pub rate_limit_note: Option<String>,
    /// Official provider key/account balance, ONLY when officially available.
    pub account_balance: Option<ProviderBalanceInfo>,
}

/// Configured GoshCoder task budget vs known metered expenditure.
///
/// Strictly distinct from provider account credit balance.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskBudgetView {
    /// Configured `budgets.totalTask.maxSpendUsd` (e.g. `Some(100.0)`), or `None` if unset.
    pub configured_limit_usd: Option<f64>,
    /// Known accumulated metered expenditure across all metered providers and roles in this task.
    pub known_task_spent_usd: f64,
    /// Known metered expenditure in the current active session only.
    pub current_session_spent_usd: f64,
    /// Remaining configured task budget (`(limit - spent).max(0.0)`), when configured.
    pub remaining_usd: Option<f64>,
    /// Remaining fraction in `0.0..=100.0` for horizontal budget bar rendering.
    pub remaining_percent: Option<f64>,
    /// True when `known_task_spent_usd >= configured_limit_usd`.
    pub exhausted: bool,
    /// True when any metered call lacked reliable pricing/cost data, preventing
    /// incomplete accounting from being presented as a complete financial total.
    pub has_unknown_costs: bool,
}

/// Complete Provider Usage view model attached to [`crate::state::TeamSidebarView`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderUsageView {
    pub subscriptions: Vec<SubscriptionProviderUsage>,
    pub metered: Vec<MeteredProviderUsage>,
    pub task_budget: TaskBudgetView,
}

impl ProviderUsageView {
    /// True when there is at least one configured subscription provider,
    /// metered API provider, recorded expenditure, or configured task budget.
    pub fn has_any(&self) -> bool {
        !self.subscriptions.is_empty()
            || !self.metered.is_empty()
            || self.task_budget.configured_limit_usd.is_some()
            || self.task_budget.known_task_spent_usd > 0.0
            || self.task_budget.current_session_spent_usd > 0.0
            || self.task_budget.has_unknown_costs
    }

    /// Concise 1-line summary of subscription accounts for tight terminals.
    pub fn compact_subscription_summary(&self) -> Option<String> {
        if self.subscriptions.is_empty() {
            return None;
        }
        let parts: Vec<String> = self
            .subscriptions
            .iter()
            .map(|sub| {
                let name = compact_provider_token(&sub.provider_name);
                let tag = sub
                    .account_tag
                    .as_deref()
                    .map(|t| format!("({t})"))
                    .unwrap_or_default();
                let state = if sub.freshness == QuotaFreshness::Unavailable {
                    "n/a".to_owned()
                } else if sub.status == QuotaStatus::Exhausted {
                    "0%!".to_owned()
                } else if sub.status == QuotaStatus::RateLimited {
                    "429".to_owned()
                } else {
                    let pcts: Vec<String> = sub
                        .windows
                        .iter()
                        .filter_map(|w| w.remaining_percent.map(|p| format!("{p:.0}%")))
                        .take(2)
                        .collect();
                    if pcts.is_empty() {
                        "n/a".to_owned()
                    } else if sub.freshness == QuotaFreshness::Stale {
                        format!("{}*", pcts.join("/"))
                    } else {
                        pcts.join("/")
                    }
                };
                format!("{name}{tag} {state}")
            })
            .collect();
        Some(parts.join(" · "))
    }

    /// Concise 1-line summary of metered API expenditure & task budget for tight terminals.
    pub fn compact_metered_summary(&self) -> Option<String> {
        if self.metered.is_empty() && self.task_budget.configured_limit_usd.is_none() {
            return None;
        }
        let mut parts = Vec::new();
        for api in &self.metered {
            let name = compact_provider_token(&api.provider_name);
            let unk = if api.has_unknown_cost { "+" } else { "" };
            parts.push(format!("{name} ${:.2}{unk}", api.total_task_usd));
        }
        if let Some(limit) = self.task_budget.configured_limit_usd {
            let rem = self.task_budget.remaining_usd.unwrap_or(0.0);
            let limit_s = format_budget_limit(limit);
            let suffix = if self.task_budget.exhausted {
                " EXHAUSTED"
            } else if self.task_budget.has_unknown_costs {
                "*"
            } else {
                ""
            };
            parts.push(format!("${rem:.2}/{limit_s} left{suffix}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// One configured role/profile target supplied to [`build_provider_usage`].
#[derive(Clone, Debug)]
pub struct ConfiguredProviderTarget {
    pub role_label: String,
    pub provider_id: String,
    pub model_id: String,
    pub model_short: String,
    pub billing_kind: BillingKind,
    /// Optional verified billing detail (e.g. `"ChatGPT subscription"`).
    pub billing_detail: Option<String>,
    pub auth_scope: String,
    pub allowance: Option<AllowanceSnapshot>,
    pub openrouter_balance: Option<OpenRouterKeyBalance>,
    /// True when this target is from an active role (higher display priority than dormant profiles).
    pub is_active_role: bool,
}

/// Unwatermarked or current-session metered delta for one `(provider, model)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MeteredModelDelta {
    pub provider: String,
    pub model: String,
    pub role: String,
    pub cost_usd: f64,
    pub unknown_cost_calls: u32,
}

/// All inputs required to construct a [`ProviderUsageView`] deterministically
/// without blocking or performing I/O.
#[derive(Clone, Debug, Default)]
pub struct ProviderUsageInput {
    pub auto_mode_active: bool,
    pub configured_targets: Vec<ConfiguredProviderTarget>,
    /// Persisted task-scoped budgets from `PersistedAutoState` (zeroed when Manual).
    pub persisted_budgets: BudgetSnapshot,
    /// Live unwatermarked metered deltas in the active session NOT yet committed to `persisted_budgets`.
    pub pending_task_deltas: Vec<MeteredModelDelta>,
    /// All metered deltas belonging strictly to the current active session (for session vs task clarity).
    pub current_session_deltas: Vec<MeteredModelDelta>,
    /// Configured `budgets.totalTask.maxSpendUsd`, if set.
    pub configured_task_budget_usd: Option<f64>,
    /// Current wall-clock epoch milliseconds for live countdowns & freshness checks.
    pub now_ms: i64,
}

/// Pure deterministic builder for [`ProviderUsageView`].
pub fn build_provider_usage(input: &ProviderUsageInput) -> ProviderUsageView {
    let now_ms = input.now_ms;

    // -----------------------------------------------------------------------
    // 1. Group subscription-backed / coding-agent accounts by verified (provider, auth_scope)
    let mut sub_order: Vec<(String, String)> = Vec::new();
    let mut sub_map: BTreeMap<(String, String), SubscriptionProviderUsage> = BTreeMap::new();

    // Track configured metered API providers and their configured models.
    let mut metered_order: Vec<(String, String)> = Vec::new();
    let mut metered_providers: BTreeMap<(String, String), MeteredAcc> = BTreeMap::new();

    for target in &input.configured_targets {
        let provider_id = target.provider_id.trim().to_ascii_lowercase();
        if provider_id.is_empty() {
            continue;
        }
        let is_subscription_group = is_subscription_target(target);
        if is_subscription_group {
            let scope = effective_subscription_scope(&provider_id, target);
            let key = (provider_id.clone(), scope.clone());
            if !sub_map.contains_key(&key) {
                sub_order.push(key.clone());
                let entry = build_subscription_entry(
                    &provider_id,
                    &scope,
                    target.billing_kind,
                    target.billing_detail.as_deref(),
                    target.allowance.as_ref(),
                    now_ms,
                );
                sub_map.insert(key.clone(), entry);
            }
            if let Some(entry) = sub_map.get_mut(&key) {
                if !target.model_short.is_empty()
                    && !entry.shared_models.iter().any(|m| m == &target.model_short)
                {
                    entry.shared_models.push(target.model_short.clone());
                }
                if !target.role_label.is_empty()
                    && !entry.shared_roles.iter().any(|r| r == &target.role_label)
                {
                    entry.shared_roles.push(target.role_label.clone());
                }
                if let Some(detail) = target
                    .billing_detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && entry.billing_label == "Agent sign-in"
                {
                    entry.billing_label = detail.to_owned();
                }
                // Upgrade entry if a later target carries an actual reported allowance
                // for the exact same verified (provider, auth_scope).
                if entry.freshness == QuotaFreshness::Unavailable
                    && let Some(snap) = target.allowance.as_ref()
                    && snap.kind != AllowanceKind::Unavailable
                    && !snap.windows.is_empty()
                {
                    let refreshed = build_subscription_entry(
                        &provider_id,
                        &scope,
                        target.billing_kind,
                        target.billing_detail.as_deref(),
                        Some(snap),
                        now_ms,
                    );
                    entry.billing_label = refreshed.billing_label;
                    entry.plan_label = refreshed.plan_label;
                    entry.windows = refreshed.windows;
                    entry.freshness = refreshed.freshness;
                    entry.freshness_note = refreshed.freshness_note;
                    entry.status = refreshed.status;
                    entry.status_note = refreshed.status_note;
                }
            }
        } else {
            let scope = if target.auth_scope.trim().is_empty() {
                "api".to_owned()
            } else {
                target.auth_scope.trim().to_owned()
            };
            let key = (provider_id.clone(), scope.clone());
            if !metered_providers.contains_key(&key) {
                metered_order.push(key.clone());
                let billing_label = match target.billing_kind {
                    BillingKind::Gateway => "Gateway",
                    BillingKind::CloudAccount => "Cloud API",
                    _ => "Metered API",
                }
                .to_owned();
                let (rl_status, rl_note) =
                    classify_http_rate_limit(target.allowance.as_ref(), now_ms);
                let balance = target
                    .openrouter_balance
                    .as_ref()
                    .map(|b| build_openrouter_balance_info(b, now_ms));
                metered_providers.insert(
                    key.clone(),
                    MeteredAcc {
                        provider_id: provider_id.clone(),
                        auth_scope: scope,
                        billing_label,
                        rate_limit_status: rl_status,
                        rate_limit_note: rl_note,
                        account_balance: balance,
                        models: BTreeMap::new(),
                        model_order: Vec::new(),
                        unattributed_task_usd: 0.0,
                    },
                );
            }
            if let Some(acc) = metered_providers.get_mut(&key) {
                if acc.account_balance.is_none()
                    && let Some(b) = target.openrouter_balance.as_ref()
                {
                    acc.account_balance = Some(build_openrouter_balance_info(b, now_ms));
                }
                if acc.rate_limit_status == QuotaStatus::Normal && target.allowance.is_some() {
                    let (rl_status, rl_note) =
                        classify_http_rate_limit(target.allowance.as_ref(), now_ms);
                    if rl_status != QuotaStatus::Normal {
                        acc.rate_limit_status = rl_status;
                        acc.rate_limit_note = rl_note;
                    }
                }
                if !target.model_id.trim().is_empty() {
                    let mkey = BudgetSnapshot::model_key(&provider_id, &target.model_id);
                    let model_clean = normalize_model_id(&provider_id, &target.model_id);
                    let row = acc.models.entry(mkey.clone()).or_insert_with(|| {
                        acc.model_order.push(mkey.clone());
                        ModelSpendRow {
                            model_id: model_clean.clone(),
                            short_label: if !target.model_short.trim().is_empty() {
                                target.model_short.clone()
                            } else {
                                short_usage_model_name(&provider_id, &model_clean)
                            },
                            task_cost_usd: 0.0,
                            session_cost_usd: 0.0,
                            roles: Vec::new(),
                            has_unknown_cost: false,
                        }
                    });
                    if !target.role_label.is_empty()
                        && !row.roles.iter().any(|r| r == &target.role_label)
                    {
                        row.roles.push(target.role_label.clone());
                    }
                }
            }
        }
    }

    // Assign concise account discriminators ONLY when multiple distinct accounts
    // exist for the same subscription provider.
    let mut provider_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (prov, _) in &sub_order {
        *provider_counts.entry(prov.clone()).or_insert(0) += 1;
    }
    let mut provider_seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut subscriptions = Vec::with_capacity(sub_order.len());
    for key in sub_order {
        if let Some(mut entry) = sub_map.remove(&key) {
            if provider_counts
                .get(&entry.provider_id)
                .copied()
                .unwrap_or(0)
                > 1
            {
                let idx = provider_seen.entry(entry.provider_id.clone()).or_insert(0);
                *idx += 1;
                entry.account_tag = Some(
                    entry
                        .plan_label
                        .clone()
                        .filter(|p| !p.is_empty())
                        .map(|p| format!("{p} #{idx}"))
                        .unwrap_or_else(|| format!("#{idx}")),
                );
            }
            subscriptions.push(entry);
        }
    }

    // -----------------------------------------------------------------------
    // 2. Aggregate metered expenditure across persisted task budgets + live pending deltas
    let mut persisted_by_model_sum = 0.0f64;
    let mut any_unknown_costs = input.persisted_budgets.has_unknown_metered_costs;

    if input.auto_mode_active {
        for counter in input.persisted_budgets.by_model.values() {
            if agents::is_agent_provider(&counter.provider) {
                continue;
            }
            let pkey = ensure_metered_provider(
                &mut metered_order,
                &mut metered_providers,
                &counter.provider,
            );
            if let Some(acc) = metered_providers.get_mut(&pkey) {
                let mkey = BudgetSnapshot::model_key(&acc.provider_id, &counter.model);
                let model_clean = normalize_model_id(&acc.provider_id, &counter.model);
                let row = acc.models.entry(mkey.clone()).or_insert_with(|| {
                    acc.model_order.push(mkey.clone());
                    ModelSpendRow {
                        model_id: model_clean.clone(),
                        short_label: short_usage_model_name(&acc.provider_id, &model_clean),
                        task_cost_usd: 0.0,
                        session_cost_usd: 0.0,
                        roles: Vec::new(),
                        has_unknown_cost: false,
                    }
                });
                if counter.metered_cost_usd.is_finite() && counter.metered_cost_usd > 0.0 {
                    row.task_cost_usd += counter.metered_cost_usd;
                    persisted_by_model_sum += counter.metered_cost_usd;
                }
                if counter.unknown_cost_calls > 0 {
                    row.has_unknown_cost = true;
                    any_unknown_costs = true;
                }
                for role in &counter.roles {
                    if !row.roles.iter().any(|r| r == role) {
                        row.roles.push(role.clone());
                    }
                }
            }
        }
    }

    // Apply live unwatermarked deltas (never double-counting anything already in persisted_budgets).
    for delta in &input.pending_task_deltas {
        if agents::is_agent_provider(&delta.provider) {
            continue;
        }
        let pkey =
            ensure_metered_provider(&mut metered_order, &mut metered_providers, &delta.provider);
        if let Some(acc) = metered_providers.get_mut(&pkey) {
            let mkey = BudgetSnapshot::model_key(&acc.provider_id, &delta.model);
            let model_clean = normalize_model_id(&acc.provider_id, &delta.model);
            let row = acc.models.entry(mkey.clone()).or_insert_with(|| {
                acc.model_order.push(mkey.clone());
                ModelSpendRow {
                    model_id: model_clean.clone(),
                    short_label: short_usage_model_name(&acc.provider_id, &model_clean),
                    task_cost_usd: 0.0,
                    session_cost_usd: 0.0,
                    roles: Vec::new(),
                    has_unknown_cost: false,
                }
            });
            if delta.cost_usd.is_finite() && delta.cost_usd > 0.0 {
                row.task_cost_usd += delta.cost_usd;
            }
            if delta.unknown_cost_calls > 0 {
                row.has_unknown_cost = true;
                any_unknown_costs = true;
            }
            if !delta.role.is_empty() && !row.roles.iter().any(|r| r == &delta.role) {
                row.roles.push(delta.role.clone());
            }
        }
    }

    // Track current-session expenditure separately from cumulative task expenditure.
    let mut current_session_total_usd = 0.0f64;
    for delta in &input.current_session_deltas {
        if agents::is_agent_provider(&delta.provider) {
            continue;
        }
        let pkey =
            ensure_metered_provider(&mut metered_order, &mut metered_providers, &delta.provider);
        if let Some(acc) = metered_providers.get_mut(&pkey) {
            let mkey = BudgetSnapshot::model_key(&acc.provider_id, &delta.model);
            let model_clean = normalize_model_id(&acc.provider_id, &delta.model);
            let row = acc.models.entry(mkey.clone()).or_insert_with(|| {
                acc.model_order.push(mkey.clone());
                ModelSpendRow {
                    model_id: model_clean.clone(),
                    short_label: short_usage_model_name(&acc.provider_id, &model_clean),
                    task_cost_usd: 0.0,
                    session_cost_usd: 0.0,
                    roles: Vec::new(),
                    has_unknown_cost: false,
                }
            });
            if delta.cost_usd.is_finite() && delta.cost_usd > 0.0 {
                row.session_cost_usd += delta.cost_usd;
                current_session_total_usd += delta.cost_usd;
                if !input.auto_mode_active {
                    // In Manual mode, task spend equals session spend (avoid duplicating
                    // if pending_task_deltas already carried current session).
                    if row.task_cost_usd < row.session_cost_usd {
                        row.task_cost_usd = row.session_cost_usd;
                    }
                }
            }
            if delta.unknown_cost_calls > 0 {
                row.has_unknown_cost = true;
                any_unknown_costs = true;
            }
            if !delta.role.is_empty() && !row.roles.iter().any(|r| r == &delta.role) {
                row.roles.push(delta.role.clone());
            }
        }
    }

    // Reconcile any legacy pre-2.3.4 persisted role spend that lacked `by_model` attribution
    // so upgrading mid-task never loses accumulated task expenditure.
    let persisted_role_total = if input.auto_mode_active {
        input.persisted_budgets.total_metered_cost_usd()
    } else {
        0.0
    };
    let unattributed_legacy = (persisted_role_total - persisted_by_model_sum).max(0.0);
    if unattributed_legacy > 1e-6 {
        let pkey = if let Some(first) = metered_order.first().cloned() {
            first
        } else {
            ensure_metered_provider(&mut metered_order, &mut metered_providers, "api")
        };
        if let Some(acc) = metered_providers.get_mut(&pkey) {
            acc.unattributed_task_usd += unattributed_legacy;
        }
    }

    // Finalize metered provider list & totals.
    let mut metered = Vec::with_capacity(metered_order.len());
    let mut total_known_task_usd = 0.0f64;
    for key in metered_order {
        if let Some(mut acc) = metered_providers.remove(&key) {
            let mut models: Vec<ModelSpendRow> = acc
                .model_order
                .into_iter()
                .filter_map(|k| acc.models.remove(&k))
                .collect();
            // Sort by descending known task spend while keeping configured order for ties.
            models.sort_by(|a, b| {
                b.task_cost_usd
                    .partial_cmp(&a.task_cost_usd)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let models_task_sum: f64 = models.iter().map(|m| m.task_cost_usd).sum();
            let models_session_sum: f64 = models.iter().map(|m| m.session_cost_usd).sum();
            let provider_has_unknown = models.iter().any(|m| m.has_unknown_cost);
            let total_task_usd = models_task_sum + acc.unattributed_task_usd;
            total_known_task_usd += total_task_usd;
            metered.push(MeteredProviderUsage {
                provider_name: short_provider_name(&acc.provider_id),
                provider_id: acc.provider_id,
                auth_scope: acc.auth_scope,
                billing_label: acc.billing_label,
                models,
                unattributed_task_usd: acc.unattributed_task_usd,
                total_task_usd,
                total_session_usd: models_session_sum,
                has_unknown_cost: provider_has_unknown,
                rate_limit_status: acc.rate_limit_status,
                rate_limit_note: acc.rate_limit_note,
                account_balance: acc.account_balance,
            });
        }
    }

    // -----------------------------------------------------------------------
    // 3. Configured GoshCoder task budget (distinct from provider credit balance!)
    let configured_limit_usd = input
        .configured_task_budget_usd
        .filter(|v| v.is_finite() && *v >= 0.0);
    let (remaining_usd, remaining_percent, exhausted) = match configured_limit_usd {
        Some(limit) => {
            let rem = (limit - total_known_task_usd).max(0.0);
            let pct = if limit <= 0.0 {
                0.0
            } else {
                ((rem / limit) * 100.0).clamp(0.0, 100.0)
            };
            let exh = total_known_task_usd >= limit && (limit > 0.0 || total_known_task_usd >= 0.0);
            (Some(rem), Some(pct), exh)
        }
        None => (None, None, false),
    };

    ProviderUsageView {
        subscriptions,
        metered,
        task_budget: TaskBudgetView {
            configured_limit_usd,
            known_task_spent_usd: total_known_task_usd,
            current_session_spent_usd: current_session_total_usd,
            remaining_usd,
            remaining_percent,
            exhausted,
            has_unknown_costs: any_unknown_costs,
        },
    }
}

struct MeteredAcc {
    provider_id: String,
    auth_scope: String,
    billing_label: String,
    rate_limit_status: QuotaStatus,
    rate_limit_note: Option<String>,
    account_balance: Option<ProviderBalanceInfo>,
    models: BTreeMap<String, ModelSpendRow>,
    model_order: Vec<String>,
    unattributed_task_usd: f64,
}

fn ensure_metered_provider(
    metered_order: &mut Vec<(String, String)>,
    metered_providers: &mut BTreeMap<(String, String), MeteredAcc>,
    provider_id: &str,
) -> (String, String) {
    let p = provider_id.trim().to_ascii_lowercase();
    let p = if p.is_empty() { "other".to_owned() } else { p };
    if let Some(existing) = metered_order.iter().find(|(prov, _)| prov == &p).cloned() {
        return existing;
    }
    let key = (p.clone(), "api".to_owned());
    metered_order.push(key.clone());
    metered_providers.insert(
        key.clone(),
        MeteredAcc {
            provider_id: p,
            auth_scope: "api".to_owned(),
            billing_label: "Metered API".to_owned(),
            rate_limit_status: QuotaStatus::Normal,
            rate_limit_note: None,
            account_balance: None,
            models: BTreeMap::new(),
            model_order: Vec::new(),
            unattributed_task_usd: 0.0,
        },
    );
    key
}

fn is_subscription_target(target: &ConfiguredProviderTarget) -> bool {
    match target.billing_kind {
        BillingKind::Subscription | BillingKind::AgentSignIn => true,
        BillingKind::ApiUsage | BillingKind::Gateway | BillingKind::CloudAccount => {
            agents::is_agent_provider(&target.provider_id)
                && target
                    .allowance
                    .as_ref()
                    .is_some_and(|a| a.kind == AllowanceKind::Reported)
        }
    }
}

fn effective_subscription_scope(provider_id: &str, target: &ConfiguredProviderTarget) -> String {
    if let Some(snap) = target.allowance.as_ref()
        && !snap.auth_scope.trim().is_empty()
    {
        return snap.auth_scope.trim().to_owned();
    }
    if !target.auth_scope.trim().is_empty() {
        return target.auth_scope.trim().to_owned();
    }
    if agents::is_agent_provider(provider_id) {
        "agent-signin".to_owned()
    } else {
        "subscription".to_owned()
    }
}

fn build_subscription_entry(
    provider_id: &str,
    auth_scope: &str,
    billing_kind: BillingKind,
    billing_detail: Option<&str>,
    snapshot: Option<&AllowanceSnapshot>,
    now_ms: i64,
) -> SubscriptionProviderUsage {
    let provider_name = short_provider_name(provider_id);
    let has_reported_plan = snapshot.is_some_and(|s| {
        s.kind == AllowanceKind::Reported
            || s.plan_label
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
    });
    let billing_label =
        if let Some(detail) = billing_detail.map(str::trim).filter(|s| !s.is_empty()) {
            detail.to_owned()
        } else {
            match billing_kind {
                BillingKind::Subscription => "Subscription".to_owned(),
                BillingKind::AgentSignIn if has_reported_plan => "Subscription".to_owned(),
                BillingKind::AgentSignIn => "Agent sign-in".to_owned(),
                _ => "Subscription".to_owned(),
            }
        };

    let Some(snap) =
        snapshot.filter(|s| s.kind != AllowanceKind::Unavailable && !s.windows.is_empty())
    else {
        return SubscriptionProviderUsage {
            provider_id: provider_id.to_owned(),
            provider_name,
            auth_scope: auth_scope.to_owned(),
            account_tag: None,
            billing_label,
            plan_label: snapshot.and_then(|s| s.plan_label.clone()),
            shared_models: Vec::new(),
            shared_roles: Vec::new(),
            windows: Vec::new(),
            freshness: QuotaFreshness::Unavailable,
            freshness_note: None,
            status: QuotaStatus::Unavailable,
            status_note: Some("Allowance unavailable".to_owned()),
        };
    };

    let windows: Vec<QuotaWindowView> = snap
        .windows
        .iter()
        .map(|w| build_quota_window(w, snap.kind, snap.note.as_deref(), now_ms))
        .collect();

    let all_resets_elapsed = !windows.is_empty()
        && windows.iter().any(|w| w.reset_passed)
        && windows
            .iter()
            .all(|w| w.reset_passed || w.reset_in.is_none());

    let (freshness, freshness_note) = if snap.is_stale(now_ms) {
        let age = snap
            .age_ms(now_ms)
            .map(format_compact_age)
            .unwrap_or_else(|| "cached".to_owned());
        (QuotaFreshness::Stale, Some(format!("stale {age}")))
    } else if all_resets_elapsed {
        (
            QuotaFreshness::Stale,
            Some("reset elapsed · awaiting refresh".to_owned()),
        )
    } else if let Some(age_ms) = snap.age_ms(now_ms)
        && age_ms >= 5_000
    {
        (
            QuotaFreshness::Cached,
            Some(format!("cached {}", format_compact_age(age_ms))),
        )
    } else {
        (QuotaFreshness::Current, None)
    };

    // Derive aggregate status across windows without misclassifying temporary rate limits as exhausted.
    let status = if windows.iter().any(|w| w.status == QuotaStatus::Exhausted) {
        QuotaStatus::Exhausted
    } else if windows.iter().any(|w| w.status == QuotaStatus::RateLimited) {
        QuotaStatus::RateLimited
    } else if windows.iter().any(|w| w.status == QuotaStatus::Warning) {
        QuotaStatus::Warning
    } else {
        QuotaStatus::Normal
    };

    let status_note = match status {
        QuotaStatus::Exhausted => Some("Allowance exhausted".to_owned()),
        QuotaStatus::RateLimited => Some("Rate limited (temporary)".to_owned()),
        QuotaStatus::Warning => snap
            .note
            .clone()
            .or_else(|| Some("Approaching limit".to_owned())),
        QuotaStatus::Unavailable => Some("Allowance unavailable".to_owned()),
        QuotaStatus::Normal => None,
    };

    SubscriptionProviderUsage {
        provider_id: provider_id.to_owned(),
        provider_name,
        auth_scope: auth_scope.to_owned(),
        account_tag: None,
        billing_label,
        plan_label: snap.plan_label.clone().map(|p| format_plan_label(&p)),
        shared_models: Vec::new(),
        shared_roles: Vec::new(),
        windows,
        freshness,
        freshness_note,
        status,
        status_note,
    }
}

fn build_quota_window(
    window: &AllowanceWindow,
    kind: AllowanceKind,
    snapshot_note: Option<&str>,
    now_ms: i64,
) -> QuotaWindowView {
    let reset_passed = window.reset_has_passed(now_ms);
    let reset_in = if reset_passed {
        None
    } else {
        window.resets_display(now_ms)
    };

    let status = if reset_passed {
        QuotaStatus::Normal
    } else if kind == AllowanceKind::Reported && window.remaining_percent.is_some_and(|r| r <= 0.5)
    {
        QuotaStatus::Exhausted
    } else if window.rate_limited {
        // Temporary 429 or rate-limit window without reported 0% subscription allowance
        // is strictly RateLimited, NEVER Exhausted!
        if kind == AllowanceKind::Reported && window.used_percent.is_some_and(|u| u >= 99.5) {
            QuotaStatus::Exhausted
        } else {
            QuotaStatus::RateLimited
        }
    } else if window.remaining_percent.is_some_and(|r| r <= 15.0)
        || snapshot_note == Some("approaching limit")
    {
        QuotaStatus::Warning
    } else {
        QuotaStatus::Normal
    };

    QuotaWindowView {
        label: format_window_label(&window.label, window.pool.as_deref()),
        pool: window.pool.clone(),
        remaining_percent: window.remaining_percent.map(|r| r.clamp(0.0, 100.0)),
        reset_in,
        reset_passed,
        status,
    }
}

fn classify_http_rate_limit(
    snapshot: Option<&AllowanceSnapshot>,
    now_ms: i64,
) -> (QuotaStatus, Option<String>) {
    let Some(snap) =
        snapshot.filter(|s| s.kind != AllowanceKind::Unavailable && !s.windows.is_empty())
    else {
        return (QuotaStatus::Normal, None);
    };
    if snap.is_stale(now_ms) {
        return (QuotaStatus::Normal, None);
    }
    if let Some(rl) = snap
        .windows
        .iter()
        .find(|w| w.rate_limited && !w.reset_has_passed(now_ms))
    {
        let reset = rl
            .resets_display(now_ms)
            .map(|r| format!(" · retry {r}"))
            .unwrap_or_default();
        return (
            QuotaStatus::RateLimited,
            Some(format!("Rate limited (temporary){reset}")),
        );
    }
    (QuotaStatus::Normal, None)
}

fn build_openrouter_balance_info(
    balance: &OpenRouterKeyBalance,
    now_ms: i64,
) -> ProviderBalanceInfo {
    let (freshness, freshness_note) = if balance.is_stale(now_ms) {
        let age = balance
            .age_ms(now_ms)
            .map(format_compact_age)
            .unwrap_or_else(|| "cached".to_owned());
        (QuotaFreshness::Stale, Some(format!("stale {age}")))
    } else if let Some(age_ms) = balance.age_ms(now_ms)
        && age_ms >= 5_000
    {
        (
            QuotaFreshness::Cached,
            Some(format!("cached {}", format_compact_age(age_ms))),
        )
    } else {
        (QuotaFreshness::Current, None)
    };
    let label = if balance.remaining_usd.is_some() {
        "OpenRouter key limit remaining".to_owned()
    } else {
        "OpenRouter key usage (no key cap)".to_owned()
    };
    ProviderBalanceInfo {
        label,
        remaining_usd: balance.remaining_usd,
        limit_usd: balance.limit_usd,
        total_usage_usd: balance.usage_usd,
        limit_reset: balance.limit_reset.clone(),
        freshness,
        freshness_note,
    }
}

/// Maps canonical provider IDs to short, readable sidebar titles.
pub fn short_provider_name(provider_id: &str) -> String {
    match provider_id.trim().to_ascii_lowercase().as_str() {
        "muse-code" | "muse" => "Muse Code".to_owned(),
        "claude-code" => "Claude Code".to_owned(),
        "codex-cli" => "Codex CLI".to_owned(),
        "codex" => "Codex".to_owned(),
        "openrouter" => "OpenRouter".to_owned(),
        "anthropic" => "Anthropic".to_owned(),
        "openai" => "OpenAI".to_owned(),
        "google" => "Google".to_owned(),
        "google-gemini-cli" => "Gemini CLI".to_owned(),
        "google-vertex" => "Vertex AI".to_owned(),
        "typesafe" => "TypeSafe".to_owned(),
        "copilot" | "copilot-cli" => "Copilot CLI".to_owned(),
        "kiro" | "kiro-cli" => "Kiro CLI".to_owned(),
        "kimi" | "kimi-cli" => "Kimi CLI".to_owned(),
        "vibe" | "mistral-vibe" => "Mistral Vibe".to_owned(),
        "opencode" | "opencode-cli" => "OpenCode CLI".to_owned(),
        "grok" | "grok-build" => "Grok Build".to_owned(),
        "devin" | "devin-cli" => "Devin CLI".to_owned(),
        "antigravity" => "Antigravity".to_owned(),
        "bedrock" | "amazon-bedrock" => "Bedrock".to_owned(),
        "mistral" => "Mistral".to_owned(),
        "xai" => "xAI".to_owned(),
        "deepseek" => "DeepSeek".to_owned(),
        "groq" => "Groq".to_owned(),
        "aperture" => "Aperture".to_owned(),
        "omni" => "OmniRoute".to_owned(),
        other => other
            .split(['-', '_'])
            .filter(|p| !p.is_empty())
            .map(|p| {
                let mut chars = p.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn compact_provider_token(name: &str) -> String {
    match name {
        "Muse Code" => "Muse".to_owned(),
        "Claude Code" => "Claude".to_owned(),
        "Codex CLI" => "Codex".to_owned(),
        "OpenRouter" => "OpenRouter".to_owned(),
        other => other.to_owned(),
    }
}

fn normalize_model_id(provider_id: &str, model_id: &str) -> String {
    let p = provider_id.trim().to_ascii_lowercase();
    let m = model_id.trim();
    if p.is_empty() {
        m.to_owned()
    } else {
        m.strip_prefix(&format!("{p}/"))
            .unwrap_or(m)
            .trim()
            .to_owned()
    }
}

/// Formats a readable model label for Provider Usage rows (e.g. `Gemini Neon`,
/// `Haiku 5.5`, `Jev 1.14`, `Ember 1.1`).
pub fn short_usage_model_name(provider: &str, model_id: &str) -> String {
    let raw = model_id.trim();
    if raw.is_empty() {
        return short_provider_name(provider);
    }
    let tail = raw.rsplit('/').next().unwrap_or(raw);
    let lower = tail.to_ascii_lowercase();
    let cleaned = if let Some((prefix, suffix)) = lower.rsplit_once('-')
        && suffix.len() == 8
        && suffix.chars().all(|c| c.is_ascii_digit())
    {
        prefix
    } else {
        lower.as_str()
    };
    let stripped = cleaned
        .strip_prefix("claude-")
        .or_else(|| cleaned.strip_prefix("muse-"))
        .unwrap_or(cleaned);
    let raw_tokens: Vec<&str> = stripped
        .split(['-', '_'])
        .filter(|t| !t.is_empty())
        .collect();
    if raw_tokens.is_empty() {
        return tail.to_owned();
    }
    let mut parts = Vec::with_capacity(raw_tokens.len());
    let mut i = 0;
    while i < raw_tokens.len() {
        let tok = raw_tokens[i];
        if i + 1 < raw_tokens.len()
            && tok.len() <= 2
            && tok.chars().all(|c| c.is_ascii_digit())
            && raw_tokens[i + 1].len() <= 2
            && raw_tokens[i + 1].chars().all(|c| c.is_ascii_digit())
        {
            parts.push(format!("{tok}.{}", raw_tokens[i + 1]));
            i += 2;
            continue;
        }
        let mut chars = tok.chars();
        let pretty = match chars.next() {
            Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
            None => String::new(),
        };
        parts.push(pretty);
        i += 1;
    }
    parts.join(" ")
}

/// Formats a window label cleanly for compact and expanded views.
pub fn format_window_label(raw_label: &str, pool: Option<&str>) -> String {
    let base = match raw_label.trim().to_ascii_lowercase().as_str() {
        "5h" | "five_hour" | "5-hour" => "5-hour".to_owned(),
        "7d" | "seven_day" | "weekly" => "Weekly".to_owned(),
        "7d opus" => return "Weekly (Opus)".to_owned(),
        "7d sonnet" => return "Weekly (Sonnet)".to_owned(),
        "window" | "primary" => "Window".to_owned(),
        "secondary" => "Weekly".to_owned(),
        "requests" => "Requests".to_owned(),
        "tokens" => "Tokens".to_owned(),
        "rate" => "Rate limit".to_owned(),
        "overage" => "Overage".to_owned(),
        "" => "Allowance".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => "Allowance".to_owned(),
            }
        }
    };
    if let Some(pool_name) = pool.map(str::trim).filter(|s| !s.is_empty()) {
        if base
            .to_ascii_lowercase()
            .contains(&pool_name.to_ascii_lowercase())
        {
            base
        } else {
            format!("{base} ({pool_name})")
        }
    } else {
        base
    }
}

fn format_plan_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// Formats a USD budget limit compactly (`$100` for whole dollars, `$100.50` otherwise).
pub fn format_budget_limit(limit_usd: f64) -> String {
    if (limit_usd - limit_usd.round()).abs() < 1e-6 {
        format!("${:.0}", limit_usd.round())
    } else {
        format!("${limit_usd:.2}")
    }
}

/// Formats an age duration compactly (`30s ago`, `4m ago`, `2h ago`).
pub fn format_compact_age(age_ms: u64) -> String {
    let secs = age_ms / 1_000;
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

/// Computes `(filled_cells, empty_cells)` for a horizontal remaining-capacity bar.
pub fn bar_cells(remaining_percent: f64, width: usize) -> (usize, usize) {
    let width = width.max(4);
    let pct = remaining_percent.clamp(0.0, 100.0);
    if pct <= 0.0 {
        return (0, width);
    }
    if pct >= 100.0 {
        return (width, 0);
    }
    let mut filled = ((pct / 100.0) * (width as f64)).round() as usize;
    if filled == 0 {
        filled = 1;
    }
    if filled == width && pct < 99.5 {
        filled = width.saturating_sub(1);
    }
    (filled, width.saturating_sub(filled))
}

/// Deduplicates configured model/role targets into a unique set of provider IDs
/// that support background allowance refresh.
pub fn unique_configured_agent_providers(targets: &[ConfiguredProviderTarget]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for target in targets {
        let p = target.provider_id.trim().to_ascii_lowercase();
        if agents::is_agent_provider(&p) && seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Persisted usage counters (formerly part of the removed summarizer module)

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleUsageCounter {
    pub calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub metered_cost_usd: f64,
    pub is_subscription_or_agent: bool,
}

pub const MAX_TRACKED_BUDGET_MODELS: usize = 128;

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelUsageCounter {
    pub provider: String,
    pub model: String,
    pub calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub metered_cost_usd: f64,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unknown_cost_calls: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
}

/// Usage per role and per model, as the sidebar and budget views read it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BudgetSnapshot {
    pub executor: RoleUsageCounter,
    pub advisor: RoleUsageCounter,
    pub arbitrator: RoleUsageCounter,
    pub decision_engine: RoleUsageCounter,
    pub summarizer: RoleUsageCounter,
    pub specialist: RoleUsageCounter,
    pub audits: RoleUsageCounter,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_model: BTreeMap<String, ModelUsageCounter>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_unknown_metered_costs: bool,
}

impl BudgetSnapshot {
    pub fn model_key(provider: &str, model: &str) -> String {
        let p = provider.trim().to_ascii_lowercase();
        let m = model.trim();
        let m_stripped = m.strip_prefix(&format!("{p}/")).unwrap_or(m).trim();
        if p.is_empty() {
            m_stripped.to_owned()
        } else {
            format!("{p}/{m_stripped}")
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_model_usage(
        &mut self,
        provider: &str,
        model: &str,
        role: &str,
        calls: u32,
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: f64,
        unknown_cost_calls: u32,
    ) {
        let provider_norm = provider.trim().to_ascii_lowercase();
        let model_raw = model.trim();
        let model_norm = model_raw
            .strip_prefix(&format!("{provider_norm}/"))
            .unwrap_or(model_raw)
            .trim();
        if provider_norm.is_empty() && model_norm.is_empty() {
            return;
        }
        let mut key = Self::model_key(&provider_norm, model_norm);
        let overflow =
            !self.by_model.contains_key(&key) && self.by_model.len() >= MAX_TRACKED_BUDGET_MODELS;
        if overflow {
            key = if provider_norm.is_empty() {
                "other/overflow".to_owned()
            } else {
                format!("{provider_norm}/other")
            };
        }
        let entry = self
            .by_model
            .entry(key)
            .or_insert_with(|| ModelUsageCounter {
                provider: if provider_norm.is_empty() {
                    "other".to_owned()
                } else {
                    provider_norm.clone()
                },
                model: if overflow {
                    "other".to_owned()
                } else {
                    model_norm.to_owned()
                },
                ..ModelUsageCounter::default()
            });
        entry.calls = entry.calls.saturating_add(calls);
        entry.input_tokens = entry.input_tokens.saturating_add(input_tokens);
        entry.output_tokens = entry.output_tokens.saturating_add(output_tokens);
        if cost_usd.is_finite() && cost_usd > 0.0 {
            entry.metered_cost_usd += cost_usd;
        }
        if unknown_cost_calls > 0 {
            entry.unknown_cost_calls = entry.unknown_cost_calls.saturating_add(unknown_cost_calls);
            self.has_unknown_metered_costs = true;
        }
        let role_trim = role.trim();
        if !role_trim.is_empty()
            && entry.roles.len() < 8
            && !entry.roles.iter().any(|r| r == role_trim)
        {
            entry.roles.push(role_trim.to_owned());
        }
    }

    pub fn total_metered_cost_usd(&self) -> f64 {
        self.executor.metered_cost_usd
            + self.advisor.metered_cost_usd
            + self.arbitrator.metered_cost_usd
            + self.decision_engine.metered_cost_usd
            + self.summarizer.metered_cost_usd
            + self.specialist.metered_cost_usd
            + self.audits.metered_cost_usd
    }

    pub fn total_tokens(&self) -> u64 {
        let sum = |c: &RoleUsageCounter| c.input_tokens.saturating_add(c.output_tokens);
        sum(&self.executor)
            .saturating_add(sum(&self.advisor))
            .saturating_add(sum(&self.arbitrator))
            .saturating_add(sum(&self.decision_engine))
            .saturating_add(sum(&self.summarizer))
            .saturating_add(sum(&self.specialist))
            .saturating_add(sum(&self.audits))
    }

    pub fn total_calls(&self) -> u32 {
        self.executor
            .calls
            .saturating_add(self.advisor.calls)
            .saturating_add(self.arbitrator.calls)
            .saturating_add(self.decision_engine.calls)
            .saturating_add(self.summarizer.calls)
            .saturating_add(self.specialist.calls)
            .saturating_add(self.audits.calls)
    }
}

/// The last segment of a model reference, for compact labels.
pub fn short_model_display(raw: &str) -> String {
    let tail = raw.rsplit('/').next().unwrap_or(raw).trim();
    if tail.is_empty() {
        "Unselected".to_owned()
    } else {
        tail.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{DEFAULT_ALLOWANCE_STALE_MS, now_epoch_ms};

    fn sub_target(
        role: &str,
        provider: &str,
        model: &str,
        short: &str,
        auth_scope: &str,
        allowance: Option<AllowanceSnapshot>,
    ) -> ConfiguredProviderTarget {
        ConfiguredProviderTarget {
            role_label: role.to_owned(),
            provider_id: provider.to_owned(),
            model_id: model.to_owned(),
            model_short: short.to_owned(),
            billing_kind: BillingKind::AgentSignIn,
            billing_detail: None,
            auth_scope: auth_scope.to_owned(),
            allowance,
            openrouter_balance: None,
            is_active_role: true,
        }
    }

    fn api_target(
        role: &str,
        provider: &str,
        model: &str,
        short: &str,
        auth_scope: &str,
    ) -> ConfiguredProviderTarget {
        ConfiguredProviderTarget {
            role_label: role.to_owned(),
            provider_id: provider.to_owned(),
            model_id: model.to_owned(),
            model_short: short.to_owned(),
            billing_kind: BillingKind::ApiUsage,
            billing_detail: None,
            auth_scope: auth_scope.to_owned(),
            allowance: None,
            openrouter_balance: None,
            is_active_role: true,
        }
    }

    #[test]
    fn groups_shared_subscription_models_and_keeps_distinct_accounts_separate() {
        let now = now_epoch_ms();
        let muse_snap = AllowanceSnapshot {
            provider: "muse-code".to_owned(),
            auth_scope: "agent-signin:pro".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("pro".to_owned()),
            windows: vec![
                AllowanceWindow::from_remaining_percent(
                    "weekly",
                    78.0,
                    Some("in 4d 12h".to_owned()),
                    false,
                )
                .with_resets_at_ms(Some(now + (4 * 86_400 + 12 * 3_600) * 1_000)),
            ],
            note: None,
            fetched_at_ms: now,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };
        let claude_snap_a = AllowanceSnapshot {
            provider: "claude-code".to_owned(),
            auth_scope: "agent-signin:acct-a".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("max".to_owned()),
            windows: vec![
                AllowanceWindow::from_remaining_percent("5h", 64.0, None, false),
                AllowanceWindow::from_remaining_percent("7d", 42.0, None, false)
                    .with_resets_at_ms(Some(now + (5 * 86_400 + 9 * 3_600) * 1_000)),
            ],
            note: None,
            fetched_at_ms: now,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };
        let claude_snap_b = AllowanceSnapshot {
            provider: "claude-code".to_owned(),
            auth_scope: "agent-signin:acct-b".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("pro".to_owned()),
            windows: vec![AllowanceWindow::from_remaining_percent(
                "5h", 91.0, None, false,
            )],
            note: None,
            fetched_at_ms: now,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };

        let view = build_provider_usage(&ProviderUsageInput {
            auto_mode_active: true,
            configured_targets: vec![
                // Ember + Wonder Full share ONE Muse subscription account -> grouped!
                sub_target(
                    "Executor",
                    "muse-code",
                    "muse-ember-1.1",
                    "Ember 1.1",
                    "agent-signin:pro",
                    Some(muse_snap.clone()),
                ),
                sub_target(
                    "Arbitrator",
                    "muse-code",
                    "muse-wonder-full-1.0",
                    "Wonder Full",
                    "agent-signin:pro",
                    Some(muse_snap),
                ),
                // Opus as Executor + Advisor on same Claude account -> grouped!
                sub_target(
                    "Executor",
                    "claude-code",
                    "claude-opus-5-5",
                    "Opus 5.5",
                    "agent-signin:acct-a",
                    Some(claude_snap_a.clone()),
                ),
                sub_target(
                    "Advisor",
                    "claude-code",
                    "claude-opus-5-5",
                    "Opus 5.5",
                    "agent-signin:acct-a",
                    Some(claude_snap_a),
                ),
                // Different authenticated Claude account -> kept strictly separate!
                sub_target(
                    "Fallback Advisor",
                    "claude-code",
                    "claude-sonnet-5-5",
                    "Sonnet 5.5",
                    "agent-signin:acct-b",
                    Some(claude_snap_b),
                ),
            ],
            now_ms: now,
            ..ProviderUsageInput::default()
        });

        assert_eq!(view.subscriptions.len(), 3);
        assert_eq!(view.subscriptions[0].provider_name, "Muse Code");
        assert_eq!(
            view.subscriptions[0].shared_models,
            vec!["Ember 1.1", "Wonder Full"]
        );
        assert!(view.subscriptions[0].account_tag.is_none());

        assert_eq!(view.subscriptions[1].provider_name, "Claude Code");
        assert_eq!(view.subscriptions[1].shared_models, vec!["Opus 5.5"]);
        assert_eq!(
            view.subscriptions[1].shared_roles,
            vec!["Executor", "Advisor"]
        );
        assert!(view.subscriptions[1].account_tag.is_some());

        assert_eq!(view.subscriptions[2].provider_name, "Claude Code");
        assert_eq!(view.subscriptions[2].shared_models, vec!["Sonnet 5.5"]);
        assert!(view.subscriptions[2].account_tag.is_some());
        assert_ne!(
            view.subscriptions[1].account_tag,
            view.subscriptions[2].account_tag
        );
    }

    #[test]
    fn separates_temporary_rate_limit_from_exhausted_allowance_and_missing_quota() {
        let now = now_epoch_ms();
        let temp_429 = AllowanceSnapshot {
            provider: "claude-code".to_owned(),
            auth_scope: "agent-signin".to_owned(),
            kind: AllowanceKind::RateLimits,
            plan_label: None,
            windows: vec![AllowanceWindow {
                label: "rate".to_owned(),
                pool: None,
                used_percent: None,
                remaining_percent: None,
                resets_at: Some("in 2m".to_owned()),
                resets_at_ms: Some(now + 120_000),
                rate_limited: true,
            }],
            note: Some("rate limited".to_owned()),
            fetched_at_ms: now,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };
        let exhausted = AllowanceSnapshot {
            provider: "muse-code".to_owned(),
            auth_scope: "agent-signin".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("pro".to_owned()),
            windows: vec![
                AllowanceWindow::from_remaining_percent("weekly", 0.0, None, true)
                    .with_resets_at_ms(Some(now + 3_600_000)),
            ],
            note: Some("usage limit reached".to_owned()),
            fetched_at_ms: now,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };
        let unavailable = AllowanceSnapshot::unavailable("copilot", "unavailable");

        let view = build_provider_usage(&ProviderUsageInput {
            auto_mode_active: true,
            configured_targets: vec![
                sub_target(
                    "Executor",
                    "claude-code",
                    "opus",
                    "Opus",
                    "agent-signin",
                    Some(temp_429),
                ),
                sub_target(
                    "Arbitrator",
                    "muse-code",
                    "ember",
                    "Ember",
                    "agent-signin",
                    Some(exhausted),
                ),
                sub_target(
                    "Advisor",
                    "copilot",
                    "default",
                    "Copilot",
                    "agent-signin",
                    Some(unavailable),
                ),
            ],
            now_ms: now,
            ..ProviderUsageInput::default()
        });

        assert_eq!(view.subscriptions[0].status, QuotaStatus::RateLimited);
        assert_eq!(view.subscriptions[0].windows[0].remaining_percent, None);
        assert_eq!(view.subscriptions[1].status, QuotaStatus::Exhausted);
        assert_eq!(
            view.subscriptions[1].windows[0].remaining_percent,
            Some(0.0)
        );
        assert_eq!(view.subscriptions[2].freshness, QuotaFreshness::Unavailable);
        assert_eq!(view.subscriptions[2].status, QuotaStatus::Unavailable);
        assert_eq!(
            view.subscriptions[2].status_note.as_deref(),
            Some("Allowance unavailable")
        );
    }

    #[test]
    fn aggregates_openrouter_models_across_roles_and_calculates_task_budget() {
        let now = now_epoch_ms();
        let mut persisted = BudgetSnapshot::default();
        // Neon used as Executor ($5.00), Advisor ($2.00), and Arbitrator ($1.42) -> $8.42 total, no double count!
        persisted.executor.metered_cost_usd = 5.00;
        persisted.advisor.metered_cost_usd = 2.00;
        persisted.arbitrator.metered_cost_usd = 1.42;
        persisted.summarizer.metered_cost_usd = 0.0390;
        persisted.decision_engine.metered_cost_usd = 0.0006;
        persisted.record_model_usage(
            "openrouter",
            "google/gemini-neon",
            "Executor",
            4,
            1000,
            500,
            5.00,
            0,
        );
        persisted.record_model_usage(
            "openrouter",
            "google/gemini-neon",
            "Advisor",
            2,
            500,
            200,
            2.00,
            0,
        );
        persisted.record_model_usage(
            "openrouter",
            "google/gemini-neon",
            "Arbitrator",
            1,
            300,
            100,
            1.42,
            0,
        );
        persisted.record_model_usage(
            "openrouter",
            "anthropic/claude-haiku-5-5",
            "Summarizer",
            3,
            800,
            200,
            0.0390,
            0,
        );
        persisted.record_model_usage(
            "openrouter",
            "typesafe/jev-1.14",
            "Decision engine",
            6,
            600,
            0,
            0.0006,
            0,
        );

        let view = build_provider_usage(&ProviderUsageInput {
            auto_mode_active: true,
            configured_targets: vec![
                api_target(
                    "Advisor",
                    "openrouter",
                    "google/gemini-neon",
                    "Gemini Neon",
                    "api-key:or",
                ),
                api_target(
                    "Summarizer",
                    "openrouter",
                    "anthropic/claude-haiku-5-5",
                    "Haiku 5.5",
                    "api-key:or",
                ),
                api_target(
                    "Decision engine",
                    "openrouter",
                    "typesafe/jev-1.14",
                    "Jev 1.14",
                    "api-key:or",
                ),
            ],
            persisted_budgets: persisted,
            pending_task_deltas: Vec::new(),
            current_session_deltas: vec![MeteredModelDelta {
                provider: "openrouter".to_owned(),
                model: "google/gemini-neon".to_owned(),
                role: "Advisor".to_owned(),
                cost_usd: 1.25,
                unknown_cost_calls: 0,
            }],
            configured_task_budget_usd: Some(100.0),
            now_ms: now,
        });

        assert_eq!(view.metered.len(), 1);
        let or = &view.metered[0];
        assert_eq!(or.provider_name, "OpenRouter");
        assert_eq!(or.models.len(), 3);
        assert!((or.models[0].task_cost_usd - 8.42).abs() < 1e-6);
        assert!((or.models[0].session_cost_usd - 1.25).abs() < 1e-6);
        assert!((or.models[1].task_cost_usd - 0.0390).abs() < 1e-6);
        assert!((or.models[2].task_cost_usd - 0.0006).abs() < 1e-6);
        assert!((view.task_budget.known_task_spent_usd - 8.4596).abs() < 1e-6);
        assert!((view.task_budget.remaining_usd.unwrap() - 91.5404).abs() < 1e-6);
        assert!(!view.task_budget.exhausted);
        assert!(!view.task_budget.has_unknown_costs);
    }

    #[test]
    fn separate_model_specific_quota_pools_stay_distinct() {
        let now = now_epoch_ms();
        let snap = AllowanceSnapshot {
            provider: "claude-code".to_owned(),
            auth_scope: "agent-signin:max".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("max".to_owned()),
            windows: vec![
                AllowanceWindow::from_remaining_percent("5h", 64.0, None, false)
                    .with_resets_at_ms(Some(now + 2 * 3_600 * 1_000)),
                AllowanceWindow::from_remaining_percent("7d", 42.0, None, false)
                    .with_resets_at_ms(Some(now + 5 * 86_400 * 1_000)),
                AllowanceWindow::from_remaining_percent("7d", 25.0, None, false)
                    .with_pool(Some("Opus".to_owned()))
                    .with_resets_at_ms(Some(now + 5 * 86_400 * 1_000)),
                AllowanceWindow::from_remaining_percent("7d", 81.0, None, false)
                    .with_pool(Some("Sonnet".to_owned()))
                    .with_resets_at_ms(Some(now + 5 * 86_400 * 1_000)),
            ],
            note: None,
            fetched_at_ms: now,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };
        let view = build_provider_usage(&ProviderUsageInput {
            auto_mode_active: true,
            configured_targets: vec![sub_target(
                "Executor",
                "claude-code",
                "claude-opus-5-5",
                "Opus 5.5",
                "agent-signin:max",
                Some(snap),
            )],
            now_ms: now,
            ..ProviderUsageInput::default()
        });
        assert_eq!(view.subscriptions.len(), 1);
        let labels: Vec<&str> = view.subscriptions[0]
            .windows
            .iter()
            .map(|w| w.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec!["5-hour", "Weekly", "Weekly (Opus)", "Weekly (Sonnet)"]
        );
        assert_eq!(
            view.subscriptions[0].windows[2].pool.as_deref(),
            Some("Opus")
        );
        assert_eq!(
            view.subscriptions[0].windows[3].pool.as_deref(),
            Some("Sonnet")
        );
    }

    #[test]
    fn multiple_metered_providers_unknown_costs_and_exhausted_budget() {
        let now = now_epoch_ms();
        let mut persisted = BudgetSnapshot::default();
        persisted.record_model_usage(
            "openrouter",
            "google/gemini-neon",
            "Executor",
            10,
            10_000,
            5_000,
            62.50,
            0,
        );
        persisted.record_model_usage(
            "anthropic",
            "claude-sonnet-4-6",
            "Advisor",
            4,
            8_000,
            2_000,
            38.00,
            0,
        );
        persisted.record_model_usage(
            "openai",
            "custom-unpriced-model",
            "Arbitrator",
            1,
            2_000,
            500,
            0.0,
            1,
        );

        let view = build_provider_usage(&ProviderUsageInput {
            auto_mode_active: true,
            configured_targets: vec![
                api_target(
                    "Executor",
                    "openrouter",
                    "google/gemini-neon",
                    "Gemini Neon",
                    "api:or",
                ),
                api_target(
                    "Advisor",
                    "anthropic",
                    "claude-sonnet-4-6",
                    "Sonnet 4.6",
                    "api:ant",
                ),
                api_target(
                    "Arbitrator",
                    "openai",
                    "custom-unpriced-model",
                    "Custom",
                    "api:oai",
                ),
            ],
            persisted_budgets: persisted,
            configured_task_budget_usd: Some(100.0),
            now_ms: now,
            ..ProviderUsageInput::default()
        });

        assert_eq!(view.metered.len(), 3);
        assert_eq!(view.metered[0].provider_name, "OpenRouter");
        assert_eq!(view.metered[1].provider_name, "Anthropic");
        assert_eq!(view.metered[2].provider_name, "OpenAI");
        assert!(view.metered[2].has_unknown_cost);
        assert!(view.task_budget.has_unknown_costs);
        assert!((view.task_budget.known_task_spent_usd - 100.50).abs() < 1e-6);
        assert!((view.task_budget.remaining_usd.unwrap() - 0.0).abs() < 1e-6);
        assert!(view.task_budget.exhausted);

        // Unconfigured task budget must NEVER fabricate a $100 limit.
        let unconfigured = build_provider_usage(&ProviderUsageInput {
            auto_mode_active: false,
            current_session_deltas: vec![MeteredModelDelta {
                provider: "openrouter".to_owned(),
                model: "google/gemini-neon".to_owned(),
                role: "Executor".to_owned(),
                cost_usd: 1.50,
                unknown_cost_calls: 0,
            }],
            configured_task_budget_usd: None,
            now_ms: now,
            ..ProviderUsageInput::default()
        });
        assert!(unconfigured.task_budget.configured_limit_usd.is_none());
        assert!(unconfigured.task_budget.remaining_usd.is_none());
        assert!(!unconfigured.task_budget.exhausted);
        assert!((unconfigured.task_budget.known_task_spent_usd - 1.50).abs() < 1e-6);
    }

    #[test]
    fn stale_quota_and_live_reset_countdowns_update_from_timestamps() {
        let t0 = 1_800_000_000_000i64;
        let reset_at = t0 + (4 * 86_400 + 12 * 3_600) * 1_000;
        let snap = AllowanceSnapshot {
            provider: "muse-code".to_owned(),
            auth_scope: "agent-signin:pro".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("pro".to_owned()),
            windows: vec![
                AllowanceWindow::from_remaining_percent("weekly", 78.0, None, false)
                    .with_resets_at_ms(Some(reset_at)),
            ],
            note: None,
            fetched_at_ms: t0,
            stale_after_ms: 5 * 60 * 1_000,
        };
        let mk = |now_ms: i64| {
            build_provider_usage(&ProviderUsageInput {
                auto_mode_active: true,
                configured_targets: vec![sub_target(
                    "Executor",
                    "muse-code",
                    "muse-ember-1.1",
                    "Ember 1.1",
                    "agent-signin:pro",
                    Some(snap.clone()),
                )],
                now_ms,
                ..ProviderUsageInput::default()
            })
        };

        // Current at t0 (< 5s).
        let v_cur = mk(t0 + 1_000);
        assert_eq!(v_cur.subscriptions[0].freshness, QuotaFreshness::Current);
        assert_eq!(
            v_cur.subscriptions[0].windows[0].reset_in.as_deref(),
            Some("in 4d 11h")
        );

        // Cached at t0 + 2m.
        let v_cached = mk(t0 + 120_000);
        assert_eq!(v_cached.subscriptions[0].freshness, QuotaFreshness::Cached);
        assert!(
            v_cached.subscriptions[0]
                .freshness_note
                .as_deref()
                .is_some_and(|n| n.contains("cached 2m"))
        );

        // Stale after 5m TTL (t0 + 12m), countdown continues ticking locally.
        let v_stale = mk(t0 + 12 * 60 * 1_000);
        assert_eq!(v_stale.subscriptions[0].freshness, QuotaFreshness::Stale);
        assert!(
            v_stale.subscriptions[0]
                .freshness_note
                .as_deref()
                .is_some_and(|n| n.contains("stale 12m"))
        );

        // Elapsed reset timestamp marks reset_passed and never shows stale data as current.
        let v_elapsed = mk(reset_at + 60_000);
        assert!(v_elapsed.subscriptions[0].windows[0].reset_passed);
        assert_eq!(v_elapsed.subscriptions[0].freshness, QuotaFreshness::Stale);
    }

    #[test]
    fn legacy_pre_234_budgets_and_openrouter_key_balance_stay_distinct() {
        let now = now_epoch_ms();
        // Pre-2.3.4 state file had role totals but empty `by_model`.
        let mut legacy = BudgetSnapshot::default();
        legacy.executor.metered_cost_usd = 7.25;
        legacy.advisor.metered_cost_usd = 5.25;
        assert!(legacy.by_model.is_empty());

        let mut or_target = api_target(
            "Advisor",
            "openrouter",
            "google/gemini-neon",
            "Gemini Neon",
            "api:or",
        );
        or_target.openrouter_balance = Some(OpenRouterKeyBalance {
            auth_scope: "api:or".to_owned(),
            label: Some("prod".to_owned()),
            limit_usd: Some(500.0),
            remaining_usd: Some(420.0),
            usage_usd: Some(80.0),
            limit_reset: Some("monthly".to_owned()),
            is_free_tier: false,
            fetched_at_ms: now,
            stale_after_ms: 15 * 60 * 1_000,
        });

        let view = build_provider_usage(&ProviderUsageInput {
            auto_mode_active: true,
            configured_targets: vec![or_target],
            persisted_budgets: legacy,
            configured_task_budget_usd: Some(100.0),
            now_ms: now,
            ..ProviderUsageInput::default()
        });

        // Legacy $12.50 is preserved as unattributed task spend -> $87.50 remaining of $100 task budget.
        assert!((view.metered[0].unattributed_task_usd - 12.50).abs() < 1e-6);
        assert!((view.task_budget.known_task_spent_usd - 12.50).abs() < 1e-6);
        assert!((view.task_budget.remaining_usd.unwrap() - 87.50).abs() < 1e-6);
        // Official OpenRouter key balance ($420 / $500) is kept strictly distinct from GoshCoder $100 task budget.
        let bal = view.metered[0]
            .account_balance
            .as_ref()
            .expect("openrouter key balance attached");
        assert!((bal.remaining_usd.unwrap() - 420.0).abs() < 1e-6);
        assert!((bal.limit_usd.unwrap() - 500.0).abs() < 1e-6);
        assert_ne!(
            bal.remaining_usd.unwrap(),
            view.task_budget.remaining_usd.unwrap()
        );
    }
}
