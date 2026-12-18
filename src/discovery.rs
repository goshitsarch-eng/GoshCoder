//! Asynchronous, cancellable host provider discovery, capability reporting,
//! connection testing, and searchable role-validated model selection for
//! GoshCoder 2.4.0.
//!
//! Design guarantees:
//! - Inspects the authoritative [`crate::catalog::Catalog`] and installed
//!   official coding-agent CLIs rather than hardcoding model lists.
//! - Distinguishes [`CapabilitySource::Verified`] facts from
//!   [`CapabilitySource::Inferred`] and [`CapabilitySource::Unavailable`] facts.
//! - Never reads, extracts, logs, or exports provider credentials or session
//!   tokens, never fabricates subscription quotas, and never claims a reasoning
//!   level is active when unsupported or clamped by the model/provider.
//! - All subprocess version probes and network connection tests run off the TUI
//!   thread with bounded timeouts and responsive [`CancellationToken`] checks.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static ACTIVE_DISCOVERY_WORKERS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_DISCOVERY_READERS: AtomicUsize = AtomicUsize::new(0);

struct AtomicScopeGuard(&'static AtomicUsize);
impl AtomicScopeGuard {
    fn enter(counter: &'static AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}
impl Drop for AtomicScopeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Returns the number of live background discovery/connection-test worker threads (R6-19).
pub fn active_discovery_workers() -> usize {
    ACTIVE_DISCOVERY_WORKERS.load(Ordering::Acquire)
}

/// Returns the number of live version-probe pipe-reader threads (R6-19).
#[cfg(test)]
pub(crate) fn active_discovery_reader_threads() -> usize {
    ACTIVE_DISCOVERY_READERS.load(Ordering::Acquire)
}

use reqwest::{
    blocking::Client,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
    redirect::Policy as RedirectPolicy,
};
use serde::{Deserialize, Serialize};

use crate::{
    advisor::{self, BillingKind},
    agent::CancellationToken,
    agents::{self, AllowanceKind, AuditReadOnlyEnforcement, ModelIdentitySource},
    auto_config::RoleTarget,
    catalog::{AuthKind, AuthMechanism, Catalog, CatalogError, Provider},
    decision::{
        DecisionProvider, OPENROUTER_DEFAULT_MODEL, TYPESAFE_DEFAULT_ENDPOINT,
        TYPESAFE_DEFAULT_MODEL, TYPESAFE_DEFAULT_MODELS_URL, is_jev_router_model,
    },
    llm, providers, stream,
};

/// Maximum time spent probing one local coding-agent binary for `--version`.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_millis(2_000);
/// Maximum time spent on one lightweight HTTP connection probe.
const CONNECTION_PROBE_TIMEOUT: Duration = Duration::from_secs(6);
/// Poll granularity for responsive cancellation during subprocess / HTTP waits.
const CANCEL_POLL_STEP: Duration = Duration::from_millis(25);
/// Maximum bytes kept from a CLI `--version` output line.
const MAX_VERSION_LEN: usize = 96;

/// Truthful provenance of a discovered provider or model capability.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapabilitySource {
    /// Directly verified from live metadata, official config, or CLI probe.
    Verified,
    /// Inferred from the bundled catalog or documented provider profile.
    Inferred,
    /// Not exposed or not reliably verifiable on this host.
    #[default]
    Unavailable,
}

impl CapabilitySource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Inferred => "inferred",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Truthful authentication status discovered for a provider.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum AuthDiscoveryStatus {
    Authenticated {
        mechanism: AuthMechanism,
        source: String,
        #[serde(default)]
        ambient: bool,
        #[serde(default)]
        environment_shadowed: bool,
    },
    /// Coding-agent binary is installed on PATH, but account sign-in & subscription
    /// allowance have not been verified by a live probe (S14).
    InstalledUnverified {
        mechanism: AuthMechanism,
        source: String,
        #[serde(default)]
        environment_shadowed: bool,
    },
    Expired {
        detail: String,
    },
    Retired {
        detail: String,
    },
    Unconfigured {
        hint: String,
    },
}

impl AuthDiscoveryStatus {
    /// Returns true ONLY when authentication is genuinely verified (S14:
    /// an installed CLI binary whose account sign-in has NOT been verified
    /// is NOT reported as verified-ready!).
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Authenticated { .. })
    }

    /// Returns true when the provider is either verified-ready OR an installed
    /// coding-agent CLI whose account sign-in is verified at execution time.
    pub const fn is_installed_or_ready(&self) -> bool {
        matches!(
            self,
            Self::Authenticated { .. } | Self::InstalledUnverified { .. }
        )
    }

    pub const fn is_verified_authenticated(&self) -> bool {
        matches!(self, Self::Authenticated { .. })
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Authenticated {
                source,
                ambient,
                environment_shadowed,
                ..
            } => {
                let mut out = source.clone();
                if *ambient {
                    out.push_str(" (ambient)");
                }
                if *environment_shadowed {
                    out.push_str(" · env shadowed");
                }
                out
            }
            Self::InstalledUnverified {
                source,
                environment_shadowed,
                ..
            } => {
                let mut out = source.clone();
                if *environment_shadowed {
                    out.push_str(" · env shadowed");
                }
                out
            }
            Self::Expired { detail } => format!("expired: {detail}"),
            Self::Retired { detail } => format!("retired: {detail}"),
            Self::Unconfigured { hint } => hint.clone(),
        }
    }

    pub const fn mechanism(&self) -> Option<AuthMechanism> {
        match self {
            Self::Authenticated { mechanism, .. } | Self::InstalledUnverified { mechanism, .. } => {
                Some(*mechanism)
            }
            _ => None,
        }
    }
}

/// Truthful subscription quota availability discovered for a provider.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum SubscriptionAvailability {
    Reported {
        summary: String,
        windows: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        resets_in: Option<String>,
    },
    RateLimited {
        note: String,
    },
    Exhausted {
        note: String,
    },
    Unavailable {
        note: String,
    },
    #[default]
    NotApplicable,
}

impl SubscriptionAvailability {
    pub fn summary(&self) -> String {
        match self {
            Self::Reported {
                summary, resets_in, ..
            } => match resets_in {
                Some(reset) => format!("{summary} (resets {reset})"),
                None => summary.clone(),
            },
            Self::RateLimited { note } => format!("rate limited ({note})"),
            Self::Exhausted { note } => format!("exhausted ({note})"),
            Self::Unavailable { note } => note.clone(),
            Self::NotApplicable => "n/a".to_owned(),
        }
    }
}

/// Status of an asynchronous provider connection test.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum ConnectionTestStatus {
    #[default]
    Untested,
    Testing,
    Ok {
        latency_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        resolved_model: Option<String>,
        detail: String,
        source: CapabilitySource,
    },
    /// Coding-agent binary responded (`--version`), but account authentication
    /// has NOT been verified yet (S14: never misrepresented as `Ok`!).
    BinaryReachableUnverified {
        latency_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        resolved_model: Option<String>,
        detail: String,
    },
    Failed {
        detail: String,
    },
    Cancelled,
}

impl ConnectionTestStatus {
    pub fn summary(&self) -> String {
        match self {
            Self::Untested => "untested".to_owned(),
            Self::Testing => "testing…".to_owned(),
            Self::Ok {
                latency_ms, detail, ..
            } => format!("ok ({latency_ms} ms) · {detail}"),
            Self::BinaryReachableUnverified {
                latency_ms, detail, ..
            } => format!("CLI reachable ({latency_ms} ms, sign-in unverified) · {detail}"),
            Self::Failed { detail } => format!("failed: {detail}"),
            Self::Cancelled => "cancelled".to_owned(),
        }
    }
}

