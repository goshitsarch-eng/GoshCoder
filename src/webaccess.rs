//! Native cited web search for the Rust/Ratatui runtime.
//!
//! A Rust adaptation of the `pi-web-access` provider shapes, by way of
//! GoshCoder's earlier Go implementation. It intentionally owns
//! only search transport and normalization: callers supply OpenAI/Codex
//! credentials through [`ResolveOpenAIAuth`], then register [`Service::tool`]
//! with the public [`crate::agent`] runtime.
//!
//! The module reads the existing `web-search.json` path from
//! [`crate::config::web_search_path`] by default.  Its default JSON mode accepts
//! the established camelCase document and snake_case aliases so a partially
//! migrated Rust configuration remains usable.
//!
//! The provider shapes were first written against pi-web-access v0.22.0 and
//! brought up to its v0.48.0 line (commit 4427fb2): automatic provider order,
//! OpenAI stream-error and `web_search_call` validation, the Luna search model
//! preference, keyless Exa's advanced tool and rate-limit reply, Exa
//! `objective`/`category`, per-query error isolation, and gateway base URLs.

use std::{
    cmp::Ordering as CmpOrdering,
    collections::{BTreeMap, BTreeSet},
    env, fmt,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Method, blocking::Client};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use time::{Duration as TimeDuration, OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

use crate::{agent, config, llm};

pub const DEFAULT_OPENAI_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
pub const DEFAULT_CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const DEFAULT_EXA_MCP_URL: &str = "https://mcp.exa.ai/mcp";
pub const DEFAULT_EXA_SEARCH_URL: &str = "https://api.exa.ai/search";
pub const DEFAULT_KAGI_SEARCH_URL: &str = "https://kagi.com/api/v1/search";
/// Hosted search runs on the low-cost Luna tier: upstream moved off Terra,
/// which costs about 20 times as much per token (pi-web-access #525).  This is
/// the Luna id GoshCoder's catalog knows; [`pick_search_model`] prefers the
/// newest Luna a provider lists.
pub const DEFAULT_SEARCH_MODEL: &str = "gpt-5.6-luna";
/// Client name sent in Exa's `x-exa-source` (keyless MCP) and
/// `x-exa-integration` (API key) attribution headers.  Upstream sends
/// `pi-web-access`; these requests come from GoshCoder, so they say so.
pub const EXA_CLIENT_NAME: &str = "goshcoder";
/// Value of the Codex `originator` header, for the same reason.
pub const CODEX_ORIGINATOR: &str = "goshcoder";

/// Maximum size of `web-search.json`.
pub const MAX_CONFIG_BYTES: usize = 1 << 20;
/// Maximum size accepted from a search provider, including an SSE stream.
pub const MAX_RESPONSE_BODY_BYTES: usize = 8 << 20;
/// Maximum text returned to a model for one `web_search` invocation.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 50 << 10;
/// Total timeout for one blocking provider request.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_QUERIES: usize = 8;
const MAX_QUERY_BYTES: usize = 2_000;
const MAX_RESULTS: usize = 20;
const DEFAULT_RESULTS: usize = 5;
const MAX_SNIPPET_BYTES: usize = 1_000;
const MAX_DISPLAY_SNIPPET_BYTES: usize = 500;
/// Upstream's Exa `objective` limit (`exa.ts`), counted in characters.
const MAX_OBJECTIVE_CHARS: usize = 4_096;
/// Queries of one call run this many at a time (`web-tool-core.ts`).
const SEARCH_QUERY_CONCURRENCY: usize = 3;
/// How often a caller waiting on a provider request looks at its
/// cancellation token.
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);
const EXA_MCP_BASIC_TOOL: &str = "web_search_exa";
const EXA_MCP_ADVANCED_TOOL: &str = "web_search_advanced_exa";
const OFFICIAL_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const OFFICIAL_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";
const SUPPORTED_PROVIDERS: [&str; 3] = ["openai", "exa", "kagi"];
const USER_AGENT: &str = "goshcoder-web-access/1.0 (+https://github.com/goshitsarch-eng/GoshCoder)";

/// A non-secret error returned by the web-search service.
///
/// Provider credentials are intentionally never retained in this value.  HTTP
/// response text is redacted against all request credential/header values
/// before it can become an error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebAccessError {
    message: String,
    status: Option<u16>,
}

impl WebAccessError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
        }
    }

    fn http(status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: Some(status),
        }
    }

    /// The safe, model-visible diagnostic.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The provider's HTTP status when the request itself was answered with
    /// a non-success status.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    fn is_cancellation(&self) -> bool {
        self.message == CANCELLED_MESSAGE
    }

    fn prefixed(self, prefix: &str) -> Self {
        if self.is_cancellation() {
            return self;
        }
        Self {
            message: format!("{prefix}: {}", self.message),
            status: self.status,
        }
    }
}

const CANCELLED_MESSAGE: &str = "web search was cancelled";

impl fmt::Display for WebAccessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for WebAccessError {}

/// Result type used by this module.  It is named separately from [`Result`],
/// which is the public cited-search result shape retained for Go/pi parity.
pub type WebAccessResult<T> = std::result::Result<T, WebAccessError>;

/// Authentication headers can override or suppress the OpenAI defaults.
///
/// `None` removes a case-insensitive matching default header, matching the
/// catalog's public auth-header convention without making this module depend
/// on the catalog implementation.
pub type ProviderHeaders = BTreeMap<String, Option<String>>;

/// OpenAI or Codex credentials supplied by the active runtime/session.
///
/// This intentionally does not implement `Debug` or `Display`: all fields
/// except `provider` can contain credentials or credential-derived values.
#[derive(Clone, Default)]
pub struct OpenAIAuth {
    /// Usually `openai` or `openai-codex`.
    pub provider: String,
    /// API key or OAuth access token.  Never log or render this value.
    pub api_key: String,
    /// Search-capable model selected by the credential resolver.
    pub model: String,
    /// Optional request-header overrides from the authenticated provider.
    pub headers: ProviderHeaders,
}

/// Resolves current OpenAI/Codex credentials for a single search.
///
/// The resolver is called for every search, allowing a surrounding session to
/// refresh OAuth tokens without coupling this module to any non-public runtime
/// state.  Resolver failures are deliberately reduced to a safe generic
/// diagnostic; an arbitrary resolver error must not be able to leak a token.
pub type ResolveOpenAIAuth = Arc<
    dyn Fn(&agent::CancellationToken) -> std::result::Result<Option<OpenAIAuth>, String>
        + Send
        + Sync
        + 'static,
>;

/// Process-environment lookup used for credentials configured as `$NAME`.
pub type EnvironmentLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync + 'static>;

/// One normalized, cited web result.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Result {
    pub title: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snippet: String,
}

/// A normalized response from a selected search route.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Response {
    pub provider: String,
    pub query: String,
    pub answer: String,
    pub results: Vec<Result>,
}

/// Controls one search.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Options {
    pub num_results: usize,
    pub recency_filter: String,
    pub domain_filter: Vec<String>,
    pub include_content: bool,
    pub provider: String,
    /// The goal the search serves.  Exa ranks API results by it, and keyless
    /// Exa receives it (or the query) as `web_search_exa`'s `objective`;
    /// other providers ignore it.
    pub objective: String,
    /// An Exa content category such as `news` or `publication`; other
    /// providers ignore it.
    pub category: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            num_results: DEFAULT_RESULTS,
            recency_filter: String::new(),
            domain_filter: Vec::new(),
            include_content: false,
            provider: String::new(),
            objective: String::new(),
            category: String::new(),
        }
    }
}

/// Chooses whether legacy Rust snake_case JSON aliases are accepted.
///
/// [`JsonCompatibility::Compatible`] is the default because the persistent
/// document is shared with the prior Go runtime, whose canonical keys are
/// camelCase.  Strict mode remains useful for callers that want to reject
/// accidental noncanonical configuration before rollout.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum JsonCompatibility {
    /// Accept only established pi/Go camelCase parameter and config names.
    Strict,
    /// Accept camelCase plus documented snake_case aliases.
    #[default]
    Compatible,
}

/// Provider endpoint overrides, primarily useful for self-hosted proxies and
/// deterministic tests.  The configured OpenAI Responses URL remains a
/// per-user `web-search.json` override, as in the Go implementation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Endpoints {
    pub openai_responses_url: String,
    pub codex_responses_url: String,
    pub exa_mcp_url: String,
    pub exa_search_url: String,
    pub kagi_search_url: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            openai_responses_url: DEFAULT_OPENAI_RESPONSES_URL.to_owned(),
            codex_responses_url: DEFAULT_CODEX_RESPONSES_URL.to_owned(),
            exa_mcp_url: DEFAULT_EXA_MCP_URL.to_owned(),
            exa_search_url: DEFAULT_EXA_SEARCH_URL.to_owned(),
            kagi_search_url: DEFAULT_KAGI_SEARCH_URL.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigFile {
    /// pi-web-access accepts a provider name or a list of them; a list is
    /// kept so a shared `web-search.json` does not fail to parse here.
    #[serde(default, deserialize_with = "provider_setting")]
    provider: Vec<String>,
    #[serde(
        default,
        alias = "search_provider",
        deserialize_with = "provider_setting"
    )]
    search_provider: Vec<String>,
    #[serde(default, alias = "openai_api_key")]
    openai_api_key: String,
    #[serde(default, alias = "openai_responses_url")]
    openai_responses_url: String,
    #[serde(default, alias = "openai_search_model")]
    openai_search_model: String,
    #[serde(default, alias = "exa_api_key")]
    exa_api_key: String,
    #[serde(default, alias = "exa_base_url")]
    exa_base_url: String,
    #[serde(default, alias = "kagi_api_key")]
    kagi_api_key: String,
    #[serde(default, alias = "kagi_base_url")]
    kagi_base_url: String,
}

impl ConfigFile {
    /// The configured default providers, lower-cased, `searchProvider` first
    /// as before.  Empty means automatic selection.
    fn configured_providers(&self) -> Vec<String> {
        let chosen = if self
            .search_provider
            .iter()
            .any(|value| !value.trim().is_empty())
        {
            &self.search_provider
        } else {
            &self.provider
        };
        chosen
            .iter()
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .collect()
    }
}

fn provider_setting<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Setting {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<Setting>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(Setting::One(value)) => vec![value],
        Some(Setting::Many(values)) => values,
    })
}

/// A service that routes one query to OpenAI/Codex, Exa, or Kagi.
///
/// No background task is started.  Configuration is re-read for each query so
/// edits to `web-search.json` take effect without restarting Ratatui.
#[derive(Clone)]
pub struct Service {
    config_path: PathBuf,
    client: Client,
    resolve_openai: Option<ResolveOpenAIAuth>,
    environment: EnvironmentLookup,
    endpoints: Endpoints,
    json_compatibility: JsonCompatibility,
}

impl Service {
    /// Constructs a service using the stable agent configuration path.
    pub fn new(resolve_openai: Option<ResolveOpenAIAuth>) -> WebAccessResult<Self> {
        Self::with_config_path(config::web_search_path(), resolve_openai)
    }

    /// Constructs a service with a caller-selected config file.
    pub fn with_config_path(
        config_path: impl Into<PathBuf>,
        resolve_openai: Option<ResolveOpenAIAuth>,
    ) -> WebAccessResult<Self> {
        // Provider requests carry API keys in headers; following a redirect
        // would hand them to whichever host the provider named.
        let client = Client::builder()
            .timeout(SEARCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| WebAccessError::new("initialize web-search HTTP client"))?;
        Ok(Self {
            config_path: config_path.into(),
            client,
            resolve_openai,
            environment: Arc::new(|name| env::var(name).ok()),
            endpoints: Endpoints::default(),
            json_compatibility: JsonCompatibility::default(),
        })
    }

