//! Structured decision engine abstraction and TypeSafe Jev API client.
//!
//! Unlike generative text-completion providers in [`crate::providers`], TypeSafe
//! Jev is a System One structured decision model: callers submit an arbitrary
//! structured `state` together with a batch of typed questions (`choice`,
//! `score`, `noul`) evaluated independently and in parallel, and receive typed
//! decisions, probability distributions, and calibrated confidence metrics.
//!
//! Supported official endpoints:
//! - **TypeSafe direct**: `POST https://api.typesafe.ai/v1/systemone`
//!   (and `GET https://api.typesafe.ai/v1/models`), authenticated with
//!   `Authorization: Bearer <TYPESAFE_API_KEY>`.
//! - **OpenRouter Decisions API**: `POST https://openrouter.ai/api/alpha/decisions`
//!   (and OpenRouter's TypeSafe-compatible `POST https://openrouter.ai/api/v1/systemone`),
//!   authenticated with `Authorization: Bearer <OPENROUTER_API_KEY>`.
//!
//! This module deliberately rejects `typesafe/jev-router` / `jev-router`: Jev
//! Router is a chat-completion model router, whereas GoshCoder must retain full
//! deterministic control of engineering profiles, coding-agent bridges,
//! subscriptions, and permissions.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    io::Read,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use reqwest::{
    blocking::Client,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue},
    redirect::Policy as RedirectPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    advisor::Redactor,
    agent::CancellationToken,
    catalog::{AuthMechanism, Catalog},
    oauth,
};

/// Default TypeSafe System One endpoint.
pub const TYPESAFE_DEFAULT_ENDPOINT: &str = "https://api.typesafe.ai/v1/systemone";
/// Default TypeSafe models listing endpoint.
pub const TYPESAFE_DEFAULT_MODELS_URL: &str = "https://api.typesafe.ai/v1/models";
/// Default OpenRouter Decisions API endpoint.
pub const OPENROUTER_DECISIONS_ENDPOINT: &str = "https://openrouter.ai/api/alpha/decisions";
/// OpenRouter System One compatibility endpoint.
pub const OPENROUTER_SYSTEMONE_ENDPOINT: &str = "https://openrouter.ai/api/v1/systemone";

/// Default model alias for TypeSafe direct (`jev-latest` -> `jev-1.14.0`).
pub const TYPESAFE_DEFAULT_MODEL: &str = "jev-latest";
/// Default model alias for OpenRouter (`~typesafe/jev-latest` -> `typesafe/jev-1.14`).
pub const OPENROUTER_DEFAULT_MODEL: &str = "~typesafe/jev-latest";

/// Documented Jev input token pricing ($0.042 / 1M input tokens; output tokens are free).
pub const JEV_INPUT_PRICE_PER_MILLION_USD: f64 = 0.042;

/// TypeSafe hard request body limit (32 MiB).
pub const MAX_API_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Default client-side request size limit (28 KiB keeps requests in fast default context).
pub const DEFAULT_MAX_INPUT_BYTES: usize = 28 * 1024;
/// Maximum JSON nesting depth accepted by TypeSafe and OpenRouter Decisions API.
pub const MAX_JSON_NESTING_DEPTH: usize = 64;
/// Maximum options accepted by a TypeSafe `Choice` question.
pub const MAX_CHOICE_OPTIONS: usize = 255;
/// Maximum levels accepted by a TypeSafe `Score` question.
pub const MAX_SCORE_LEVELS: usize = 10;
/// Maximum response body bytes read from a decision endpoint (4 MiB).
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum error body bytes retained for diagnostics.
pub const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
/// Upper bound on cached decision evaluations to keep memory bounded.
pub const MAX_DECISION_CACHE_ENTRIES: usize = 64;
/// Upper bound on retries per decision request.
pub const MAX_DECISION_RETRIES: u32 = 5;
/// Maximum backoff delay between retries.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(15);
/// Cancellation poll interval while waiting on blocking HTTP.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Supported structured decision providers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DecisionProvider {
    /// Direct TypeSafe API (`https://api.typesafe.ai/v1/systemone`).
    #[default]
    #[serde(rename = "typesafe", alias = "type-safe", alias = "typesafe-ai")]
    TypeSafe,
    /// OpenRouter Decisions / System One API (`https://openrouter.ai/api/alpha/decisions`).
    #[serde(rename = "openrouter", alias = "open-router")]
    OpenRouter,
}

impl DecisionProvider {
    pub const ALL: [Self; 2] = [Self::TypeSafe, Self::OpenRouter];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TypeSafe => "typesafe",
            Self::OpenRouter => "openrouter",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::TypeSafe => "TypeSafe",
            Self::OpenRouter => "OpenRouter",
        }
    }

    pub const fn catalog_provider_id(self) -> &'static str {
        self.as_str()
    }

    pub const fn default_model(self) -> &'static str {
        match self {
            Self::TypeSafe => TYPESAFE_DEFAULT_MODEL,
            Self::OpenRouter => OPENROUTER_DEFAULT_MODEL,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "typesafe" | "type-safe" | "typesafe-ai" => Some(Self::TypeSafe),
            "openrouter" | "open-router" => Some(Self::OpenRouter),
            _ => None,
        }
    }
}

/// Which documented OpenRouter HTTP surface to invoke for Jev.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpenRouterSurface {
    /// `POST /api/alpha/decisions` (OpenRouter's primary Decisions API).
    #[default]
    Decisions,
    /// `POST /api/v1/systemone` (OpenRouter's TypeSafe SDK compatibility endpoint).
    #[serde(alias = "systemone")]
    SystemOne,
}

impl OpenRouterSurface {
    pub const ALL: [Self; 2] = [Self::Decisions, Self::SystemOne];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Decisions => "decisions",
            Self::SystemOne => "system-one",
        }
    }

    pub const fn endpoint(self) -> &'static str {
        match self {
            Self::Decisions => OPENROUTER_DECISIONS_ENDPOINT,
            Self::SystemOne => OPENROUTER_SYSTEMONE_ENDPOINT,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "decisions" | "alpha" | "alpha-decisions" => Some(Self::Decisions),
            "system-one" | "systemone" | "v1-systemone" => Some(Self::SystemOne),
            _ => None,
        }
    }
}

/// Returns whether a model string refers to Jev Router (a generative model router)
/// rather than the Jev structured decision model.
pub fn is_jev_router_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower == "jev-router"
        || lower == "typesafe/jev-router"
        || lower == "~typesafe/jev-router"
        || lower.ends_with("/jev-router")
        || lower.contains("jev-router:")
}

/// Normalizes a Jev model identifier for the target provider/surface without
/// inventing arbitrary non-Jev models.
pub fn normalize_model_id(
    provider: DecisionProvider,
    surface: OpenRouterSurface,
    model: &str,
) -> Result<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return Ok(provider.default_model().to_owned());
    }
    if is_jev_router_model(trimmed) {
        return Err(DecisionError::UnsupportedModel(
            "typesafe/jev-router is a chat-completion router, not the Jev structured decision model; use jev-latest, jev-1.14.0, ~typesafe/jev-latest, or typesafe/jev-1.14".to_owned(),
        ));
    }
    match provider {
        DecisionProvider::TypeSafe => {
            // Strip OpenRouter namespace if the user switched providers cleanly.
            let bare = trimmed
                .strip_prefix("~typesafe/")
                .or_else(|| trimmed.strip_prefix("typesafe/"))
                .unwrap_or(trimmed);
            Ok(bare.to_owned())
        }
        DecisionProvider::OpenRouter => match surface {
            OpenRouterSurface::Decisions => {
                if trimmed.contains('/') {
                    Ok(trimmed.to_owned())
                } else {
                    match trimmed {
                        "jev-latest" => Ok("~typesafe/jev-latest".to_owned()),
                        "jev-1.14.0" | "jev-1.14" => Ok("typesafe/jev-1.14".to_owned()),
                        "jev-1.13.0" | "jev-1.13" => Ok("typesafe/jev-1.13".to_owned()),
                        other => Ok(format!("typesafe/{other}")),
                    }
                }
            }
            OpenRouterSurface::SystemOne => {
                // OpenRouter's /api/v1/systemone accepts both bare and prefixed IDs,
                // mapping jev-latest -> ~typesafe/jev-latest server-side.
                Ok(trimmed.to_owned())
            }
        },
    }
}

/// Resolves the full POST endpoint URL for a provider and optional user override.
pub fn resolve_endpoint(
    provider: DecisionProvider,
    surface: OpenRouterSurface,
    override_endpoint: Option<&str>,
) -> Result<String> {
    let raw = override_endpoint
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(custom) = raw else {
        return Ok(match provider {
            DecisionProvider::TypeSafe => TYPESAFE_DEFAULT_ENDPOINT.to_owned(),
            DecisionProvider::OpenRouter => surface.endpoint().to_owned(),
        });
    };
    let parsed = Url::parse(custom)
        .map_err(|error| DecisionError::Configuration(format!("invalid endpoint URL: {error}")))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(DecisionError::Configuration(format!(
            "unsupported endpoint URL scheme {:?}",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(DecisionError::Configuration(
            "endpoint URL must include a host".to_owned(),
        ));
    }
    let trimmed = custom.trim_end_matches('/');
    let path = parsed.path().trim_end_matches('/');
    if path.ends_with("/systemone") || path.ends_with("/decisions") {
        return Ok(trimmed.to_owned());
    }
    let suffix = match provider {
        DecisionProvider::TypeSafe => {
            if path.ends_with("/v1") {
                "/systemone"
            } else {
                "/v1/systemone"
            }
        }
        DecisionProvider::OpenRouter => match surface {
            OpenRouterSurface::Decisions => {
                if path.ends_with("/api") {
                    "/alpha/decisions"
                } else {
                    "/api/alpha/decisions"
                }
            }
            OpenRouterSurface::SystemOne => {
                if path.ends_with("/api/v1") {
                    "/systemone"
                } else if path.ends_with("/api") {
                    "/v1/systemone"
                } else {
                    "/api/v1/systemone"
                }
            }
        },
    };
    Ok(format!("{trimmed}{suffix}"))
}

/// Resolves the TypeSafe `GET /v1/models` URL from an optional custom endpoint.
pub fn resolve_models_url(override_endpoint: Option<&str>) -> Result<String> {
    let Some(custom) = override_endpoint
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(TYPESAFE_DEFAULT_MODELS_URL.to_owned());
    };
    let parsed = Url::parse(custom)
        .map_err(|error| DecisionError::Configuration(format!("invalid endpoint URL: {error}")))?;
    if !matches!(parsed.scheme(), "https" | "http") || parsed.host_str().is_none() {
        return Err(DecisionError::Configuration(
            "endpoint URL must be http or https with a host".to_owned(),
        ));
    }
    let trimmed = custom.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/v1/systemone") {
        return Ok(format!("{prefix}/v1/models"));
    }
    if let Some(prefix) = trimmed.strip_suffix("/systemone") {
        return Ok(format!("{prefix}/models"));
    }
    if trimmed.ends_with("/v1") {
        return Ok(format!("{trimmed}/models"));
    }
    Ok(format!("{trimmed}/v1/models"))
}

