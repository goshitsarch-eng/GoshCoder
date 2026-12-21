//! Classification of provider failures.
//!
//! The 3.0 engine needs one answer from a failure: retry it, replace the role
//! with its authorized fallback, or report an infrastructure blocker. This
//! module turns HTTP status, coding-agent failure kinds and error text into
//! that answer deterministically, without consulting any model.

use std::{
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::agents::{self, FailureKind};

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

    /// Whether retrying the same target is pointless.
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderFailureReport {
    pub provider_id: String,
    pub model_id: String,
    pub class: ProviderFailureClass,
    pub retry_after_ms: Option<u64>,
    pub reset_at_ms: Option<i64>,
    pub detail: String,
}

/// Classifies one failure from everything the transport reported.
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
    let report = |class: ProviderFailureClass, retry: Option<u64>, reset: Option<i64>| {
        ProviderFailureReport {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            class,
            retry_after_ms: retry,
            reset_at_ms: reset,
            detail: truncate_detail(error_text),
        }
    };
    let any = |patterns: &[&str]| patterns.iter().any(|p| lower.contains(p));

    // 1. Authentication and authorization.
    if agent_failure == Some(FailureKind::SignedOut)
        || http_status == Some(401)
        || any(&[
            "token expired",
            "session expired",
            "oauth session expired",
            "not logged in",
            "please run /login",
            "authentication_failed",
            "invalid_api_key",
            "expired authentication",
        ])
    {
        return report(ProviderFailureClass::ExpiredAuthentication, None, None);
    }
    if http_status == Some(403)
        || any(&[
            "revoked",
            "account suspended",
            "permission denied",
            "access_denied",
            "forbidden",
            "organization disabled",
        ])
    {
        return report(ProviderFailureClass::RevokedAuthorization, None, None);
    }
    // 2. Unsupported or retired model.
    if http_status == Some(404)
        || any(&[
            "model_not_found",
            "model not found",
            "does not exist",
            "unsupported model",
            "model has been retired",
            "not a valid model id",
        ])
    {
        return report(ProviderFailureClass::UnsupportedModel, None, None);
    }
    // 3. Metered budget exhaustion (402 unless an OpenRouter in-flight budget blip).
    if (http_status == Some(402) && !lower.contains("openrouter_in_flight_budget"))
        || any(&[
            "insufficient credits",
            "insufficient_quota",
            "credit balance is too low",
            "out of budget",
            "available balance",
            "billing limit",
            "spend limit exceeded",
            "local budget exhausted",
        ])
    {
        let class = if is_agent {
            ProviderFailureClass::ConfirmedSubscriptionExhaustion
        } else {
            ProviderFailureClass::MeteredApiBudgetExhaustion
        };
        return report(class, None, known_reset_at_ms);
    }
    // 4. A model-specific pool is spent while others may not be.
    if any(&[
        "seven_day_opus",
        "seven_day_sonnet",
        "model quota",
        "model limit reached",
        "opus limit",
        "sonnet limit",
        "per-model limit",
    ]) {
        return report(
            ProviderFailureClass::ProviderModelLimit,
            retry_after_ms,
            known_reset_at_ms,
        );
    }
    // 5. Confirmed subscription exhaustion.
    let explicit = any(&[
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
    ]);
    let zero_remaining = allowance_remaining_pct.is_some_and(|pct| pct <= 0.5);
    if explicit
        || zero_remaining
        || (agent_failure == Some(FailureKind::Quota)
            && !lower.contains("429")
            && !lower.contains("too many requests"))
    {
        return report(
            ProviderFailureClass::ConfirmedSubscriptionExhaustion,
            retry_after_ms,
            known_reset_at_ms,
        );
    }
    // 6. Temporary rate limiting.
    if http_status == Some(429)
        || lower.contains("openrouter_in_flight_budget")
        || any(&[
            "too many requests",
            "rate limit",
            "rate_limit",
            "ratelimitexceeded",
            "requests per minute",
            "tokens per minute",
            "retry-after",
            "throttl",
        ])
    {
        let reset = known_reset_at_ms.or_else(|| {
            retry_after_ms.map(|ms| now_epoch_ms().saturating_add(ms.min(i64::MAX as u64) as i64))
        });
        return report(
            ProviderFailureClass::TemporaryRateLimit,
            retry_after_ms,
            reset,
        );
    }
    // 7. Provider outage.
    if http_status.is_some_and(|s| s >= 500)
        || any(&[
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
        ])
    {
        return report(
            ProviderFailureClass::ProviderServiceOutage,
            retry_after_ms,
            known_reset_at_ms,
        );
    }
    // 8. Network.
    if any(&[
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
    ]) {
        return report(ProviderFailureClass::NetworkFailure, retry_after_ms, None);
    }
    report(
        ProviderFailureClass::UnknownAvailability,
        retry_after_ms,
        known_reset_at_ms,
    )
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
    use super::*;

    fn class(status: Option<u16>, text: &str) -> ProviderFailureClass {
        classify_provider_failure("openrouter", "x", status, None, text, None, None, None).class
    }

    #[test]
    fn classes_follow_status_and_text() {
        assert_eq!(
            class(Some(401), "x"),
            ProviderFailureClass::ExpiredAuthentication
        );
        assert_eq!(
            class(Some(403), "x"),
            ProviderFailureClass::RevokedAuthorization
        );
        assert_eq!(
            class(Some(404), "x"),
            ProviderFailureClass::UnsupportedModel
        );
        assert_eq!(
            class(Some(402), "x"),
            ProviderFailureClass::MeteredApiBudgetExhaustion
        );
        assert_eq!(
            class(Some(429), "Too Many Requests"),
            ProviderFailureClass::TemporaryRateLimit
        );
        assert_eq!(
            class(Some(503), "x"),
            ProviderFailureClass::ProviderServiceOutage
        );
        assert_eq!(
            class(None, "connection reset by peer"),
            ProviderFailureClass::NetworkFailure
        );
        assert_eq!(
            class(None, "weekly usage limit reached"),
            ProviderFailureClass::ConfirmedSubscriptionExhaustion
        );
        assert_eq!(
            class(None, "something odd"),
            ProviderFailureClass::UnknownAvailability
        );
    }

    #[test]
    fn agent_quota_and_sign_out_are_recognized() {
        let quota = classify_provider_failure(
            "claude-code",
            "default",
            None,
            Some(FailureKind::Quota),
            "usage limit",
            None,
            None,
            None,
        );
        assert_eq!(
            quota.class,
            ProviderFailureClass::ConfirmedSubscriptionExhaustion
        );
        let out = classify_provider_failure(
            "claude-code",
            "default",
            None,
            Some(FailureKind::SignedOut),
            "x",
            None,
            None,
            None,
        );
        assert_eq!(out.class, ProviderFailureClass::ExpiredAuthentication);
        let budget = classify_provider_failure(
            "claude-code",
            "default",
            Some(402),
            None,
            "x",
            None,
            None,
            None,
        );
        assert_eq!(
            budget.class,
            ProviderFailureClass::ConfirmedSubscriptionExhaustion,
            "an agent has no metered budget"
        );
    }

    #[test]
    fn rate_limit_carries_retry_hint() {
        let report = classify_provider_failure(
            "openai",
            "m",
            Some(429),
            None,
            "rate limit",
            Some(5_000),
            None,
            None,
        );
        assert_eq!(report.retry_after_ms, Some(5_000));
        assert!(report.reset_at_ms.is_some());
        assert!(!report.class.warrants_immediate_failover());
        assert!(ProviderFailureClass::ExpiredAuthentication.warrants_immediate_failover());
    }
}