    /// Replaces endpoint defaults.  Endpoints are validated before requests
    /// are sent so a malformed configured URL never reaches reqwest.
    pub fn set_endpoints(&mut self, endpoints: Endpoints) {
        self.endpoints = endpoints;
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn json_compatibility(&self) -> JsonCompatibility {
        self.json_compatibility
    }

    pub fn set_json_compatibility(&mut self, compatibility: JsonCompatibility) {
        self.json_compatibility = compatibility;
    }

    /// Configures JSON compatibility while constructing an embedded service.
    pub fn with_json_compatibility(mut self, compatibility: JsonCompatibility) -> Self {
        self.set_json_compatibility(compatibility);
        self
    }

    /// Replaces environment lookup for embedding applications and tests.
    pub fn set_environment_lookup(&mut self, environment: EnvironmentLookup) {
        self.environment = environment;
    }

    /// Returns the native `web_search` agent tool.
    pub fn tool(&self) -> agent::Tool {
        let service = self.clone();
        agent::Tool::new(
            "web_search",
            "Web Search",
            "Search the web for sources or answers with cited results. Prefer 2-4 varied \
             queries. Supports OpenAI/Codex authentication, zero-config Exa, and Kagi; the \
             configured provider is used when provider is omitted or auto.",
            web_search_schema(),
            move |cancellation, _call_id, parameters, on_update| {
                service
                    .execute_tool(&cancellation, &parameters, &on_update)
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// Executes a model-facing tool invocation.  This is public so a runtime
    /// that wraps agent tools can retain the same validation/progress behavior.
    ///
    /// Queries run up to three at a time.  As upstream (`web-tool-core.ts`)
    /// does, a failed query is reported in its own section instead of
    /// discarding the others; the call fails only when every query failed or
    /// the search was cancelled.
    pub fn execute_tool(
        &self,
        cancellation: &agent::CancellationToken,
        parameters: &BTreeMap<String, Value>,
        on_update: &agent::ToolUpdate,
    ) -> WebAccessResult<agent::ToolResult> {
        let queries = query_params(parameters, self.json_compatibility)?;
        let options = options_from_params(parameters, self.json_compatibility)?;
        let outcomes = self.run_queries(cancellation, &queries, &options, on_update)?;

        if outcomes.iter().all(std::result::Result::is_err) {
            let mut errors = outcomes
                .into_iter()
                .filter_map(std::result::Result::err)
                .collect::<Vec<_>>();
            if errors.len() == 1 {
                return Err(errors.remove(0));
            }
            let lines = queries
                .iter()
                .zip(&errors)
                .map(|(query, error)| format!("{query:?}: {error}"))
                .collect::<Vec<_>>();
            return Err(WebAccessError::new(format!(
                "every web search query failed:\n  - {}",
                lines.join("\n  - ")
            )));
        }

        let mut sections = Vec::with_capacity(outcomes.len());
        let mut details = Vec::with_capacity(outcomes.len());
        for (query, outcome) in queries.iter().zip(&outcomes) {
            match outcome {
                Ok(response) => {
                    sections.push(QuerySection::Found(response));
                    details.push(
                        serde_json::to_value(response).map_err(|_| {
                            WebAccessError::new("serialize web-search result details")
                        })?,
                    );
                }
                Err(error) => {
                    sections.push(QuerySection::Failed {
                        query,
                        error: error.message(),
                    });
                    details.push(json!({"query": query, "error": error.message()}));
                }
            }
        }
        let mut output = format_sections(&sections);
        if output.len() > MAX_TOOL_OUTPUT_BYTES {
            output = format!(
                "{}\n\n[web search output truncated at 50 KiB]",
                clip_utf8(&output, MAX_TOOL_OUTPUT_BYTES)
            );
        }
        Ok(agent::ToolResult {
            content: vec![llm::ContentBlock::text(output)],
            details: Some(Value::Array(details)),
            ..agent::ToolResult::default()
        })
    }

    /// Runs every query with at most [`SEARCH_QUERY_CONCURRENCY`] in flight,
    /// keeping each outcome in query order.  Cancellation ends the whole call.
    fn run_queries(
        &self,
        cancellation: &agent::CancellationToken,
        queries: &[String],
        options: &Options,
        on_update: &agent::ToolUpdate,
    ) -> WebAccessResult<Vec<WebAccessResult<Response>>> {
        let total = queries.len();
        let next = AtomicUsize::new(0);
        let slots = Mutex::new(
            (0..total)
                .map(|_| None)
                .collect::<Vec<Option<WebAccessResult<Response>>>>(),
        );
        thread::scope(|scope| {
            for _ in 0..SEARCH_QUERY_CONCURRENCY.min(total) {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= total || cancellation.is_cancelled() {
                            break;
                        }
                        let query = &queries[index];
                        on_update(agent::ToolResult {
                            content: vec![llm::ContentBlock::text(format!(
                                "Searching {}/{total}: {query:?}...",
                                index + 1
                            ))],
                            ..agent::ToolResult::default()
                        });
                        let outcome =
                            self.search_with_cancellation(cancellation, query, options.clone());
                        slots.lock().unwrap_or_else(|error| error.into_inner())[index] =
                            Some(outcome);
                    }
                });
            }
        });
        check_cancelled(cancellation)?;
        let slots = slots
            .into_inner()
            .unwrap_or_else(|error| error.into_inner());
        let mut outcomes = Vec::with_capacity(total);
        for slot in slots {
            let outcome = slot.unwrap_or_else(|| Err(WebAccessError::new(CANCELLED_MESSAGE)));
            if outcome.as_ref().is_err_and(WebAccessError::is_cancellation) {
                return Err(WebAccessError::new(CANCELLED_MESSAGE));
            }
            outcomes.push(outcome);
        }
        Ok(outcomes)
    }

    /// Executes one query without a caller-owned cancellation token.
    pub fn search(&self, query: impl AsRef<str>, options: Options) -> WebAccessResult<Response> {
        self.search_with_cancellation(&agent::CancellationToken::default(), query, options)
    }

    /// Executes one query with the public agent cancellation token.
    pub fn search_with_cancellation(
        &self,
        cancellation: &agent::CancellationToken,
        query: impl AsRef<str>,
        mut options: Options,
    ) -> WebAccessResult<Response> {
        check_cancelled(cancellation)?;
        let query = query.as_ref().trim();
        if query.is_empty() {
            return Err(WebAccessError::new("query is required"));
        }
        if query.len() > MAX_QUERY_BYTES {
            return Err(WebAccessError::new(format!(
                "query exceeds {MAX_QUERY_BYTES} characters"
            )));
        }
        validate_options(&options)?;
        options.num_results = normalize_count(options.num_results);

        let configuration = self.load_config()?;
        let requested = options.provider.trim().to_ascii_lowercase();
        if !requested.is_empty() && requested != "auto" {
            return self.search_provider(cancellation, &configuration, &requested, query, &options);
        }
        match configuration.configured_providers().as_slice() {
            [] => self.search_auto(cancellation, &configuration, query, &options),
            [single] if single == "auto" => {
                self.search_auto(cancellation, &configuration, query, &options)
            }
            [single] => self.search_provider(cancellation, &configuration, single, query, &options),
            providers => self.search_configured_list(
                cancellation,
                &configuration,
                providers,
                query,
                &options,
            ),
        }
    }

    /// A configured provider list is tried in order until one answers.
    /// pi-web-access shares this file format and has many more providers, so
    /// names this adaptation does not implement are skipped rather than
    /// failing every search; a list naming none of them selects automatically.
    fn search_configured_list(
        &self,
        cancellation: &agent::CancellationToken,
        configuration: &ConfigFile,
        providers: &[String],
        query: &str,
        options: &Options,
    ) -> WebAccessResult<Response> {
        let mut chain: Vec<&str> = Vec::new();
        for provider in providers {
            let provider = provider.as_str();
            if (provider == "auto" || SUPPORTED_PROVIDERS.contains(&provider))
                && !chain.contains(&provider)
            {
                chain.push(provider);
            }
        }
        if chain.is_empty() {
            return self.search_auto(cancellation, configuration, query, options);
        }
        let mut diagnostics = Vec::new();
        for provider in chain {
            let outcome = if provider == "auto" {
                self.search_auto(cancellation, configuration, query, options)
            } else {
                self.search_provider(cancellation, configuration, provider, query, options)
            };
            match outcome {
                Ok(response) => return Ok(response),
                Err(error) => {
                    check_cancelled(cancellation)?;
                    diagnostics.push(format!("{provider}: {error}"));
                }
            }
        }
        Err(WebAccessError::new(format!(
            "configured web search providers failed:\n  - {}",
            diagnostics.join("\n  - ")
        )))
    }

    /// Automatic selection follows pi-web-access's `search()` in
    /// `gemini-search.ts`: OpenAI first only for a ChatGPT/Codex subscription,
    /// then Exa (keyed, or the keyless MCP endpoint), then OpenAI if it was
    /// not tried first, then Kagi when a key is configured.  Upstream decides
    /// "subscription" from the session's active model; this module only sees
    /// the resolved credential, so a resolved `openai-codex` login stands in
    /// for it, and an OpenAI API key no longer spends paid credits ahead of
    /// free Exa.  Filters and result counts no longer steer the order
    /// (upstream #426).  Cancellation stops the chain instead of falling
    /// through; a timeout or provider error moves on.
    fn search_auto(
        &self,
        cancellation: &agent::CancellationToken,
        configuration: &ConfigFile,
        query: &str,
        options: &Options,
    ) -> WebAccessResult<Response> {
        let mut diagnostics = Vec::new();
        let mut openai = match self.resolve_openai(cancellation, configuration) {
            Ok(auth) => auth,
            Err(error) => {
                check_cancelled(cancellation)?;
                diagnostics.push(format!("OpenAI: {error}"));
                None
            }
        };

        if openai.as_ref().is_some_and(is_subscription_auth)
            && let Some(auth) = openai.take()
        {
            match self.search_openai(cancellation, configuration, auth, query, options) {
                Ok(response) => return Ok(response),
                Err(error) => {
                    check_cancelled(cancellation)?;
                    diagnostics.push(format!("OpenAI: {error}"));
                }
            }
        }

        match self.search_exa(cancellation, configuration, query, options) {
            Ok(response) => return Ok(response),
            Err(error) => {
                check_cancelled(cancellation)?;
                diagnostics.push(format!("Exa: {error}"));
            }
        }

        if let Some(auth) = openai.take() {
            match self.search_openai(cancellation, configuration, auth, query, options) {
                Ok(response) => return Ok(response),
                Err(error) => {
                    check_cancelled(cancellation)?;
                    diagnostics.push(format!("OpenAI: {error}"));
                }
            }
        }

        if !self
            .credential(&configuration.kagi_api_key, "KAGI_API_KEY")
            .is_empty()
        {
            match self.search_kagi(cancellation, configuration, query, options) {
                Ok(response) => return Ok(response),
                Err(error) => {
                    check_cancelled(cancellation)?;
                    diagnostics.push(format!("Kagi: {error}"));
                }
            }
        }

        Err(WebAccessError::new(format!(
            "automatic web search failed:\n  - {}",
            diagnostics.join("\n  - ")
        )))
    }

    fn search_provider(
        &self,
        cancellation: &agent::CancellationToken,
        configuration: &ConfigFile,
        provider: &str,
        query: &str,
        options: &Options,
    ) -> WebAccessResult<Response> {
        match provider {
            "openai" => match self.resolve_openai(cancellation, configuration)? {
                Some(auth) => self.search_openai(cancellation, configuration, auth, query, options),
                None => Err(WebAccessError::new(format!(
                    "OpenAI web search is unavailable; log in to openai-codex, set \
                     OPENAI_API_KEY, or configure openaiApiKey in {}",
                    self.config_path.display()
                ))),
            },
            "exa" => self.search_exa(cancellation, configuration, query, options),
            "kagi" => self.search_kagi(cancellation, configuration, query, options),
            other => Err(WebAccessError::new(format!(
                "unsupported web search provider {other:?} (use auto, openai, exa, or kagi)"
            ))),
        }
    }

    fn search_exa(
        &self,
        cancellation: &agent::CancellationToken,
        configuration: &ConfigFile,
        query: &str,
        options: &Options,
    ) -> WebAccessResult<Response> {
        let api_key = self.credential(&configuration.exa_api_key, "EXA_API_KEY");
        if api_key.is_empty() {
            self.search_exa_mcp(cancellation, query, options)
        } else {
            let endpoint = self.exa_search_url(configuration)?;
            self.search_exa_api(cancellation, &endpoint, &api_key, query, options)
        }
    }

    /// Keyless Exa through its public MCP endpoint (`exa.ts`).  A plain
    /// search uses `web_search_exa`, which takes only the query, result count
    /// and objective.  Filters, page text and categories need
    /// `web_search_advanced_exa` (the same free tier), which applies them as
    /// real parameters.  If the advanced call itself fails (not every
    /// deployment exposes it), the filters degrade into query text on the
    /// basic tool; an advanced reply that cannot be read is not retried,
    /// because the retry would silently drop the filters.
    fn search_exa_mcp(
        &self,
        cancellation: &agent::CancellationToken,
        query: &str,
        options: &Options,
    ) -> WebAccessResult<Response> {
        // Exa's current `web_search_exa` schema lists `objective` as
        // required.  Upstream still omits it; sending the caller's objective,
        // or the query, keeps keyless search working if Exa enforces it.
        let objective = if options.objective.trim().is_empty() {
            query
        } else {
            options.objective.trim()
        };
        let basic = Map::from_iter([
            (
                "query".to_owned(),
                Value::String(constrained_query(query, options)),
            ),
            ("numResults".to_owned(), Value::from(options.num_results)),
            ("objective".to_owned(), Value::String(objective.to_owned())),
        ]);
        let filtered = options.include_content
            || !options.recency_filter.is_empty()
            || !options.domain_filter.is_empty()
            || !options.category.trim().is_empty();
        let text = if filtered {
            match self.call_exa_mcp(
                cancellation,
                EXA_MCP_ADVANCED_TOOL,
                exa_advanced_arguments(query, options),
            ) {
                Ok(text) => text,
                Err(_) => {
                    check_cancelled(cancellation)?;
                    self.call_exa_mcp(cancellation, EXA_MCP_BASIC_TOOL, basic)?
                }
            }
        } else {
            self.call_exa_mcp(cancellation, EXA_MCP_BASIC_TOOL, basic)?
        };
        let results = parse_exa_mcp_results(&text, options.num_results)?;
        Ok(Response {
            provider: "exa".to_owned(),
            query: query.to_owned(),
            answer: answer_from_results(&results),
            results,
        })
    }

    fn call_exa_mcp(
        &self,
        cancellation: &agent::CancellationToken,
        tool: &str,
        arguments: Map<String, Value>,
    ) -> WebAccessResult<String> {
        let mut endpoint = parse_http_url(&self.endpoints.exa_mcp_url, "Exa MCP URL")?;
        endpoint.query_pairs_mut().append_pair("tools", tool);
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": arguments,
            }
        });
        let headers = BTreeMap::from([
            (
                "Accept".to_owned(),
                "application/json, text/event-stream".to_owned(),
            ),
            ("x-exa-source".to_owned(), EXA_CLIENT_NAME.to_owned()),
        ]);
        let raw = self
            .do_json(
                cancellation,
                Method::POST,
                endpoint.as_str(),
                &body,
                &headers,
                &[],
            )
            .map_err(|error| {
                if error.status() == Some(429) {
                    exa_rate_limit_error()
                } else {
                    error
                }
            })?;
        parse_exa_mcp_envelope(&raw)
    }

    fn search_exa_api(
        &self,
        cancellation: &agent::CancellationToken,
        endpoint: &str,
        api_key: &str,
        query: &str,
        options: &Options,
    ) -> WebAccessResult<Response> {
        let mut body = Map::from_iter([
            ("query".to_owned(), Value::String(query.to_owned())),
            ("type".to_owned(), Value::String("auto".to_owned())),
            ("numResults".to_owned(), Value::from(options.num_results)),
            ("contents".to_owned(), json!({"highlights": true})),
        ]);
        if options.include_content {
            body.insert(
                "contents".to_owned(),
                json!({"highlights": true, "text": true}),
            );
        }
        if !options.objective.trim().is_empty() {
            body.insert(
                "objective".to_owned(),
                Value::String(options.objective.trim().to_owned()),
            );
        }
        apply_exa_filters(&mut body, options);
        let headers = BTreeMap::from([
            ("x-api-key".to_owned(), api_key.to_owned()),
            ("x-exa-integration".to_owned(), EXA_CLIENT_NAME.to_owned()),
        ]);
        let secrets = secrets_for(&headers, Some(api_key));
        let raw = self.do_json(
            cancellation,
            Method::POST,
            endpoint,
            &Value::Object(body),
            &headers,
            &secrets,
        )?;
        let payload: Value = serde_json::from_slice(&raw)
            .map_err(|_| WebAccessError::new("invalid JSON from the Exa API"))?;
        let results = exa_api_results(&payload, options.num_results);
        if results.is_empty() {
            return Err(WebAccessError::new("no results from the Exa API"));
        }
        Ok(Response {
            provider: "exa".to_owned(),
            query: query.to_owned(),
            answer: answer_from_results(&results),
            results,
        })
    }

    fn search_kagi(
        &self,
        cancellation: &agent::CancellationToken,
        configuration: &ConfigFile,
        query: &str,
        options: &Options,
    ) -> WebAccessResult<Response> {
        let api_key = self.credential(&configuration.kagi_api_key, "KAGI_API_KEY");
        if api_key.is_empty() {
            return Err(WebAccessError::new(format!(
                "no Kagi API key; set KAGI_API_KEY or kagiApiKey in {}",
                self.config_path.display()
            )));
        }
        let endpoint = self.kagi_search_url(configuration)?;
        let headers = BTreeMap::from([
            ("Authorization".to_owned(), format!("Bearer {api_key}")),
            ("Accept".to_owned(), "application/json".to_owned()),
        ]);
        let secrets = secrets_for(&headers, Some(&api_key));
        let raw = self.do_json(
            cancellation,
            Method::POST,
            &endpoint,
            &json!({"query": query, "limit": options.num_results}),
            &headers,
            &secrets,
        )?;
        let payload: Value = serde_json::from_slice(&raw)
            .map_err(|_| WebAccessError::new("invalid JSON from the Kagi API"))?;
        if let Some(error) = kagi_error(&payload).filter(|error| !error.is_empty()) {
            return Err(WebAccessError::new(format!(
                "error from the Kagi API: {}",
                redact_many(&error, &secrets)
            )));
        }
        let mut results = Vec::new();
        if let Some(data) = kagi_data(&payload) {
            append_kagi_results(data, &mut results, options.num_results);
        }
        if results.is_empty() {
            return Err(WebAccessError::new("no results from the Kagi API"));
        }
        Ok(Response {
            provider: "kagi".to_owned(),
            query: query.to_owned(),
            answer: answer_from_results(&results),
            results,
        })
    }

    /// Exa API endpoint.  `EXA_BASE_URL` or `exaBaseUrl` names a gateway root
    /// (upstream `resolveApiBaseUrl`, environment first) under which
    /// `/search` is requested; otherwise the built-in endpoint is used.
    fn exa_search_url(&self, configuration: &ConfigFile) -> WebAccessResult<String> {
        Ok(
            match self.gateway_base_url(
                "EXA_BASE_URL",
                &configuration.exa_base_url,
                "exaBaseUrl",
            )? {
                Some(base) => format!("{base}/search"),
                None => self.endpoints.exa_search_url.clone(),
            },
        )
    }

    /// Kagi Search endpoint.  As upstream `resolveProviderApiUrl` does, a
    /// `KAGI_BASE_URL`/`kagiBaseUrl` gateway root keeps Kagi's own API path.
    fn kagi_search_url(&self, configuration: &ConfigFile) -> WebAccessResult<String> {
        Ok(
            match self.gateway_base_url(
                "KAGI_BASE_URL",
                &configuration.kagi_base_url,
                "kagiBaseUrl",
            )? {
                Some(base) => format!("{base}/api/v1/search"),
                None => self.endpoints.kagi_search_url.clone(),
            },
        )
    }

    fn gateway_base_url(
        &self,
        environment_name: &str,
        configured: &str,
        config_key: &str,
    ) -> WebAccessResult<Option<String>> {
        let from_environment = self.environment(environment_name);
        let (value, source) = if !from_environment.trim().is_empty() {
            (from_environment, environment_name.to_owned())
        } else if !configured.trim().is_empty() {
            (
                configured.to_owned(),
                format!("{config_key} in {}", self.config_path.display()),
            )
        } else {
            return Ok(None);
        };
        validate_gateway_base_url(&value)
            .map(Some)
            .map_err(|problem| WebAccessError::new(format!("{source} {problem}")))
    }

    /// Searches with already-resolved OpenAI/Codex credentials.
    fn search_openai(
        &self,
        cancellation: &agent::CancellationToken,
        configuration: &ConfigFile,
        mut auth: OpenAIAuth,
        query: &str,
        options: &Options,
    ) -> WebAccessResult<Response> {
        auth.api_key = auth.api_key.trim().to_owned();
        if auth.api_key.is_empty() {
            return Err(WebAccessError::new("OpenAI credentials are empty"));
        }

        let codex = auth.provider.trim().eq_ignore_ascii_case("openai-codex")
            || is_codex_jwt(&auth.api_key);
        let endpoint = if codex {
            self.endpoints.codex_responses_url.clone()
        } else if configuration.openai_responses_url.trim().is_empty() {
            self.endpoints.openai_responses_url.clone()
        } else {
            parse_http_url(
                configuration.openai_responses_url.trim(),
                "openaiResponsesUrl",
            )?
            .to_string()
        };
        let model = first_nonempty(&[
            &configuration.openai_search_model,
            &auth.model,
            DEFAULT_SEARCH_MODEL,
        ])
        .to_owned();
        let mut headers = BTreeMap::from([
            (
                "Authorization".to_owned(),
                format!("Bearer {}", auth.api_key),
            ),
            (
                "OpenAI-Beta".to_owned(),
                "responses=experimental".to_owned(),
            ),
        ]);
        for (name, value) in &auth.headers {
            match value {
                Some(value) => insert_header_fold(&mut headers, name, value),
                None => delete_header_fold(&mut headers, name),
            }
        }
        if codex {
            if let Some(account_id) = codex_account_id(&auth.api_key) {
                insert_header_fold(&mut headers, "chatgpt-account-id", &account_id);
            }
            insert_header_fold(&mut headers, "originator", CODEX_ORIGINATOR);
        }
        let body = json!({
            "model": model,
            "instructions": build_openai_instructions(options),
            "input": [{
                "role": "user",
                "content": [{"type": "input_text", "text": query}],
            }],
            "tools": [build_openai_web_tool(options)],
            "include": ["web_search_call.action.sources"],
            "store": false,
            "stream": true,
            "tool_choice": "required",
            "parallel_tool_calls": true,
        });
        let secrets = secrets_for(&headers, Some(&auth.api_key));
        let raw = self
            .do_json(
                cancellation,
                Method::POST,
                &endpoint,
                &body,
                &headers,
                &secrets,
            )
            .map_err(|error| error.prefixed("OpenAI web search"))?;
        let parsed = parse_openai_output(&raw).map_err(|error| WebAccessError {
            message: redact_many(&error.message, &secrets),
            status: error.status,
        })?;
        // A reply with no hosted search is the model answering from memory,
        // which is not a cited web search (upstream `openai-search.ts`); auto
        // mode moves on to the next provider.
        if !parsed.web_search_call_seen {
            return Err(WebAccessError::new(
                "OpenAI web search returned no web_search_call",
            ));
        }
        let answer = openai_answer(&parsed.output);
        let results = openai_results(&parsed.output, options.num_results);
        if answer.is_empty() && results.is_empty() {
            return Err(WebAccessError::new(
                "OpenAI web search returned no answer or sources",
            ));
        }
        Ok(Response {
            provider: "openai".to_owned(),
            query: query.to_owned(),
            answer,
            results,
        })
    }

    fn resolve_openai(
        &self,
        cancellation: &agent::CancellationToken,
        configuration: &ConfigFile,
    ) -> WebAccessResult<Option<OpenAIAuth>> {
        check_cancelled(cancellation)?;
        let mut resolver_failed = false;
        if let Some(resolve_openai) = &self.resolve_openai {
            match resolve_openai(cancellation) {
                Ok(Some(auth)) if !auth.api_key.trim().is_empty() => return Ok(Some(auth)),
                Ok(_) => {}
                // A resolver owns arbitrary external/provider errors.  Do not
                // repeat their text because it could contain a bearer token.
                Err(_) => resolver_failed = true,
            }
        }
        let api_key = self.credential(&configuration.openai_api_key, "OPENAI_API_KEY");
        if !api_key.is_empty() {
            return Ok(Some(OpenAIAuth {
                provider: "openai".to_owned(),
                api_key,
                model: first_nonempty(&[&configuration.openai_search_model, DEFAULT_SEARCH_MODEL])
                    .to_owned(),
                headers: ProviderHeaders::new(),
            }));
        }
        if resolver_failed {
            return Err(WebAccessError::new("resolve OpenAI credentials failed"));
        }
        Ok(None)
    }

    fn load_config(&self) -> WebAccessResult<ConfigFile> {
        if self.config_path.as_os_str().is_empty() {
            return Ok(ConfigFile::default());
        }
        let mut file = match File::open(&self.config_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ConfigFile::default());
            }
            Err(_) => {
                return Err(WebAccessError::new(format!(
                    "read web search config: {}",
                    self.config_path.display()
                )));
            }
        };
        let contents = read_bounded(&mut file, MAX_CONFIG_BYTES)
            .map_err(|_| WebAccessError::new("read web search config"))?;
        if contents.len() > MAX_CONFIG_BYTES {
            return Err(WebAccessError::new("web search config exceeds 1 MiB"));
        }
        if contents.iter().all(u8::is_ascii_whitespace) {
            return Ok(ConfigFile::default());
        }
        let document: Value = serde_json::from_slice(&contents).map_err(|_| {
            WebAccessError::new(format!(
                "parse {}: invalid JSON",
                self.config_path.display()
            ))
        })?;
        let Some(object) = document.as_object() else {
            return Err(WebAccessError::new(format!(
                "parse {}: web search config must be a JSON object",
                self.config_path.display()
            )));
        };
        if self.json_compatibility == JsonCompatibility::Strict {
            for alias in [
                "search_provider",
                "openai_api_key",
                "openai_responses_url",
                "openai_search_model",
                "exa_api_key",
                "exa_base_url",
                "kagi_api_key",
                "kagi_base_url",
            ] {
                if object.contains_key(alias) {
                    return Err(WebAccessError::new(format!(
                        "parse {}: {alias:?} requires compatible JSON mode",
                        self.config_path.display()
                    )));
                }
            }
        }
        serde_json::from_value(document).map_err(|_| {
            WebAccessError::new(format!(
                "parse {}: invalid web search configuration",
                self.config_path.display()
            ))
        })
    }

    fn credential(&self, configured: &str, environment_name: &str) -> String {
        let mut value = configured.trim().to_owned();
        if value.starts_with("${") && value.ends_with('}') {
            value = self.environment(&value[2..value.len().saturating_sub(1)]);
        } else if let Some(name) = value.strip_prefix('$') {
            value = self.environment(name);
        }
        if value.trim().is_empty() {
            value = self.environment(environment_name);
        }
        value.trim().to_owned()
    }

    fn environment(&self, name: &str) -> String {
        (self.environment)(name).unwrap_or_default()
    }

    /// Sends one provider request and returns its bounded body.
    ///
    /// The blocking request runs on a helper thread while this thread polls
    /// the cancellation token, so an abort returns at once instead of after
    /// up to [`SEARCH_TIMEOUT`] (upstream aborts its `fetch` through an
    /// `AbortSignal`).  A helper abandoned this way finishes on its own: the
    /// client timeout bounds it, and its body reader watches the same token
    /// and stops at the next chunk.
    fn do_json(
        &self,
        cancellation: &agent::CancellationToken,
        method: Method,
        endpoint: &str,
        body: &Value,
        headers: &BTreeMap<String, String>,
        secrets: &[String],
    ) -> WebAccessResult<Vec<u8>> {
        check_cancelled(cancellation)?;
        let endpoint = parse_http_url(endpoint, "search provider URL")?;
        let encoded = serde_json::to_vec(body)
            .map_err(|_| WebAccessError::new("serialize web-search request"))?;
        let mut request = self
            .client
            .request(method, endpoint)
            .header("Content-Type", "application/json")
            .header("User-Agent", USER_AGENT)
            .body(encoded);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        // reqwest can include the endpoint in its errors.  Do not expose a
        // configured endpoint's query string, which may itself be secret.
        let request = request
            .build()
            .map_err(|_| WebAccessError::new("build web search request failed"))?;
        let client = self.client.clone();
        let worker_cancellation = cancellation.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("web-search-request".to_owned())
            .spawn(move || {
                let outcome = client
                    .execute(request)
                    .map_err(|error| request_error(&error))
                    .and_then(|response| {
                        let status = response.status().as_u16();
                        read_response_bounded(response, &worker_cancellation)
                            .map(|raw| (status, raw))
                    });
                let _ = sender.send(outcome);
            })
            .map_err(|_| WebAccessError::new("start web search request failed"))?;
        let (status, raw) = await_request(&receiver, cancellation)?;
        if !(200..300).contains(&status) {
            let message = compact_text(&redact_many(&String::from_utf8_lossy(&raw), secrets), 300);
            return Err(WebAccessError::http(
                status,
                if message.is_empty() {
                    format!("HTTP {status}")
                } else {
                    format!("HTTP {status}: {message}")
                },
            ));
        }
        Ok(raw)
    }
}