// ---------------------------------------------------------------------------
// Question & Answer Primitives

/// Optional clarification criteria for a `Noul` (yes/no) question.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NoulCriteria {
    #[serde(rename = "true")]
    pub when_true: Value,
    #[serde(rename = "false")]
    pub when_false: Value,
}

impl NoulCriteria {
    pub fn text(when_true: impl Into<String>, when_false: impl Into<String>) -> Self {
        Self {
            when_true: Value::String(when_true.into()),
            when_false: Value::String(when_false.into()),
        }
    }
}

/// One typed structured question sent to Jev.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Question {
    /// Select one option from a closed map of option keys to descriptions.
    Choice {
        instructions: Value,
        criteria: BTreeMap<String, Value>,
    },
    /// Rate content on an ordered scale of 2..=10 level descriptions.
    Score {
        instructions: Value,
        criteria: Vec<Value>,
    },
    /// Evaluate a yes/no proposition, returning probability in `[0.0, 1.0]`.
    Noul {
        instructions: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
    },
}

impl Question {
    pub fn choice(
        instructions: impl Into<String>,
        options: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let criteria = options
            .into_iter()
            .map(|(key, desc)| (key, Value::String(desc)))
            .collect();
        Self::Choice {
            instructions: Value::String(instructions.into()),
            criteria,
        }
    }

    pub fn score(
        instructions: impl Into<String>,
        levels: impl IntoIterator<Item = String>,
    ) -> Self {
        let criteria = levels.into_iter().map(Value::String).collect();
        Self::Score {
            instructions: Value::String(instructions.into()),
            criteria,
        }
    }

    pub fn noul(instructions: impl Into<String>, criteria: Option<NoulCriteria>) -> Self {
        Self::Noul {
            instructions: Value::String(instructions.into()),
            criteria,
        }
    }

    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Choice { .. } => "choice",
            Self::Score { .. } => "score",
            Self::Noul { .. } => "noul",
        }
    }
}

/// A structured decision batch request sent to a decision backend.
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionRequest {
    /// Model override (if empty, backend uses its configured model).
    pub model: String,
    /// Structured state evaluated by all questions in parallel.
    pub state: Value,
    /// Map of question IDs to typed questions (evaluated independently in one call).
    pub questions: BTreeMap<String, Question>,
    /// Optional session grouping identifier for OpenRouter observability.
    pub session_id: Option<String>,
    /// Optional cache key discriminator (e.g. rubric revision / workspace epoch).
    pub state_version: String,
}

impl DecisionRequest {
    pub fn new(state: Value, questions: BTreeMap<String, Question>) -> Self {
        Self {
            model: String::new(),
            state,
            questions,
            session_id: None,
            state_version: String::new(),
        }
    }
}

/// One typed answer returned by Jev for a question key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Answer {
    Choice {
        choice: String,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
        #[serde(default)]
        confidence: Option<f64>,
    },
    Score {
        score: f64,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
        #[serde(default)]
        legend: BTreeMap<String, Value>,
        #[serde(default)]
        confidence: Option<f64>,
    },
    Noul {
        noul: f64,
        #[serde(default)]
        confidence: Option<f64>,
    },
    /// OpenRouter Decisions API refusal answer (provider declined to answer).
    Refusal,
}

impl Answer {
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Choice { .. } => "choice",
            Self::Score { .. } => "score",
            Self::Noul { .. } => "noul",
            Self::Refusal => "refusal",
        }
    }

    /// Returns calibrated confidence in `[0.0, 1.0]`, computing it with
    /// TypeSafe's documented exact formulas whenever the provider omits it
    /// (including `|2p - 1|` for `Noul`).
    pub fn effective_confidence(&self) -> f64 {
        match self {
            Self::Choice {
                probabilities,
                confidence,
                ..
            } => confidence
                .filter(|value| value.is_finite())
                .map(|value| value.clamp(0.0, 1.0))
                .unwrap_or_else(|| choice_confidence(probabilities.values().copied())),
            Self::Score {
                probabilities,
                confidence,
                ..
            } => confidence
                .filter(|value| value.is_finite())
                .map(|value| value.clamp(0.0, 1.0))
                .unwrap_or_else(|| score_confidence_from_map(probabilities)),
            Self::Noul { noul, confidence } => confidence
                .filter(|value| value.is_finite())
                .map(|value| value.clamp(0.0, 1.0))
                .unwrap_or_else(|| noul_confidence(*noul)),
            Self::Refusal => 0.0,
        }
    }

    /// For a `Choice`, returns the probability assigned to the winning choice.
    pub fn choice_top_probability(&self) -> Option<f64> {
        match self {
            Self::Choice {
                choice,
                probabilities,
                ..
            } => probabilities.get(choice).copied(),
            _ => None,
        }
    }

    /// For a `Choice`, returns the ratio `p_max / p_second` (or `f64::INFINITY`
    /// when `p_second == 0.0` and `p_max > 0.0`).
    pub fn choice_runner_up_ratio(&self) -> Option<f64> {
        let Self::Choice { probabilities, .. } = self else {
            return None;
        };
        if probabilities.len() < 2 {
            return None;
        }
        let mut sorted: Vec<f64> = probabilities.values().copied().collect();
        sorted.sort_by(|a, b| b.total_cmp(a));
        let top = sorted[0];
        let second = sorted[1];
        if second <= 0.0 {
            Some(if top > 0.0 { f64::INFINITY } else { 1.0 })
        } else {
            Some(top / second)
        }
    }

    pub fn as_choice(&self) -> Option<&str> {
        match self {
            Self::Choice { choice, .. } => Some(choice.as_str()),
            _ => None,
        }
    }

    pub fn as_score(&self) -> Option<f64> {
        match self {
            Self::Score { score, .. } => Some(*score),
            _ => None,
        }
    }

    pub fn as_noul(&self) -> Option<f64> {
        match self {
            Self::Noul { noul, .. } => Some(*noul),
            _ => None,
        }
    }

    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Refusal)
    }
}

/// TypeSafe's documented Noul confidence formula: `|2p - 1|`.
pub fn noul_confidence(probability: f64) -> f64 {
    if !probability.is_finite() {
        return 0.0;
    }
    (2.0 * probability.clamp(0.0, 1.0) - 1.0)
        .abs()
        .clamp(0.0, 1.0)
}

/// TypeSafe's documented Choice confidence formula: `(p_max - 1/n) / (1 - 1/n)`.
pub fn choice_confidence(probabilities: impl IntoIterator<Item = f64>) -> f64 {
    let values: Vec<f64> = probabilities
        .into_iter()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .collect();
    let n = values.len();
    if n < 2 {
        return 0.0;
    }
    let p_max = values.into_iter().fold(0.0_f64, f64::max).clamp(0.0, 1.0);
    let uniform = 1.0 / (n as f64);
    ((p_max - uniform) / (1.0 - uniform)).clamp(0.0, 1.0)
}

/// TypeSafe's documented Score confidence formula using `MAD_unif`.
pub fn score_confidence(probabilities: &[f64]) -> f64 {
    let n = probabilities.len();
    if n < 2 {
        return 0.0;
    }
    let mut peak_index = 0usize;
    let mut peak_value = -1.0_f64;
    for (index, &probability) in probabilities.iter().enumerate() {
        if probability.is_finite() && probability > peak_value {
            peak_value = probability;
            peak_index = index;
        }
    }
    let spread: f64 = probabilities
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_finite() && **p >= 0.0)
        .map(|(index, &p)| p * (index as f64 - peak_index as f64).abs())
        .sum();
    let mid = (n as f64 - 1.0) / 2.0;
    let mad_unif: f64 = (0..n).map(|index| (index as f64 - mid).abs()).sum::<f64>() / (n as f64);
    if mad_unif <= 0.0 {
        return 0.0;
    }
    (1.0 - spread / mad_unif).clamp(0.0, 1.0)
}

fn score_confidence_from_map(probabilities: &BTreeMap<String, f64>) -> f64 {
    let mut indexed: Vec<(usize, f64)> = probabilities
        .iter()
        .filter_map(|(key, &value)| key.parse::<usize>().ok().map(|idx| (idx, value)))
        .collect();
    if indexed.len() < 2 {
        return 0.0;
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let ordered: Vec<f64> = indexed.into_iter().map(|(_, p)| p).collect();
    score_confidence(&ordered)
}

/// Token and cost usage reported for one structured decision call.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    /// Provider-reported cost in USD (populated by OpenRouter `usage.cost`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_cost_usd: Option<f64>,
    /// Estimated cost in USD when provider does not report monetary cost
    /// (computed from documented TypeSafe input token pricing: $0.042/M input, $0 output).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

impl DecisionUsage {
    /// Returns provider-reported cost when present, otherwise estimated cost.
    pub fn effective_cost_usd(&self) -> f64 {
        self.reported_cost_usd
            .or(self.estimated_cost_usd)
            .unwrap_or(0.0)
    }
}

/// Parsed, validated response from a structured decision call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub answers: BTreeMap<String, Answer>,
    pub usage: DecisionUsage,
    pub duration_ms: u64,
    pub attempts: u32,
    pub cached: bool,
}