/// One discovered model entry exposed by a provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredModel {
    pub provider: String,
    pub id: String,
    pub display_name: String,
    /// Effective resolved model ID when `id` is an alias (e.g. `codex-cli/default` -> `gpt-6.3-astra`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_resolved_model: Option<String>,
    pub effective_source: CapabilitySource,
    pub is_rolling_alias: bool,
    pub supported_thinking: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_thinking: Option<String>,
    pub context_window: u64,
    pub max_tokens: u64,
    pub cost_summary: String,
    pub supports_read_only_audit: bool,
    pub is_agent_bridge: bool,
    pub capability_source: CapabilitySource,
}

impl DiscoveredModel {
    pub fn reference(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}

/// Complete discovery card for one provider (coding-agent CLI, API, or gateway).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredProvider {
    pub provider_id: String,
    pub name: String,
    pub is_agent_bridge: bool,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub version_source: CapabilitySource,
    pub auth_status: AuthDiscoveryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_kind: Option<BillingKind>,
    pub billing_label: String,
    pub available_models: Vec<DiscoveredModel>,
    pub subscription_availability: SubscriptionAvailability,
    pub connection_status: ConnectionTestStatus,
    pub known_limitations: Vec<String>,
    pub setup_hint: String,
}

impl DiscoveredProvider {
    /// True ONLY when credentials/sign-in are verified ready (S14).
    pub fn is_ready(&self) -> bool {
        self.auth_status.is_ready() && (!self.is_agent_bridge || self.installed)
    }

    /// True when the provider is selectable (verified ready OR installed coding-agent CLI).
    pub fn is_selectable(&self) -> bool {
        self.auth_status.is_installed_or_ready() && (!self.is_agent_bridge || self.installed)
    }

    pub fn is_subscription_or_agent(&self) -> bool {
        matches!(
            self.billing_kind,
            Some(BillingKind::Subscription | BillingKind::AgentSignIn)
        )
    }
}

/// Full host discovery snapshot.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDiscoveryReport {
    pub providers: Vec<DiscoveredProvider>,
    pub scanned_at_ms: i64,
    pub duration_ms: u64,
    pub cancelled: bool,
}

impl ProviderDiscoveryReport {
    pub fn provider(&self, id: &str) -> Option<&DiscoveredProvider> {
        self.providers.iter().find(|p| p.provider_id == id)
    }

    pub fn provider_mut(&mut self, id: &str) -> Option<&mut DiscoveredProvider> {
        self.providers.iter_mut().find(|p| p.provider_id == id)
    }

    pub fn ready_providers(&self) -> impl Iterator<Item = &DiscoveredProvider> {
        self.providers.iter().filter(|p| p.is_ready())
    }

    pub fn installed_agents(&self) -> impl Iterator<Item = &DiscoveredProvider> {
        self.providers
            .iter()
            .filter(|p| p.is_agent_bridge && p.installed)
    }
}

/// Streaming events emitted by asynchronous provider discovery.
#[derive(Clone, Debug)]
pub enum DiscoveryEvent {
    Progress {
        completed: usize,
        total: usize,
        provider_id: String,
    },
    ProviderUpdated(Box<DiscoveredProvider>),
    Finished(ProviderDiscoveryReport),
}

/// Events emitted by an asynchronous provider connection test.
#[derive(Clone, Debug)]
pub enum ConnectionTestEvent {
    Started {
        provider_id: String,
    },
    Finished {
        provider_id: String,
        status: ConnectionTestStatus,
    },
}

/// Engineering role used to filter and validate candidate models.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelSearchRole {
    Executor,
    Advisor,
    Arbitrator,
    AuditExecutor,
    HardeningExecutor,
    Summarizer,
    DecisionEngine,
}

impl ModelSearchRole {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Executor => "Executor",
            Self::Advisor => "Advisor",
            Self::Arbitrator => "Arbitrator",
            Self::AuditExecutor => "Independent Audit Executor",
            Self::HardeningExecutor => "Hardening Executor",
            Self::Summarizer => "Context Summarizer",
            Self::DecisionEngine => "Decision Engine (Jev)",
        }
    }
}

/// Billing filter in the searchable model selector.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BillingFilter {
    #[default]
    All,
    SubscriptionOnly,
    MeteredOnly,
}

impl BillingFilter {
    pub const ALL: [Self; 3] = [Self::All, Self::SubscriptionOnly, Self::MeteredOnly];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All billing",
            Self::SubscriptionOnly => "Subscription / CLI",
            Self::MeteredOnly => "Metered API / Gateway",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::SubscriptionOnly,
            Self::SubscriptionOnly => Self::MeteredOnly,
            Self::MeteredOnly => Self::All,
        }
    }
}

/// Query passed to [`search_models`].
#[derive(Clone, Debug, Default)]
pub struct ModelSearchQuery {
    pub text: String,
    pub provider_filter: Option<String>,
    pub billing_filter: BillingFilter,
    pub role: Option<ModelSearchRole>,
    pub ready_only: bool,
    pub allow_agent_summarizer: bool,
    /// Optional peer model (e.g. executor when choosing an advisor) to flag self-review.
    pub exclude_same_as: Option<String>,
}

/// One searchable model row returned for UI selectors and presets.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectableModel {
    pub provider: String,
    pub provider_name: String,
    pub model_id: String,
    pub display_name: String,
    pub effective_resolved_model: Option<String>,
    pub effective_source: CapabilitySource,
    pub is_rolling_alias: bool,
    pub supported_thinking: Vec<String>,
    pub billing_kind: Option<BillingKind>,
    pub billing_label: String,
    pub auth_ready: bool,
    pub cost_summary: String,
    pub eligible: bool,
    pub ineligibility_reason: Option<String>,
}

impl SelectableModel {
    pub fn reference(&self) -> String {
        format!("{}/{}", self.provider, self.model_id)
    }

    pub fn effective_label(&self) -> String {
        match &self.effective_resolved_model {
            Some(resolved) if resolved != &self.model_id => {
                format!(
                    "{} -> {} ({})",
                    self.display_name,
                    agents::humanize_model_name(resolved, None),
                    self.effective_source.label()
                )
            }
            _ => self.display_name.clone(),
        }
    }
}

/// Returns true when a model ID is a documented rolling alias that should be
/// preserved verbatim when explicitly chosen by the user.
pub fn is_rolling_model_alias(provider: &str, model_id: &str) -> bool {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('~')
        || trimmed.ends_with("-latest")
        || trimmed.contains("-latest:")
        || trimmed == "default"
        || trimmed == "auto"
        || trimmed.starts_with("auto/")
    {
        return true;
    }
    provider == "claude-code" && matches!(trimmed, "opus" | "sonnet" | "haiku" | "fable")
}

/// Runs provider discovery on a background worker thread and streams updates.
pub fn spawn_provider_discovery(
    catalog: Arc<Catalog>,
    workspace: Option<PathBuf>,
    probe_versions: bool,
    cancel: CancellationToken,
) -> Receiver<DiscoveryEvent> {
    spawn_provider_discovery_tracked(catalog, workspace, probe_versions, cancel).0
}

/// Runs provider discovery on a background worker thread, returning both the event
/// receiver and the worker [`JoinHandle`] so callers can account for worker lifetime (R6-19).
pub fn spawn_provider_discovery_tracked(
    catalog: Arc<Catalog>,
    workspace: Option<PathBuf>,
    probe_versions: bool,
    cancel: CancellationToken,
) -> (Receiver<DiscoveryEvent>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let _guard = AtomicScopeGuard::enter(&ACTIVE_DISCOVERY_WORKERS);
        let report = discover_providers_with_sink(
            &catalog,
            workspace.as_deref(),
            probe_versions,
            &cancel,
            |event| {
                let _ = tx.send(event);
            },
        );
        let _ = tx.send(DiscoveryEvent::Finished(report));
    });
    (rx, handle)
}