/// Waits for a request helper while watching the cancellation token.
fn await_request<T>(
    receiver: &mpsc::Receiver<WebAccessResult<T>>,
    cancellation: &agent::CancellationToken,
) -> WebAccessResult<T> {
    loop {
        check_cancelled(cancellation)?;
        match receiver.recv_timeout(CANCELLATION_POLL_INTERVAL) {
            Ok(outcome) => {
                check_cancelled(cancellation)?;
                return outcome;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(WebAccessError::new(
                    "web search request worker stopped unexpectedly",
                ));
            }
        }
    }
}

fn request_error(error: &reqwest::Error) -> WebAccessError {
    if error.is_timeout() {
        WebAccessError::new(format!(
            "web search request timed out after {} s",
            SEARCH_TIMEOUT.as_secs()
        ))
    } else {
        WebAccessError::new("web search request failed")
    }
}

/// Whether `auth` draws on a ChatGPT subscription (a Codex login, or a
/// ChatGPT access token), which upstream searches with before free Exa.
fn is_subscription_auth(auth: &OpenAIAuth) -> bool {
    auth.provider.trim().eq_ignore_ascii_case("openai-codex") || is_codex_jwt(auth.api_key.trim())
}

/// Whether `base_url` is the official API base for an OpenAI search
/// credential provider (`openai` or `openai-codex`).
///
/// This module sends `openai` credentials to `api.openai.com` and
/// `openai-codex` credentials to the Codex Responses endpoint.  A credential
/// whose provider points somewhere else (a gateway or proxy route) belongs to
/// that destination, so upstream (`openai-search.ts` `resolvePiAuth`, #370)
/// refuses to pair it with the official endpoint; callers resolving
/// credentials should skip it.
pub fn is_official_openai_base_url(provider_id: &str, base_url: &str) -> bool {
    let expected = match provider_id {
        "openai" => OFFICIAL_OPENAI_BASE_URL,
        "openai-codex" => OFFICIAL_CODEX_BASE_URL,
        _ => return false,
    };
    Url::parse(base_url.trim()).is_ok_and(|url| url.as_str().trim_end_matches('/') == expected)
}

/// Picks the model that runs hosted web search from a provider's model ids,
/// as upstream `pickSearchModel` (`openai-search.ts`) does: ids with a `pro`
/// or `ultra` price-tier segment are excluded, the rest are compared
/// numerically newest first (so `gpt-5.10` precedes `gpt-5.9`), and the
/// low-cost `luna` tier wins, then a bare `gpt-N[.N]`, then any `gpt-N…` id.
pub fn pick_search_model<'a>(ids: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut candidates = ids
        .into_iter()
        .filter(|id| {
            !id.split('-')
                .any(|segment| segment == "pro" || segment == "ultra")
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| natural_cmp(right, left));
    let preferences: [fn(&str) -> bool; 3] = [
        |id| id.contains("luna"),
        is_bare_gpt_version,
        |id| {
            id.strip_prefix("gpt-")
                .and_then(|rest| rest.chars().next())
                .is_some_and(|first| first.is_ascii_digit())
        },
    ];
    preferences
        .iter()
        .find_map(|prefers| candidates.iter().find(|id| prefers(id)))
        .or_else(|| candidates.first())
        .map(|id| (*id).to_owned())
}

fn is_bare_gpt_version(id: &str) -> bool {
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    let Some(version) = id.strip_prefix("gpt-") else {
        return false;
    };
    match version.split_once('.') {
        Some((major, minor)) => digits(major) && digits(minor),
        None => digits(version),
    }
}

/// Orders strings with embedded numbers by value, like JavaScript's
/// `localeCompare(…, { numeric: true })` on these ASCII model ids.
fn natural_cmp(left: &str, right: &str) -> CmpOrdering {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        if left[i].is_ascii_digit() && right[j].is_ascii_digit() {
            let start_i = i;
            while i < left.len() && left[i].is_ascii_digit() {
                i += 1;
            }
            let start_j = j;
            while j < right.len() && right[j].is_ascii_digit() {
                j += 1;
            }
            let a = trim_leading_zeros(&left[start_i..i]);
            let b = trim_leading_zeros(&right[start_j..j]);
            let ordering = a.len().cmp(&b.len()).then_with(|| a.cmp(b));
            if ordering != CmpOrdering::Equal {
                return ordering;
            }
        } else {
            let ordering = left[i].cmp(&right[j]);
            if ordering != CmpOrdering::Equal {
                return ordering;
            }
            i += 1;
            j += 1;
        }
    }
    (left.len() - i).cmp(&(right.len() - j))
}

fn trim_leading_zeros(digits: &[u8]) -> &[u8] {
    let first = digits
        .iter()
        .position(|digit| *digit != b'0')
        .unwrap_or(digits.len());
    &digits[first..]
}

/// Validates a provider gateway root as upstream `resolveApiBaseUrl` does:
/// API keys travel to it, so it must be HTTPS (plain HTTP only on this
/// machine) and must not carry credentials, a query or a fragment.
fn validate_gateway_base_url(value: &str) -> std::result::Result<String, &'static str> {
    const ABSOLUTE: &str = "must be an absolute HTTPS URL (plain HTTP only for a loopback host)";
    let url = Url::parse(value.trim()).map_err(|_| ABSOLUTE)?;
    let loopback = match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => return Err(ABSOLUTE),
    };
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback)) {
        return Err(ABSOLUTE);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("must not include credentials");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("must not include query parameters or fragments");
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn exa_rate_limit_error() -> WebAccessError {
    WebAccessError::http(
        429,
        "Exa's free MCP search hit its rate limit; set EXA_API_KEY or exaApiKey in \
         web-search.json for unthrottled Exa search",
    )
}

/// JSON Schema exposed by the native `web_search` tool.
pub fn web_search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": "Single search query. Prefer queries for broad research."
            },
            "queries": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Multiple varied search queries, run up to three at a time."
            },
            "objective": {
                "type": "string",
                "maxLength": MAX_OBJECTIVE_CHARS,
                "description": "The goal the search serves; Exa ranks results by it"
            },
            "numResults": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_RESULTS,
                "description": "Results per query (default 5)"
            },
            "includeContent": {
                "type": "boolean",
                "description": "Ask providers that support it to include fuller result text"
            },
            "recencyFilter": {
                "type": "string",
                "enum": ["day", "week", "month", "year"],
                "description": "Filter by recency"
            },
            "domainFilter": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Limit to domains; prefix a domain with - to exclude it"
            },
            "category": {
                "type": "string",
                "description": "Exa only: a content category such as news, publication, or company"
            },
            "provider": {
                "type": "string",
                "enum": ["auto", "openai", "exa", "kagi"],
                "description": "Override the configured search provider"
            },
            "workflow": {
                "type": "string",
                "enum": ["none", "summary-review", "auto-summary"],
                "description": "Accepted for pi-web-access compatibility; native GoshCoder returns results directly"
            }
        }
    })
}