/// A model entry returned by `GET /v1/models` on TypeSafe direct.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DecisionModelInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub release_date: String,
}

// ---------------------------------------------------------------------------
// Errors

/// Errors emitted by the structured decision engine.
/// Credential values are never included in any error variant or Display text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecisionError {
    Configuration(String),
    UnsupportedModel(String),
    Authentication(String),
    InvalidRequest(String),
    ContextLimitExceeded(String),
    RateLimited {
        message: String,
        retry_after_ms: Option<u64>,
    },
    Overloaded(String),
    Timeout(String),
    Transport(String),
    MalformedResponse(String),
    Cancelled,
}

impl DecisionError {
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::Overloaded(_) | Self::Timeout(_) | Self::Transport(_)
        )
    }

    pub const fn code(&self) -> &'static str {
        match self {
            Self::Configuration(_) => "configuration",
            Self::UnsupportedModel(_) => "unsupported-model",
            Self::Authentication(_) => "authentication",
            Self::InvalidRequest(_) => "invalid-request",
            Self::ContextLimitExceeded(_) => "context-limit-exceeded",
            Self::RateLimited { .. } => "rate-limited",
            Self::Overloaded(_) => "overloaded",
            Self::Timeout(_) => "timeout",
            Self::Transport(_) => "transport",
            Self::MalformedResponse(_) => "malformed-response",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for DecisionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(msg) => write!(formatter, "decision engine configuration: {msg}"),
            Self::UnsupportedModel(msg) => write!(formatter, "unsupported decision model: {msg}"),
            Self::Authentication(msg) => write!(formatter, "decision engine authentication: {msg}"),
            Self::InvalidRequest(msg) => write!(formatter, "invalid decision request: {msg}"),
            Self::ContextLimitExceeded(msg) => {
                write!(formatter, "decision request exceeded context limit: {msg}")
            }
            Self::RateLimited { message, .. } => {
                write!(formatter, "decision engine rate limited: {message}")
            }
            Self::Overloaded(msg) => write!(formatter, "decision engine overloaded: {msg}"),
            Self::Timeout(msg) => write!(formatter, "decision request timed out: {msg}"),
            Self::Transport(msg) => write!(formatter, "decision transport failed: {msg}"),
            Self::MalformedResponse(msg) => {
                write!(formatter, "malformed decision response: {msg}")
            }
            Self::Cancelled => formatter.write_str("decision request cancelled"),
        }
    }
}

impl std::error::Error for DecisionError {}

pub type Result<T> = std::result::Result<T, DecisionError>;

// ---------------------------------------------------------------------------
// Backend Trait

/// Extensible backend abstraction for structured decision models.
///
/// Additional System One / structured decision providers can implement this
/// trait without altering the Auto Mode lifecycle or policy layers.
pub trait DecisionBackend: Send + Sync {
    fn evaluate(
        &self,
        request: &DecisionRequest,
        cancel: &CancellationToken,
    ) -> Result<DecisionResponse>;

    fn list_models(&self, cancel: &CancellationToken) -> Result<Vec<DecisionModelInfo>>;

    fn provider_label(&self) -> String;
}

// ---------------------------------------------------------------------------
// Request Validation & Redaction