/// Synchronous provider discovery suitable for CLI commands and deterministic tests.
pub fn discover_providers_sync(
    catalog: &Catalog,
    workspace: Option<&Path>,
    probe_versions: bool,
    cancel: &CancellationToken,
) -> ProviderDiscoveryReport {
    discover_providers_with_sink(catalog, workspace, probe_versions, cancel, |_| {})
}

fn discover_providers_with_sink(
    catalog: &Catalog,
    workspace: Option<&Path>,
    probe_versions: bool,
    cancel: &CancellationToken,
    mut sink: impl FnMut(DiscoveryEvent),
) -> ProviderDiscoveryReport {
    let started = Instant::now();
    let all_providers = catalog.providers();
    let total = all_providers.len();
    let env_lookup = |name: &str| std::env::var(name).ok();
    let mut discovered = Vec::with_capacity(total);
    let mut cancelled = false;

    for (idx, provider) in all_providers.iter().enumerate() {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        sink(DiscoveryEvent::Progress {
            completed: idx,
            total,
            provider_id: provider.id.clone(),
        });
        let card = discover_one_provider(
            catalog,
            provider,
            workspace,
            probe_versions,
            &env_lookup,
            cancel,
        );
        sink(DiscoveryEvent::ProviderUpdated(Box::new(card.clone())));
        discovered.push(card);
    }

    // Sort: ready coding-agent bridges first, then ready API/gateway providers,
    // then unconfigured agents, then unconfigured API providers alphabetically.
    discovered.sort_by(|a, b| {
        let rank = |p: &DiscoveredProvider| match (p.is_ready(), p.is_agent_bridge) {
            (true, true) => 0u8,
            (true, false) => 1u8,
            (false, true) => 2u8,
            (false, false) => 3u8,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });

    ProviderDiscoveryReport {
        providers: discovered,
        scanned_at_ms: now_epoch_ms(),
        duration_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        cancelled,
    }
}

fn discover_one_provider(
    catalog: &Catalog,
    provider: &Provider,
    workspace: Option<&Path>,
    probe_versions: bool,
    env_lookup: &impl Fn(&str) -> Option<String>,
    cancel: &CancellationToken,
) -> DiscoveredProvider {
    let is_agent = provider.auth_kind == AuthKind::Agent;
    let overview = catalog.auth_overview(&provider.id);

    let (installed, binary_path, version, version_source) = if is_agent {
        let located = agents::locate(&provider.id, env_lookup);
        let is_inst = located.is_some() && overview.active.is_some();
        let (ver, src) = if probe_versions && is_inst {
            match located
                .as_deref()
                .and_then(|bin| probe_binary_version(bin, cancel))
            {
                Some(v) => (Some(v), CapabilitySource::Verified),
                None => (None, CapabilitySource::Unavailable),
            }
        } else {
            (None, CapabilitySource::Unavailable)
        };
        (is_inst, located.map(|p| p.display().to_string()), ver, src)
    } else {
        (true, None, None, CapabilitySource::Unavailable)
    };

    let (auth_status, billing_kind, billing_label) = if is_agent {
        match overview.active {
            Some(mechanism) => {
                let b = advisor::billing(&provider.id, mechanism, &overview.environment);
                // S14: Distinguish installed CLI (sign-in unverified) from API-key metered
                // or verified subscription state rather than overclaiming verified auth!
                if b.kind == BillingKind::ApiUsage {
                    (
                        AuthDiscoveryStatus::Authenticated {
                            mechanism,
                            source: format!("installed · {} (API key)", b.label),
                            ambient: false,
                            environment_shadowed: overview.environment_shadowed,
                        },
                        Some(b.kind),
                        b.label,
                    )
                } else {
                    (
                        AuthDiscoveryStatus::InstalledUnverified {
                            mechanism,
                            source: format!("CLI installed · sign-in unverified ({})", b.label),
                            environment_shadowed: overview.environment_shadowed,
                        },
                        Some(b.kind),
                        format!("{} (unverified)", b.label),
                    )
                }
            }
            None => (
                AuthDiscoveryStatus::Unconfigured {
                    hint: format!("install `{}` and sign in", agents::program(&provider.id)),
                },
                None,
                "not installed".to_owned(),
            ),
        }
    } else {
        match catalog.resolve_auth(&provider.id) {
            Ok(Some(auth)) => {
                let mech = overview.active.unwrap_or(AuthMechanism::StoredKey);
                let b = advisor::billing(&provider.id, mech, &overview.environment);
                (
                    AuthDiscoveryStatus::Authenticated {
                        mechanism: mech,
                        source: auth.source().to_owned(),
                        ambient: auth.is_ambient(),
                        environment_shadowed: overview.environment_shadowed,
                    },
                    Some(b.kind),
                    b.label,
                )
            }
            Ok(None) => {
                if let Some(retired) = catalog.retired_login(&provider.id) {
                    (
                        AuthDiscoveryStatus::Retired { detail: retired },
                        None,
                        "retired login".to_owned(),
                    )
                } else {
                    (
                        AuthDiscoveryStatus::Unconfigured {
                            hint: provider_setup_hint_text(provider),
                        },
                        None,
                        "unconfigured".to_owned(),
                    )
                }
            }
            Err(CatalogError::StoredLoginExpired { .. }) => (
                AuthDiscoveryStatus::Expired {
                    detail: "stored login expired; sign in again".to_owned(),
                },
                None,
                "expired".to_owned(),
            ),
            Err(err) => (
                AuthDiscoveryStatus::Unconfigured {
                    hint: err.to_string(),
                },
                None,
                "error".to_owned(),
            ),
        }
    };

    let mut available_models = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for model in provider.models() {
        seen_ids.insert(model.id.clone());
        available_models.push(build_discovered_model(&model, workspace, is_agent));
    }

    // For installed coding-agent CLIs whose active configured model (e.g.
    // `gpt-6.3-astra` in `~/.codex/config.toml`) is not yet in the static
    // bundled list, surface it honestly as a verified/configured discovered model!
    if is_agent && installed {
        let resolved_default =
            agents::resolve_agent_model_identity(&provider.id, "default", workspace);
        if let Some(resolved_id) = resolved_default.resolved_id.as_deref()
            && !seen_ids.contains(resolved_id)
            && let Some(model) = catalog.model(&provider.id, resolved_id)
        {
            seen_ids.insert(resolved_id.to_owned());
            available_models.push(build_discovered_model(&model, workspace, true));
        }
    }

    // Include TypeSafe Jev models cleanly so Jev discovery is transparent.
    if provider.id == "typesafe" && available_models.is_empty() {
        available_models.push(DiscoveredModel {
            provider: "typesafe".to_owned(),
            id: TYPESAFE_DEFAULT_MODEL.to_owned(),
            display_name: "TypeSafe Jev (latest)".to_owned(),
            effective_resolved_model: None,
            effective_source: CapabilitySource::Inferred,
            is_rolling_alias: true,
            supported_thinking: vec!["off".to_owned()],
            effective_thinking: None,
            context_window: 128_000,
            max_tokens: 0,
            cost_summary: "$0.042/1M input (structured decisions)".to_owned(),
            supports_read_only_audit: false,
            is_agent_bridge: false,
            capability_source: CapabilitySource::Inferred,
        });
    }

    let subscription_availability = inspect_subscription_availability(&provider.id, is_agent);
    let known_limitations = collect_provider_limitations(provider, &overview, is_agent);
    let setup_hint = provider_setup_hint_text(provider);

    DiscoveredProvider {
        provider_id: provider.id.clone(),
        name: provider.name.clone(),
        is_agent_bridge: is_agent,
        installed,
        binary_path,
        version,
        version_source,
        auth_status,
        billing_kind,
        billing_label,
        available_models,
        subscription_availability,
        connection_status: ConnectionTestStatus::Untested,
        known_limitations,
        setup_hint,
    }
}

fn build_discovered_model(
    model: &llm::Model,
    workspace: Option<&Path>,
    is_agent: bool,
) -> DiscoveredModel {
    let supported_thinking = stream::supported_thinking_levels(model);
    let is_rolling = is_rolling_model_alias(&model.provider, &model.id);

    let (effective_resolved_model, effective_source, effective_thinking) = if is_agent {
        let ident = agents::resolve_agent_model_identity(&model.provider, &model.id, workspace);
        let src = match ident.source {
            ModelIdentitySource::VerifiedRuntime => CapabilitySource::Verified,
            ModelIdentitySource::ConfiguredAgent | ModelIdentitySource::ConfiguredExplicit => {
                CapabilitySource::Inferred
            }
            ModelIdentitySource::Unverified => CapabilitySource::Unavailable,
        };
        (ident.resolved_id, src, ident.effective_effort)
    } else if is_rolling {
        (None, CapabilitySource::Inferred, None)
    } else {
        (Some(model.id.clone()), CapabilitySource::Inferred, None)
    };

    let display_name = if !model.name.trim().is_empty() {
        model.name.clone()
    } else {
        agents::humanize_model_name(&model.id, None)
    };

    let cost_summary = if is_agent {
        "agent sign-in / subscription".to_owned()
    } else if model.cost.rates.input > 0.0 || model.cost.rates.output > 0.0 {
        format!(
            "${:.2}/${:.2} per 1M",
            model.cost.rates.input, model.cost.rates.output
        )
    } else {
        "pricing unavailable".to_owned()
    };

    let supports_read_only_audit = if is_agent {
        agents::audit_read_only_enforcement(&model.provider).uses_read_only_permission()
    } else {
        advisor::arbitrator_read_only_limitation(&model.provider).is_none()
            && !is_jev_model(&model.provider, &model.id)
    };

    let capability_source = if effective_source == CapabilitySource::Verified {
        CapabilitySource::Verified
    } else {
        CapabilitySource::Inferred
    };

    DiscoveredModel {
        provider: model.provider.clone(),
        id: model.id.clone(),
        display_name,
        effective_resolved_model,
        effective_source,
        is_rolling_alias: is_rolling,
        supported_thinking,
        effective_thinking,
        context_window: model.context_window,
        max_tokens: model.max_tokens,
        cost_summary,
        supports_read_only_audit,
        is_agent_bridge: is_agent,
        capability_source,
    }
}

fn inspect_subscription_availability(
    provider_id: &str,
    is_agent: bool,
) -> SubscriptionAvailability {
    if !is_agent {
        return SubscriptionAvailability::NotApplicable;
    }
    let Some(bridge) = agents::bridge() else {
        return SubscriptionAvailability::Unavailable {
            note: "allowance not exposed until active session".to_owned(),
        };
    };
    let snapshot = bridge.allowance(provider_id);
    match snapshot.kind {
        AllowanceKind::Reported => {
            if snapshot.windows.is_empty() {
                return SubscriptionAvailability::Unavailable {
                    note: "allowance reported without window details".to_owned(),
                };
            }
            let mut min_rem = 100.0_f64;
            let mut parts = Vec::new();
            let mut next_reset: Option<String> = None;
            let now = now_epoch_ms();
            for win in &snapshot.windows {
                if let Some(rem) = win.remaining_percent {
                    min_rem = min_rem.min(rem);
                    parts.push(format!("{} {:.0}%", win.label, rem));
                }
                if next_reset.is_none()
                    && let Some(at) = win.resets_at_ms
                    && at > now
                {
                    next_reset = Some(format_relative_ms(at - now));
                }
            }
            if min_rem <= 0.5 {
                SubscriptionAvailability::Exhausted {
                    note: if parts.is_empty() {
                        "0% remaining".to_owned()
                    } else {
                        parts.join(" · ")
                    },
                }
            } else {
                SubscriptionAvailability::Reported {
                    summary: if parts.is_empty() {
                        "reported".to_owned()
                    } else {
                        parts.join(" · ")
                    },
                    windows: snapshot.windows.len(),
                    resets_in: next_reset,
                }
            }
        }
        AllowanceKind::RateLimits => SubscriptionAvailability::RateLimited {
            note: snapshot
                .note
                .unwrap_or_else(|| "temporary rate limit active".to_owned()),
        },
        AllowanceKind::Unavailable => SubscriptionAvailability::Unavailable {
            note: snapshot
                .note
                .unwrap_or_else(|| "allowance not exposed until active session".to_owned()),
        },
    }
}

fn collect_provider_limitations(
    provider: &Provider,
    overview: &crate::catalog::AuthOverview,
    is_agent: bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    if is_agent {
        match agents::audit_read_only_enforcement(&provider.id) {
            AuditReadOnlyEnforcement::Enforced(desc) => {
                notes.push(format!("Audit read-only: enforced ({desc})"));
            }
            AuditReadOnlyEnforcement::ModeRequested(desc) => {
                notes.push(format!("Audit read-only: mode requested ({desc})"));
            }
            AuditReadOnlyEnforcement::Unavailable(desc) => {
                notes.push(format!("Audit read-only unavailable: {desc}"));
            }
        }
    }
    if let Some(arb_limit) = advisor::arbitrator_read_only_limitation(&provider.id) {
        notes.push(format!("Arbitrator restriction: {arb_limit}"));
    }
    if overview.environment_shadowed {
        notes.push(
            "Environment variable shadows another auth mechanism; pin auth explicitly to prevent accidental billing changes"
                .to_owned(),
        );
    }
    if !is_agent && !overview.environment.is_empty() && provider.auth_kind == AuthKind::Agent {
        notes.push(format!(
            "Billing env override active: {}",
            overview.environment.join(", ")
        ));
    }
    notes
}

fn provider_setup_hint_text(provider: &Provider) -> String {
    if provider.auth_kind == AuthKind::Agent {
        let sign_in = agents::sign_in_command(&provider.id);
        format!("install and sign in via `{sign_in}`")
    } else if provider.id == "openrouter" {
        "run `/login openrouter` or set `OPENROUTER_API_KEY`".to_owned()
    } else if let Some(env_var) = provider.env_keys.first() {
        format!(
            "run `goshcoder auth set {}` or set `{env_var}`",
            provider.id
        )
    } else {
        format!("run `goshcoder auth set {}`", provider.id)
    }
}

/// Runs `<binary> --version` with a bounded timeout, pre-descendant process-tree
/// containment, bounded pipe-reader joins, and responsive cancellation (R6-19).
pub(crate) fn probe_binary_version(binary: &Path, cancel: &CancellationToken) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    let mut cmd = if cfg!(windows)
        && binary
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(binary).arg("--version");
        c
    } else {
        let mut c = Command::new(binary);
        c.arg("--version");
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::process::detach_console(&mut cmd);

    let (mut child, mut tree_guard) =
        crate::process::ProcessTreeGuard::spawn_contained(&mut cmd).ok()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = mpsc::sync_channel::<Vec<u8>>(1);
    let (err_tx, err_rx) = mpsc::sync_channel::<Vec<u8>>(1);
    let reader_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let out_cancel = std::sync::Arc::clone(&reader_cancel);
    let err_cancel = std::sync::Arc::clone(&reader_cancel);
    let out_handle = thread::spawn(move || {
        let _reader_guard = AtomicScopeGuard::enter(&ACTIVE_DISCOVERY_READERS);
        let buf = match stdout_pipe {
            Some(r) => crate::process::read_pipe_interruptible(r, 16 * 1024, false, &out_cancel)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let _ = out_tx.send(buf);
    });
    let err_handle = thread::spawn(move || {
        let _reader_guard = AtomicScopeGuard::enter(&ACTIVE_DISCOVERY_READERS);
        let buf = match stderr_pipe {
            Some(r) => crate::process::read_pipe_interruptible(r, 16 * 1024, false, &err_cancel)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let _ = err_tx.send(buf);
    });
    let join_both = |out_rx: &mpsc::Receiver<Vec<u8>>,
                     err_rx: &mpsc::Receiver<Vec<u8>>,
                     h1: thread::JoinHandle<()>,
                     h2: thread::JoinHandle<()>| {
        reader_cancel.store(true, Ordering::Release);
        let _ = crate::process::join_readers_bounded(
            out_rx,
            err_rx,
            h1,
            h2,
            Duration::from_millis(500),
        );
    };

    let deadline = Instant::now() + VERSION_PROBE_TIMEOUT;
    loop {
        if cancel.is_cancelled() {
            tree_guard.terminate_tree(&mut child);
            join_both(&out_rx, &err_rx, out_handle, err_handle);
            return None;
        }
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    tree_guard.terminate_tree(&mut child);
                    join_both(&out_rx, &err_rx, out_handle, err_handle);
                    return None;
                }
                thread::sleep(CANCEL_POLL_STEP);
            }
            Err(_) => {
                tree_guard.terminate_tree(&mut child);
                join_both(&out_rx, &err_rx, out_handle, err_handle);
                return None;
            }
        }
    }
    let hard_deadline = deadline.max(Instant::now() + Duration::from_millis(200));
    let mut stdout_opt: Option<Vec<u8>> = None;
    let mut stderr_opt: Option<Vec<u8>> = None;
    while stdout_opt.is_none() || stderr_opt.is_none() {
        if cancel.is_cancelled() || Instant::now() >= hard_deadline {
            tree_guard.terminate_descendants();
            join_both(&out_rx, &err_rx, out_handle, err_handle);
            return None;
        }
        if stdout_opt.is_none() {
            match out_rx.try_recv() {
                Ok(b) => stdout_opt = Some(b),
                Err(mpsc::TryRecvError::Disconnected) => {
                    tree_guard.terminate_descendants();
                    join_both(&out_rx, &err_rx, out_handle, err_handle);
                    return None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if stderr_opt.is_none() {
            match err_rx.try_recv() {
                Ok(b) => stderr_opt = Some(b),
                Err(mpsc::TryRecvError::Disconnected) => {
                    tree_guard.terminate_descendants();
                    join_both(&out_rx, &err_rx, out_handle, err_handle);
                    return None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if stdout_opt.is_none() || stderr_opt.is_none() {
            thread::sleep(CANCEL_POLL_STEP);
        }
    }
    tree_guard.mark_clean_exit();
    join_both(&out_rx, &err_rx, out_handle, err_handle);
    let stdout = stdout_opt?;
    let stderr = stderr_opt?;
    let combined = if !stdout.is_empty() {
        String::from_utf8_lossy(&stdout).into_owned()
    } else {
        String::from_utf8_lossy(&stderr).into_owned()
    };
    let line = combined
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?
        .to_owned();
    let clean: String = line
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_VERSION_LEN)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// Runs an asynchronous, cancellable connection test for one provider.
pub fn spawn_connection_test(
    catalog: Arc<Catalog>,
    provider_id: String,
    workspace: Option<PathBuf>,
    cancel: CancellationToken,
) -> Receiver<ConnectionTestEvent> {
    spawn_connection_test_tracked(catalog, provider_id, workspace, cancel).0
}

/// Runs an asynchronous, cancellable connection test returning both the event receiver
/// and the worker [`JoinHandle`] so callers can account for worker completion (R6-19).
pub fn spawn_connection_test_tracked(
    catalog: Arc<Catalog>,
    provider_id: String,
    workspace: Option<PathBuf>,
    cancel: CancellationToken,
) -> (Receiver<ConnectionTestEvent>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let _guard = AtomicScopeGuard::enter(&ACTIVE_DISCOVERY_WORKERS);
        let _ = tx.send(ConnectionTestEvent::Started {
            provider_id: provider_id.clone(),
        });
        let status =
            test_provider_connection_sync(&catalog, &provider_id, workspace.as_deref(), &cancel);
        let _ = tx.send(ConnectionTestEvent::Finished {
            provider_id,
            status,
        });
    });
    (rx, handle)
}

/// Performs a lightweight, honest connection test for a provider.
///
/// - Coding agents: verifies binary presence, `--version` responsiveness, and
///   non-secret configured model identity (without consuming billable inference).
/// - OpenRouter: performs official non-billable `GET /api/v1/key` auth check.
/// - TypeSafe: performs official non-billable `GET /v1/models` auth check.
/// - Other API providers: verifies credential resolution and protocol readiness
///   without triggering billable generation calls.
pub fn test_provider_connection_sync(
    catalog: &Catalog,
    provider_id: &str,
    workspace: Option<&Path>,
    cancel: &CancellationToken,
) -> ConnectionTestStatus {
    if cancel.is_cancelled() {
        return ConnectionTestStatus::Cancelled;
    }
    let started = Instant::now();
    let Some(provider) = catalog.provider(provider_id) else {
        return ConnectionTestStatus::Failed {
            detail: format!("unknown provider {provider_id:?}"),
        };
    };

    if provider.auth_kind == AuthKind::Agent {
        let env_lookup = |name: &str| std::env::var(name).ok();
        let Some(binary) = agents::locate(provider_id, &env_lookup) else {
            return ConnectionTestStatus::Failed {
                detail: format!(
                    "agent binary `{}` not found on PATH",
                    agents::program(provider_id)
                ),
            };
        };
        let version = probe_binary_version(&binary, cancel);
        if cancel.is_cancelled() {
            return ConnectionTestStatus::Cancelled;
        }
        let ident = agents::resolve_agent_model_identity(provider_id, "default", workspace);
        let detail = match version {
            Some(ver) => format!(
                "{ver} ({}) — binary reachable; account sign-in verified on execution",
                binary.display()
            ),
            None => format!(
                "binary present at {} (version & account sign-in unverified)",
                binary.display()
            ),
        };
        // S14: A binary/version probe proves the CLI binary runs, NOT that an
        // authenticated account session is active — report `BinaryReachableUnverified`
        // rather than claiming `ConnectionTestStatus::Ok`!
        return ConnectionTestStatus::BinaryReachableUnverified {
            latency_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            resolved_model: ident.resolved_id,
            detail,
        };
    }

    let auth = match catalog.resolve_auth(provider_id) {
        Ok(Some(auth)) => auth,
        Ok(None) => {
            return ConnectionTestStatus::Failed {
                detail: format!("no credentials configured for {provider_id}"),
            };
        }
        Err(err) => {
            return ConnectionTestStatus::Failed {
                detail: err.to_string(),
            };
        }
    };

    if provider_id == "openrouter" {
        return match auth.api_key() {
            Some(key) => probe_openrouter_key(key, started, cancel),
            None => ConnectionTestStatus::Failed {
                detail: "OpenRouter auth resolved without API key".to_owned(),
            },
        };
    }
    if provider_id == "typesafe" {
        return match auth.api_key() {
            Some(key) => probe_typesafe_models(key, started, cancel),
            None => ConnectionTestStatus::Failed {
                detail: "TypeSafe auth resolved without API key".to_owned(),
            },
        };
    }

    ConnectionTestStatus::Ok {
        latency_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        resolved_model: provider.models().first().map(|m| m.id.clone()),
        detail: format!("credentials ready ({})", auth.source()),
        source: CapabilitySource::Inferred,
    }
}

fn probe_openrouter_key(
    api_key: &str,
    started: Instant,
    cancel: &CancellationToken,
) -> ConnectionTestStatus {
    let url = "https://openrouter.ai/api/v1/key";
    probe_bearer_get(url, api_key, started, cancel, |body| {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(body)
            && let Some(data) = val.get("data")
        {
            let label = data
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("key valid");
            if let Some(rem) = data.get("limit_remaining").and_then(|v| v.as_f64()) {
                return format!("OpenRouter {label} (${rem:.2} remaining)");
            }
            return format!("OpenRouter {label} (verified)");
        }
        "OpenRouter key verified".to_owned()
    })
}

fn probe_typesafe_models(
    api_key: &str,
    started: Instant,
    cancel: &CancellationToken,
) -> ConnectionTestStatus {
    probe_bearer_get(
        TYPESAFE_DEFAULT_MODELS_URL,
        api_key,
        started,
        cancel,
        |_| format!("TypeSafe API reachable ({TYPESAFE_DEFAULT_ENDPOINT})"),
    )
}

fn probe_bearer_get(
    url: &str,
    api_key: &str,
    started: Instant,
    cancel: &CancellationToken,
    summarize: impl FnOnce(&str) -> String + Send + 'static,
) -> ConnectionTestStatus {
    if cancel.is_cancelled() {
        return ConnectionTestStatus::Cancelled;
    }
    let url_owned = url.to_owned();
    let key_owned = api_key.to_owned();
    let cancel_worker = cancel.clone();
    let (tx, rx) = mpsc::channel();
    let worker_handle = thread::spawn(move || {
        let _guard = AtomicScopeGuard::enter(&ACTIVE_DISCOVERY_WORKERS);
        if cancel_worker.is_cancelled() {
            return;
        }
        let result = (|| -> Result<String, String> {
            let client = Client::builder()
                .connect_timeout(Duration::from_secs(2))
                .timeout(CONNECTION_PROBE_TIMEOUT)
                .redirect(RedirectPolicy::none())
                .build()
                .map_err(|e| format!("http client: {e}"))?;
            if cancel_worker.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            let mut headers = HeaderMap::new();
            let auth_val = HeaderValue::from_str(&format!("Bearer {key_owned}"))
                .map_err(|_| "invalid API key header characters".to_owned())?;
            headers.insert(AUTHORIZATION, auth_val);
            let resp = client
                .get(&url_owned)
                .headers(headers)
                .send()
                .map_err(|e| format!("connection error: {e}"))?;
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            if status.is_success() {
                Ok(summarize(&body))
            } else if status.as_u16() == 401 {
                Err("authentication rejected (HTTP 401)".to_owned())
            } else if status.as_u16() == 403 {
                Err("authorization denied (HTTP 403)".to_owned())
            } else if status.as_u16() == 429 {
                Err("temporarily rate limited (HTTP 429)".to_owned())
            } else {
                Err(format!("HTTP {}", status.as_u16()))
            }
        })();
        let _ = tx.send(result);
    });

    loop {
        if cancel.is_cancelled() {
            // R7-22: Never drop an unfinished probe worker handle untracked; join within
            // a short grace window or park it in the supervised retiring pool.
            if rx.recv_timeout(Duration::from_millis(50)).is_ok() || worker_handle.is_finished() {
                let _ = worker_handle.join();
            } else {
                crate::process::park_retiring_worker(worker_handle);
            }
            return ConnectionTestStatus::Cancelled;
        }
        match rx.recv_timeout(CANCEL_POLL_STEP) {
            Ok(Ok(detail)) => {
                let _ = worker_handle.join();
                return ConnectionTestStatus::Ok {
                    latency_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    resolved_model: None,
                    detail,
                    source: CapabilitySource::Verified,
                };
            }
            Ok(Err(detail)) => {
                let _ = worker_handle.join();
                return ConnectionTestStatus::Failed { detail };
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker_handle.join();
                return ConnectionTestStatus::Failed {
                    detail: "connection probe worker exited".to_owned(),
                };
            }
        }
    }
}

/// Returns true if `(provider, model_id)` refers to a structured Jev decision model.
pub fn is_jev_model(provider: &str, model_id: &str) -> bool {
    let prov = provider.trim().to_ascii_lowercase();
    let model = model_id.trim().to_ascii_lowercase();
    prov == "typesafe"
        || model.contains("typesafe/jev")
        || model.starts_with("jev-")
        || is_jev_router_model(&model)
}

/// Validates whether a model is eligible for a specific engineering role.
pub fn check_model_role_eligibility(
    catalog: &Catalog,
    provider_id: &str,
    model_id: &str,
    role: ModelSearchRole,
    allow_agent_summarizer: bool,
    exclude_same_as: Option<&str>,
) -> Result<(), String> {
    if role == ModelSearchRole::DecisionEngine {
        if is_jev_router_model(model_id) {
            return Err("jev-router is not allowed as structured decision engine".to_owned());
        }
        if provider_id == "typesafe"
            || (provider_id == "openrouter"
                && model_id.to_ascii_lowercase().contains("typesafe/jev"))
        {
            return Ok(());
        }
        return Err(
            "decision engine requires TypeSafe Jev or OpenRouter Decisions (~typesafe/jev-latest)"
                .to_owned(),
        );
    }

    if is_jev_model(provider_id, model_id) {
        return Err(format!(
            "Jev is a structured decision engine and cannot serve as {}",
            role.label()
        ));
    }

    let Some(model) = catalog.model(provider_id, model_id) else {
        return Err(format!(
            "{provider_id}/{model_id} is not in the model catalog"
        ));
    };

    if !providers::supports_api(&model.api) {
        return Err(format!("unsupported protocol {:?}", model.api));
    }

    let is_agent = agents::is_agent_provider(provider_id);
    if role == ModelSearchRole::Summarizer && is_agent && !allow_agent_summarizer {
        return Err(
            "external coding-agent bridges are disabled for summarization by default".to_owned(),
        );
    }

    if matches!(
        role,
        ModelSearchRole::Arbitrator | ModelSearchRole::Summarizer
    ) && let Some(limitation) = advisor::arbitrator_read_only_limitation(provider_id)
    {
        return Err(limitation.to_owned());
    }

    if role == ModelSearchRole::AuditExecutor
        && is_agent
        && !agents::audit_read_only_enforcement(provider_id).uses_read_only_permission()
    {
        return Err(format!(
            "{provider_id} does not support enforced or requested read-only audit mode"
        ));
    }

    if let Some(peer) = exclude_same_as {
        let candidate_ref = format!("{provider_id}/{model_id}");
        if candidate_ref.eq_ignore_ascii_case(peer.trim()) {
            return Err("cannot assign the same model to review its own work".to_owned());
        }
    }

    Ok(())
}

/// Validates a complete [`RoleTarget`] (model, role compatibility, reasoning level, auth pin).
pub fn validate_target_for_role(
    catalog: &Catalog,
    target: &RoleTarget,
    role: ModelSearchRole,
    allow_agent_summarizer: bool,
    exclude_same_as: Option<&str>,
) -> Result<(), String> {
    if !target.is_configured() {
        return Err("provider and model are required".to_owned());
    }
    check_model_role_eligibility(
        catalog,
        &target.provider,
        &target.model,
        role,
        allow_agent_summarizer,
        exclude_same_as,
    )?;

    if role != ModelSearchRole::DecisionEngine
        && !target.thinking.trim().is_empty()
        && let Some(model) = catalog.model(&target.provider, &target.model)
    {
        let supported = stream::supported_thinking_levels(&model);
        if !supported.iter().any(|s| s == target.thinking.trim()) {
            return Err(format!(
                "reasoning level {:?} is not supported by {}/{} (supported: {})",
                target.thinking,
                target.provider,
                target.model,
                supported.join(", ")
            ));
        }
    }

    if let Some(pinned) = target.auth
        && catalog
            .resolve_auth_requiring(&target.provider, pinned)
            .is_err()
    {
        return Err(format!(
            "pinned auth {:?} is not available for {}",
            pinned.as_str(),
            target.provider
        ));
    }

    Ok(())
}

/// Builds a pure in-memory [`ProviderDiscoveryReport`] snapshot from `catalog`
/// ONCE without any PATH/filesystem/network probes so the interactive wizard's
/// model picker never rebuilds `catalog.providers()` repeatedly on every keypress (W02).
pub fn build_static_catalog_report(catalog: &Catalog) -> ProviderDiscoveryReport {
    let providers: Vec<DiscoveredProvider> = catalog
        .providers()
        .into_iter()
        .map(|p| {
            let is_agent = p.auth_kind == AuthKind::Agent;
            let available_models = p
                .models()
                .into_iter()
                .map(|m| {
                    let supported_thinking = stream::supported_thinking_levels(&m);
                    let cost_summary = if is_agent {
                        "agent CLI (discovering…)".to_owned()
                    } else if m.cost.rates.input > 0.0 || m.cost.rates.output > 0.0 {
                        format!(
                            "${:.2}/${:.2} per 1M",
                            m.cost.rates.input, m.cost.rates.output
                        )
                    } else {
                        "see provider".to_owned()
                    };
                    DiscoveredModel {
                        provider: m.provider.clone(),
                        id: m.id.clone(),
                        display_name: if m.name.trim().is_empty() {
                            m.id.clone()
                        } else {
                            m.name.clone()
                        },
                        effective_resolved_model: None,
                        effective_source: CapabilitySource::Inferred,
                        is_rolling_alias: m.id == "default"
                            || m.id.ends_with("-latest")
                            || m.id == "jev-latest",
                        supported_thinking,
                        effective_thinking: None,
                        context_window: m.context_window,
                        max_tokens: m.max_tokens,
                        cost_summary,
                        supports_read_only_audit: advisor::arbitrator_read_only_limitation(
                            &m.provider,
                        )
                        .is_none(),
                        is_agent_bridge: is_agent,
                        capability_source: CapabilitySource::Inferred,
                    }
                })
                .collect();
            DiscoveredProvider {
                provider_id: p.id.clone(),
                name: p.name.clone(),
                is_agent_bridge: is_agent,
                installed: !is_agent,
                binary_path: None,
                version: None,
                version_source: CapabilitySource::Unavailable,
                auth_status: AuthDiscoveryStatus::Unconfigured {
                    hint: "discovering…".to_owned(),
                },
                billing_kind: None,
                billing_label: "discovering…".to_owned(),
                available_models,
                subscription_availability: SubscriptionAvailability::NotApplicable,
                connection_status: ConnectionTestStatus::Untested,
                known_limitations: Vec::new(),
                setup_hint: String::new(),
            }
        })
        .collect();
    ProviderDiscoveryReport {
        providers,
        scanned_at_ms: 0,
        duration_ms: 0,
        cancelled: false,
    }
}

/// Searches models across the catalog + optional live discovery report.
pub fn search_models(
    catalog: &Catalog,
    discovery: Option<&ProviderDiscoveryReport>,
    query: &ModelSearchQuery,
) -> Vec<SelectableModel> {
    let terms: Vec<String> = query
        .text
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();

    let mut results = Vec::new();

    // Special case: DecisionEngine returns the official Jev targets cleanly.
    if query.role == Some(ModelSearchRole::DecisionEngine) {
        let jev_candidates = [
            (
                DecisionProvider::TypeSafe.catalog_provider_id(),
                "TypeSafe",
                TYPESAFE_DEFAULT_MODEL,
                "Jev Latest (TypeSafe Direct)",
            ),
            (
                DecisionProvider::OpenRouter.catalog_provider_id(),
                "OpenRouter",
                OPENROUTER_DEFAULT_MODEL,
                "Jev Latest (OpenRouter Decisions)",
            ),
        ];
        for (prov, pname, mid, label) in jev_candidates {
            if let Some(pf) = query.provider_filter.as_deref()
                && !pf.eq_ignore_ascii_case(prov)
            {
                continue;
            }
            // W02: Never run synchronous `catalog.auth_overview` probes on the UI thread
            // when async discovery has not reported yet; read strictly from `discovery`!
            let auth_ready = discovery
                .and_then(|d| d.provider(prov))
                .is_some_and(DiscoveredProvider::is_selectable);
            if query.ready_only && !auth_ready {
                continue;
            }
            let hay = format!("{prov} {pname} {mid} {label}").to_ascii_lowercase();
            if !terms.iter().all(|t| hay.contains(t)) {
                continue;
            }
            results.push(SelectableModel {
                provider: prov.to_owned(),
                provider_name: pname.to_owned(),
                model_id: mid.to_owned(),
                display_name: label.to_owned(),
                effective_resolved_model: None,
                effective_source: CapabilitySource::Inferred,
                is_rolling_alias: true,
                supported_thinking: vec!["off".to_owned()],
                billing_kind: Some(BillingKind::ApiUsage),
                billing_label: "Metered API".to_owned(),
                auth_ready,
                cost_summary: "$0.042/1M input".to_owned(),
                eligible: true,
                ineligibility_reason: None,
            });
        }
        return results;
    }

    // Wizard #2: NEVER run synchronous filesystem/PATH or auth probes inside
    // `search_models` when the async discovery report has not arrived yet — use
    // pure in-memory catalog metadata and refresh the open picker incrementally
    // as `DiscoveryEvent::ProviderUpdated` / `Finished` arrives!
    let providers_iter: Vec<DiscoveredProvider> = match discovery {
        Some(rep) => rep.providers.clone(),
        None => catalog
            .providers()
            .into_iter()
            .map(|p| {
                let is_agent = p.auth_kind == AuthKind::Agent;
                let available_models = p
                    .models()
                    .into_iter()
                    .map(|m| {
                        let supported_thinking = stream::supported_thinking_levels(&m);
                        let cost_summary = if is_agent {
                            "agent CLI (discovering…)".to_owned()
                        } else if m.cost.rates.input > 0.0 || m.cost.rates.output > 0.0 {
                            format!(
                                "${:.2}/${:.2} per 1M",
                                m.cost.rates.input, m.cost.rates.output
                            )
                        } else {
                            "see provider".to_owned()
                        };
                        DiscoveredModel {
                            provider: m.provider.clone(),
                            id: m.id.clone(),
                            display_name: if m.name.trim().is_empty() {
                                m.id.clone()
                            } else {
                                m.name.clone()
                            },
                            effective_resolved_model: None,
                            effective_source: CapabilitySource::Unavailable,
                            is_rolling_alias: m.id == "default" || m.id.ends_with("-latest"),
                            supported_thinking,
                            effective_thinking: None,
                            context_window: m.context_window,
                            max_tokens: m.max_tokens,
                            cost_summary,
                            supports_read_only_audit: !is_agent
                                || agents::audit_read_only_enforcement(&p.id)
                                    .uses_read_only_permission(),
                            is_agent_bridge: is_agent,
                            capability_source: CapabilitySource::Inferred,
                        }
                    })
                    .collect();
                DiscoveredProvider {
                    provider_id: p.id.clone(),
                    name: p.name.clone(),
                    is_agent_bridge: is_agent,
                    installed: !is_agent,
                    binary_path: None,
                    version: None,
                    version_source: CapabilitySource::Unavailable,
                    auth_status: AuthDiscoveryStatus::Unconfigured {
                        hint: "discovering…".to_owned(),
                    },
                    billing_kind: None,
                    billing_label: "discovering…".to_owned(),
                    subscription_availability: SubscriptionAvailability::NotApplicable,
                    connection_status: ConnectionTestStatus::Untested,
                    available_models,
                    known_limitations: Vec::new(),
                    setup_hint: String::new(),
                }
            })
            .collect(),
    };

    for prov in providers_iter {
        if let Some(pf) = query.provider_filter.as_deref()
            && !pf.eq_ignore_ascii_case(&prov.provider_id)
        {
            continue;
        }
        if query.ready_only && !prov.is_selectable() {
            continue;
        }
        match query.billing_filter {
            BillingFilter::All => {}
            BillingFilter::SubscriptionOnly => {
                if !prov.is_subscription_or_agent() {
                    continue;
                }
            }
            BillingFilter::MeteredOnly => {
                if prov.is_subscription_or_agent() {
                    continue;
                }
            }
        }

        let auth_ready = prov.is_ready();
        for model in prov.available_models {
            let hay = format!(
                "{} {} {} {} {}",
                prov.provider_id,
                prov.name,
                model.id,
                model.display_name,
                model.effective_resolved_model.as_deref().unwrap_or("")
            )
            .to_ascii_lowercase();
            if !terms.iter().all(|t| hay.contains(t)) {
                continue;
            }

            let (eligible, reason) = match query.role {
                Some(role) => match check_model_role_eligibility(
                    catalog,
                    &model.provider,
                    &model.id,
                    role,
                    query.allow_agent_summarizer,
                    query.exclude_same_as.as_deref(),
                ) {
                    Ok(()) => (true, None),
                    Err(msg) => (false, Some(msg)),
                },
                None => (true, None),
            };

            results.push(SelectableModel {
                provider: model.provider,
                provider_name: prov.name.clone(),
                model_id: model.id,
                display_name: model.display_name,
                effective_resolved_model: model.effective_resolved_model,
                effective_source: model.effective_source,
                is_rolling_alias: model.is_rolling_alias,
                supported_thinking: model.supported_thinking,
                billing_kind: prov.billing_kind,
                billing_label: prov.billing_label.clone(),
                auth_ready,
                cost_summary: model.cost_summary,
                eligible,
                ineligibility_reason: reason,
            });
        }
    }

    // Put eligible & ready models first, then alphabetical.
    results.sort_by(|a, b| {
        b.eligible
            .cmp(&a.eligible)
            .then_with(|| b.auth_ready.cmp(&a.auth_ready))
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.model_id.cmp(&b.model_id))
    });
    results
}

fn format_relative_ms(ms: i64) -> String {
    let secs = (ms.max(0) / 1000) as u64;
    if secs < 60 {
        "<1m".to_owned()
    } else if secs < 3600 {
        format!("in {}m", secs / 60)
    } else if secs < 86_400 {
        format!("in {}h {}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("in {}d {}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(i64::MAX as u128) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_catalog() -> Arc<Catalog> {
        Arc::new(
            Catalog::with_environment(
                None,
                Arc::new(|key| match key {
                    "OPENROUTER_API_KEY" => Some("sk-or-v1-test-discovery-key".to_owned()),
                    "TYPESAFE_API_KEY" => Some("ts-test-discovery-key".to_owned()),
                    _ => None,
                }),
            )
            .expect("catalog"),
        )
    }

    #[test]
    fn rolling_aliases_are_recognized_and_preserved() {
        assert!(is_rolling_model_alias(
            "openrouter",
            "~anthropic/claude-opus-latest"
        ));
        assert!(is_rolling_model_alias("claude-code", "opus"));
        assert!(is_rolling_model_alias("codex-cli", "default"));
        assert!(is_rolling_model_alias("google", "gemini-pro-latest"));
        assert!(!is_rolling_model_alias("anthropic", "claude-opus-5-5"));
        assert!(!is_rolling_model_alias("muse-code", "muse-ember-1.1"));
    }

    #[test]
    fn discovery_cancels_promptly_and_reports_cancelled_flag() {
        let catalog = test_catalog();
        let cancel = CancellationToken::default();
        cancel.cancel();
        let report = discover_providers_sync(&catalog, None, false, &cancel);
        assert!(report.cancelled);
        assert!(report.providers.is_empty());
    }

    #[test]
    fn role_eligibility_blocks_jev_executor_self_review_and_unsupported_reasoning() {
        let catalog = test_catalog();
        // Jev cannot be executor or summarizer
        assert!(
            check_model_role_eligibility(
                &catalog,
                "openrouter",
                "typesafe/jev-router",
                ModelSearchRole::Executor,
                false,
                None
            )
            .is_err()
        );
        assert!(
            check_model_role_eligibility(
                &catalog,
                "openrouter",
                "typesafe/jev-router",
                ModelSearchRole::DecisionEngine,
                false,
                None
            )
            .is_err()
        );
        // Self-review blocked
        assert!(
            check_model_role_eligibility(
                &catalog,
                "openrouter",
                "anthropic/claude-opus-5.5",
                ModelSearchRole::Advisor,
                false,
                Some("openrouter/anthropic/claude-opus-5.5")
            )
            .is_err()
        );
        // Unsupported reasoning blocked
        let bad_target = RoleTarget::new("openrouter", "google/gemini-4-neon", "max", None);
        let err = validate_target_for_role(
            &catalog,
            &bad_target,
            ModelSearchRole::Executor,
            false,
            None,
        )
        .expect_err("gemini-4-neon does not support max");
        assert!(err.contains("not supported"), "{err}");

        // Valid reasoning passes
        let ok_target = RoleTarget::new("openrouter", "google/gemini-4-neon", "xhigh", None);
        validate_target_for_role(&catalog, &ok_target, ModelSearchRole::Executor, false, None)
            .expect("xhigh is supported");
    }

    #[test]
    fn search_models_filters_by_text_provider_and_role() {
        let catalog = test_catalog();
        let report = discover_providers_sync(&catalog, None, false, &CancellationToken::default());
        assert!(
            report
                .provider("openrouter")
                .is_some_and(DiscoveredProvider::is_ready)
        );

        let matches = search_models(
            &catalog,
            Some(&report),
            &ModelSearchQuery {
                text: "gemini neon".to_owned(),
                provider_filter: Some("openrouter".to_owned()),
                billing_filter: BillingFilter::MeteredOnly,
                role: Some(ModelSearchRole::Executor),
                ready_only: true,
                allow_agent_summarizer: false,
                exclude_same_as: None,
            },
        );
        assert!(
            matches
                .iter()
                .any(|m| m.model_id == "google/gemini-4-neon" && m.eligible),
            "expected google/gemini-4-neon in results: {matches:?}"
        );
        assert!(
            matches
                .iter()
                .any(|m| m.model_id == "~google/gemini-neon-latest" && m.is_rolling_alias),
            "expected rolling alias preserved in search results"
        );
    }

    #[test]
    fn async_discovery_emits_progress_and_finished_without_blocking() {
        let catalog = test_catalog();
        let rx = spawn_provider_discovery(catalog, None, false, CancellationToken::default());
        let mut saw_finished = false;
        while let Ok(evt) = rx.recv_timeout(Duration::from_secs(10)) {
            if let DiscoveryEvent::Finished(report) = evt {
                assert!(!report.cancelled);
                assert!(!report.providers.is_empty());
                saw_finished = true;
                break;
            }
        }
        assert!(saw_finished);
    }
}