/// Parses the Exa MCP JSON-RPC result from either a direct JSON response or
/// SSE `data:` records.
pub fn parse_exa_mcp_envelope(raw: &[u8]) -> WebAccessResult<String> {
    let mut candidates = Vec::new();
    for line in String::from_utf8_lossy(raw).lines() {
        let line = line.trim();
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            if !data.is_empty() {
                candidates.push(data.as_bytes().to_vec());
            }
        }
    }
    candidates.push(raw.to_vec());

    for candidate in candidates {
        let Ok(envelope) = serde_json::from_slice::<Value>(&candidate) else {
            continue;
        };
        if let Some(error) = envelope.get("error").and_then(Value::as_object) {
            let code = error
                .get("code")
                .map(Value::to_string)
                .unwrap_or_else(|| "unknown".to_owned())
                .trim_matches('"')
                .to_owned();
            let message = string_value(error.get("message"));
            return Err(WebAccessError::new(format!(
                "error {code} from Exa MCP: {message}"
            )));
        }
        let Some(result) = envelope.get("result").and_then(Value::as_object) else {
            continue;
        };
        // The free endpoint answers a rate limit with HTTP 200, this flag and
        // advice text rather than a 429 (upstream `exa.ts`, #638).
        if result
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|meta| meta.get("ai.exa/rateLimited"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Err(exa_rate_limit_error());
        }
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        for content in result
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(content) = content.as_object() else {
                continue;
            };
            if content.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let text = string_value(content.get("text"));
            if text.is_empty() {
                continue;
            }
            if is_error {
                return Err(WebAccessError::new(compact_text(&text, 500)));
            }
            return Ok(text);
        }
    }
    Err(WebAccessError::new("empty response from Exa MCP"))
}

/// Parses Exa MCP's text representation into safe normalized citations.
pub fn parse_exa_text_results(text: &str, limit: usize) -> Vec<Result> {
    if limit == 0 {
        return Vec::new();
    }
    let starts = title_line_starts(text);
    let mut results = Vec::with_capacity(starts.len().min(limit));
    for (index, start) in starts.iter().copied().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(text.len());
        let block = text[start..end].trim();
        let mut lines = block.lines();
        let Some(first_line) = lines.next() else {
            continue;
        };
        let title = first_line
            .strip_prefix("Title:")
            .unwrap_or(first_line)
            .trim()
            .to_owned();
        // Metadata is read from the header only, before the page text, so a
        // `URL:` line quoted in a page cannot replace the citation (upstream
        // `parseMcpResults` reads its header fields the same way).
        let mut url = String::new();
        let mut content = Vec::new();
        let mut in_content = false;
        for line in lines {
            if in_content {
                content.push(line);
                continue;
            }
            let line = line.trim();
            if let Some(rest) = line
                .strip_prefix("Text:")
                .or_else(|| line.strip_prefix("Highlights:"))
            {
                in_content = true;
                // `Text: …` carries its first line of page text inline.
                if !rest.trim().is_empty() {
                    content.push(rest);
                }
            } else if url.is_empty()
                && let Some(value) = line.strip_prefix("URL:")
            {
                url = value.trim().to_owned();
            }
        }
        // Exa separates results with a `---` line.
        while content
            .last()
            .is_some_and(|line| matches!(line.trim(), "" | "---"))
        {
            content.pop();
        }
        let snippet = content.join(" ");
        if let Some(result) = normalize_result(title, url, snippet, MAX_SNIPPET_BYTES) {
            results.push(result);
            if results.len() >= limit {
                break;
            }
        }
    }
    results
}

/// Reads a keyless Exa MCP reply: `web_search_advanced_exa` returns Exa's
/// search JSON, `web_search_exa` a formatted text block.
fn parse_exa_mcp_results(text: &str, limit: usize) -> WebAccessResult<Vec<Result>> {
    if let Ok(payload) = serde_json::from_str::<Value>(text.trim())
        && payload.get("results").is_some_and(Value::is_array)
    {
        let results = exa_api_results(&payload, limit);
        if results.is_empty() {
            return Err(WebAccessError::new("no results from Exa MCP"));
        }
        return Ok(results);
    }
    let results = parse_exa_text_results(text, limit);
    if results.is_empty() {
        // Show what Exa sent, so a changed reply is diagnosable (#638).
        return Err(WebAccessError::new(format!(
            "Exa MCP returned no parseable results: {}",
            compact_text(text, 200)
        )));
    }
    Ok(results)
}

/// Normalizes the `results` of Exa's search JSON, preferring highlights over
/// page text for the snippet.
fn exa_api_results(payload: &Value, limit: usize) -> Vec<Result> {
    let mut results = Vec::new();
    for item in payload
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(record) = item.as_object() else {
            continue;
        };
        let snippet = record
            .get("highlights")
            .and_then(Value::as_array)
            .map(|highlights| {
                highlights
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|highlights| !highlights.trim().is_empty())
            .unwrap_or_else(|| string_value(record.get("text")));
        if let Some(result) = normalize_result(
            string_value(record.get("title")),
            string_value(record.get("url")),
            snippet,
            MAX_SNIPPET_BYTES,
        ) {
            results.push(result);
            if results.len() >= limit {
                break;
            }
        }
    }
    results
}

/// Arguments for keyless `web_search_advanced_exa`, following upstream
/// `exaSearchArgs` plus highlights and a page-text budget.
fn exa_advanced_arguments(query: &str, options: &Options) -> Map<String, Value> {
    let mut arguments = Map::from_iter([
        ("query".to_owned(), Value::String(query.to_owned())),
        ("type".to_owned(), Value::String("auto".to_owned())),
        ("numResults".to_owned(), Value::from(options.num_results)),
    ]);
    apply_exa_filters(&mut arguments, options);
    arguments.insert("enableHighlights".to_owned(), Value::Bool(true));
    arguments.insert(
        "textMaxCharacters".to_owned(),
        Value::from(if options.include_content {
            50_000
        } else {
            3_000
        }),
    );
    arguments
}

/// Output items of one Responses API call, and whether a hosted web search
/// ran in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedOpenAIOutput {
    pub output: Vec<Value>,
    pub web_search_call_seen: bool,
}

/// Parses direct JSON or the Responses API's SSE output records.
///
/// A stream can fail with HTTP 200: a terminal `error` event, or a
/// `response.failed`/`response.*` record carrying `error`, holds the real
/// cause (such as a usage limit), and any output parsed before it is not a
/// successful search.  Such a stream is reported as that error, as upstream
/// does (`openai-search.ts`, #505).
pub fn parse_openai_output(raw: &[u8]) -> WebAccessResult<ParsedOpenAIOutput> {
    let trimmed = trim_ascii(raw);
    if trimmed.starts_with(b"{") || trimmed.starts_with(b"[") {
        let parsed: Value = serde_json::from_slice(trimmed)
            .map_err(|_| WebAccessError::new("OpenAI API returned invalid JSON"))?;
        let output = match parsed {
            Value::Array(items) => items,
            Value::Object(mut response) => match response.remove("output") {
                Some(Value::Array(items)) => items,
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        let web_search_call_seen = output.iter().any(is_web_search_call);
        return Ok(ParsedOpenAIOutput {
            output,
            web_search_call_seen,
        });
    }

    let mut items = Vec::new();
    let mut completed: Option<Map<String, Value>> = None;
    let mut web_search_call_seen = false;
    let mut stream_error: Option<OpenAIStreamError> = None;
    for line in String::from_utf8_lossy(raw).lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "error" && stream_error.is_none() {
            stream_error = Some(match event.get("error") {
                Some(Value::Object(error)) => OpenAIStreamError::from_object(error),
                Some(Value::String(message)) => OpenAIStreamError {
                    code: string_value(event.get("code")),
                    message: message.clone(),
                    ..OpenAIStreamError::default()
                },
                _ => OpenAIStreamError {
                    code: string_value(event.get("code")),
                    message: string_value(event.get("message")),
                    ..OpenAIStreamError::default()
                },
            });
        }
        if kind.starts_with("response.web_search_call") {
            web_search_call_seen = true;
        }
        if kind == "response.output_item.done"
            && let Some(item) = event.get("item")
        {
            web_search_call_seen |= is_web_search_call(item);
            items.push(item.clone());
        }
        if matches!(
            kind,
            "response.failed" | "response.incomplete" | "response.done" | "response.completed"
        ) && let Some(Value::Object(response)) = event.get("response")
        {
            if stream_error.is_none()
                && let Some(Value::Object(error)) = response.get("error")
            {
                stream_error = Some(OpenAIStreamError::from_object(error));
            }
            // A failed response can carry `error: null`; its partial output
            // must still not pass for a successful search.
            if kind == "response.failed" && stream_error.is_none() {
                stream_error = Some(OpenAIStreamError {
                    message: "response stream failed with no error payload (invalid response)"
                        .to_owned(),
                    ..OpenAIStreamError::default()
                });
            }
            completed = Some(response.clone());
        }
    }

    if let Some(error) = stream_error {
        return Err(error.into_error());
    }
    let output = match completed
        .as_ref()
        .and_then(|response| response.get("output"))
        .and_then(Value::as_array)
        .filter(|output| !output.is_empty())
    {
        Some(output) => output.clone(),
        None if completed.is_some() || !items.is_empty() => items,
        None => {
            return Err(WebAccessError::new(
                "OpenAI API returned no parseable response output",
            ));
        }
    };
    web_search_call_seen |= output.iter().any(is_web_search_call);
    Ok(ParsedOpenAIOutput {
        output,
        web_search_call_seen,
    })
}

#[derive(Default)]
struct OpenAIStreamError {
    kind: String,
    code: String,
    message: String,
}

impl OpenAIStreamError {
    fn from_object(error: &Map<String, Value>) -> Self {
        Self {
            kind: string_value(error.get("type")),
            code: string_value(error.get("code")),
            message: string_value(error.get("message")),
        }
    }

    fn into_error(self) -> WebAccessError {
        let detail = [self.kind, self.code]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        let message = if self.message.trim().is_empty() {
            "OpenAI API stream failed".to_owned()
        } else {
            compact_text(&self.message, 500)
        };
        WebAccessError::new(if detail.is_empty() {
            format!("OpenAI API stream error: {message}")
        } else {
            format!("OpenAI API stream error ({detail}): {message}")
        })
    }
}

fn is_web_search_call(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("web_search_call")
}

/// Normalizes one OpenAI citation URL and removes OpenAI's tracking parameter.
///
/// Only absolute HTTP(S) URLs are returned.  That restriction prevents
/// provider text from creating a `javascript:` or relative Markdown citation.
pub fn normalize_citation_url(value: &str) -> Option<String> {
    let value = value.trim();
    let mut parsed = Url::parse(value).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    let has_openai_tracking = parsed
        .query_pairs()
        .any(|(name, value)| name == "utm_source" && value == "openai");
    if !has_openai_tracking {
        // The WHATWG parser silently drops embedded tabs and newlines, so the
        // serialized form is what was validated; returning the raw text would
        // put those control characters back into a Markdown citation.
        return Some(if value.chars().any(char::is_control) {
            parsed.to_string()
        } else {
            value.to_owned()
        });
    }
    let retained = parsed
        .query_pairs()
        .filter(|(name, value)| !(name == "utm_source" && value == "openai"))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    if retained.is_empty() {
        // `query_pairs_mut().clear()` preserves an empty `?` delimiter.  Go's
        // `url.Values.Encode()` clears RawQuery entirely, so remove it too.
        parsed.set_query(None);
    } else {
        let mut query = parsed.query_pairs_mut();
        query.clear();
        query.extend_pairs(
            retained
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
    }
    Some(parsed.to_string())
}

/// Parses the account id encoded in an OpenAI Codex JWT's payload.
///
/// Invalid/malformed tokens are intentionally indistinguishable from
/// non-Codex tokens and return `None`.
pub fn codex_account_id(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    if parts.next().is_none() || parts.next().is_some() {
        return None;
    }
    let payload = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('=').as_bytes())
        .ok()?;
    let claims: Value = serde_json::from_slice(&payload).ok()?;
    claims
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object)
        .and_then(|authentication| authentication.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|account_id| !account_id.is_empty())
        .map(str::to_owned)
}

/// Replaces every exact occurrence of one known credential.
pub fn redact(value: &str, secret: &str) -> String {
    if secret.is_empty() {
        value.to_owned()
    } else {
        value.replace(secret, "[REDACTED]")
    }
}

fn query_params(
    parameters: &BTreeMap<String, Value>,
    compatibility: JsonCompatibility,
) -> WebAccessResult<Vec<String>> {
    let mut queries = Vec::new();
    if let Some(value) = parameter(parameters, "queries", &[], compatibility) {
        for query in string_list(value, "queries")? {
            let query = query.trim();
            if !query.is_empty() {
                queries.push(query.to_owned());
            }
        }
    }
    if queries.is_empty()
        && let Some(value) = parameter(parameters, "query", &[], compatibility)
    {
        let query = value
            .as_str()
            .ok_or_else(|| WebAccessError::new("query must be a string"))?;
        // Some models put a query list into `query` as a JSON array, and
        // searching that literal text finds nothing (upstream
        // `expandQueryString`).  Only an all-string array is expanded.
        let expanded = expand_json_string_array(query).unwrap_or_else(|| vec![query.to_owned()]);
        for query in expanded {
            let query = query.trim();
            if !query.is_empty() {
                queries.push(query.to_owned());
            }
        }
    }
    if queries.is_empty() {
        return Err(WebAccessError::new(
            "no query provided; use query or queries",
        ));
    }
    if queries.len() > MAX_QUERIES {
        return Err(WebAccessError::new(format!(
            "at most {MAX_QUERIES} queries may be searched at once"
        )));
    }
    for (index, query) in queries.iter().enumerate() {
        if query.len() > MAX_QUERY_BYTES {
            return Err(WebAccessError::new(format!(
                "query {} exceeds {MAX_QUERY_BYTES} characters",
                index + 1
            )));
        }
    }
    Ok(queries)
}

fn options_from_params(
    parameters: &BTreeMap<String, Value>,
    compatibility: JsonCompatibility,
) -> WebAccessResult<Options> {
    if compatibility == JsonCompatibility::Strict {
        for alias in [
            "num_results",
            "recency_filter",
            "include_content",
            "domain_filter",
        ] {
            if parameters.contains_key(alias) {
                return Err(WebAccessError::new(format!(
                    "{alias:?} requires compatible JSON mode"
                )));
            }
        }
    }
    let mut options = Options::default();
    if let Some(value) = parameter(parameters, "numResults", &["num_results"], compatibility) {
        options.num_results = parse_result_count(value)?;
    }
    if let Some(value) = parameter(
        parameters,
        "recencyFilter",
        &["recency_filter"],
        compatibility,
    ) {
        options.recency_filter = required_string(value, "recencyFilter")?.trim().to_owned();
    }
    if let Some(value) = parameter(parameters, "provider", &[], compatibility) {
        options.provider = required_string(value, "provider")?.trim().to_owned();
    }
    if let Some(value) = parameter(parameters, "objective", &[], compatibility) {
        options.objective = required_string(value, "objective")?.trim().to_owned();
    }
    if let Some(value) = parameter(parameters, "category", &[], compatibility) {
        options.category = required_string(value, "category")?.trim().to_owned();
    }
    if let Some(value) = parameter(
        parameters,
        "includeContent",
        &["include_content"],
        compatibility,
    ) {
        options.include_content = value
            .as_bool()
            .ok_or_else(|| WebAccessError::new("includeContent must be a boolean"))?;
    }
    if let Some(value) = parameter(
        parameters,
        "domainFilter",
        &["domain_filter"],
        compatibility,
    ) {
        for domain in string_list(value, "domainFilter")? {
            let domain = domain.trim();
            if !domain.is_empty() {
                options.domain_filter.push(domain.to_owned());
            }
        }
    }
    if let Some(value) = parameter(parameters, "workflow", &[], compatibility) {
        // Agents often fill optional fields with "", which means "omitted"
        // (upstream #699).
        let workflow = required_string(value, "workflow")?.trim();
        if !matches!(workflow, "" | "none" | "summary-review" | "auto-summary") {
            return Err(WebAccessError::new(format!(
                "invalid workflow {workflow:?}"
            )));
        }
    }
    validate_options(&options)?;
    options.num_results = normalize_count(options.num_results);
    Ok(options)
}