/// Validates a question key against the strictest documented rule across
/// TypeSafe and OpenRouter Decisions API (`[A-Za-z0-9_-]{1,64}`).
pub fn is_valid_question_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Measures the maximum object/array nesting depth of a JSON value.
pub fn json_nesting_depth(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(json_nesting_depth).max().unwrap_or(0),
        Value::Object(map) => 1 + map.values().map(json_nesting_depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// Recursively redacts every string value inside a JSON tree using `redactor`.
pub fn redact_json_value(value: &Value, redactor: &Redactor) -> Value {
    match value {
        Value::String(text) => Value::String(redactor.redact(text)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_json_value(item, redactor))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, entry) in map {
                out.insert(redactor.redact(key), redact_json_value(entry, redactor));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Recursively redacts a single typed `Question`.
fn redact_question(question: &Question, redactor: &Redactor) -> Question {
    match question {
        Question::Choice {
            instructions,
            criteria,
        } => Question::Choice {
            instructions: redact_json_value(instructions, redactor),
            criteria: criteria
                .iter()
                .map(|(k, v)| (k.clone(), redact_json_value(v, redactor)))
                .collect(),
        },
        Question::Score {
            instructions,
            criteria,
        } => Question::Score {
            instructions: redact_json_value(instructions, redactor),
            criteria: criteria
                .iter()
                .map(|v| redact_json_value(v, redactor))
                .collect(),
        },
        Question::Noul {
            instructions,
            criteria,
        } => Question::Noul {
            instructions: redact_json_value(instructions, redactor),
            criteria: criteria.as_ref().map(|c| NoulCriteria {
                when_true: redact_json_value(&c.when_true, redactor),
                when_false: redact_json_value(&c.when_false, redactor),
            }),
        },
    }
}

/// Validates a `DecisionRequest` against TypeSafe / OpenRouter request rules.
pub fn validate_request(request: &DecisionRequest, max_input_bytes: usize) -> Result<()> {
    if request.questions.is_empty() {
        return Err(DecisionError::InvalidRequest(
            "at least one question is required".to_owned(),
        ));
    }
    if json_nesting_depth(&request.state) > MAX_JSON_NESTING_DEPTH {
        return Err(DecisionError::InvalidRequest(format!(
            "state exceeds maximum JSON nesting depth of {MAX_JSON_NESTING_DEPTH}"
        )));
    }
    for (key, question) in &request.questions {
        if !is_valid_question_key(key) {
            return Err(DecisionError::InvalidRequest(format!(
                "question key {key:?} must be 1..=64 ASCII letters, digits, underscores, or hyphens"
            )));
        }
        match question {
            Question::Choice {
                instructions,
                criteria,
            } => {
                if criteria.len() < 2 || criteria.len() > MAX_CHOICE_OPTIONS {
                    return Err(DecisionError::InvalidRequest(format!(
                        "choice question {key:?} must define between 2 and {MAX_CHOICE_OPTIONS} options (got {})",
                        criteria.len()
                    )));
                }
                if json_nesting_depth(instructions) > MAX_JSON_NESTING_DEPTH {
                    return Err(DecisionError::InvalidRequest(format!(
                        "question {key:?} instructions exceed nesting depth {MAX_JSON_NESTING_DEPTH}"
                    )));
                }
                for (opt_key, opt_val) in criteria {
                    if opt_key.trim().is_empty() {
                        return Err(DecisionError::InvalidRequest(format!(
                            "choice question {key:?} contains an empty option key"
                        )));
                    }
                    if json_nesting_depth(opt_val) > MAX_JSON_NESTING_DEPTH {
                        return Err(DecisionError::InvalidRequest(format!(
                            "choice option {opt_key:?} in {key:?} exceeds nesting depth {MAX_JSON_NESTING_DEPTH}"
                        )));
                    }
                }
            }
            Question::Score {
                instructions,
                criteria,
            } => {
                if criteria.len() < 2 || criteria.len() > MAX_SCORE_LEVELS {
                    return Err(DecisionError::InvalidRequest(format!(
                        "score question {key:?} must define between 2 and {MAX_SCORE_LEVELS} levels (got {})",
                        criteria.len()
                    )));
                }
                if json_nesting_depth(instructions) > MAX_JSON_NESTING_DEPTH {
                    return Err(DecisionError::InvalidRequest(format!(
                        "question {key:?} instructions exceed nesting depth {MAX_JSON_NESTING_DEPTH}"
                    )));
                }
                for level in criteria {
                    if json_nesting_depth(level) > MAX_JSON_NESTING_DEPTH {
                        return Err(DecisionError::InvalidRequest(format!(
                            "score level in {key:?} exceeds nesting depth {MAX_JSON_NESTING_DEPTH}"
                        )));
                    }
                }
            }
            Question::Noul {
                instructions,
                criteria,
            } => {
                if json_nesting_depth(instructions) > MAX_JSON_NESTING_DEPTH {
                    return Err(DecisionError::InvalidRequest(format!(
                        "question {key:?} instructions exceed nesting depth {MAX_JSON_NESTING_DEPTH}"
                    )));
                }
                if let Some(criteria) = criteria
                    && (json_nesting_depth(&criteria.when_true) > MAX_JSON_NESTING_DEPTH
                        || json_nesting_depth(&criteria.when_false) > MAX_JSON_NESTING_DEPTH)
                {
                    return Err(DecisionError::InvalidRequest(format!(
                        "noul criteria in {key:?} exceeds nesting depth {MAX_JSON_NESTING_DEPTH}"
                    )));
                }
            }
        }
    }

    let capped_limit = max_input_bytes.clamp(1024, MAX_API_BODY_BYTES);
    let body_size = serde_json::to_vec(&json!({
        "state": &request.state,
        "questions": &request.questions,
    }))
    .map_err(|error| DecisionError::InvalidRequest(format!("JSON serialization failed: {error}")))?
    .len();
    if body_size > capped_limit {
        return Err(DecisionError::InvalidRequest(format!(
            "decision payload is {body_size} bytes, exceeding configured max_input_bytes ({capped_limit})"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Response Parsing & Validation

/// Parses and strictly validates a raw Jev / OpenRouter Decisions JSON response
/// against the requested questions.
pub fn parse_and_validate_response(
    raw_body: &[u8],
    requested: &BTreeMap<String, Question>,
    provider: DecisionProvider,
    duration_ms: u64,
    attempts: u32,
) -> Result<DecisionResponse> {
    let root: Value = serde_json::from_slice(raw_body).map_err(|error| {
        DecisionError::MalformedResponse(format!("invalid JSON response: {error}"))
    })?;
    let Some(obj) = root.as_object() else {
        return Err(DecisionError::MalformedResponse(
            "expected top-level JSON object".to_owned(),
        ));
    };
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            DecisionError::MalformedResponse("response missing non-empty `model` field".to_owned())
        })?
        .to_owned();
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let response_provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let Some(answers_obj) = obj.get("answers").and_then(Value::as_object) else {
        return Err(DecisionError::MalformedResponse(
            "response missing `answers` object".to_owned(),
        ));
    };

    let mut answers = BTreeMap::new();
    for (key, question) in requested {
        let Some(raw_answer) = answers_obj.get(key) else {
            return Err(DecisionError::MalformedResponse(format!(
                "response omitted answer for requested question {key:?}"
            )));
        };
        let parsed = parse_one_answer(key, question, raw_answer)?;
        answers.insert(key.clone(), parsed);
    }

    let usage = parse_usage(obj.get("usage"), provider)?;

    Ok(DecisionResponse {
        id,
        model,
        provider: response_provider,
        answers,
        usage,
        duration_ms,
        attempts,
        cached: false,
    })
}

fn parse_one_answer(key: &str, question: &Question, raw: &Value) -> Result<Answer> {
    let Some(obj) = raw.as_object() else {
        return Err(DecisionError::MalformedResponse(format!(
            "answer {key:?} must be a JSON object"
        )));
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return Err(DecisionError::MalformedResponse(format!(
            "answer {key:?} missing `type`"
        )));
    };
    if kind == "refusal" {
        return Ok(Answer::Refusal);
    }
    if kind != question.kind_name() {
        return Err(DecisionError::MalformedResponse(format!(
            "answer {key:?} returned type {kind:?}, expected {:?}",
            question.kind_name()
        )));
    }
    match (question, kind) {
        (Question::Choice { criteria, .. }, "choice") => {
            let Some(choice) = obj.get("choice").and_then(Value::as_str) else {
                return Err(DecisionError::MalformedResponse(format!(
                    "choice answer {key:?} missing string `choice`"
                )));
            };
            if !criteria.contains_key(choice) {
                return Err(DecisionError::MalformedResponse(format!(
                    "choice answer {key:?} selected unknown option {choice:?}"
                )));
            }
            let probabilities = parse_probability_map(key, obj.get("probabilities"))?;
            for prob_key in probabilities.keys() {
                if !criteria.contains_key(prob_key) {
                    return Err(DecisionError::MalformedResponse(format!(
                        "choice answer {key:?} returned probability for unknown option {prob_key:?}"
                    )));
                }
            }
            let confidence = parse_optional_unit_float(key, "confidence", obj.get("confidence"))?;
            Ok(Answer::Choice {
                choice: choice.to_owned(),
                probabilities,
                confidence,
            })
        }
        (Question::Score { criteria, .. }, "score") => {
            let Some(score) = obj.get("score").and_then(Value::as_f64) else {
                return Err(DecisionError::MalformedResponse(format!(
                    "score answer {key:?} missing numeric `score`"
                )));
            };
            let max_level = (criteria.len().saturating_sub(1)) as f64;
            if !score.is_finite() || score < -1e-6 || score > max_level + 1e-6 {
                return Err(DecisionError::MalformedResponse(format!(
                    "score answer {key:?} value {score} is out of range [0, {max_level}]"
                )));
            }
            let probabilities = parse_probability_map(key, obj.get("probabilities"))?;
            let legend = obj
                .get("legend")
                .and_then(Value::as_object)
                .map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            let confidence = parse_optional_unit_float(key, "confidence", obj.get("confidence"))?;
            Ok(Answer::Score {
                score: score.clamp(0.0, max_level),
                probabilities,
                legend,
                confidence,
            })
        }
        (Question::Noul { .. }, "noul") => {
            let Some(noul) = obj.get("noul").and_then(Value::as_f64) else {
                return Err(DecisionError::MalformedResponse(format!(
                    "noul answer {key:?} missing numeric `noul`"
                )));
            };
            if !noul.is_finite() || !(-1e-6..=1.0 + 1e-6).contains(&noul) {
                return Err(DecisionError::MalformedResponse(format!(
                    "noul answer {key:?} value {noul} is outside [0.0, 1.0]"
                )));
            }
            let confidence = parse_optional_unit_float(key, "confidence", obj.get("confidence"))?;
            Ok(Answer::Noul {
                noul: noul.clamp(0.0, 1.0),
                confidence,
            })
        }
        _ => Err(DecisionError::MalformedResponse(format!(
            "unsupported answer type {kind:?} for {key:?}"
        ))),
    }
}

fn parse_probability_map(key: &str, raw: Option<&Value>) -> Result<BTreeMap<String, f64>> {
    let Some(raw) = raw else {
        return Ok(BTreeMap::new());
    };
    if raw.is_null() {
        return Ok(BTreeMap::new());
    }
    let Some(map) = raw.as_object() else {
        return Err(DecisionError::MalformedResponse(format!(
            "answer {key:?} `probabilities` must be an object"
        )));
    };
    let mut out = BTreeMap::new();
    for (opt, val) in map {
        let Some(prob) = val.as_f64() else {
            return Err(DecisionError::MalformedResponse(format!(
                "answer {key:?} probability for {opt:?} is not numeric"
            )));
        };
        if !prob.is_finite() || !(-1e-6..=1.0 + 1e-6).contains(&prob) {
            return Err(DecisionError::MalformedResponse(format!(
                "answer {key:?} probability {prob} for {opt:?} is outside [0, 1]"
            )));
        }
        out.insert(opt.clone(), prob.clamp(0.0, 1.0));
    }
    Ok(out)
}

fn parse_optional_unit_float(key: &str, field: &str, raw: Option<&Value>) -> Result<Option<f64>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(value) = raw.as_f64() else {
        return Err(DecisionError::MalformedResponse(format!(
            "answer {key:?} `{field}` must be numeric"
        )));
    };
    if !value.is_finite() || !(-1e-6..=1.0 + 1e-6).contains(&value) {
        return Err(DecisionError::MalformedResponse(format!(
            "answer {key:?} `{field}` value {value} is outside [0, 1]"
        )));
    }
    Ok(Some(value.clamp(0.0, 1.0)))
}

fn parse_usage(raw: Option<&Value>, provider: DecisionProvider) -> Result<DecisionUsage> {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return Ok(DecisionUsage::default());
    };
    let input_tokens = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = obj
        .get("input_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reported_cost_usd = obj
        .get("cost")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0);
    let estimated_cost_usd = if reported_cost_usd.is_none()
        && input_tokens > 0
        && matches!(
            provider,
            DecisionProvider::TypeSafe | DecisionProvider::OpenRouter
        ) {
        Some((input_tokens as f64) * JEV_INPUT_PRICE_PER_MILLION_USD / 1_000_000.0)
    } else {
        None
    };
    Ok(DecisionUsage {
        input_tokens,
        output_tokens,
        cached_tokens,
        reported_cost_usd,
        estimated_cost_usd,
    })
}

// ---------------------------------------------------------------------------
// HTTP Jev Backend

/// Configuration for [`HttpJevBackend`].
#[derive(Clone, Debug, PartialEq)]
pub struct HttpJevConfig {
    pub provider: DecisionProvider,
    pub surface: OpenRouterSurface,
    pub model: String,
    pub endpoint: Option<String>,
    /// Pinned credential mechanism; refused if catalog resolves differently.
    pub required_auth: Option<AuthMechanism>,
    pub long_context: bool,
    pub timeout: Duration,
    pub max_retries: u32,
    pub max_input_bytes: usize,
}

impl Default for HttpJevConfig {
    fn default() -> Self {
        Self {
            provider: DecisionProvider::TypeSafe,
            surface: OpenRouterSurface::Decisions,
            model: TYPESAFE_DEFAULT_MODEL.to_owned(),
            endpoint: None,
            required_auth: None,
            long_context: false,
            timeout: Duration::from_secs(15),
            max_retries: 2,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
        }
    }
}

/// Concrete HTTP decision backend speaking TypeSafe `/v1/systemone` and
/// OpenRouter `/api/alpha/decisions` & `/api/v1/systemone`.
pub struct HttpJevBackend {
    config: HttpJevConfig,
    catalog: Catalog,
    client: Client,
    redactor: Redactor,
}

impl HttpJevBackend {
    pub fn new(config: HttpJevConfig, catalog: Catalog) -> Result<Self> {
        let client = Client::builder()
            .user_agent(oauth::OAUTH_USER_AGENT)
            .connect_timeout(Duration::from_secs(10).min(config.timeout))
            .timeout(config.timeout)
            // Never forward Authorization headers across HTTP redirects.
            .redirect(RedirectPolicy::none())
            .build()
            .map_err(|error| {
                DecisionError::Configuration(format!("failed to build HTTP client: {error}"))
            })?;
        let redactor = Redactor::for_catalog(&catalog, std::env::vars());
        Ok(Self {
            config,
            catalog,
            client,
            redactor,
        })
    }

    /// Resolves the pinned bearer token for the configured decision provider.
    fn resolve_api_key(&self) -> Result<String> {
        let provider_id = self.config.provider.catalog_provider_id();
        let resolved = match self.config.required_auth {
            Some(mechanism) => self
                .catalog
                .resolve_auth_requiring(provider_id, mechanism)
                .map_err(|error| DecisionError::Authentication(error.to_string()))?,
            None => self
                .catalog
                .resolve_auth(provider_id)
                .map_err(|error| DecisionError::Authentication(error.to_string()))?
                .ok_or_else(|| {
                    DecisionError::Authentication(format!(
                        "provider {provider_id:?} has no credentials configured"
                    ))
                })?,
        };

        let key = resolved
            .api_key()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                DecisionError::Authentication(format!(
                    "provider {provider_id:?} has no usable bearer API key"
                ))
            })?;
        Ok(key.to_owned())
    }

    fn build_headers(&self, api_key: &str) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        let auth_val = HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|_| {
            DecisionError::Authentication("API key contains invalid header characters".to_owned())
        })?;
        headers.insert(AUTHORIZATION, auth_val);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if self.config.provider == DecisionProvider::TypeSafe && self.config.long_context {
            headers.insert(
                "TypeSafe-Danger-Zone-Long-Context",
                HeaderValue::from_static("true"),
            );
        }
        if self.config.provider == DecisionProvider::OpenRouter {
            headers.insert(
                "HTTP-Referer",
                HeaderValue::from_static("https://github.com/goshitsarch-eng/GoshCoder"),
            );
            headers.insert("X-Title", HeaderValue::from_static("GoshCoder"));
        }
        Ok(headers)
    }

    fn send_once(
        &self,
        url: &str,
        headers: &HeaderMap,
        body: Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<(u16, HeaderMap, Vec<u8>)> {
        if cancel.is_cancelled() {
            return Err(DecisionError::Cancelled);
        }
        let client = self.client.clone();
        let url = url.to_owned();
        let headers = headers.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let outcome = (|| -> Result<(u16, HeaderMap, Vec<u8>)> {
                let response = client
                    .post(&url)
                    .headers(headers)
                    .body(body)
                    .send()
                    .map_err(classify_transport_error)?;
                let status = response.status().as_u16();
                let resp_headers = response.headers().clone();
                let mut buf = Vec::new();
                let limit = if (200..300).contains(&status) {
                    MAX_RESPONSE_BYTES
                } else {
                    MAX_ERROR_BODY_BYTES
                };
                response
                    .take((limit as u64).saturating_add(1))
                    .read_to_end(&mut buf)
                    .map_err(|error| {
                        DecisionError::Transport(format!("failed reading response body: {error}"))
                    })?;
                if buf.len() > limit {
                    return Err(DecisionError::MalformedResponse(format!(
                        "response body exceeded {limit} bytes"
                    )));
                }
                Ok((status, resp_headers, buf))
            })();
            let _ = tx.send(outcome);
        });

        let deadline = Instant::now() + self.config.timeout + Duration::from_secs(2);
        loop {
            if cancel.is_cancelled() {
                return Err(DecisionError::Cancelled);
            }
            match rx.recv_timeout(CANCEL_POLL_INTERVAL) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        return Err(DecisionError::Timeout(format!(
                            "no response within {}s",
                            self.config.timeout.as_secs()
                        )));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(DecisionError::Transport(
                        "HTTP worker thread terminated unexpectedly".to_owned(),
                    ));
                }
            }
        }
    }
}

impl DecisionBackend for HttpJevBackend {
    fn evaluate(
        &self,
        request: &DecisionRequest,
        cancel: &CancellationToken,
    ) -> Result<DecisionResponse> {
        let requested_model = if request.model.trim().is_empty() {
            self.config.model.as_str()
        } else {
            request.model.as_str()
        };
        let model = normalize_model_id(self.config.provider, self.config.surface, requested_model)?;
        let endpoint = resolve_endpoint(
            self.config.provider,
            self.config.surface,
            self.config.endpoint.as_deref(),
        )?;

        // Always redact state and question values before validation and serialization.
        let redacted_request = DecisionRequest {
            model: model.clone(),
            state: redact_json_value(&request.state, &self.redactor),
            questions: request
                .questions
                .iter()
                .map(|(k, q)| (k.clone(), redact_question(q, &self.redactor)))
                .collect(),
            session_id: request.session_id.clone(),
            state_version: request.state_version.clone(),
        };
        validate_request(&redacted_request, self.config.max_input_bytes)?;

        let api_key = self.resolve_api_key()?;
        let headers = self.build_headers(&api_key)?;

        let mut payload = Map::new();
        payload.insert("model".to_owned(), Value::String(model));
        payload.insert("state".to_owned(), redacted_request.state);
        payload.insert(
            "questions".to_owned(),
            serde_json::to_value(&redacted_request.questions).map_err(|error| {
                DecisionError::InvalidRequest(format!("failed serializing questions: {error}"))
            })?,
        );
        if self.config.provider == DecisionProvider::OpenRouter
            && self.config.surface == OpenRouterSurface::Decisions
            && let Some(session_id) = redacted_request
                .session_id
                .as_deref()
                .filter(|s| !s.is_empty())
        {
            let truncated: String = session_id.chars().take(256).collect();
            payload.insert("session_id".to_owned(), Value::String(truncated));
        }

        let body_bytes = serde_json::to_vec(&Value::Object(payload)).map_err(|error| {
            DecisionError::InvalidRequest(format!("failed serializing payload: {error}"))
        })?;
        if body_bytes.len() > MAX_API_BODY_BYTES {
            return Err(DecisionError::InvalidRequest(format!(
                "serialized payload is {} bytes (API limit is {MAX_API_BODY_BYTES})",
                body_bytes.len()
            )));
        }

        let max_retries = self.config.max_retries.min(MAX_DECISION_RETRIES);
        let started = Instant::now();
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let outcome = self.send_once(&endpoint, &headers, body_bytes.clone(), cancel);
            match outcome {
                Ok((status, _resp_headers, resp_body)) if (200..300).contains(&status) => {
                    let elapsed = started.elapsed().as_millis() as u64;
                    return parse_and_validate_response(
                        &resp_body,
                        &request.questions,
                        self.config.provider,
                        elapsed,
                        attempt,
                    );
                }
                Ok((status, resp_headers, resp_body)) => {
                    let error =
                        classify_http_error(status, &resp_headers, &resp_body, &self.redactor);
                    if error.is_retryable() && attempt <= max_retries {
                        let delay = retry_delay_for(&error, attempt);
                        if !sleep_cancellable(delay, cancel) {
                            return Err(DecisionError::Cancelled);
                        }
                        continue;
                    }
                    return Err(error);
                }
                Err(error) => {
                    if error.is_retryable() && attempt <= max_retries {
                        let delay = retry_delay_for(&error, attempt);
                        if !sleep_cancellable(delay, cancel) {
                            return Err(DecisionError::Cancelled);
                        }
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    fn list_models(&self, cancel: &CancellationToken) -> Result<Vec<DecisionModelInfo>> {
        if cancel.is_cancelled() {
            return Err(DecisionError::Cancelled);
        }
        if self.config.provider == DecisionProvider::OpenRouter {
            // OpenRouter's /api/v1/models uses OpenRouter's full catalog schema,
            // not TypeSafe's /v1/models response shape. Return the documented Jev
            // OpenRouter decision model identifiers.
            return Ok(vec![
                DecisionModelInfo {
                    name: "~typesafe/jev-latest".to_owned(),
                    description: "TypeSafe Jev Latest alias on OpenRouter Decisions API".to_owned(),
                    release_date: "2026-09-18".to_owned(),
                },
                DecisionModelInfo {
                    name: "typesafe/jev-1.14".to_owned(),
                    description: "TypeSafe Jev 1.14 structured decision model".to_owned(),
                    release_date: "2026-10-14".to_owned(),
                },
                DecisionModelInfo {
                    name: "typesafe/jev-1.13".to_owned(),
                    description: "TypeSafe Jev 1.13 structured decision model".to_owned(),
                    release_date: "2026-09-18".to_owned(),
                },
            ]);
        }
        let url = resolve_models_url(self.config.endpoint.as_deref())?;
        let api_key = self.resolve_api_key()?;
        let headers = self.build_headers(&api_key)?;
        let client = self.client.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let outcome = (|| -> Result<(u16, HeaderMap, Vec<u8>)> {
                let response = client
                    .get(&url)
                    .headers(headers)
                    .send()
                    .map_err(classify_transport_error)?;
                let status = response.status().as_u16();
                let resp_headers = response.headers().clone();
                let mut buf = Vec::new();
                response
                    .take((MAX_RESPONSE_BYTES as u64).saturating_add(1))
                    .read_to_end(&mut buf)
                    .map_err(|error| {
                        DecisionError::Transport(format!("failed reading models list: {error}"))
                    })?;
                Ok((status, resp_headers, buf))
            })();
            let _ = tx.send(outcome);
        });
        let deadline = Instant::now() + self.config.timeout + Duration::from_secs(2);
        let (status, resp_headers, resp_body) = loop {
            if cancel.is_cancelled() {
                return Err(DecisionError::Cancelled);
            }
            match rx.recv_timeout(CANCEL_POLL_INTERVAL) {
                Ok(result) => break result?,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    return Err(DecisionError::Timeout("models list timed out".to_owned()));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(DecisionError::Transport(
                        "models worker terminated unexpectedly".to_owned(),
                    ));
                }
            }
        };
        if !(200..300).contains(&status) {
            return Err(classify_http_error(
                status,
                &resp_headers,
                &resp_body,
                &self.redactor,
            ));
        }
        #[derive(Deserialize)]
        struct ModelsReply {
            models: Vec<DecisionModelInfo>,
        }
        let parsed: ModelsReply = serde_json::from_slice(&resp_body).map_err(|error| {
            DecisionError::MalformedResponse(format!("invalid models response: {error}"))
        })?;
        Ok(parsed.models)
    }

    fn provider_label(&self) -> String {
        format!(
            "{}/{}",
            self.config.provider.as_str(),
            self.config.model.trim()
        )
    }
}

fn classify_transport_error(error: reqwest::Error) -> DecisionError {
    if error.is_timeout() {
        DecisionError::Timeout(error.to_string())
    } else if error.is_redirect() {
        DecisionError::Transport(
            "refused HTTP redirect while carrying decision engine credentials".to_owned(),
        )
    } else {
        DecisionError::Transport(error.to_string())
    }
}

fn classify_http_error(
    status: u16,
    headers: &HeaderMap,
    body: &[u8],
    redactor: &Redactor,
) -> DecisionError {
    let raw_text = String::from_utf8_lossy(body);
    let snippet: String = redactor.redact(raw_text.trim()).chars().take(500).collect();
    let lower = snippet.to_ascii_lowercase();
    match status {
        401 | 403 => DecisionError::Authentication(format!(
            "HTTP {status}: {}",
            if snippet.is_empty() {
                "missing or invalid API key".to_owned()
            } else {
                snippet
            }
        )),
        400 if lower.contains("max_tokens_exceeded") || lower.contains("context length") => {
            DecisionError::ContextLimitExceeded(format!("HTTP 400: {snippet}"))
        }
        400 | 413 | 415 | 422 => DecisionError::InvalidRequest(format!("HTTP {status}: {snippet}")),
        429 => DecisionError::RateLimited {
            message: format!("HTTP 429: {snippet}"),
            retry_after_ms: parse_retry_after_ms(headers),
        },
        529 => DecisionError::Overloaded(format!("HTTP 529: {snippet}")),
        500..=599 => DecisionError::Overloaded(format!("HTTP {status}: {snippet}")),
        300..=399 => DecisionError::Transport(format!(
            "HTTP {status} redirect refused to protect decision engine credentials"
        )),
        other => DecisionError::Transport(format!("HTTP {other}: {snippet}")),
    }
}

fn parse_retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return Some(ms);
    }
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs >= 0.0)
        .map(|secs| (secs * 1000.0) as u64)
}