/// Looks up a parameter; an explicit `null` counts as omitted.
fn parameter<'a>(
    parameters: &'a BTreeMap<String, Value>,
    canonical: &str,
    aliases: &[&str],
    compatibility: JsonCompatibility,
) -> Option<&'a Value> {
    let present = |name: &str| parameters.get(name).filter(|value| !value.is_null());
    present(canonical).or_else(|| {
        (compatibility == JsonCompatibility::Compatible)
            .then(|| aliases.iter().find_map(|alias| present(alias)))
            .flatten()
    })
}

/// Reads an array-of-strings parameter.  Models sometimes send the array as
/// a JSON string (`"[\"a\",\"b\"]"`), which upstream parses back
/// (`tool-arguments.ts`, #491); any other string is a one-item list.
fn string_list(value: &Value, name: &str) -> WebAccessResult<Vec<String>> {
    let invalid = || WebAccessError::new(format!("{name} must be an array of strings"));
    match value {
        Value::Array(values) => values
            .iter()
            .map(|value| value.as_str().map(str::to_owned).ok_or_else(invalid))
            .collect(),
        Value::String(text) if text.trim_start().starts_with('[') => {
            let parsed: Value = serde_json::from_str(text.trim()).map_err(|_| {
                WebAccessError::new(format!(
                    "{name} must be an array of strings; the given value is not valid JSON"
                ))
            })?;
            match parsed {
                Value::Array(values) => values
                    .iter()
                    .map(|value| value.as_str().map(str::to_owned).ok_or_else(invalid))
                    .collect(),
                _ => Err(invalid()),
            }
        }
        Value::String(text) => Ok(vec![text.clone()]),
        _ => Err(invalid()),
    }
}

/// Expands `text` when it is a JSON array of strings.
fn expand_json_string_array(text: &str) -> Option<Vec<String>> {
    let trimmed = text.trim();
    if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        return None;
    }
    let Ok(Value::Array(values)) = serde_json::from_str::<Value>(trimmed) else {
        return None;
    };
    values
        .iter()
        .map(|value| value.as_str().map(str::to_owned))
        .collect()
}

fn required_string<'a>(value: &'a Value, name: &str) -> WebAccessResult<&'a str> {
    value
        .as_str()
        .ok_or_else(|| WebAccessError::new(format!("{name} must be a string")))
}

/// Reads `numResults` as upstream `normalizeSearchResultCount` does:
/// fractions are floored and the count is clamped to 1 through 20.
fn parse_result_count(value: &Value) -> WebAccessResult<usize> {
    let number = value
        .as_f64()
        .ok_or_else(|| WebAccessError::new("numResults must be a number"))?;
    if !number.is_finite() {
        return Err(WebAccessError::new("numResults must be a finite number"));
    }
    Ok(number.floor().clamp(1.0, MAX_RESULTS as f64) as usize)
}

fn validate_options(options: &Options) -> WebAccessResult<()> {
    if options.objective.chars().count() > MAX_OBJECTIVE_CHARS {
        return Err(WebAccessError::new(format!(
            "objective must be {MAX_OBJECTIVE_CHARS} characters or fewer"
        )));
    }
    if !options.recency_filter.is_empty()
        && !matches!(
            options.recency_filter.as_str(),
            "day" | "week" | "month" | "year"
        )
    {
        return Err(WebAccessError::new(format!(
            "invalid recencyFilter {:?}",
            options.recency_filter
        )));
    }
    let provider = options.provider.trim().to_ascii_lowercase();
    if !provider.is_empty()
        && provider != "auto"
        && !SUPPORTED_PROVIDERS.contains(&provider.as_str())
    {
        return Err(WebAccessError::new(format!(
            "unsupported web search provider {:?} (use auto, openai, exa, or kagi)",
            options.provider
        )));
    }
    Ok(())
}

fn normalize_count(value: usize) -> usize {
    if value == 0 {
        DEFAULT_RESULTS
    } else {
        value.min(MAX_RESULTS)
    }
}

fn apply_exa_filters(body: &mut Map<String, Value>, options: &Options) {
    let mut included = Vec::new();
    let mut excluded = Vec::new();
    for raw in &options.domain_filter {
        let (domain, blocked) = normalize_domain(raw);
        if domain.is_empty() {
            continue;
        }
        if blocked {
            excluded.push(domain);
        } else {
            included.push(domain);
        }
    }
    if !included.is_empty() {
        body.insert("includeDomains".to_owned(), json!(included));
    }
    if !excluded.is_empty() {
        body.insert("excludeDomains".to_owned(), json!(excluded));
    }
    if !options.recency_filter.is_empty() {
        body.insert(
            "startPublishedDate".to_owned(),
            Value::String(recency_start(&options.recency_filter)),
        );
    }
    if !options.category.trim().is_empty() {
        body.insert(
            "category".to_owned(),
            Value::String(options.category.trim().to_owned()),
        );
    }
}

/// The basic keyless Exa tool takes only query text, so filters become
/// `site:` clauses and recency a date phrase (upstream `buildMcpQuery`).
fn constrained_query(query: &str, options: &Options) -> String {
    let mut parts = vec![query.to_owned()];
    for raw in &options.domain_filter {
        let (domain, excluded) = normalize_domain(raw);
        if domain.is_empty() {
            continue;
        }
        parts.push(if excluded {
            format!("-site:{domain}")
        } else {
            format!("site:{domain}")
        });
    }
    let now = OffsetDateTime::now_utc();
    match options.recency_filter.as_str() {
        "day" => parts.push("past 24 hours".to_owned()),
        "week" => parts.push("past week".to_owned()),
        "month" => parts.push(format!("{} {}", now.month(), now.year())),
        "year" => parts.push(now.year().to_string()),
        _ => {}
    }
    if !options.category.trim().is_empty() {
        parts.push(options.category.trim().to_owned());
    }
    parts.join(" ")
}

fn normalize_domain(raw: &str) -> (String, bool) {
    let mut value = raw.trim().to_ascii_lowercase();
    let excluded = value.starts_with('-');
    if excluded {
        value = value.trim_start_matches('-').trim().to_owned();
    }
    if value.is_empty() {
        return (String::new(), excluded);
    }
    if !value.contains("://") {
        value = format!("https://{value}");
    }
    let Ok(parsed) = Url::parse(&value) else {
        return (String::new(), excluded);
    };
    let Some(host) = parsed.host_str() else {
        return (String::new(), excluded);
    };
    (host.trim_matches('.').to_owned(), excluded)
}

fn recency_start(filter: &str) -> String {
    let days = match filter {
        "day" => 1,
        "week" => 7,
        "month" => 30,
        "year" => 365,
        _ => 0,
    };
    let now = OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .unwrap_or_else(|_| OffsetDateTime::now_utc());
    (now - TimeDuration::days(days))
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn build_openai_instructions(options: &Options) -> String {
    let mut lines = vec![
        "Search the web and return a concise answer grounded only in the web results.".to_owned(),
        "Include clickable source citations in the response text when possible.".to_owned(),
    ];
    let recency = match options.recency_filter.as_str() {
        "day" => "past 24 hours",
        "week" => "past week",
        "month" => "past month",
        "year" => "past year",
        _ => "",
    };
    if !recency.is_empty() {
        lines.push(format!("Prefer sources from the {recency}."));
    }
    lines.push(format!(
        "Prefer around {} distinct sources.",
        options.num_results
    ));
    let (allowed, blocked) = split_domains(&options.domain_filter);
    if !allowed.is_empty() {
        lines.push(format!("Only use sources from: {}.", allowed.join(", ")));
    }
    if !blocked.is_empty() {
        lines.push(format!("Do not use sources from: {}.", blocked.join(", ")));
    }
    lines.join(" ")
}

fn build_openai_web_tool(options: &Options) -> Value {
    let (allowed, blocked) = split_domains(&options.domain_filter);
    let mut tool = Map::from_iter([("type".to_owned(), Value::String("web_search".to_owned()))]);
    if !allowed.is_empty() || !blocked.is_empty() {
        let mut filters = Map::new();
        if !allowed.is_empty() {
            filters.insert("allowed_domains".to_owned(), json!(allowed));
        }
        if !blocked.is_empty() {
            filters.insert("blocked_domains".to_owned(), json!(blocked));
        }
        tool.insert("filters".to_owned(), Value::Object(filters));
    }
    Value::Object(tool)
}

fn split_domains(domains: &[String]) -> (Vec<String>, Vec<String>) {
    let mut allowed = Vec::new();
    let mut blocked = Vec::new();
    for raw in domains {
        let (domain, excluded) = normalize_domain(raw);
        if domain.is_empty() {
            continue;
        }
        if excluded {
            blocked.push(domain);
        } else {
            allowed.push(domain);
        }
    }
    (allowed, blocked)
}

fn openai_answer(output: &[Value]) -> String {
    let mut parts = Vec::new();
    for item in output {
        let Some(item) = item.as_object() else {
            continue;
        };
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        for content in item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(text) = content
                .as_object()
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                parts.push(text.to_owned());
            }
        }
    }
    parts.join("\n").trim().to_owned()
}

fn openai_results(output: &[Value], limit: usize) -> Vec<Result> {
    let mut results = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |url: &Value, title: &Value, snippet: &Value| {
        let url = string_value(Some(url));
        let title = string_value(Some(title));
        let snippet = string_value(Some(snippet));
        let Some(url) = normalize_citation_url(&url) else {
            return;
        };
        if !seen.insert(url.clone()) || results.len() >= limit {
            return;
        }
        results.push(Result {
            title,
            url,
            snippet: compact_text(&snippet, MAX_DISPLAY_SNIPPET_BYTES),
        });
    };

    for item in output {
        let Some(item) = item.as_object() else {
            continue;
        };
        if item.get("type").and_then(Value::as_str) == Some("message") {
            for content in item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                for annotation in content
                    .as_object()
                    .and_then(|content| content.get("annotations"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(annotation) = annotation.as_object() else {
                        continue;
                    };
                    if annotation.get("type").and_then(Value::as_str) == Some("url_citation") {
                        add(
                            annotation.get("url").unwrap_or(&Value::Null),
                            annotation.get("title").unwrap_or(&Value::Null),
                            &Value::Null,
                        );
                    }
                }
            }
        }
        if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
            let mut groups = Vec::new();
            if let Some(sources) = item.get("sources") {
                groups.push(sources);
            }
            if let Some(results) = item.get("results") {
                groups.push(results);
            }
            if let Some(sources) = item
                .get("action")
                .and_then(Value::as_object)
                .and_then(|action| action.get("sources"))
            {
                groups.push(sources);
            }
            for group in groups {
                for source in group.as_array().into_iter().flatten() {
                    let Some(source) = source.as_object() else {
                        continue;
                    };
                    let url = first_value(source, &["url", "source_website_url"]);
                    let title = first_value(source, &["title", "caption"]);
                    add(url, title, &Value::Null);
                }
            }
        }
    }
    results
}

fn first_value<'a>(record: &'a Map<String, Value>, names: &[&str]) -> &'a Value {
    names
        .iter()
        .filter_map(|name| record.get(*name))
        .find(|value| !string_value(Some(value)).is_empty())
        .unwrap_or(&Value::Null)
}

fn kagi_data(payload: &Value) -> Option<&Value> {
    let record = payload.as_object()?;
    let data = record.get("data")?;
    data.as_object()
        .and_then(|data| data.get("search"))
        .or(Some(data))
}

fn kagi_error(payload: &Value) -> Option<String> {
    let record = payload.as_object()?;
    let value = record.get("errors").or_else(|| record.get("error"))?;
    let mut messages = Vec::new();
    append_error_messages(value, &mut messages);
    Some(messages.join("; "))
}

fn append_error_messages(value: &Value, messages: &mut Vec<String>) {
    match value {
        Value::Array(values) => {
            for value in values {
                append_error_messages(value, messages);
            }
        }
        Value::Object(record) => {
            for field in ["message", "msg", "code"] {
                let message = string_value(record.get(field));
                if !message.is_empty() {
                    messages.push(message);
                    return;
                }
            }
        }
        Value::String(value) if !value.trim().is_empty() => messages.push(value.trim().to_owned()),
        _ => {}
    }
}

fn append_kagi_results(value: &Value, results: &mut Vec<Result>, limit: usize) {
    if results.len() >= limit {
        return;
    }
    match value {
        Value::Array(values) => {
            for value in values {
                append_kagi_results(value, results, limit);
                if results.len() >= limit {
                    return;
                }
            }
        }
        Value::Object(record) => {
            let url = first_string(record, &["url", "href", "link"]);
            if url.is_empty() {
                return;
            }
            let mut title = first_string(record, &["title", "name"]);
            if title.is_empty() {
                title = url.clone();
            }
            let snippet = first_string(
                record,
                &[
                    "snippet",
                    "description",
                    "summary",
                    "content",
                    "markdown",
                    "text",
                ],
            );
            if let Some(result) = normalize_result(title, url, snippet, MAX_SNIPPET_BYTES) {
                results.push(result);
            }
        }
        _ => {}
    }
}

fn first_string(record: &Map<String, Value>, names: &[&str]) -> String {
    for name in names {
        let value = string_value(record.get(*name));
        if !value.is_empty() {
            return value;
        }
    }
    String::new()
}

fn normalize_result(
    title: String,
    url: String,
    snippet: String,
    snippet_limit: usize,
) -> Option<Result> {
    let url = normalize_citation_url(&url)?;
    Some(Result {
        title: title.trim().to_owned(),
        url,
        snippet: compact_text(&snippet, snippet_limit),
    })
}

/// Renders normalized provider results as model-readable Markdown.
pub fn format_responses(responses: &[Response]) -> String {
    format_sections(
        &responses
            .iter()
            .map(QuerySection::Found)
            .collect::<Vec<_>>(),
    )
}

/// One query's part of a tool result.
enum QuerySection<'a> {
    Found(&'a Response),
    Failed { query: &'a str, error: &'a str },
}