fn retry_delay_for(error: &DecisionError, attempt: u32) -> Duration {
    if let DecisionError::RateLimited {
        retry_after_ms: Some(ms),
        ..
    } = error
    {
        return Duration::from_millis(*ms).min(MAX_RETRY_DELAY);
    }
    #[cfg(test)]
    let base_ms = 5_u64;
    #[cfg(not(test))]
    let base_ms = 500_u64;
    let factor = 1_u64
        .checked_shl(attempt.saturating_sub(1).min(5))
        .unwrap_or(32);
    Duration::from_millis(base_ms.saturating_mul(factor)).min(MAX_RETRY_DELAY)
}

fn sleep_cancellable(duration: Duration, cancel: &CancellationToken) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(CANCEL_POLL_INTERVAL));
    }
    !cancel.is_cancelled()
}

// ---------------------------------------------------------------------------
// Bounded Decision Cache & Engine Wrapper

#[derive(Default)]
struct CacheState {
    epoch: u64,
    order: VecDeque<String>,
    entries: BTreeMap<String, DecisionResponse>,
}

impl CacheState {
    fn invalidate(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        self.order.clear();
        self.entries.clear();
    }

    fn get(&self, key: &str) -> Option<DecisionResponse> {
        self.entries.get(key).cloned().map(|mut response| {
            response.cached = true;
            response.duration_ms = 0;
            response
        })
    }

    fn insert(&mut self, key: String, response: DecisionResponse) {
        if !self.entries.contains_key(&key) {
            while self.order.len() >= MAX_DECISION_CACHE_ENTRIES {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                }
            }
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, response);
    }
}

/// Caching wrapper around any [`DecisionBackend`].
///
/// Caches responses strictly by cryptographic digest of `(epoch, provider_label,
/// model, state_version, state, questions)` and clears on any state invalidation.
pub struct DecisionEngine {
    backend: Arc<dyn DecisionBackend>,
    cache_enabled: bool,
    cache: Mutex<CacheState>,
}

impl DecisionEngine {
    pub fn new(backend: Arc<dyn DecisionBackend>, cache_enabled: bool) -> Self {
        Self {
            backend,
            cache_enabled,
            cache: Mutex::new(CacheState::default()),
        }
    }

    pub fn invalidate_cache(&self) {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .invalidate();
    }

    pub fn cache_len(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .len()
    }

    pub fn provider_label(&self) -> String {
        self.backend.provider_label()
    }

    pub fn list_models(&self, cancel: &CancellationToken) -> Result<Vec<DecisionModelInfo>> {
        self.backend.list_models(cancel)
    }

    pub fn evaluate(
        &self,
        request: &DecisionRequest,
        cancel: &CancellationToken,
    ) -> Result<DecisionResponse> {
        let cache_key = if self.cache_enabled {
            let epoch = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .epoch;
            let key = compute_cache_key(epoch, &self.backend.provider_label(), request);
            if let Some(hit) = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&key)
            {
                return Ok(hit);
            }
            Some(key)
        } else {
            None
        };

        let response = self.backend.evaluate(request, cancel)?;
        if let Some(key) = cache_key {
            self.cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(key, response.clone());
        }
        Ok(response)
    }
}

fn compute_cache_key(epoch: u64, provider_label: &str, request: &DecisionRequest) -> String {
    let mut hasher = Sha256::new();
    hasher.update(epoch.to_le_bytes());
    hasher.update(provider_label.as_bytes());
    hasher.update([0]);
    hasher.update(request.model.as_bytes());
    hasher.update([0]);
    hasher.update(request.state_version.as_bytes());
    hasher.update([0]);
    if let Ok(state_bytes) = serde_json::to_vec(&request.state) {
        hasher.update(&state_bytes);
    }
    hasher.update([0]);
    if let Ok(q_bytes) = serde_json::to_vec(&request.questions) {
        hasher.update(&q_bytes);
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// ---------------------------------------------------------------------------
// Deterministic Stand-in Backend (for exhaustive automated tests)

/// Callback signature for a deterministic stand-in decision backend.
pub type MockDecisionHandler =
    Arc<dyn Fn(&DecisionRequest) -> Result<DecisionResponse> + Send + Sync + 'static>;

/// Deterministic in-process stand-in implementing [`DecisionBackend`].
pub struct MockDecisionBackend {
    label: String,
    handler: MockDecisionHandler,
    calls: Mutex<Vec<DecisionRequest>>,
}

impl MockDecisionBackend {
    pub fn new(label: impl Into<String>, handler: MockDecisionHandler) -> Self {
        Self {
            label: label.into(),
            handler,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn recorded_calls(&self) -> Vec<DecisionRequest> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl DecisionBackend for MockDecisionBackend {
    fn evaluate(
        &self,
        request: &DecisionRequest,
        cancel: &CancellationToken,
    ) -> Result<DecisionResponse> {
        if cancel.is_cancelled() {
            return Err(DecisionError::Cancelled);
        }
        validate_request(request, DEFAULT_MAX_INPUT_BYTES * 8)?;
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.clone());
        (self.handler)(request)
    }

    fn list_models(&self, cancel: &CancellationToken) -> Result<Vec<DecisionModelInfo>> {
        if cancel.is_cancelled() {
            return Err(DecisionError::Cancelled);
        }
        Ok(vec![DecisionModelInfo {
            name: "jev-mock-1.14.0".to_owned(),
            description: "Deterministic stand-in decision backend".to_owned(),
            release_date: "2026-10-14".to_owned(),
        }])
    }

    fn provider_label(&self) -> String {
        self.label.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::catalog::Catalog;

    fn sample_questions() -> BTreeMap<String, Question> {
        let mut qs = BTreeMap::new();
        qs.insert(
            "category".to_owned(),
            Question::choice(
                "What engineering category fits this request?",
                [
                    ("simple".to_owned(), "Small isolated change".to_owned()),
                    ("new_app".to_owned(), "New application build".to_owned()),
                    ("audit".to_owned(), "Independent audit".to_owned()),
                ],
            ),
        );
        qs.insert(
            "complexity".to_owned(),
            Question::score(
                "How complex is this engineering task?",
                [
                    "Trivial".to_owned(),
                    "Routine".to_owned(),
                    "Substantial".to_owned(),
                    "Advanced".to_owned(),
                    "Specialist".to_owned(),
                ],
            ),
        );
        qs.insert(
            "needs_ralph".to_owned(),
            Question::noul(
                "Would iterative Ralph development benefit this task?",
                Some(NoulCriteria::text(
                    "Multi-step build or extended verification",
                    "Quick question or one-line edit",
                )),
            ),
        );
        qs
    }

    type MockHttpResponse = (u16, Vec<(String, String)>, String);
    type CapturedRequests = Arc<Mutex<Vec<(String, String, String)>>>;

    fn spawn_http_server(
        responses: Vec<MockHttpResponse>,
    ) -> (String, CapturedRequests, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let handle = thread::spawn(move || {
            for (status, extra_headers, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                reader.read_line(&mut request_line).expect("request line");
                let mut headers_text = String::new();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("header line");
                    if line == "\r\n" || line == "\n" || line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                    headers_text.push_str(&line);
                }
                let mut req_body = vec![0u8; content_length];
                if content_length > 0 {
                    std::io::Read::read_exact(&mut reader, &mut req_body).expect("read body");
                }
                captured_clone.lock().unwrap().push((
                    request_line.trim().to_owned(),
                    headers_text,
                    String::from_utf8_lossy(&req_body).into_owned(),
                ));
                let mut resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in extra_headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                resp.push_str(&body);
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), captured, handle)
    }

    fn test_catalog_with_env(vars: Vec<(&'static str, &'static str)>) -> Catalog {
        let map: BTreeMap<String, String> = vars
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        Catalog::with_environment(None, Arc::new(move |key| map.get(key).cloned()))
            .expect("catalog")
    }

    #[test]
    fn rejects_jev_router_model_ids() {
        for bad in ["jev-router", "typesafe/jev-router", "~typesafe/jev-router"] {
            assert!(is_jev_router_model(bad), "expected router rejection: {bad}");
            let err = normalize_model_id(
                DecisionProvider::OpenRouter,
                OpenRouterSurface::Decisions,
                bad,
            )
            .unwrap_err();
            assert_eq!(err.code(), "unsupported-model");
        }
    }

    #[test]
    fn normalizes_models_and_endpoints_for_both_providers() {
        assert_eq!(
            serde_json::to_string(&DecisionProvider::TypeSafe).unwrap(),
            "\"typesafe\""
        );
        assert_eq!(
            serde_json::to_string(&DecisionProvider::OpenRouter).unwrap(),
            "\"openrouter\""
        );
        assert_eq!(
            serde_json::from_str::<DecisionProvider>("\"typesafe\"").unwrap(),
            DecisionProvider::TypeSafe
        );
        assert_eq!(
            serde_json::from_str::<DecisionProvider>("\"type-safe\"").unwrap(),
            DecisionProvider::TypeSafe
        );
        assert_eq!(
            serde_json::from_str::<DecisionProvider>("\"openrouter\"").unwrap(),
            DecisionProvider::OpenRouter
        );
        assert_eq!(
            serde_json::from_str::<DecisionProvider>("\"open-router\"").unwrap(),
            DecisionProvider::OpenRouter
        );
        assert_eq!(
            normalize_model_id(
                DecisionProvider::TypeSafe,
                OpenRouterSurface::Decisions,
                "~typesafe/jev-latest"
            )
            .unwrap(),
            "jev-latest"
        );
        assert_eq!(
            normalize_model_id(
                DecisionProvider::OpenRouter,
                OpenRouterSurface::Decisions,
                "jev-latest"
            )
            .unwrap(),
            "~typesafe/jev-latest"
        );
        assert_eq!(
            normalize_model_id(
                DecisionProvider::OpenRouter,
                OpenRouterSurface::Decisions,
                "jev-1.14.0"
            )
            .unwrap(),
            "typesafe/jev-1.14"
        );
        assert_eq!(
            resolve_endpoint(
                DecisionProvider::TypeSafe,
                OpenRouterSurface::Decisions,
                None
            )
            .unwrap(),
            TYPESAFE_DEFAULT_ENDPOINT
        );
        assert_eq!(
            resolve_endpoint(
                DecisionProvider::OpenRouter,
                OpenRouterSurface::Decisions,
                None
            )
            .unwrap(),
            OPENROUTER_DECISIONS_ENDPOINT
        );
        assert_eq!(
            resolve_endpoint(
                DecisionProvider::OpenRouter,
                OpenRouterSurface::SystemOne,
                None
            )
            .unwrap(),
            OPENROUTER_SYSTEMONE_ENDPOINT
        );
        assert_eq!(
            resolve_endpoint(
                DecisionProvider::TypeSafe,
                OpenRouterSurface::Decisions,
                Some("http://127.0.0.1:9000")
            )
            .unwrap(),
            "http://127.0.0.1:9000/v1/systemone"
        );
    }

    #[test]
    fn confidence_formulas_match_typesafe_documentation() {
        assert!((noul_confidence(0.5) - 0.0).abs() < 1e-9);
        assert!((noul_confidence(1.0) - 1.0).abs() < 1e-9);
        assert!((noul_confidence(0.0) - 1.0).abs() < 1e-9);
        assert!((noul_confidence(0.75) - 0.5).abs() < 1e-9);

        // 3 options: (3 * 0.9 - 1) / 2 = 0.85
        assert!((choice_confidence([0.9, 0.06, 0.04]) - 0.85).abs() < 1e-9);
        // 3 levels (0, 0.52, 0.48): 1 - 0.48 / (2/3) = 0.28
        assert!((score_confidence(&[0.0, 0.52, 0.48]) - 0.28).abs() < 1e-6);
        // 3 levels split at ends (0.5, 0, 0.5): confidence 0.0
        assert!((score_confidence(&[0.5, 0.0, 0.5]) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn parses_valid_batched_response_and_rejects_malformed_answers() {
        let qs = sample_questions();
        let valid = json!({
            "model": "jev-1.14.0",
            "answers": {
                "category": {
                    "type": "choice",
                    "choice": "new_app",
                    "probabilities": { "simple": 0.05, "new_app": 0.90, "audit": 0.05 },
                    "confidence": 0.85
                },
                "complexity": {
                    "type": "score",
                    "score": 2.4,
                    "probabilities": { "0": 0.0, "1": 0.0, "2": 0.6, "3": 0.4, "4": 0.0 }
                },
                "needs_ralph": {
                    "type": "noul",
                    "noul": 0.92
                }
            },
            "usage": { "input_tokens": 500, "output_tokens": 40 }
        });
        let parsed = parse_and_validate_response(
            valid.to_string().as_bytes(),
            &qs,
            DecisionProvider::TypeSafe,
            45,
            1,
        )
        .expect("valid response");
        assert_eq!(parsed.model, "jev-1.14.0");
        assert_eq!(parsed.answers["category"].as_choice(), Some("new_app"));
        assert!((parsed.answers["complexity"].effective_confidence() - 0.666666).abs() < 1e-3);
        assert!((parsed.answers["needs_ralph"].effective_confidence() - 0.84).abs() < 1e-6);
        assert!(parsed.usage.reported_cost_usd.is_none());
        assert!(parsed.usage.estimated_cost_usd.unwrap() > 0.0);

        // Unknown choice value must be rejected.
        let invalid_choice = json!({
            "model": "jev-1.14.0",
            "answers": {
                "category": { "type": "choice", "choice": "invented_profile" },
                "complexity": { "type": "score", "score": 2.0 },
                "needs_ralph": { "type": "noul", "noul": 0.8 }
            },
            "usage": { "input_tokens": 100, "output_tokens": 10 }
        });
        let err = parse_and_validate_response(
            invalid_choice.to_string().as_bytes(),
            &qs,
            DecisionProvider::TypeSafe,
            10,
            1,
        )
        .unwrap_err();
        assert_eq!(err.code(), "malformed-response");

        // Missing question answer must be rejected.
        let missing_q = json!({
            "model": "jev-1.14.0",
            "answers": {
                "category": { "type": "choice", "choice": "simple" }
            }
        });
        let err = parse_and_validate_response(
            missing_q.to_string().as_bytes(),
            &qs,
            DecisionProvider::TypeSafe,
            10,
            1,
        )
        .unwrap_err();
        assert_eq!(err.code(), "malformed-response");

        // Type mismatch (noul answer for score question) must be rejected.
        let wrong_type = json!({
            "model": "jev-1.14.0",
            "answers": {
                "category": { "type": "choice", "choice": "simple" },
                "complexity": { "type": "noul", "noul": 0.5 },
                "needs_ralph": { "type": "noul", "noul": 0.8 }
            }
        });
        let err = parse_and_validate_response(
            wrong_type.to_string().as_bytes(),
            &qs,
            DecisionProvider::TypeSafe,
            10,
            1,
        )
        .unwrap_err();
        assert_eq!(err.code(), "malformed-response");

        // OpenRouter refusal is accepted cleanly with 0 confidence.
        let refusal = json!({
            "id": "gen-dec-123",
            "model": "typesafe/jev-1.14",
            "provider": "TypeSafe",
            "answers": {
                "category": { "type": "refusal" },
                "complexity": { "type": "score", "score": 1.0 },
                "needs_ralph": { "type": "noul", "noul": 0.2 }
            },
            "usage": { "input_tokens": 200, "output_tokens": 20, "cost": 0.00001 }
        });
        let parsed = parse_and_validate_response(
            refusal.to_string().as_bytes(),
            &qs,
            DecisionProvider::OpenRouter,
            15,
            1,
        )
        .expect("refusal parsed");
        assert!(parsed.answers["category"].is_refusal());
        assert_eq!(parsed.answers["category"].effective_confidence(), 0.0);
        assert_eq!(parsed.usage.reported_cost_usd, Some(0.00001));
    }

    #[test]
    fn http_backend_sends_typesafe_request_redacts_secrets_and_retries_429() {
        let ok_body = json!({
            "model": "jev-1.14.0",
            "answers": {
                "category": {
                    "type": "choice",
                    "choice": "new_app",
                    "probabilities": { "simple": 0.02, "new_app": 0.96, "audit": 0.02 },
                    "confidence": 0.94
                },
                "complexity": {
                    "type": "score",
                    "score": 3.0,
                    "probabilities": { "0": 0.0, "1": 0.0, "2": 0.0, "3": 1.0, "4": 0.0 },
                    "confidence": 1.0
                },
                "needs_ralph": { "type": "noul", "noul": 0.95 }
            },
            "usage": { "input_tokens": 410, "output_tokens": 35 }
        })
        .to_string();
        let (base_url, captured, handle) = spawn_http_server(vec![
            (
                429,
                vec![("Retry-After-Ms".to_owned(), "5".to_owned())],
                r#"{"error":"rate limit"}"#.to_owned(),
            ),
            (200, vec![], ok_body),
        ]);

        let catalog = test_catalog_with_env(vec![
            ("TYPESAFE_API_KEY", "ts-secret-key-99999999"),
            ("OPENAI_API_KEY", "sk-proj-supersecretvalue123456"),
        ]);
        let backend = HttpJevBackend::new(
            HttpJevConfig {
                provider: DecisionProvider::TypeSafe,
                model: "jev-latest".to_owned(),
                endpoint: Some(base_url),
                required_auth: Some(AuthMechanism::Environment),
                max_retries: 2,
                ..HttpJevConfig::default()
            },
            catalog,
        )
        .expect("backend");

        let req = DecisionRequest::new(
            json!({
                "prompt": "Build an OS kernel with key sk-proj-supersecretvalue123456"
            }),
            sample_questions(),
        );
        let resp = backend
            .evaluate(&req, &CancellationToken::default())
            .expect("decision succeeded after 429 retry");
        handle.join().expect("server done");

        assert_eq!(resp.attempts, 2);
        assert_eq!(resp.answers["category"].as_choice(), Some("new_app"));
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].0.starts_with("POST /v1/systemone "));
        assert!(requests[0].1.contains("ts-secret-key-99999999"));
        // Secret inside state MUST be redacted before leaving the process.
        assert!(!requests[0].2.contains("sk-proj-supersecretvalue123456"));
        assert!(requests[0].2.contains("[REDACTED]"));
    }

    #[test]
    fn http_backend_openrouter_decisions_and_auth_failure_not_retried() {
        let (base_url, captured, handle) = spawn_http_server(vec![(
            401,
            vec![],
            r#"{"error":"invalid openrouter key"}"#.to_owned(),
        )]);
        let catalog = test_catalog_with_env(vec![("OPENROUTER_API_KEY", "sk-or-v1-testkey123456")]);
        let backend = HttpJevBackend::new(
            HttpJevConfig {
                provider: DecisionProvider::OpenRouter,
                surface: OpenRouterSurface::Decisions,
                model: "~typesafe/jev-latest".to_owned(),
                endpoint: Some(base_url),
                required_auth: Some(AuthMechanism::Environment),
                max_retries: 3,
                ..HttpJevConfig::default()
            },
            catalog,
        )
        .expect("backend");
        let req = DecisionRequest::new(json!("hello"), sample_questions());
        let err = backend
            .evaluate(&req, &CancellationToken::default())
            .unwrap_err();
        handle.join().expect("server done");
        assert_eq!(err.code(), "authentication");
        assert_eq!(captured.lock().unwrap().len(), 1, "401 must not be retried");
        assert!(
            captured.lock().unwrap()[0]
                .0
                .starts_with("POST /api/alpha/decisions ")
        );
    }

    #[test]
    fn decision_cache_hits_and_invalidates_cleanly() {
        let count = Arc::new(AtomicUsize::new(0));
        let count_clone = Arc::clone(&count);
        let mock = Arc::new(MockDecisionBackend::new(
            "mock/jev",
            Arc::new(move |_| {
                count_clone.fetch_add(1, Ordering::SeqCst);
                let mut answers = BTreeMap::new();
                answers.insert(
                    "needs_ralph".to_owned(),
                    Answer::Noul {
                        noul: 0.9,
                        confidence: None,
                    },
                );
                Ok(DecisionResponse {
                    id: None,
                    model: "jev-mock".to_owned(),
                    provider: Some("mock".to_owned()),
                    answers,
                    usage: DecisionUsage {
                        input_tokens: 100,
                        output_tokens: 10,
                        cached_tokens: 0,
                        reported_cost_usd: None,
                        estimated_cost_usd: Some(0.0000042),
                    },
                    duration_ms: 12,
                    attempts: 1,
                    cached: false,
                })
            }),
        ));

        let engine = DecisionEngine::new(mock, true);
        let mut qs = BTreeMap::new();
        qs.insert("needs_ralph".to_owned(), Question::noul("Use Ralph?", None));
        let req = DecisionRequest::new(json!({"task": "build app"}), qs);
        let cancel = CancellationToken::default();

        let first = engine.evaluate(&req, &cancel).unwrap();
        assert!(!first.cached);
        let second = engine.evaluate(&req, &cancel).unwrap();
        assert!(second.cached);
        assert_eq!(count.load(Ordering::SeqCst), 1);

        engine.invalidate_cache();
        let third = engine.evaluate(&req, &cancel).unwrap();
        assert!(!third.cached);
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rejects_excessive_nesting_and_payload_size() {
        let mut deep = json!("leaf");
        for _ in 0..70 {
            deep = json!([deep]);
        }
        let req = DecisionRequest::new(deep, sample_questions());
        assert_eq!(
            validate_request(&req, DEFAULT_MAX_INPUT_BYTES)
                .unwrap_err()
                .code(),
            "invalid-request"
        );

        let huge = json!("x".repeat(40_000));
        let req = DecisionRequest::new(huge, sample_questions());
        assert_eq!(
            validate_request(&req, 4096).unwrap_err().code(),
            "invalid-request"
        );
    }

    #[test]
    fn openrouter_refusal_unsupported_type_missing_probs_and_malformed_json() {
        let qs = sample_questions();

        // 1. OpenRouter refusal answer parsed cleanly as Answer::Refusal.
        let refusal_body = json!({
            "id": "dec_refusal_1",
            "model": "~typesafe/jev-latest",
            "provider": "TypeSafe",
            "answers": {
                "category": { "type": "refusal" },
                "complexity": { "type": "score", "score": 2.0 },
                "needs_ralph": { "type": "noul", "noul": 0.5 }
            }
        })
        .to_string();
        let parsed = parse_and_validate_response(
            refusal_body.as_bytes(),
            &qs,
            DecisionProvider::OpenRouter,
            5,
            1,
        )
        .expect("refusal parsed");
        assert!(parsed.answers["category"].is_refusal());
        assert_eq!(parsed.answers["category"].effective_confidence(), 0.0);
        // Missing probabilities map on score falls back cleanly without panic.
        assert_eq!(parsed.answers["complexity"].as_score(), Some(2.0));

        // 2. Unsupported decision type ("box" or unknown) is rejected cleanly.
        let unsupported_body = json!({
            "answers": {
                "category": { "type": "box", "boxes": [] },
                "complexity": { "type": "score", "score": 1.0 },
                "needs_ralph": { "type": "noul", "noul": 0.5 }
            }
        })
        .to_string();
        let err = parse_and_validate_response(
            unsupported_body.as_bytes(),
            &qs,
            DecisionProvider::TypeSafe,
            5,
            1,
        )
        .unwrap_err();
        assert_eq!(err.code(), "malformed-response");

        // 3. Unknown choice option not in allowed set is rejected cleanly.
        let invented_opt = json!({
            "answers": {
                "category": { "type": "choice", "choice": "invented_option" },
                "complexity": { "type": "score", "score": 1.0 },
                "needs_ralph": { "type": "noul", "noul": 0.5 }
            }
        })
        .to_string();
        let err = parse_and_validate_response(
            invented_opt.as_bytes(),
            &qs,
            DecisionProvider::TypeSafe,
            5,
            1,
        )
        .unwrap_err();
        assert_eq!(err.code(), "malformed-response");

        // 4. Out-of-range score rejected.
        let bad_score = json!({
            "answers": {
                "category": { "type": "choice", "choice": "simple" },
                "complexity": { "type": "score", "score": 99.0 },
                "needs_ralph": { "type": "noul", "noul": 0.5 }
            }
        })
        .to_string();
        assert_eq!(
            parse_and_validate_response(
                bad_score.as_bytes(),
                &qs,
                DecisionProvider::TypeSafe,
                5,
                1,
            )
            .unwrap_err()
            .code(),
            "malformed-response"
        );
    }

    #[test]
    fn http_rejects_redirects_retries_429_and_529_within_bounds_and_handles_timeout_and_cancel() {
        // 1. 302 Redirect must NEVER be followed (prevents Authorization leak).
        let (base_url, captured, handle) = spawn_http_server(vec![(
            302,
            vec![(
                "Location".to_owned(),
                "https://evil.example/steal".to_owned(),
            )],
            String::new(),
        )]);
        let catalog = test_catalog_with_env(vec![("TYPESAFE_API_KEY", "ts-secret-no-redirect")]);
        let backend = HttpJevBackend::new(
            HttpJevConfig {
                provider: DecisionProvider::TypeSafe,
                model: "jev-latest".to_owned(),
                endpoint: Some(base_url),
                required_auth: Some(AuthMechanism::Environment),
                max_retries: 2,
                ..HttpJevConfig::default()
            },
            catalog.clone(),
        )
        .unwrap();
        let req = DecisionRequest::new(json!("test redirect"), sample_questions());
        let err = backend
            .evaluate(&req, &CancellationToken::default())
            .unwrap_err();
        handle.join().unwrap();
        assert_eq!(err.code(), "transport");
        assert_eq!(captured.lock().unwrap().len(), 1);

        // 2. HTTP 529 Overloaded retries boundedly up to 1 + max_retries and then succeeds.
        let ok_body = json!({
            "model": "jev-latest",
            "answers": {
                "category": { "type": "choice", "choice": "simple", "probabilities": {"simple": 0.9, "new_app": 0.1}, "confidence": 0.8 },
                "complexity": { "type": "score", "score": 1.0, "probabilities": {"1": 0.9}, "confidence": 0.9 },
                "needs_ralph": { "type": "noul", "noul": 0.1 }
            },
            "usage": { "input_tokens": 50, "output_tokens": 5 }
        })
        .to_string();
        let (base_url, captured, handle) = spawn_http_server(vec![
            (
                429,
                vec![("Retry-After".to_owned(), "0".to_owned())],
                r#"{"error":"rate limited"}"#.to_owned(),
            ),
            (529, Vec::new(), r#"{"error":"overloaded"}"#.to_owned()),
            (200, Vec::new(), ok_body),
        ]);
        let backend = HttpJevBackend::new(
            HttpJevConfig {
                provider: DecisionProvider::TypeSafe,
                model: "jev-latest".to_owned(),
                endpoint: Some(base_url),
                required_auth: Some(AuthMechanism::Environment),
                max_retries: 2,
                ..HttpJevConfig::default()
            },
            catalog.clone(),
        )
        .unwrap();
        let resp = backend
            .evaluate(&req, &CancellationToken::default())
            .expect("succeeds on 3rd attempt after 429 and 529");
        handle.join().unwrap();
        assert_eq!(resp.attempts, 3);
        assert_eq!(captured.lock().unwrap().len(), 3);

        // 3. Cancellation before/during call aborts cleanly.
        let cancel = CancellationToken::default();
        cancel.cancel();
        let err = backend.evaluate(&req, &cancel).unwrap_err();
        assert_eq!(err.code(), "cancelled");

        // 4. Stalled socket triggers clean Timeout error.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stalled = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(1800));
        });
        let timeout_backend = HttpJevBackend::new(
            HttpJevConfig {
                provider: DecisionProvider::TypeSafe,
                model: "jev-latest".to_owned(),
                endpoint: Some(format!("http://{addr}")),
                required_auth: Some(AuthMechanism::Environment),
                timeout: Duration::from_secs(1),
                max_retries: 0,
                ..HttpJevConfig::default()
            },
            catalog,
        )
        .unwrap();
        let err = timeout_backend
            .evaluate(&req, &CancellationToken::default())
            .unwrap_err();
        assert_eq!(err.code(), "timeout");
        let _ = stalled.join();
    }

    #[test]
    fn decision_cache_stays_bounded_under_high_churn() {
        let mock = Arc::new(MockDecisionBackend::new(
            "mock/jev",
            Arc::new(|_| {
                Ok(DecisionResponse {
                    id: None,
                    model: "jev-mock".to_owned(),
                    provider: Some("mock".to_owned()),
                    answers: BTreeMap::from([(
                        "needs_ralph".to_owned(),
                        Answer::Noul {
                            noul: 0.2,
                            confidence: None,
                        },
                    )]),
                    usage: DecisionUsage::default(),
                    duration_ms: 1,
                    attempts: 1,
                    cached: false,
                })
            }),
        ));
        let engine = DecisionEngine::new(mock, true);
        let mut qs = BTreeMap::new();
        qs.insert("needs_ralph".to_owned(), Question::noul("Use Ralph?", None));
        let cancel = CancellationToken::default();
        for i in 0..(MAX_DECISION_CACHE_ENTRIES + 40) {
            let mut req = DecisionRequest::new(json!({"turn": i}), qs.clone());
            req.state_version = format!("v{i}");
            engine.evaluate(&req, &cancel).unwrap();
        }
        assert!(engine.cache_len() <= MAX_DECISION_CACHE_ENTRIES);
    }
}