fn format_sections(sections: &[QuerySection<'_>]) -> String {
    let multiple = sections.len() > 1;
    let mut rendered = Vec::with_capacity(sections.len());
    for section in sections {
        let mut text = String::new();
        match section {
            QuerySection::Found(response) => {
                if multiple {
                    text.push_str(&format!("## {}\n\n", response.query));
                }
                text.push_str(&format!("Provider: {}\n", response.provider));
                if !response.answer.trim().is_empty() {
                    text.push('\n');
                    text.push_str(response.answer.trim());
                    text.push('\n');
                }
                if !response.results.is_empty() {
                    // Titles and URLs only, as upstream `formatSearchSummary`
                    // lists them: Exa and Kagi answers are built from these
                    // snippets already, and repeating them doubled the output.
                    text.push_str("\nSources:\n");
                    for (index, result) in response.results.iter().enumerate() {
                        text.push_str(&format!(
                            "{}. [{}]({})\n",
                            index + 1,
                            fallback_title(result),
                            result.url
                        ));
                    }
                }
            }
            QuerySection::Failed { query, error } => {
                if multiple {
                    text.push_str(&format!("## {query}\n\n"));
                }
                text.push_str(&format!("Error: {error}"));
            }
        }
        rendered.push(text.trim().to_owned());
    }
    rendered.join("\n\n---\n\n")
}

fn answer_from_results(results: &[Result]) -> String {
    results
        .iter()
        .map(|result| {
            if result.snippet.is_empty() {
                format!("Source: {} ({})", fallback_title(result), result.url)
            } else {
                format!(
                    "{}\nSource: {} ({})",
                    result.snippet,
                    fallback_title(result),
                    result.url
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn fallback_title(result: &Result) -> String {
    if result.title.trim().is_empty() {
        result.url.clone()
    } else {
        result.title.trim().replace(']', "\\]")
    }
}

fn compact_text(value: &str, limit: usize) -> String {
    let compact = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= limit {
        compact
    } else {
        format!("{}...", clip_utf8(&compact, limit.saturating_sub(3)))
    }
}

fn clip_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn first_nonempty<'a>(values: &[&'a str]) -> &'a str {
    values
        .iter()
        .copied()
        .find(|value| !value.trim().is_empty())
        .unwrap_or_default()
}

fn string_value(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn title_line_starts(text: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']).starts_with("Title:") {
            starts.push(offset);
        }
        offset += line.len();
    }
    // `split_inclusive` skips an empty final segment but not a non-newline
    // final line.  It also yields no segment for an empty input.
    if offset < text.len() && text[offset..].starts_with("Title:") {
        starts.push(offset);
    }
    starts
}

fn parse_http_url(value: &str, label: &str) -> WebAccessResult<Url> {
    let parsed = Url::parse(value.trim()).map_err(|_| {
        WebAccessError::new(format!("invalid {label}: must be an absolute HTTP(S) URL"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(WebAccessError::new(format!(
            "invalid {label}: must be an absolute HTTP(S) URL"
        )));
    }
    Ok(parsed)
}

fn is_codex_jwt(token: &str) -> bool {
    codex_account_id(token).is_some()
}

fn delete_header_fold(headers: &mut BTreeMap<String, String>, target: &str) {
    headers.retain(|name, _| !name.eq_ignore_ascii_case(target));
}

fn insert_header_fold(headers: &mut BTreeMap<String, String>, name: &str, value: &str) {
    delete_header_fold(headers, name);
    headers.insert(name.to_owned(), value.to_owned());
}

fn secrets_for(headers: &BTreeMap<String, String>, api_key: Option<&str>) -> Vec<String> {
    let mut secrets = BTreeSet::new();
    if let Some(api_key) = api_key.filter(|key| !key.is_empty()) {
        secrets.insert(api_key.to_owned());
    }
    for value in headers.values().filter(|value| !value.is_empty()) {
        secrets.insert(value.clone());
    }
    let mut secrets = secrets.into_iter().collect::<Vec<_>>();
    secrets.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
    secrets
}

fn redact_many(value: &str, secrets: &[String]) -> String {
    secrets
        .iter()
        .fold(value.to_owned(), |value, secret| redact(&value, secret))
}

fn check_cancelled(cancellation: &agent::CancellationToken) -> WebAccessResult<()> {
    if cancellation.is_cancelled() {
        Err(WebAccessError::new(CANCELLED_MESSAGE))
    } else {
        Ok(())
    }
}

fn read_bounded(reader: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut contents = Vec::with_capacity(limit.min(8_192));
    reader
        .take(limit.saturating_add(1) as u64)
        .read_to_end(&mut contents)?;
    Ok(contents)
}

fn read_response_bounded(
    response: reqwest::blocking::Response,
    cancellation: &agent::CancellationToken,
) -> WebAccessResult<Vec<u8>> {
    let mut reader = response.take((MAX_RESPONSE_BODY_BYTES + 1) as u64);
    let mut contents = Vec::with_capacity(8_192);
    let mut buffer = [0_u8; 8_192];
    loop {
        check_cancelled(cancellation)?;
        let read = reader.read(&mut buffer).map_err(|error| {
            WebAccessError::new(if error.kind() == io::ErrorKind::TimedOut {
                format!(
                    "search provider response timed out after {} s",
                    SEARCH_TIMEOUT.as_secs()
                )
            } else {
                "read search provider response failed".to_owned()
            })
        })?;
        if read == 0 {
            break;
        }
        contents.extend_from_slice(&buffer[..read]);
        if contents.len() > MAX_RESPONSE_BODY_BYTES {
            return Err(WebAccessError::new(
                "search provider response exceeds 8 MiB",
            ));
        }
    }
    check_cancelled(cancellation)?;
    Ok(contents)
}

fn trim_ascii(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    while value.last().is_some_and(u8::is_ascii_whitespace) {
        value = &value[..value.len() - 1];
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Cursor, Write},
        net::{Shutdown, TcpListener, TcpStream},
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
        thread,
    };

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    impl RecordedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .get(&name.to_ascii_lowercase())
                .map(String::as_str)
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).expect("request JSON")
        }
    }

    #[derive(Clone)]
    struct TestResponse {
        status: u16,
        content_type: &'static str,
        body: String,
        location: Option<String>,
    }

    impl TestResponse {
        fn ok_json(body: impl Into<String>) -> Self {
            Self {
                status: 200,
                content_type: "application/json",
                body: body.into(),
                location: None,
            }
        }

        fn sse(body: impl Into<String>) -> Self {
            Self {
                status: 200,
                content_type: "text/event-stream",
                body: body.into(),
                location: None,
            }
        }

        fn redirect(location: impl Into<String>) -> Self {
            Self {
                status: 302,
                content_type: "text/plain",
                body: String::new(),
                location: Some(location.into()),
            }
        }

        fn status(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                content_type: "text/plain",
                body: body.into(),
                location: None,
            }
        }

        /// A keyless Exa MCP reply whose tool result is `text`.
        fn mcp_text(text: &str) -> Self {
            Self::sse(format!(
                "event: message\ndata: {}\n",
                json!({
                    "result": {"content": [{"type": "text", "text": text}]},
                    "jsonrpc": "2.0",
                    "id": 1
                })
            ))
        }
    }

    struct TestServer {
        address: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        stop: Arc<AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn new(handler: impl Fn(&RecordedRequest) -> TestResponse + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let address = listener.local_addr().expect("local address").to_string();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let request_log = requests.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            let handler = Arc::new(handler);
            let worker = thread::spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // macOS and Windows hand out accepted sockets in
                            // the listener's non-blocking mode; Linux does
                            // not. The request loop below wants blocking I/O.
                            if stream.set_nonblocking(false).is_err() {
                                continue;
                            }
                            let Some(request) = read_request(&mut stream) else {
                                continue;
                            };
                            request_log
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .push(request.clone());
                            let response = handler(&request);
                            write_response(&mut stream, response);
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                requests,
                stop,
                worker: Some(worker),
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.address)
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Ok(mut stream) = TcpStream::connect(&self.address) {
                let _ = stream.write_all(b"GET / HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
                let _ = stream.shutdown(Shutdown::Both);
            }
            if let Some(worker) = self.worker.take() {
                let joined = worker.join();
                // A second panic while a test is already unwinding aborts the
                // whole test binary and hides the assertion that failed.
                if !thread::panicking() {
                    joined.expect("join test server");
                }
            }
        }
    }

    fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("request read timeout");
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4_096];
        let header_end = loop {
            let read = stream.read(&mut buffer).ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let header = std::str::from_utf8(&bytes[..header_end]).ok()?;
        let mut lines = header.split("\r\n");
        let request_line = lines.next()?;
        let path = request_line.split_whitespace().nth(1)?.to_owned();
        let mut headers = BTreeMap::new();
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or_default();
        while bytes.len() < header_end.saturating_add(content_length) {
            let read = stream.read(&mut buffer).ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        Some(RecordedRequest {
            path,
            headers,
            body: bytes[header_end..header_end + content_length].to_vec(),
        })
    }

    fn write_response(stream: &mut TcpStream, response: TestResponse) {
        let status_text = if response.status < 300 { "OK" } else { "Error" };
        let location = response
            .location
            .as_ref()
            .map(|location| format!("Location: {location}\r\n"))
            .unwrap_or_default();
        let head = format!(
            "HTTP/1.1 {} {status_text}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{location}Connection: close\r\n\r\n",
            response.status,
            response.content_type,
            response.body.len()
        );
        // A client that stops reading early (a bounded body, a refused
        // redirect) closes its end first; that is the behaviour under test,
        // not a server failure.
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let _ = stream.write_all(response.body.as_bytes());
        let _ = stream.flush();
    }

    fn test_service(resolve_openai: Option<ResolveOpenAIAuth>) -> Service {
        config_service(PathBuf::new(), resolve_openai)
    }

    /// A service whose environment is empty, so a developer's own
    /// `EXA_API_KEY`/`KAGI_API_KEY` cannot change which route a test takes.
    fn config_service(
        path: impl Into<PathBuf>,
        resolve_openai: Option<ResolveOpenAIAuth>,
    ) -> Service {
        let mut service = Service::with_config_path(path, resolve_openai).expect("create service");
        service.set_environment_lookup(Arc::new(|_| None));
        service
    }

    fn api_key_resolver(provider: &str, api_key: &str) -> ResolveOpenAIAuth {
        let (provider, api_key) = (provider.to_owned(), api_key.to_owned());
        Arc::new(move |_| {
            Ok(Some(OpenAIAuth {
                provider: provider.clone(),
                api_key: api_key.clone(),
                ..OpenAIAuth::default()
            }))
        })
    }

    const OPENAI_SEARCH_SSE: &str = "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"action\":{\"sources\":[{\"url\":\"https://openai.example/\",\"title\":\"OpenAI source\"}]}}}\n\
         data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"An answer.\"}]}}\n\
         data: [DONE]\n";

    fn endpoints_with(update: impl FnOnce(&mut Endpoints)) -> Endpoints {
        let mut endpoints = Endpoints::default();
        update(&mut endpoints);
        endpoints
    }

    fn scratch_file(label: &str, contents: &str) -> PathBuf {
        let path = env::temp_dir().join(format!(
            "goshcoder-webaccess-{label}-{}-{}",
            std::process::id(),
            TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, contents).expect("write test config");
        path
    }

    fn test_codex_jwt(account_id: &str) -> String {
        let payload = serde_json::to_vec(&json!({
            "https://api.openai.com/auth": {"chatgpt_account_id": account_id}
        }))
        .expect("encode JWT payload");
        format!("header.{}.signature", URL_SAFE_NO_PAD.encode(payload))
    }

    fn tool_text(result: &agent::ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(llm::ContentBlock::plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn mcp_tool(server: &TestServer, request: &RecordedRequest) -> String {
        let url = Url::parse(&format!("{}{}", server.url(), request.path)).expect("request URL");
        url.query_pairs()
            .find(|(name, _)| name == "tools")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default()
    }

    #[test]
    fn exa_mcp_basic_search_sends_objective_and_identifies_as_goshcoder() {
        let server = TestServer::new(|_| {
            TestResponse::mcp_text(
                "Title: Go\nURL: https://go.dev/\nPublished: N/A\nHighlights:\nThe Go programming language\n\n---\n\nTitle: Docs\nURL: https://go.dev/doc/\nText: Official documentation\nmore text",
            )
        });
        let mut service = test_service(None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = server.url();
        }));
        let response = service
            .search(
                "Go language",
                Options {
                    provider: "exa".to_owned(),
                    num_results: 2,
                    ..Options::default()
                },
            )
            .expect("Exa MCP search");

        assert_eq!(response.provider, "exa");
        assert_eq!(response.results.len(), 2);
        assert_eq!(response.results[0].url, "https://go.dev/");
        assert_eq!(
            response.results[0].snippet, "The Go programming language",
            "the --- separator is not page text"
        );
        assert_eq!(
            response.results[1].snippet, "Official documentation more text",
            "text on the Text: line itself is kept"
        );
        let request = server.requests().pop().expect("MCP request");
        assert_eq!(mcp_tool(&server, &request), "web_search_exa");
        assert_eq!(request.header("x-exa-source"), Some("goshcoder"));
        let arguments = &request.json()["params"]["arguments"];
        assert_eq!(arguments["query"], "Go language");
        assert_eq!(arguments["numResults"], 2);
        assert_eq!(
            arguments["objective"], "Go language",
            "objective falls back to the query"
        );
        assert!(arguments.get("includeDomains").is_none());
    }

    #[test]
    fn filtered_keyless_exa_uses_the_advanced_tool_with_real_parameters() {
        let server = TestServer::new(|_| {
            TestResponse::mcp_text(
                &json!({"results": [
                    {"title": "Go", "url": "https://go.dev/", "highlights": ["Go highlight"]},
                    {"title": "Blog", "url": "https://go.dev/blog/", "text": "Blog text"}
                ]})
                .to_string(),
            )
        });
        let mut service = test_service(None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = server.url();
        }));
        let response = service
            .search(
                "Go language",
                Options {
                    provider: "exa".to_owned(),
                    num_results: 2,
                    domain_filter: vec!["go.dev".to_owned(), "-old.go.dev".to_owned()],
                    recency_filter: "year".to_owned(),
                    category: "news".to_owned(),
                    ..Options::default()
                },
            )
            .expect("advanced Exa MCP search");

        assert_eq!(response.results.len(), 2);
        assert_eq!(response.results[0].snippet, "Go highlight");
        assert_eq!(response.results[1].snippet, "Blog text");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(mcp_tool(&server, &requests[0]), "web_search_advanced_exa");
        assert_eq!(requests[0].header("x-exa-source"), Some("goshcoder"));
        let arguments = &requests[0].json()["params"]["arguments"];
        assert_eq!(
            arguments["query"], "Go language",
            "no site: text in the query"
        );
        assert_eq!(arguments["includeDomains"], json!(["go.dev"]));
        assert_eq!(arguments["excludeDomains"], json!(["old.go.dev"]));
        assert_eq!(arguments["category"], "news");
        assert_eq!(arguments["enableHighlights"], true);
        assert_eq!(arguments["textMaxCharacters"], 3_000);
        assert!(arguments["startPublishedDate"].as_str().is_some());
    }

    #[test]
    fn advanced_exa_failure_degrades_to_basic_but_an_unreadable_reply_is_not_retried() {
        let server = TestServer::new(|request| {
            if request.path.contains("web_search_advanced_exa") {
                TestResponse::status(404, "no such tool")
            } else {
                TestResponse::mcp_text("Title: Go\nURL: https://go.dev/\nHighlights:\nGo")
            }
        });
        let mut service = test_service(None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = server.url();
        }));
        let options = Options {
            provider: "exa".to_owned(),
            domain_filter: vec!["go.dev".to_owned(), "-old.go.dev".to_owned()],
            recency_filter: "year".to_owned(),
            ..Options::default()
        };
        let response = service
            .search("Go language", options.clone())
            .expect("basic fallback");
        assert_eq!(response.results[0].url, "https://go.dev/");
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(mcp_tool(&server, &requests[1]), "web_search_exa");
        let query = requests[1].json()["params"]["arguments"]["query"]
            .as_str()
            .expect("basic query")
            .to_owned();
        let year = OffsetDateTime::now_utc().year().to_string();
        for expected in ["site:go.dev", "-site:old.go.dev", year.as_str()] {
            assert!(
                query.contains(expected),
                "{query:?} should contain {expected:?}"
            );
        }

        // An advanced reply Exa answered but that has no results is reported
        // with what Exa sent; retrying on the basic tool would drop filters.
        let unreadable = TestServer::new(|_| TestResponse::mcp_text(r#"{"requestId":"abc"}"#));
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = unreadable.url();
        }));
        let error = service
            .search("Go language", options)
            .expect_err("unreadable reply");
        assert!(
            error.to_string().contains("no parseable results")
                && error.to_string().contains("requestId"),
            "{error}"
        );
        assert_eq!(unreadable.requests().len(), 1);
    }

    #[test]
    fn exa_mcp_rate_limits_name_the_api_key_fix() {
        let flagged = TestServer::new(|_| {
            TestResponse::sse(format!(
                "event: message\ndata: {}\n",
                json!({
                    "result": {
                        "_meta": {"ai.exa/rateLimited": true},
                        "content": [{"type": "text", "text": "You've hit Exa's free MCP rate limit."}]
                    },
                    "jsonrpc": "2.0",
                    "id": 1
                })
            ))
        });
        let throttled = TestServer::new(|_| TestResponse::status(429, "slow down"));
        for server in [&flagged, &throttled] {
            let mut service = test_service(None);
            service.set_endpoints(endpoints_with(|endpoints| {
                endpoints.exa_mcp_url = server.url();
            }));
            let error = service
                .search(
                    "limited",
                    Options {
                        provider: "exa".to_owned(),
                        ..Options::default()
                    },
                )
                .expect_err("rate limited");
            assert!(error.to_string().contains("rate limit"), "{error}");
            assert!(error.to_string().contains("EXA_API_KEY"), "{error}");
            assert_eq!(error.status(), Some(429));
        }
    }

    #[test]
    fn exa_text_metadata_comes_from_the_header_only() {
        let text = "Title: Real\nURL: https://real.example/\nHighlights:\nquoted page line\nURL: https://evil.example/\nmore";
        let results = parse_exa_text_results(text, 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://real.example/");
        assert_eq!(
            results[0].snippet,
            "quoted page line URL: https://evil.example/ more"
        );
        assert!(parse_exa_text_results("You've hit a rate limit.", 5).is_empty());
    }

    #[test]
    fn provider_redirects_are_not_followed_with_the_api_key() {
        let victim = TestServer::new(|_| TestResponse::ok_json(r#"{"results":[]}"#));
        let victim_url = format!("{}/search", victim.url());
        let redirecting = TestServer::new(move |_| TestResponse::redirect(victim_url.clone()));
        let config = scratch_file("exa-redirect", r#"{"exaApiKey":"exa-secret"}"#);
        let mut service = config_service(&config, None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_search_url = redirecting.url();
        }));

        let error = service
            .search(
                "redirect",
                Options {
                    provider: "exa".to_owned(),
                    ..Options::default()
                },
            )
            .expect_err("a redirect must be reported as a failed request");
        assert!(
            error.to_string().contains("HTTP 302"),
            "unexpected error: {error}"
        );
        let request = redirecting.requests().pop().expect("original request");
        assert_eq!(request.header("x-api-key"), Some("exa-secret"));
        assert!(
            victim.requests().is_empty(),
            "the redirect target must never receive the keyed request"
        );
        let _ = std::fs::remove_file(config);
    }

    #[test]
    fn kagi_search_uses_config_credential_and_normalizes_results() {
        let server = TestServer::new(|_| {
            TestResponse::ok_json(
                json!({
                    "data": [
                        {"title": "Kagi result", "url": "https://example.com/one", "snippet": "First result"},
                        {"name": "Second", "href": "https://example.org/two", "description": "Second result"}
                    ]
                })
                .to_string(),
            )
        });
        let config = scratch_file("kagi", r#"{"provider":"kagi","kagiApiKey":"kagi-secret"}"#);
        let mut service = config_service(&config, None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.kagi_search_url = server.url();
        }));
        let response = service
            .search(
                "current Go release",
                Options {
                    num_results: 2,
                    ..Options::default()
                },
            )
            .expect("Kagi search");
        let _ = std::fs::remove_file(config);

        assert_eq!(response.provider, "kagi");
        assert_eq!(response.results.len(), 2);
        assert_eq!(response.results[1].title, "Second");
        let request = server.requests().pop().expect("Kagi request");
        assert_eq!(request.header("authorization"), Some("Bearer kagi-secret"));
        assert_eq!(request.json()["query"], "current Go release");
        assert_eq!(request.json()["limit"], 2);
    }

    #[test]
    fn openai_codex_search_reuses_oauth_headers_and_parses_sse() {
        let jwt = test_codex_jwt("acct-search");
        let server = TestServer::new(|_| {
            TestResponse::sse(
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"action\":{\"sources\":[{\"url\":\"https://go.dev/\",\"title\":\"Go\"}]}}}\n\
                 data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Go is a programming language [Go](https://go.dev/).\",\"annotations\":[{\"type\":\"url_citation\",\"url\":\"https://go.dev/?utm_source=openai\",\"title\":\"The Go Programming Language\"}]}]}}\n\
                 data: [DONE]\n",
            )
        });
        let resolver: ResolveOpenAIAuth = Arc::new(move |_| {
            Ok(Some(OpenAIAuth {
                provider: "openai-codex".to_owned(),
                api_key: jwt.clone(),
                model: "gpt-5.6-terra".to_owned(),
                headers: ProviderHeaders::new(),
            }))
        });
        let mut service = test_service(Some(resolver));
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.codex_responses_url = server.url();
        }));
        let response = service
            .search(
                "what is Go",
                Options {
                    provider: "openai".to_owned(),
                    ..Options::default()
                },
            )
            .expect("Codex search");

        assert!(!response.answer.is_empty());
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.results[0].url, "https://go.dev/");
        let request = server.requests().pop().expect("Codex request");
        assert_eq!(request.header("chatgpt-account-id"), Some("acct-search"));
        assert_eq!(request.header("originator"), Some("goshcoder"));
        assert_eq!(request.json()["tool_choice"], "required");
    }

    /// Answers `/codex` and `/openai` with `openai`, `/exa` with `exa`, and
    /// `/kagi` with `kagi`, recording the order they were asked in.
    fn auto_server(
        openai: TestResponse,
        exa: TestResponse,
        kagi: TestResponse,
    ) -> (TestServer, Service) {
        let server = TestServer::new(move |request| {
            if request.path.starts_with("/codex") || request.path.starts_with("/openai") {
                openai.clone()
            } else if request.path.starts_with("/exa") {
                exa.clone()
            } else {
                kagi.clone()
            }
        });
        let mut service = test_service(None);
        let base = server.url();
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.codex_responses_url = format!("{base}/codex");
            endpoints.openai_responses_url = format!("{base}/openai");
            endpoints.exa_mcp_url = format!("{base}/exa");
            endpoints.kagi_search_url = format!("{base}/kagi");
        }));
        (server, service)
    }

    fn request_paths(server: &TestServer) -> Vec<String> {
        server
            .requests()
            .iter()
            .map(|request| {
                request
                    .path
                    .split(['?', '/'])
                    .find(|part| !part.is_empty())
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    fn exa_hit() -> TestResponse {
        TestResponse::mcp_text("Title: Exa\nURL: https://exa.example/\nHighlights:\nfrom Exa")
    }

    #[test]
    fn auto_tries_a_codex_subscription_first_even_with_filters_then_exa() {
        let (server, service) = auto_server(
            TestResponse::status(503, "temporarily unavailable"),
            exa_hit(),
            TestResponse::status(500, "unused"),
        );
        let service = Service {
            resolve_openai: Some(api_key_resolver("openai-codex", &test_codex_jwt("acct"))),
            ..service
        };
        let response = service
            .search(
                "fallback",
                Options {
                    recency_filter: "week".to_owned(),
                    num_results: 7,
                    ..Options::default()
                },
            )
            .expect("auto fallback");

        assert_eq!(response.provider, "exa");
        assert_eq!(request_paths(&server), ["codex", "exa"]);
    }

    #[test]
    fn auto_prefers_free_exa_over_an_openai_api_key_and_falls_back_to_it() {
        let (server, service) = auto_server(
            TestResponse::sse(OPENAI_SEARCH_SSE),
            exa_hit(),
            TestResponse::status(500, "unused"),
        );
        let service = Service {
            resolve_openai: Some(api_key_resolver("openai", "sk-test")),
            ..service
        };
        let response = service
            .search("first", Options::default())
            .expect("Exa answers");
        assert_eq!(response.provider, "exa");
        assert_eq!(request_paths(&server), ["exa"], "the paid key is not used");

        let (server, service) = auto_server(
            TestResponse::sse(OPENAI_SEARCH_SSE),
            TestResponse::status(429, "rate limited"),
            TestResponse::status(500, "unused"),
        );
        let service = Service {
            resolve_openai: Some(api_key_resolver("openai", "sk-test")),
            ..service
        };
        let response = service
            .search("second", Options::default())
            .expect("OpenAI after Exa");
        assert_eq!(response.provider, "openai");
        assert_eq!(request_paths(&server), ["exa", "openai"]);
    }

    #[test]
    fn auto_reaches_kagi_only_when_a_key_is_configured() {
        let kagi_ok = TestResponse::ok_json(
            json!({"data": {"search": [{"title": "K", "url": "https://kagi.example/"}]}})
                .to_string(),
        );
        let (server, mut service) = auto_server(
            TestResponse::status(500, "unused"),
            TestResponse::status(500, "exa down"),
            kagi_ok.clone(),
        );
        service.set_environment_lookup(Arc::new(|name| {
            (name == "KAGI_API_KEY").then(|| "kagi-key".to_owned())
        }));
        let response = service
            .search("last resort", Options::default())
            .expect("Kagi answers");
        assert_eq!(response.provider, "kagi");
        assert_eq!(request_paths(&server), ["exa", "kagi"]);

        let (server, service) = auto_server(
            TestResponse::status(500, "unused"),
            TestResponse::status(500, "exa down"),
            kagi_ok,
        );
        let error = service
            .search("no key", Options::default())
            .expect_err("nothing else configured");
        assert!(error.to_string().contains("Exa: HTTP 500"), "{error}");
        assert!(!error.to_string().contains("Kagi"), "{error}");
        assert_eq!(request_paths(&server), ["exa"]);
    }

    #[test]
    fn cancellation_returns_while_a_provider_is_still_answering() {
        let release = Arc::new(AtomicBool::new(false));
        let held = release.clone();
        let server = TestServer::new(move |_| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !held.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            exa_hit()
        });
        let mut service = test_service(None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = server.url();
        }));
        let cancellation = agent::CancellationToken::default();
        let canceller = cancellation.clone();
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            canceller.cancel();
        });
        let started = std::time::Instant::now();
        let error = service
            .search_with_cancellation(
                &cancellation,
                "slow",
                Options {
                    provider: "exa".to_owned(),
                    ..Options::default()
                },
            )
            .expect_err("cancelled");
        let elapsed = started.elapsed();
        release.store(true, Ordering::Release);
        cancel_thread.join().expect("cancel thread");

        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellation waited {elapsed:?} for the provider"
        );
    }

    #[test]
    fn openai_stream_errors_are_reported_instead_of_partial_results() {
        let usage_limit = b"data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"action\":{\"sources\":[{\"url\":\"https://partial.example/\"}]}}}\n\
            data: {\"type\":\"error\",\"error\":{\"type\":\"usage_limit_reached\",\"code\":\"rate_limit_exceeded\",\"message\":\"The usage limit has been reached\"}}\n";
        let error = parse_openai_output(usage_limit).expect_err("stream error");
        assert_eq!(
            error.to_string(),
            "OpenAI API stream error (usage_limit_reached/rate_limit_exceeded): The usage limit has been reached"
        );

        let failed = b"data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\"}}\n\
            data: {\"type\":\"response.failed\",\"response\":{\"error\":null,\"output\":[{\"type\":\"web_search_call\"}]}}\n";
        assert!(
            parse_openai_output(failed)
                .expect_err("failed response")
                .to_string()
                .contains("invalid response")
        );

        let completed = b"data: {\"type\":\"response.web_search_call.completed\"}\n\
            data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"text\":\"done\"}]}]}}\n";
        let parsed = parse_openai_output(completed).expect("completed stream");
        assert!(parsed.web_search_call_seen);
        assert_eq!(openai_answer(&parsed.output), "done");

        let server = TestServer::new(|_| {
            TestResponse::sse(
                "data: {\"type\":\"error\",\"error\":{\"message\":\"quota for sk-secret exhausted\"}}\n",
            )
        });
        let mut service = test_service(Some(api_key_resolver("openai", "sk-secret")));
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.openai_responses_url = server.url();
        }));
        let error = service
            .search(
                "quota",
                Options {
                    provider: "openai".to_owned(),
                    ..Options::default()
                },
            )
            .expect_err("stream error surfaces");
        assert!(
            error.to_string().contains("quota for [REDACTED] exhausted"),
            "{error}"
        );
    }

    #[test]
    fn openai_answer_without_a_web_search_call_is_not_a_search() {
        let server = TestServer::new(|_| {
            TestResponse::sse(
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"From memory.\"}]}}\n",
            )
        });
        let mut service = test_service(Some(api_key_resolver("openai", "sk-test")));
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.openai_responses_url = server.url();
        }));
        let options = Options {
            provider: "openai".to_owned(),
            ..Options::default()
        };
        let error = service
            .search("remembered", options.clone())
            .expect_err("no hosted search ran");
        assert!(error.to_string().contains("no web_search_call"), "{error}");

        let searched = TestServer::new(|_| TestResponse::sse(OPENAI_SEARCH_SSE));
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.openai_responses_url = searched.url();
        }));
        let response = service.search("searched", options).expect("hosted search");
        assert_eq!(response.answer, "An answer.");
        assert_eq!(searched.requests()[0].json()["model"], DEFAULT_SEARCH_MODEL);
    }

    fn exa_query_server() -> TestServer {
        TestServer::new(|request| {
            let query = request.json()["params"]["arguments"]["query"]
                .as_str()
                .expect("query")
                .to_owned();
            if query == "beta" {
                return TestResponse::status(500, "beta broke");
            }
            TestResponse::mcp_text(&format!(
                "Title: {query}\nURL: https://example.com/{query}\nHighlights:\nanswer for {query}"
            ))
        })
    }

    #[test]
    fn web_search_tool_keeps_successful_queries_when_one_fails() {
        let server = exa_query_server();
        let mut service = test_service(None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = server.url();
        }));
        let tool = service.tool();
        let updates = Arc::new(AtomicUsize::new(0));
        let updates_seen = updates.clone();
        let result = (tool.execute)(
            agent::CancellationToken::default(),
            "call-1".to_owned(),
            BTreeMap::from([
                ("queries".to_owned(), json!(["alpha", "beta"])),
                ("provider".to_owned(), json!("exa")),
                ("numResults".to_owned(), json!(1)),
            ]),
            Arc::new(move |_| {
                updates_seen.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .expect("one query succeeded");

        assert_eq!(updates.load(Ordering::Relaxed), 2);
        let text = tool_text(&result);
        assert!(text.contains("## alpha"), "{text}");
        assert!(
            text.contains("## beta\n\nError: HTTP 500: beta broke"),
            "{text}"
        );
        assert_eq!(
            text.matches("answer for alpha").count(),
            1,
            "snippets are not repeated in the source list: {text}"
        );
        let details = result.details.expect("details");
        assert_eq!(details[0]["provider"], "exa");
        assert_eq!(details[1]["query"], "beta");
        assert_eq!(details[1]["error"], "HTTP 500: beta broke");

        let error = service
            .execute_tool(
                &agent::CancellationToken::default(),
                &BTreeMap::from([
                    ("queries".to_owned(), json!(["beta", "beta"])),
                    ("provider".to_owned(), json!("exa")),
                ]),
                &(Arc::new(|_| {}) as agent::ToolUpdate),
            )
            .expect_err("every query failed");
        assert!(
            error.to_string().contains("every web search query failed"),
            "{error}"
        );
    }

    #[test]
    fn web_search_tool_runs_three_queries_at_a_time() {
        let started = Arc::new(AtomicUsize::new(0));
        let seen_by_first = Arc::new(AtomicUsize::new(0));
        let (server_started, server_seen) = (started.clone(), seen_by_first.clone());
        let server = TestServer::new(move |request| {
            // The first request waits (bounded) for the other workers, which
            // only start while it is still in flight if queries overlap.
            if server_seen.load(Ordering::Acquire) == 0 {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while server_started.load(Ordering::Acquire) < 3
                    && std::time::Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(5));
                }
                server_seen.store(server_started.load(Ordering::Acquire), Ordering::Release);
            }
            let query = request.json()["params"]["arguments"]["query"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            TestResponse::mcp_text(&format!(
                "Title: {query}\nURL: https://example.com/{query}\nHighlights:\nok"
            ))
        });
        let mut service = test_service(None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = server.url();
        }));
        let counter = started.clone();
        let update: agent::ToolUpdate = Arc::new(move |_| {
            counter.fetch_add(1, Ordering::AcqRel);
        });
        let result = service
            .execute_tool(
                &agent::CancellationToken::default(),
                &BTreeMap::from([
                    ("queries".to_owned(), json!(["q1", "q2", "q3", "q4"])),
                    ("provider".to_owned(), json!("exa")),
                ]),
                &update,
            )
            .expect("all queries");

        assert_eq!(seen_by_first.load(Ordering::Acquire), 3);
        assert_eq!(started.load(Ordering::Acquire), 4);
        let text = tool_text(&result);
        let positions = ["## q1", "## q2", "## q3", "## q4"]
            .map(|heading| text.find(heading).expect("heading"));
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{text}");
    }

    #[test]
    fn input_validation_limits_queries_and_rejects_invalid_fields() {
        let service = test_service(None);
        let update: agent::ToolUpdate = Arc::new(|_| {});
        let no_query = service.execute_tool(
            &agent::CancellationToken::default(),
            &BTreeMap::new(),
            &update,
        );
        assert!(no_query.unwrap_err().to_string().contains("no query"));

        let too_many = BTreeMap::from([(
            "queries".to_owned(),
            Value::Array(
                (0..=MAX_QUERIES)
                    .map(|index| json!(format!("q{index}")))
                    .collect(),
            ),
        )]);
        assert!(
            service
                .execute_tool(&agent::CancellationToken::default(), &too_many, &update)
                .unwrap_err()
                .to_string()
                .contains("at most")
        );

        let invalid_recency = BTreeMap::from([
            ("query".to_owned(), json!("q")),
            ("recencyFilter".to_owned(), json!("tomorrow")),
        ]);
        assert!(
            service
                .execute_tool(
                    &agent::CancellationToken::default(),
                    &invalid_recency,
                    &update
                )
                .unwrap_err()
                .to_string()
                .contains("invalid recencyFilter")
        );

        let long_objective = BTreeMap::from([
            ("query".to_owned(), json!("q")),
            (
                "objective".to_owned(),
                json!("é".repeat(MAX_OBJECTIVE_CHARS + 1)),
            ),
        ]);
        assert!(
            service
                .execute_tool(
                    &agent::CancellationToken::default(),
                    &long_objective,
                    &update
                )
                .unwrap_err()
                .to_string()
                .contains("objective must be")
        );
        let text_count = BTreeMap::from([
            ("query".to_owned(), json!("q")),
            ("numResults".to_owned(), json!("five")),
        ]);
        assert!(
            service
                .execute_tool(&agent::CancellationToken::default(), &text_count, &update)
                .unwrap_err()
                .to_string()
                .contains("numResults must be a number")
        );
    }

    #[test]
    fn result_counts_floor_and_clamp_like_upstream() {
        let count = |value: Value| {
            options_from_params(
                &BTreeMap::from([("numResults".to_owned(), value)]),
                JsonCompatibility::Compatible,
            )
            .expect("count")
            .num_results
        };
        assert_eq!(count(json!(7.9)), 7);
        assert_eq!(count(json!(1.5)), 1);
        assert_eq!(count(json!(0)), 1);
        assert_eq!(count(json!(-3)), 1);
        assert_eq!(count(json!(50)), MAX_RESULTS);
        assert_eq!(count(Value::Null), DEFAULT_RESULTS, "null means omitted");
        let schema = web_search_schema();
        assert_eq!(schema["properties"]["numResults"]["type"], "integer");
        assert_eq!(schema["properties"]["numResults"]["minimum"], 1);
        assert_eq!(schema["properties"]["numResults"]["maximum"], 20);
        assert!(schema["properties"]["objective"].is_object());
        assert!(schema["properties"]["category"].is_object());
    }

    #[test]
    fn stringified_arrays_and_empty_optional_fields_are_accepted() {
        let compatible = JsonCompatibility::Compatible;
        let queries = |entries: &[(&str, Value)]| {
            query_params(
                &entries
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), value.clone()))
                    .collect(),
                compatible,
            )
        };
        assert_eq!(
            queries(&[("queries", json!("[\"a\", \" b \"]"))]).expect("JSON-string queries"),
            ["a", "b"]
        );
        assert_eq!(
            queries(&[("query", json!("[\"x\",\"y\"]"))]).expect("JSON array in query"),
            ["x", "y"]
        );
        assert_eq!(
            queries(&[("query", json!("[1, \"y\"]"))]).expect("mixed array stays literal"),
            ["[1, \"y\"]"]
        );
        assert_eq!(
            queries(&[("query", json!("rust [async] book"))]).expect("brackets inside text"),
            ["rust [async] book"]
        );
        assert!(
            queries(&[("queries", json!("[\"a\""))])
                .unwrap_err()
                .to_string()
                .contains("not valid JSON")
        );
        assert!(
            queries(&[("queries", json!([1, 2]))])
                .unwrap_err()
                .to_string()
                .contains("array of strings")
        );

        let options = options_from_params(
            &BTreeMap::from([
                (
                    "domainFilter".to_owned(),
                    json!("[\"go.dev\", \"-old.go.dev\"]"),
                ),
                ("workflow".to_owned(), json!("")),
                ("recencyFilter".to_owned(), json!("")),
                ("provider".to_owned(), json!("")),
                ("objective".to_owned(), Value::Null),
                ("category".to_owned(), json!(" news ")),
            ]),
            compatible,
        )
        .expect("lenient options");
        assert_eq!(options.domain_filter, ["go.dev", "-old.go.dev"]);
        assert_eq!(options.category, "news");
        assert!(options.objective.is_empty());
        assert!(
            options_from_params(
                &BTreeMap::from([("workflow".to_owned(), json!("later"))]),
                compatible
            )
            .unwrap_err()
            .to_string()
            .contains("invalid workflow")
        );
    }

    #[test]
    fn configured_provider_lists_are_tried_in_order_skipping_unknown_names() {
        let server = TestServer::new(|request| {
            if request.path.starts_with("/kagi") {
                TestResponse::status(500, "kagi down")
            } else {
                exa_hit()
            }
        });
        let config = scratch_file(
            "provider-list",
            r#"{"provider":["brave","kagi","exa"],"kagiApiKey":"kagi-key"}"#,
        );
        let mut service = config_service(&config, None);
        let base = server.url();
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = format!("{base}/exa");
            endpoints.kagi_search_url = format!("{base}/kagi");
        }));
        let response = service
            .search("listed", Options::default())
            .expect("exa after kagi");
        assert_eq!(response.provider, "exa");
        assert_eq!(request_paths(&server), ["kagi", "exa"]);

        std::fs::write(&config, r#"{"provider":["brave","serper"]}"#).expect("rewrite config");
        let response = service
            .search("unknown names", Options::default())
            .expect("automatic selection");
        assert_eq!(response.provider, "exa");

        std::fs::write(&config, r#"{"provider":"brave"}"#).expect("rewrite config");
        assert!(
            service
                .search("single unknown", Options::default())
                .unwrap_err()
                .to_string()
                .contains("unsupported web search provider")
        );
        let _ = std::fs::remove_file(config);
    }

    #[test]
    fn gateway_base_urls_route_keyed_exa_and_kagi_requests() {
        let server = TestServer::new(|request| {
            if request.path.contains("/api/v1/search") {
                TestResponse::ok_json(
                    json!({"data": {"search": [{"title": "K", "url": "https://kagi.example/"}]}})
                        .to_string(),
                )
            } else {
                TestResponse::ok_json(
                    json!({"results": [{"title": "E", "url": "https://exa.example/", "highlights": ["hit"]}]})
                        .to_string(),
                )
            }
        });
        let config = scratch_file(
            "gateways",
            &json!({
                "exaApiKey": "exa-key",
                "exaBaseUrl": format!("{}/exa-gw/", server.url()),
                "kagiApiKey": "kagi-key",
                "kagiBaseUrl": format!("{}/kagi-gw", server.url()),
            })
            .to_string(),
        );
        let service = config_service(&config, None);
        let exa = service
            .search(
                "gateway",
                Options {
                    provider: "exa".to_owned(),
                    objective: "find the release notes".to_owned(),
                    category: "news".to_owned(),
                    ..Options::default()
                },
            )
            .expect("Exa through the gateway");
        assert_eq!(exa.results[0].snippet, "hit");
        let kagi = service
            .search(
                "gateway",
                Options {
                    provider: "kagi".to_owned(),
                    ..Options::default()
                },
            )
            .expect("Kagi through the gateway");
        assert_eq!(kagi.provider, "kagi");

        let requests = server.requests();
        assert_eq!(requests[0].path, "/exa-gw/search");
        assert_eq!(requests[0].header("x-exa-integration"), Some("goshcoder"));
        assert_eq!(requests[0].header("x-api-key"), Some("exa-key"));
        assert_eq!(requests[0].json()["objective"], "find the release notes");
        assert_eq!(requests[0].json()["category"], "news");
        assert_eq!(requests[1].path, "/kagi-gw/api/v1/search");
        let _ = std::fs::remove_file(&config);

        for (base, problem) in [
            ("http://gateway.example", "HTTPS"),
            ("https://user:pass@gateway.example", "credentials"),
            ("https://gateway.example/?key=1", "query"),
            ("gateway.example", "HTTPS"),
        ] {
            let config = scratch_file(
                "bad-gateway",
                &json!({"exaApiKey": "exa-key", "exaBaseUrl": base}).to_string(),
            );
            let error = config_service(&config, None)
                .search(
                    "bad",
                    Options {
                        provider: "exa".to_owned(),
                        ..Options::default()
                    },
                )
                .expect_err("rejected gateway");
            let _ = std::fs::remove_file(config);
            assert!(error.to_string().contains("exaBaseUrl"), "{error}");
            assert!(error.to_string().contains(problem), "{base}: {error}");
        }
        assert_eq!(
            validate_gateway_base_url("http://localhost:8080/exa/"),
            Ok("http://localhost:8080/exa".to_owned())
        );
        assert_eq!(
            validate_gateway_base_url("http://[::1]:9/"),
            Ok("http://[::1]:9".to_owned())
        );
    }

    #[test]
    fn search_model_preference_and_official_bases() {
        let pick = |ids: &[&str]| pick_search_model(ids.iter().copied());
        assert_eq!(
            pick(&[
                "gpt-5.6-terra",
                "gpt-5.6-luna",
                "gpt-5.4-luna",
                "gpt-realtime-2.1"
            ])
            .as_deref(),
            Some("gpt-5.6-luna")
        );
        assert_eq!(
            pick(&["gpt-5.9", "gpt-5.10", "gpt-5.10-pro", "gpt-5.10-mini"]).as_deref(),
            Some("gpt-5.10"),
            "numeric order, bare versions before suffixed ids"
        );
        assert_eq!(
            pick(&["gpt-6-luna-pro", "gpt-5.5-mini"]).as_deref(),
            Some("gpt-5.5-mini")
        );
        assert_eq!(pick(&["gpt-5-ultra"]), None);
        assert_eq!(pick(&[]), None);

        assert!(is_official_openai_base_url(
            "openai",
            "https://api.openai.com/v1/"
        ));
        assert!(is_official_openai_base_url(
            "openai-codex",
            "https://chatgpt.com/backend-api"
        ));
        assert!(!is_official_openai_base_url(
            "openai",
            "http://127.0.0.1:20998"
        ));
        assert!(!is_official_openai_base_url(
            "openai",
            "https://chatgpt.com/backend-api"
        ));
        assert!(!is_official_openai_base_url(
            "mistral",
            "https://api.openai.com/v1"
        ));
    }

    #[test]
    fn compatibility_mode_accepts_snake_case_config_and_parameters() {
        let config = scratch_file(
            "compatible",
            r#"{"search_provider":"kagi","kagi_api_key":"compatible-key"}"#,
        );
        let mut service = config_service(&config, None);
        let configuration = service.load_config().expect("compatible config");
        assert_eq!(configuration.search_provider, ["kagi"]);
        assert_eq!(configuration.kagi_api_key, "compatible-key");

        let options = options_from_params(
            &BTreeMap::from([
                ("num_results".to_owned(), json!(2)),
                ("recency_filter".to_owned(), json!("week")),
                ("include_content".to_owned(), json!(true)),
                ("domain_filter".to_owned(), json!(["example.com"])),
            ]),
            JsonCompatibility::Compatible,
        )
        .expect("compatible parameters");
        assert_eq!(options.num_results, 2);
        assert_eq!(options.recency_filter, "week");
        assert!(options.include_content);

        service.set_json_compatibility(JsonCompatibility::Strict);
        assert!(
            service
                .load_config()
                .unwrap_err()
                .to_string()
                .contains("compatible JSON mode")
        );
        let _ = std::fs::remove_file(config);
    }

    #[test]
    fn citations_jwt_and_provider_errors_are_normalized_and_redacted() {
        assert_eq!(
            normalize_citation_url("https://go.dev/?q=rust&utm_source=openai"),
            Some("https://go.dev/?q=rust".to_owned())
        );
        assert_eq!(normalize_citation_url("javascript:alert(1)"), None);
        assert_eq!(
            normalize_citation_url("https://go.dev/doc\t/faq\n"),
            Some("https://go.dev/doc/faq".to_owned()),
            "control characters the parser drops must not resurface in the citation"
        );
        assert_eq!(
            normalize_citation_url("https://go.dev/?utm_source=openai&q=a\tb"),
            Some("https://go.dev/?q=ab".to_owned())
        );
        assert_eq!(
            codex_account_id(&test_codex_jwt("acct")),
            Some("acct".to_owned())
        );
        assert_eq!(codex_account_id("not.a.jwt.extra"), None);
        assert_eq!(redact("key=secret", "secret"), "key=[REDACTED]");

        let server = TestServer::new(|_| TestResponse {
            status: 401,
            content_type: "text/plain",
            body: "invalid key secret-token and Bearer secret-token".to_owned(),
            location: None,
        });
        let config = scratch_file(
            "redaction",
            r#"{"provider":"kagi","kagiApiKey":"secret-token"}"#,
        );
        let mut service = config_service(&config, None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.kagi_search_url = server.url();
        }));
        let error = service
            .search("redaction", Options::default())
            .expect_err("Kagi response should fail");
        let _ = std::fs::remove_file(config);
        assert!(error.to_string().contains("[REDACTED]"));
        assert!(!error.to_string().contains("secret-token"));
    }

    #[test]
    fn provider_response_body_is_bounded_before_parsing() {
        let oversized = "x".repeat(MAX_RESPONSE_BODY_BYTES + 1);
        let server = TestServer::new(move |_| TestResponse::ok_json(oversized.clone()));
        let mut service = test_service(None);
        service.set_endpoints(endpoints_with(|endpoints| {
            endpoints.exa_mcp_url = server.url();
        }));

        let error = service
            .search(
                "bounded",
                Options {
                    provider: "exa".to_owned(),
                    ..Options::default()
                },
            )
            .expect_err("oversized response must be rejected");
        assert!(error.to_string().contains("exceeds 8 MiB"));
    }

    #[test]
    fn bounded_reads_cancel_and_preserve_utf8_output_boundaries() {
        let mut input = Cursor::new(vec![b'x'; 17]);
        assert_eq!(
            read_bounded(&mut input, 16).expect("bounded read").len(),
            17
        );
        assert_eq!(clip_utf8("éé", 3), "é");
        assert_eq!(compact_text(" one\n two  three ", 9), "one tw...");

        let cancellation = agent::CancellationToken::default();
        cancellation.cancel();
        assert!(
            check_cancelled(&cancellation)
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
    }

    #[test]
    fn parses_direct_openai_and_kagi_error_shapes() {
        let parsed = parse_openai_output(
            br#"{"output":[{"type":"message","content":[{"text":"answer","annotations":[{"type":"url_citation","url":"https://example.com/","title":"Example"}]}]}]}"#,
        )
        .expect("direct response");
        assert!(!parsed.web_search_call_seen);
        assert_eq!(openai_answer(&parsed.output), "answer");
        assert_eq!(openai_results(&parsed.output, 5)[0].title, "Example");
        let array = parse_openai_output(br#"[{"type":"web_search_call"}]"#).expect("array");
        assert!(array.web_search_call_seen);
        assert!(parse_openai_output(b"{not json").is_err());

        let payload = json!({"errors": [{"message": "first"}, {"code": "second"}]});
        assert_eq!(kagi_error(&payload), Some("first; second".to_owned()));
    }
}
