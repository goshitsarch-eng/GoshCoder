//! Capability-driven engineering team presets, portable configuration
//! import/export, structured configuration diffs, atomic backups/rollback, and
//! safe deferred activation for GoshCoder 2.4.0.
//!
//! Design invariants:
//! - Presets are capability-driven and vendor-neutral, resolving against the
//!   actual live [`crate::catalog::Catalog`] and discovered providers.
//! - Portable exports NEVER include API keys, auth tokens, credential pins,
//!   repository/remote Git authorizations, or metered billing authorizations.
//! - Portable imports validate before applying, preview exact diffs and
//!   stripped authorizations, preserve forward-compatible unknown fields
//!   (after secret scanning), and NEVER silently authorize new billing,
//!   repositories, or Git destinations.
//! - Applying configuration updates creates recoverable backups and NEVER
//!   silently resets Ralph loops, audit records, advisor approvals, budgets,
//!   provider usage history, background jobs, or pending Git operations.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    advisor::{self, Scope},
    agents,
    auto_config::{
        AuditPolicy, AutoSettings, AutoStore, BudgetPolicy, ClassificationRubric, CompletionPolicy,
        ContextRotationPolicy, ContextStrategy, DecisionSettings, EngineeringProfile,
        EscalationPolicy, MAX_CONFIG_BYTES, OperatingMode, PORTABLE_BUNDLE_FORMAT,
        PortableAutoBundle, ProfileRole, RiskLevel, RoleBudget, RoleTarget, RubricRule,
        SCHEMA_VERSION, SummarizerFailurePolicy, SummarizerSettings, TaskCategory, ValidationIssue,
        ValidationSeverity, contains_forbidden_secret_fields, sanitize_profile_name,
        validate_settings,
    },
    catalog::Catalog,
    config,
    decision::{DecisionProvider, OPENROUTER_DEFAULT_MODEL, TYPESAFE_DEFAULT_MODEL},
    discovery::{ProviderDiscoveryReport, is_jev_model},
    failover::{
        CapabilityTier, FailoverBillingPolicy, FailoverRestorationPolicy, FailoverSettings,
        FailoverStrategy, infer_capability_tier, model_family, target_is_subscription_or_agent,
    },
    git_auto::{GitAutomationMode, GitAutomationSettings},
    stream,
};

/// Format tag for GoshCoder 2.4.0 portable configuration bundles.
pub const PORTABLE_CONFIG_FORMAT: &str = "goshcoder-config-bundle";
/// Maximum number of timestamped backups retained per scope.
pub const MAX_RETAINED_BACKUPS: usize = 20;

static BACKUP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Engineering Team Presets (Section 9)

/// Built-in editable engineering team preset identifiers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TeamPresetId {
    SingleAgent,
    Economical,
    #[default]
    TieredAiEngineering,
    Balanced,
    MaximumAssurance,
    Custom,
}

impl TeamPresetId {
    pub const ALL: [Self; 6] = [
        Self::SingleAgent,
        Self::Economical,
        Self::TieredAiEngineering,
        Self::Balanced,
        Self::MaximumAssurance,
        Self::Custom,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SingleAgent => "single-agent",
            Self::Economical => "economical",
            Self::TieredAiEngineering => "tiered-ai-engineering",
            Self::Balanced => "balanced",
            Self::MaximumAssurance => "maximum-assurance",
            Self::Custom => "custom",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::SingleAgent => "Single-agent development",
            Self::Economical => "Economical engineering",
            Self::TieredAiEngineering => "Tiered AI Engineering (TAIE)",
            Self::Balanced => "Balanced engineering",
            Self::MaximumAssurance => "Maximum assurance",
            Self::Custom => "Custom engineering team",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::SingleAgent => {
                "One strong coding model with optional local Git checkpoints; no Advisor, Arbitrator, or Auto Mode required."
            }
            Self::Economical => {
                "Prioritizes subscriptions and low-cost sustained execution; reserves frontier advisors for architecture, audits, and hardening."
            }
            Self::TieredAiEngineering => {
                "Full 6-profile TAIE workflow (Simple, Architecture, Sustained, Specialist, Independent Audit, Hardening) with independent advisor review, optional arbitration, Ralph, Jev, and cheap summarization."
            }
            Self::Balanced => {
                "Pragmatic 6-profile engineering team pairing fast sustained execution with independent review on major work, audits, and hardening."
            }
            Self::MaximumAssurance => {
                "Strict independent advisor review and read-only arbitrator across engineering phases, frequent two-stage audits, mandatory hardening, and verified Git checkpoints."
            }
            Self::Custom => {
                "Start from your existing configuration or customize every profile, role, policy, Git rule, and failover preference manually."
            }
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "single" | "single-agent" => Some(Self::SingleAgent),
            "economical" | "economy" | "budget" => Some(Self::Economical),
            "taie" | "tiered" | "tiered-ai-engineering" => Some(Self::TieredAiEngineering),
            "balanced" | "balanced-engineering" => Some(Self::Balanced),
            "max" | "maximum" | "maximum-assurance" | "strict" => Some(Self::MaximumAssurance),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// Summary of how a preset was resolved against the actual host catalog.
#[derive(Clone, Debug)]
pub struct PresetBuildResult {
    pub preset: TeamPresetId,
    pub settings: AutoSettings,
    pub notes: Vec<String>,
    pub used_example_team_layout: bool,
}

/// Capability buckets discovered from the live catalog (vendor-neutral).
#[derive(Clone, Debug, Default)]
struct CapabilityPool {
    /// Ordered frontier/high-reasoning models across distinct families.
    frontier: Vec<RoleTarget>,
    /// Ordered fast/sustained coding models (preferring subscriptions first).
    sustained: Vec<RoleTarget>,
    /// Ordered lightweight / economical summarizer models (native API preferred).
    summarizers: Vec<RoleTarget>,
    /// Ready Jev decision provider (TypeSafe or OpenRouter).
    decision_provider: Option<DecisionProvider>,
}

/// Builds a complete, editable [`AutoSettings`] for `preset` resolved dynamically
/// against the live `catalog` and optional host `discovery` report.
pub fn build_preset_settings(
    preset: TeamPresetId,
    catalog: &Catalog,
    discovery: Option<&ProviderDiscoveryReport>,
    existing: Option<&AutoSettings>,
) -> PresetBuildResult {
    if preset == TeamPresetId::Custom
        && let Some(prev) = existing
    {
        let mut copy = prev.clone();
        copy.preset = Some(preset.as_str().to_owned());
        ensure_six_canonical_profiles(&mut copy, catalog, discovery);
        return PresetBuildResult {
            preset,
            settings: copy.sanitized(),
            notes: vec!["Loaded current configuration into Custom team editor".to_owned()],
            used_example_team_layout: false,
        };
    }

    let pool = build_capability_pool(catalog, discovery);
    let mut notes = Vec::new();
    let mut settings = existing.cloned().unwrap_or_default();
    settings.version = SCHEMA_VERSION;
    settings.preset = Some(preset.as_str().to_owned());

    // Configure Decision Engine (Jev) from available providers.
    match pool.decision_provider {
        Some(DecisionProvider::TypeSafe) => {
            settings.decision.provider = DecisionProvider::TypeSafe;
            settings.decision.model = TYPESAFE_DEFAULT_MODEL.to_owned();
        }
        Some(DecisionProvider::OpenRouter) => {
            settings.decision.provider = DecisionProvider::OpenRouter;
            settings.decision.model = OPENROUTER_DEFAULT_MODEL.to_owned();
        }
        None => {
            notes.push(
                "No TypeSafe or OpenRouter key detected; Auto Mode starts in Manual until Jev credentials are configured."
                    .to_owned(),
            );
        }
    }

    // Configure inexpensive independent summarizer if available (M01: resolve
    // supported thinking level dynamically so models like gemini-3.8-flash never get `"off"`!).
    if let Some(sum) = pool.summarizers.first() {
        settings.summarizer.enabled = preset != TeamPresetId::SingleAgent;
        settings.summarizer.provider = sum.provider.clone();
        settings.summarizer.model = sum.model.clone();
        settings.summarizer.thinking = sum.thinking.clone();
        settings.summarizer.on_failure = SummarizerFailurePolicy::AuthoritativeStateOnly;
    } else {
        settings.summarizer.enabled = false;
        if preset != TeamPresetId::SingleAgent {
            notes.push(
                "No native API summarizer configured; context rotation will fall back to AuthoritativeState until a cheap API summarizer is selected."
                    .to_owned(),
            );
        }
    }

    // Choose operating mode responsibly (never auto-enable Full without Jev!).
    settings.mode = match preset {
        TeamPresetId::SingleAgent => OperatingMode::Manual,
        TeamPresetId::Economical | TeamPresetId::Balanced | TeamPresetId::Custom => {
            if pool.decision_provider.is_some() {
                OperatingMode::Assisted
            } else {
                OperatingMode::Manual
            }
        }
        TeamPresetId::TieredAiEngineering | TeamPresetId::MaximumAssurance => {
            if pool.decision_provider.is_some() {
                OperatingMode::Assisted
            } else {
                OperatingMode::Manual
            }
        }
    };

    // Build the six canonical profiles dynamically from available providers.
    let (profiles, used_example) =
        build_six_profiles_for_preset(preset, catalog, discovery, &pool, &mut notes);
    settings.profiles = profiles;
    settings.default_profile = Some(if settings.profiles.contains_key("sustained") {
        "sustained".to_owned()
    } else {
        "simple".to_owned()
    });

    // Wire audit, escalation, rubric, budgets, Git & failover defaults per preset.
    settings.audit = AuditPolicy {
        enabled: preset != TeamPresetId::SingleAgent,
        audit_profile: settings
            .profiles
            .contains_key("audit")
            .then(|| "audit".to_owned()),
        hardening_profile: settings
            .profiles
            .contains_key("hardening")
            .then(|| "hardening".to_owned()),
        return_profile: settings
            .profiles
            .contains_key("sustained")
            .then(|| "sustained".to_owned()),
        every_n_ralph_iterations: match preset {
            TeamPresetId::MaximumAssurance => 5,
            TeamPresetId::Economical => 15,
            _ => 10,
        },
        two_stage_independent: preset != TeamPresetId::SingleAgent,
        suspend_feature_development: true,
        max_audits_per_task: match preset {
            TeamPresetId::MaximumAssurance => 8,
            _ => 5,
        },
        max_hardening_cycles: match preset {
            TeamPresetId::MaximumAssurance => 5,
            _ => 3,
        },
        ..AuditPolicy::default()
    };

    settings.escalation = EscalationPolicy {
        enabled: preset != TeamPresetId::SingleAgent,
        specialist_profile: settings
            .profiles
            .contains_key("specialist")
            .then(|| "specialist".to_owned()),
        ..EscalationPolicy::default()
    };

    settings.rubric = build_default_rubric_for_profiles(&settings.profiles);

    settings.budgets = match preset {
        TeamPresetId::Economical => BudgetPolicy {
            total_task: RoleBudget {
                max_spend_usd: Some(15.0),
                ..Default::default()
            },
            ..BudgetPolicy::default()
        },
        TeamPresetId::Balanced | TeamPresetId::TieredAiEngineering => BudgetPolicy {
            total_task: RoleBudget {
                max_spend_usd: Some(50.0),
                ..Default::default()
            },
            ..BudgetPolicy::default()
        },
        TeamPresetId::MaximumAssurance => BudgetPolicy {
            total_task: RoleBudget {
                max_spend_usd: Some(100.0),
                ..Default::default()
            },
            ..BudgetPolicy::default()
        },
        _ => settings.budgets,
    };

    // Preserve any existing Git repository authorizations while setting safe defaults.
    if existing.is_none() {
        settings.git = GitAutomationSettings {
            mode: match preset {
                TeamPresetId::MaximumAssurance | TeamPresetId::TieredAiEngineering => {
                    GitAutomationMode::LocalCheckpoints
                }
                _ => GitAutomationMode::Manual,
            },
            ..GitAutomationSettings::default()
        };
    }

    settings.failover = FailoverSettings {
        strategy: match preset {
            TeamPresetId::SingleAgent => FailoverStrategy::Disabled,
            TeamPresetId::Economical => FailoverStrategy::OrderedDeterministic,
            TeamPresetId::TieredAiEngineering
            | TeamPresetId::Balanced
            | TeamPresetId::MaximumAssurance => {
                if pool.decision_provider.is_some() {
                    FailoverStrategy::IntelligentRecommendation
                } else {
                    FailoverStrategy::OrderedDeterministic
                }
            }
            TeamPresetId::Custom => settings.failover.strategy,
        },
        billing_policy: FailoverBillingPolicy::SubscriptionOnly,
        restoration_policy: FailoverRestorationPolicy::NextSafeCheckpoint,
        require_provider_family_diversity: preset != TeamPresetId::SingleAgent,
        min_audit_capability_tier: match preset {
            TeamPresetId::MaximumAssurance => CapabilityTier::Frontier,
            TeamPresetId::Economical => CapabilityTier::Standard,
            _ => CapabilityTier::Advanced,
        },
        ..settings.failover
    };

    PresetBuildResult {
        preset,
        settings: settings.sanitized(),
        notes,
        used_example_team_layout: used_example,
    }
}

/// Attempts to build the Section 9 illustrative multi-subscription TAIE example
/// team strictly from models actually available in `catalog` (never forced as a
/// mandatory default if those coding agents are not installed!).
pub fn resolve_example_multi_subscription_team(
    catalog: &Catalog,
    discovery: Option<&ProviderDiscoveryReport>,
) -> Option<BTreeMap<String, EngineeringProfile>> {
    let provider_usable = |pid: &str| -> bool {
        if let Some(rep) = discovery {
            rep.provider(pid)
                .is_some_and(crate::discovery::DiscoveredProvider::is_selectable)
        } else {
            catalog.auth_overview(pid).active.is_some()
        }
    };
    let has_muse = provider_usable("muse-code");
    let has_codex = provider_usable("codex-cli");
    let has_claude = provider_usable("claude-code");
    if !(has_muse && has_codex && has_claude) {
        return None;
    }

    let ember = resolve_target_with_effort(catalog, "muse-code", "muse-ember-1.1", "max")
        .or_else(|| resolve_target_with_effort(catalog, "muse-code", "default", "max"))?;
    let wonder = resolve_target_with_effort(catalog, "muse-code", "muse-wonder-full-1.0", "max")
        .or_else(|| resolve_target_with_effort(catalog, "muse-code", "muse-wonder-1.0", "max"))
        .or_else(|| resolve_target_with_effort(catalog, "muse-code", "default", "max"))?;

    // Resolve Astra 6.3 dynamically if Codex reports it in discovery/config, else `codex-cli/default`.
    let codex_model_id = discovery
        .and_then(|d| d.provider("codex-cli"))
        .and_then(|p| {
            p.available_models
                .iter()
                .find(|m| m.id.to_ascii_lowercase().contains("astra"))
                .map(|m| m.id.clone())
        })
        .unwrap_or_else(|| "default".to_owned());
    let astra = resolve_target_with_effort(catalog, "codex-cli", &codex_model_id, "xhigh")?;

    let opus_xhigh = resolve_target_with_effort(catalog, "claude-code", "opus", "xhigh")?;
    let opus_high = resolve_target_with_effort(catalog, "claude-code", "opus", "high")?;

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "simple".to_owned(),
        EngineeringProfile {
            name: "simple".to_owned(),
            description: "Quick edits and straightforward questions (no advisor)".to_owned(),
            role: ProfileRole::Simple,
            categories: vec![
                TaskCategory::GeneralQuestion,
                TaskCategory::SimpleModification,
                TaskCategory::Documentation,
            ],
            min_complexity: 1,
            max_complexity: 2,
            executor: ember.clone(),
            advisor_enabled: false,
            advisor: None,
            advisor_policy: advisor::Policy::Disabled,
            arbitrator_enabled: false,
            arbitrator: None,
            ralph_enabled: false,
            context_policy: ContextStrategy::Continue,
            verification_required: false,
            audit_eligible: false,
            completion_policy: CompletionPolicy::Standard,
            ..Default::default()
        },
    );
    profiles.insert(
        "architecture".to_owned(),
        EngineeringProfile {
            name: "architecture".to_owned(),
            description: "System design, contracts, and major architectural blueprints".to_owned(),
            role: ProfileRole::Architecture,
            categories: vec![
                TaskCategory::ArchitecturePlanning,
                TaskCategory::NewApplication,
            ],
            min_complexity: 3,
            max_complexity: 5,
            executor: astra.clone(),
            advisor_enabled: true,
            advisor: Some(opus_xhigh.clone()),
            advisor_policy: advisor::Policy::Strict,
            arbitrator_enabled: true,
            arbitrator: Some(wonder.clone()),
            allow_arbitrator_as_substitute_advisor: false,
            ralph_enabled: false,
            context_policy: ContextStrategy::FreshSession,
            verification_required: true,
            audit_eligible: true,
            completion_policy: CompletionPolicy::VerifiedEvidence,
            ..Default::default()
        },
    );
    profiles.insert(
        "sustained".to_owned(),
        EngineeringProfile {
            name: "sustained".to_owned(),
            description: "Sustained iterative engineering with Ralph and independent review"
                .to_owned(),
            role: ProfileRole::Sustained,
            categories: vec![
                TaskCategory::RoutineImplementation,
                TaskCategory::ProjectContinuation,
                TaskCategory::BugInvestigation,
                TaskCategory::Refactoring,
                TaskCategory::TestingVerification,
            ],
            min_complexity: 2,
            max_complexity: 4,
            executor: ember,
            advisor_enabled: true,
            advisor: Some(opus_xhigh.clone()),
            advisor_policy: advisor::Policy::Balanced,
            arbitrator_enabled: true,
            arbitrator: Some(astra.clone()),
            allow_arbitrator_as_substitute_advisor: false,
            ralph_enabled: true,
            ralph_max_iterations: 50,
            ralph_reflect_every: 5,
            ralph_items_per_iteration: 1,
            context_policy: ContextStrategy::Compact,
            verification_required: true,
            audit_eligible: true,
            completion_policy: CompletionPolicy::VerifiedEvidence,
            ..Default::default()
        },
    );
    profiles.insert(
        "specialist".to_owned(),
        EngineeringProfile {
            name: "specialist".to_owned(),
            description: "Complex debugging, deep optimization, and specialist escalations"
                .to_owned(),
            role: ProfileRole::Specialist,
            categories: vec![
                TaskCategory::ComplexDebugging,
                TaskCategory::PerformanceOptimization,
            ],
            min_complexity: 4,
            max_complexity: 5,
            executor: wonder.clone(),
            advisor_enabled: true,
            advisor: Some(opus_xhigh.clone()),
            advisor_policy: advisor::Policy::Strict,
            arbitrator_enabled: true,
            arbitrator: Some(astra.clone()),
            allow_arbitrator_as_substitute_advisor: false,
            ralph_enabled: false,
            context_policy: ContextStrategy::Compact,
            verification_required: true,
            audit_eligible: true,
            completion_policy: CompletionPolicy::VerifiedEvidence,
            ..Default::default()
        },
    );
    profiles.insert(
        "audit".to_owned(),
        EngineeringProfile {
            name: "audit".to_owned(),
            description: "Fresh-session read-only two-stage independent engineering audit"
                .to_owned(),
            role: ProfileRole::Audit,
            categories: vec![
                TaskCategory::IndependentAudit,
                TaskCategory::ReleasePreparation,
            ],
            min_complexity: 3,
            max_complexity: 5,
            executor: astra.clone(),
            advisor_enabled: true,
            advisor: Some(opus_xhigh),
            advisor_policy: advisor::Policy::Strict,
            arbitrator_enabled: true,
            arbitrator: Some(wonder.clone()),
            allow_arbitrator_as_substitute_advisor: false,
            ralph_enabled: false,
            context_policy: ContextStrategy::FreshSession,
            verification_required: true,
            audit_eligible: false,
            completion_policy: CompletionPolicy::AuditRequired,
            ..Default::default()
        },
    );
    profiles.insert(
        "hardening".to_owned(),
        EngineeringProfile {
            name: "hardening".to_owned(),
            description: "Feature-freeze defect remediation and verified hardening".to_owned(),
            role: ProfileRole::Hardening,
            categories: vec![TaskCategory::FeatureFreezeHardening],
            min_complexity: 3,
            max_complexity: 5,
            executor: opus_high,
            advisor_enabled: true,
            advisor: Some(astra),
            advisor_policy: advisor::Policy::Strict,
            arbitrator_enabled: true,
            arbitrator: Some(wonder),
            allow_arbitrator_as_substitute_advisor: false,
            ralph_enabled: false,
            context_policy: ContextStrategy::FreshSession,
            verification_required: true,
            audit_eligible: false,
            completion_policy: CompletionPolicy::VerifiedEvidence,
            ..Default::default()
        },
    );
    Some(profiles)
}

fn build_six_profiles_for_preset(
    preset: TeamPresetId,
    catalog: &Catalog,
    discovery: Option<&ProviderDiscoveryReport>,
    pool: &CapabilityPool,
    notes: &mut Vec<String>,
) -> (BTreeMap<String, EngineeringProfile>, bool) {
    // If TAIE/MaximumAssurance/Balanced and the multi-subscription host stack is available,
    // use the resolved multi-subscription layout cleanly as an editable starting point,
    // tailoring advisor/arbitrator policies to the selected preset!
    if matches!(
        preset,
        TeamPresetId::TieredAiEngineering | TeamPresetId::MaximumAssurance | TeamPresetId::Balanced
    ) && let Some(mut example) = resolve_example_multi_subscription_team(catalog, discovery)
    {
        if preset == TeamPresetId::MaximumAssurance {
            for (name, p) in &mut example {
                if name != "simple" {
                    p.advisor_policy = advisor::Policy::Strict;
                }
            }
        } else if preset == TeamPresetId::Balanced
            && let Some(sustained) = example.get_mut("sustained")
        {
            sustained.arbitrator_enabled = false;
            sustained.arbitrator = None;
        }
        notes.push(
            "Resolved 6-profile team across installed Muse Code, Codex CLI, and Claude Code providers (verify individual CLI sign-in & billing in Stage 2)."
                .to_owned(),
        );
        return (example, true);
    }

    // Fully vendor-neutral capability-driven assignment from whatever providers are configured.
    let primary_exec = pool
        .sustained
        .first()
        .or_else(|| pool.frontier.first())
        .cloned()
        .unwrap_or_default();
    let frontier_exec = pool
        .frontier
        .first()
        .cloned()
        .unwrap_or_else(|| primary_exec.clone());

    // Pick independent advisor from a distinct model family when available.
    let pick_distinct =
        |exclude_a: &RoleTarget, exclude_b: Option<&RoleTarget>| -> Option<RoleTarget> {
            let fam_a = model_family(&exclude_a.provider, &exclude_a.model);
            let fam_b = exclude_b.map(|b| model_family(&b.provider, &b.model));
            for list in [&pool.frontier, &pool.sustained] {
                if let Some(found) = list.iter().find(|cand| {
                    let cfam = model_family(&cand.provider, &cand.model);
                    cfam != fam_a
                        && fam_b.as_deref() != Some(cfam.as_str())
                        && !cand
                            .reference()
                            .eq_ignore_ascii_case(&exclude_a.reference())
                }) {
                    return Some(found.clone());
                }
            }
            // Fallback: distinct model ID even if only one vendor is configured.
            for list in [&pool.frontier, &pool.sustained] {
                if let Some(found) = list.iter().find(|cand| {
                    !cand
                        .reference()
                        .eq_ignore_ascii_case(&exclude_a.reference())
                        && exclude_b
                            .is_none_or(|b| !cand.reference().eq_ignore_ascii_case(&b.reference()))
                }) {
                    return Some(found.clone());
                }
            }
            None
        };

    let audit_exec = pool
        .frontier
        .iter()
        .find(|t| {
            !agents::is_agent_provider(&t.provider)
                || agents::audit_read_only_enforcement(&t.provider).uses_read_only_permission()
        })
        .cloned()
        .unwrap_or_else(|| frontier_exec.clone());

    let primary_advisor = pick_distinct(&primary_exec, None);
    let audit_advisor = pick_distinct(&audit_exec, None);
    let hardening_exec = audit_advisor
        .clone()
        .unwrap_or_else(|| frontier_exec.clone());
    let hardening_advisor = pick_distinct(&hardening_exec, None);
    let primary_arb = primary_advisor
        .as_ref()
        .and_then(|adv| pick_distinct(&primary_exec, Some(adv)))
        .filter(|t| advisor::arbitrator_read_only_limitation(&t.provider).is_none());
    let audit_arb = audit_advisor
        .as_ref()
        .and_then(|adv| pick_distinct(&audit_exec, Some(adv)))
        .filter(|t| advisor::arbitrator_read_only_limitation(&t.provider).is_none());

    if primary_exec.is_configured()
        && primary_advisor.is_none()
        && preset != TeamPresetId::SingleAgent
    {
        notes.push(
            "Only one model is currently ready; configure a second model/provider to enable independent advisor reviews."
                .to_owned(),
        );
    }

    let enable_sustained_adv = matches!(
        preset,
        TeamPresetId::TieredAiEngineering | TeamPresetId::Balanced | TeamPresetId::MaximumAssurance
    ) && primary_advisor.is_some();
    let enable_high_impact_adv = preset != TeamPresetId::SingleAgent && audit_advisor.is_some();
    let enable_arb = matches!(
        preset,
        TeamPresetId::TieredAiEngineering | TeamPresetId::MaximumAssurance
    );

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "simple".to_owned(),
        EngineeringProfile {
            name: "simple".to_owned(),
            description: "Quick questions and small isolated edits".to_owned(),
            role: ProfileRole::Simple,
            categories: vec![
                TaskCategory::GeneralQuestion,
                TaskCategory::SimpleModification,
                TaskCategory::Documentation,
            ],
            min_complexity: 1,
            max_complexity: 2,
            executor: primary_exec.clone(),
            advisor_enabled: false,
            advisor: None,
            advisor_policy: advisor::Policy::Disabled,
            arbitrator_enabled: false,
            arbitrator: None,
            ralph_enabled: false,
            context_policy: ContextStrategy::Continue,
            verification_required: false,
            audit_eligible: false,
            completion_policy: CompletionPolicy::Standard,
            ..Default::default()
        },
    );
    profiles.insert(
        "architecture".to_owned(),
        EngineeringProfile {
            name: "architecture".to_owned(),
            description: "Architecture planning, interfaces, and migrations".to_owned(),
            role: ProfileRole::Architecture,
            categories: vec![
                TaskCategory::ArchitecturePlanning,
                TaskCategory::NewApplication,
            ],
            min_complexity: 3,
            max_complexity: 5,
            executor: frontier_exec.clone(),
            advisor_enabled: enable_high_impact_adv,
            advisor: enable_high_impact_adv
                .then(|| audit_advisor.clone())
                .flatten(),
            advisor_policy: if preset == TeamPresetId::Economical {
                advisor::Policy::Balanced
            } else {
                advisor::Policy::Strict
            },
            arbitrator_enabled: enable_arb && audit_arb.is_some(),
            arbitrator: enable_arb.then(|| audit_arb.clone()).flatten(),
            ralph_enabled: false,
            context_policy: ContextStrategy::FreshSession,
            verification_required: true,
            audit_eligible: true,
            completion_policy: CompletionPolicy::VerifiedEvidence,
            ..Default::default()
        },
    );
    profiles.insert(
        "sustained".to_owned(),
        EngineeringProfile {
            name: "sustained".to_owned(),
            description: "Sustained feature implementation and iterative development".to_owned(),
            role: ProfileRole::Sustained,
            categories: vec![
                TaskCategory::RoutineImplementation,
                TaskCategory::ProjectContinuation,
                TaskCategory::BugInvestigation,
                TaskCategory::Refactoring,
                TaskCategory::TestingVerification,
            ],
            min_complexity: 2,
            max_complexity: 4,
            executor: primary_exec.clone(),
            advisor_enabled: enable_sustained_adv,
            advisor: enable_sustained_adv
                .then(|| primary_advisor.clone())
                .flatten(),
            advisor_policy: if preset == TeamPresetId::MaximumAssurance {
                advisor::Policy::Strict
            } else {
                advisor::Policy::Balanced
            },
            arbitrator_enabled: enable_arb && primary_arb.is_some(),
            arbitrator: enable_arb.then(|| primary_arb.clone()).flatten(),
            ralph_enabled: preset != TeamPresetId::SingleAgent,
            ralph_max_iterations: 50,
            ralph_reflect_every: 5,
            ralph_items_per_iteration: 1,
            context_policy: ContextStrategy::Compact,
            verification_required: true,
            audit_eligible: preset != TeamPresetId::SingleAgent,
            completion_policy: CompletionPolicy::VerifiedEvidence,
            ..Default::default()
        },
    );
    profiles.insert(
        "specialist".to_owned(),
        EngineeringProfile {
            name: "specialist".to_owned(),
            description: "Deep debugging, concurrency, and performance escalations".to_owned(),
            role: ProfileRole::Specialist,
            categories: vec![
                TaskCategory::ComplexDebugging,
                TaskCategory::PerformanceOptimization,
            ],
            min_complexity: 4,
            max_complexity: 5,
            executor: frontier_exec,
            advisor_enabled: enable_high_impact_adv,
            advisor: enable_high_impact_adv
                .then(|| audit_advisor.clone())
                .flatten(),
            advisor_policy: advisor::Policy::Strict,
            arbitrator_enabled: enable_arb && audit_arb.is_some(),
            arbitrator: enable_arb.then(|| audit_arb.clone()).flatten(),
            ralph_enabled: false,
            context_policy: ContextStrategy::Compact,
            verification_required: true,
            audit_eligible: true,
            completion_policy: CompletionPolicy::VerifiedEvidence,
            ..Default::default()
        },
    );
    profiles.insert(
        "audit".to_owned(),
        EngineeringProfile {
            name: "audit".to_owned(),
            description: "Fresh-session read-only independent audit".to_owned(),
            role: ProfileRole::Audit,
            categories: vec![
                TaskCategory::IndependentAudit,
                TaskCategory::ReleasePreparation,
            ],
            min_complexity: 3,
            max_complexity: 5,
            executor: audit_exec,
            advisor_enabled: enable_high_impact_adv,
            advisor: enable_high_impact_adv.then_some(audit_advisor).flatten(),
            advisor_policy: advisor::Policy::Strict,
            arbitrator_enabled: enable_arb && audit_arb.is_some(),
            arbitrator: enable_arb.then(|| audit_arb.clone()).flatten(),
            ralph_enabled: false,
            context_policy: ContextStrategy::FreshSession,
            verification_required: true,
            audit_eligible: false,
            completion_policy: CompletionPolicy::AuditRequired,
            ..Default::default()
        },
    );
    profiles.insert(
        "hardening".to_owned(),
        EngineeringProfile {
            name: "hardening".to_owned(),
            description: "Feature-freeze corrective work and final verification".to_owned(),
            role: ProfileRole::Hardening,
            categories: vec![TaskCategory::FeatureFreezeHardening],
            min_complexity: 3,
            max_complexity: 5,
            executor: hardening_exec,
            advisor_enabled: enable_high_impact_adv && hardening_advisor.is_some(),
            advisor: enable_high_impact_adv
                .then_some(hardening_advisor)
                .flatten(),
            advisor_policy: advisor::Policy::Strict,
            arbitrator_enabled: enable_arb && audit_arb.is_some(),
            arbitrator: enable_arb.then_some(audit_arb).flatten(),
            ralph_enabled: false,
            context_policy: ContextStrategy::FreshSession,
            verification_required: true,
            audit_eligible: false,
            completion_policy: CompletionPolicy::VerifiedEvidence,
            ..Default::default()
        },
    );
    (profiles, false)
}

fn ensure_six_canonical_profiles(
    settings: &mut AutoSettings,
    catalog: &Catalog,
    discovery: Option<&ProviderDiscoveryReport>,
) {
    let generated = build_preset_settings(TeamPresetId::Balanced, catalog, discovery, None);
    for key in [
        "simple",
        "architecture",
        "sustained",
        "specialist",
        "audit",
        "hardening",
    ] {
        if !settings.profiles.contains_key(key)
            && let Some(prof) = generated.settings.profiles.get(key)
        {
            settings.profiles.insert(key.to_owned(), prof.clone());
        }
    }
}

fn build_capability_pool(
    catalog: &Catalog,
    discovery: Option<&ProviderDiscoveryReport>,
) -> CapabilityPool {
    let mut pool = CapabilityPool::default();

    // Decision engine availability
    if catalog.auth_overview("typesafe").active.is_some() {
        pool.decision_provider = Some(DecisionProvider::TypeSafe);
    } else if catalog.auth_overview("openrouter").active.is_some() {
        pool.decision_provider = Some(DecisionProvider::OpenRouter);
    }

    let mut all_ready_targets: Vec<RoleTarget> = Vec::new();
    let mut seen = BTreeSet::new();

    let mut consider = |prov: &str, mid: &str, effort: &str| {
        if is_jev_model(prov, mid) {
            return;
        }
        // S14: Honor live discovery readiness when present and avoid treating
        // unconfigured/unverified providers as confirmed subscriptions.
        let usable = if let Some(rep) = discovery {
            rep.provider(prov)
                .is_some_and(crate::discovery::DiscoveredProvider::is_selectable)
        } else {
            catalog.auth_overview(prov).active.is_some()
        };
        if !usable {
            return;
        }
        if let Some(target) = resolve_target_with_effort(catalog, prov, mid, effort) {
            let key = target.reference().to_ascii_lowercase();
            if seen.insert(key) {
                all_ready_targets.push(target);
            }
        }
    };

    // Prefer installed subscription coding-agent bridges first.
    let agent_priority = [
        ("codex-cli", "default", "xhigh"),
        ("claude-code", "opus", "xhigh"),
        ("claude-code", "sonnet", "high"),
        ("muse-code", "muse-ember-1.1", "max"),
        ("muse-code", "muse-wonder-full-1.0", "max"),
        ("copilot-cli", "default", "high"),
        ("kimi-cli", "default", "high"),
        ("antigravity", "default", "high"),
    ];
    for (prov, mid, effort) in agent_priority {
        consider(prov, mid, effort);
    }

    // Add discovered dynamic models (like `codex-cli/gpt-6.3-astra`).
    if let Some(rep) = discovery {
        for p in rep.ready_providers() {
            for m in p.available_models.iter().take(12) {
                let effort = preferred_effort_for_levels(&m.supported_thinking);
                consider(&p.provider_id, &m.id, effort);
            }
        }
    }

    // Then ready API providers' well-known engineering models from the live catalog.
    let api_priority = [
        ("anthropic", "claude-opus-5-5", "xhigh"),
        ("anthropic", "claude-sonnet-5-5", "high"),
        ("openai", "gpt-6.2-astra", "xhigh"),
        ("openai", "gpt-6.2-sol", "high"),
        ("google", "gemini-4-neon", "xhigh"),
        ("google", "gemini-4-carbon", "high"),
        ("openrouter", "anthropic/claude-opus-5.5", "xhigh"),
        ("openrouter", "openai/gpt-6.2-astra", "xhigh"),
        ("openrouter", "google/gemini-4-neon", "xhigh"),
        ("openrouter", "anthropic/claude-sonnet-5.5", "high"),
        ("openrouter", "meta/muse-ember", "high"),
        ("meta", "muse-ember-1.1", "max"),
        ("deepseek", "deepseek-v4-pro", "high"),
        ("xai", "grok-4.7", "high"),
    ];
    for (prov, mid, effort) in api_priority {
        consider(prov, mid, effort);
    }

    // Fallback: scan any remaining configured provider's models from catalog so
    // any vendor-specific setup still works cleanly.
    drop(consider);
    if all_ready_targets.is_empty()
        && let Ok(configured) = catalog.configured_provider_ids()
    {
        for pid in configured {
            if let Some(p) = catalog.provider(&pid) {
                for m in p.models().into_iter().take(4) {
                    if is_jev_model(&pid, &m.id) || catalog.auth_overview(&pid).active.is_none() {
                        continue;
                    }
                    let levels = stream::supported_thinking_levels(&m);
                    let effort = preferred_effort_for_levels(&levels);
                    if let Some(target) = resolve_target_with_effort(catalog, &pid, &m.id, effort) {
                        let key = target.reference().to_ascii_lowercase();
                        if seen.insert(key) {
                            all_ready_targets.push(target);
                        }
                    }
                }
            }
        }
    }

    // Partition into frontier vs sustained buckets, preferring subscriptions first.
    let mut frontier = Vec::new();
    let mut sustained = Vec::new();
    for target in &all_ready_targets {
        let tier = infer_capability_tier(catalog, target);
        if tier >= CapabilityTier::Advanced {
            frontier.push(target.clone());
        }
        sustained.push(target.clone());
    }
    frontier.sort_by_key(|t| {
        let is_sub = target_is_subscription_or_agent(catalog, t);
        let tier_rank = match infer_capability_tier(catalog, t) {
            CapabilityTier::Frontier => 0u8,
            CapabilityTier::Advanced => 1u8,
            CapabilityTier::Standard => 2u8,
            CapabilityTier::Basic => 3u8,
        };
        (u8::from(!is_sub), tier_rank)
    });
    sustained.sort_by_key(|t| {
        let is_sub = target_is_subscription_or_agent(catalog, t);
        let fast_hint = t.model.to_ascii_lowercase().contains("ember")
            || t.model.to_ascii_lowercase().contains("sonnet")
            || t.model.to_ascii_lowercase().contains("sol");
        (u8::from(!is_sub), u8::from(!fast_hint))
    });

    // Cheap native API summarizers (never Jev, never coding agents by default).
    let summarizer_candidates = [
        ("openrouter", "anthropic/claude-haiku-5.5"),
        ("openrouter", "google/gemini-3.8-flash"),
        ("openrouter", "openai/gpt-4.1-mini"),
        ("anthropic", "claude-haiku-5-5"),
        ("google", "gemini-3.8-flash"),
        ("openai", "gpt-4.1-mini"),
        ("meta", "muse-ember-1.1"),
    ];
    for (prov, mid) in summarizer_candidates {
        if catalog.auth_overview(prov).active.is_some()
            && !agents::is_agent_provider(prov)
            && let Some(target) = resolve_target_with_effort(catalog, prov, mid, "off")
        {
            pool.summarizers.push(target);
        }
    }

    pool.frontier = frontier;
    pool.sustained = sustained;
    pool
}

fn resolve_target_with_effort(
    catalog: &Catalog,
    provider: &str,
    model_id: &str,
    desired_effort: &str,
) -> Option<RoleTarget> {
    let model = catalog.model(provider, model_id)?;
    let supported = stream::supported_thinking_levels(&model);
    let thinking = if supported.iter().any(|l| l == desired_effort) {
        desired_effort.to_owned()
    } else {
        stream::clamp_thinking_level(&model, desired_effort)
    };
    Some(RoleTarget::new(provider, model_id, thinking, None))
}

fn preferred_effort_for_levels(levels: &[String]) -> &'static str {
    for candidate in ["xhigh", "high", "max", "medium", "low", "off"] {
        if levels.iter().any(|l| l == candidate) {
            return candidate;
        }
    }
    "off"
}

fn build_default_rubric_for_profiles(
    profiles: &BTreeMap<String, EngineeringProfile>,
) -> ClassificationRubric {
    let mut rubric = ClassificationRubric::default();
    let mut rules = Vec::new();
    if profiles.contains_key("simple") {
        rules.push(RubricRule {
            name: "quick-edits".to_owned(),
            categories: vec![
                TaskCategory::GeneralQuestion,
                TaskCategory::SimpleModification,
                TaskCategory::Documentation,
            ],
            min_complexity: 1,
            max_complexity: 2,
            min_risk: RiskLevel::Low,
            max_risk: RiskLevel::Moderate,
            target_profile: "simple".to_owned(),
            ..Default::default()
        });
    }
    if profiles.contains_key("architecture") {
        rules.push(RubricRule {
            name: "architecture-design".to_owned(),
            categories: vec![
                TaskCategory::ArchitecturePlanning,
                TaskCategory::NewApplication,
            ],
            min_complexity: 3,
            max_complexity: 5,
            min_risk: RiskLevel::Low,
            max_risk: RiskLevel::Critical,
            target_profile: "architecture".to_owned(),
            require_advisor: Some(true),
            context_strategy: Some(ContextStrategy::FreshSession),
            ..Default::default()
        });
    }
    if profiles.contains_key("sustained") {
        rules.push(RubricRule {
            name: "sustained-dev".to_owned(),
            categories: vec![
                TaskCategory::RoutineImplementation,
                TaskCategory::ProjectContinuation,
                TaskCategory::BugInvestigation,
                TaskCategory::Refactoring,
                TaskCategory::TestingVerification,
            ],
            min_complexity: 2,
            max_complexity: 4,
            min_risk: RiskLevel::Low,
            max_risk: RiskLevel::High,
            target_profile: "sustained".to_owned(),
            escalation_profile: profiles
                .contains_key("specialist")
                .then(|| "specialist".to_owned()),
            ..Default::default()
        });
    }
    if profiles.contains_key("specialist") {
        rules.push(RubricRule {
            name: "specialist-escalation".to_owned(),
            categories: vec![
                TaskCategory::ComplexDebugging,
                TaskCategory::PerformanceOptimization,
            ],
            min_complexity: 4,
            max_complexity: 5,
            min_risk: RiskLevel::Moderate,
            max_risk: RiskLevel::Critical,
            target_profile: "specialist".to_owned(),
            require_advisor: Some(true),
            ..Default::default()
        });
    }
    if profiles.contains_key("audit") {
        rules.push(RubricRule {
            name: "independent-audit".to_owned(),
            categories: vec![
                TaskCategory::IndependentAudit,
                TaskCategory::ReleasePreparation,
            ],
            min_complexity: 1,
            max_complexity: 5,
            min_risk: RiskLevel::Low,
            max_risk: RiskLevel::Critical,
            target_profile: "audit".to_owned(),
            require_advisor: Some(true),
            context_strategy: Some(ContextStrategy::FreshSession),
            require_audit: Some(true),
            ..Default::default()
        });
    }
    if profiles.contains_key("hardening") {
        rules.push(RubricRule {
            name: "hardening-freeze".to_owned(),
            categories: vec![TaskCategory::FeatureFreezeHardening],
            min_complexity: 1,
            max_complexity: 5,
            min_risk: RiskLevel::Low,
            max_risk: RiskLevel::Critical,
            target_profile: "hardening".to_owned(),
            require_advisor: Some(true),
            context_strategy: Some(ContextStrategy::FreshSession),
            ..Default::default()
        });
    }
    rubric.rules = rules;
    rubric.sanitized()
}

// ---------------------------------------------------------------------------
// Portable Configuration Bundles (Section 10)

/// Scope of a portable export or import bundle.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PortableScope {
    Global,
    Project,
    Team,
    Preset,
    Profile,
}

impl PortableScope {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::Team => "team",
            Self::Preset => "preset",
            Self::Profile => "profile",
        }
    }
}

/// Human-readable, schema-versioned, secret-free portable configuration bundle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableConfigBundle {
    pub format: String,
    pub schema_version: u32,
    pub scope: PortableScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub exported_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<OperatingMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<DecisionSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summarizer: Option<SummarizerSettings>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, EngineeringProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rubric: Option<ClassificationRubric>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotation: Option<ContextRotationPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escalation: Option<EscalationPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budgets: Option<BudgetPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<GitAutomationSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failover: Option<FailoverSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_scope: Option<crate::mission_scope::MissionScopeSettings>,
    /// Preserves unknown fields for forward compatibility (still secret-scanned on import!).
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unknown_fields: BTreeMap<String, Value>,
}

impl PortableConfigBundle {
    /// Builds a secret-free export bundle from [`AutoSettings`].
    pub fn export_from(
        settings: &AutoSettings,
        scope: PortableScope,
        profile_only: Option<&str>,
    ) -> Result<Self, String> {
        let mut profiles = BTreeMap::new();
        if let Some(name) = profile_only {
            let key = sanitize_profile_name(name);
            let Some(prof) = settings.profiles.get(&key) else {
                return Err(format!("profile {name:?} does not exist"));
            };
            let mut p = prof.portable();
            p.allow_billing_change_on_fallback = false;
            profiles.insert(key, p);
            return Ok(Self {
                format: PORTABLE_CONFIG_FORMAT.to_owned(),
                schema_version: SCHEMA_VERSION,
                scope: PortableScope::Profile,
                preset: None,
                description: Some(format!("Exported GoshCoder profile {:?}", name)),
                exported_at_ms: now_epoch_ms(),
                mode: None,
                default_profile: None,
                decision: None,
                summarizer: None,
                profiles,
                rubric: None,
                rotation: None,
                audit: None,
                escalation: None,
                budgets: None,
                git: None,
                failover: None,
                mission_scope: None,
                unknown_fields: BTreeMap::new(),
            });
        }

        for (k, p) in &settings.profiles {
            let mut clean = p.portable();
            clean.allow_billing_change_on_fallback = false;
            profiles.insert(k.clone(), clean);
        }

        let mut decision = settings.decision.clone();
        decision.auth = None;
        // R11-01: Sanitize custom decision endpoints so embedded userinfo (`user:pass@`),
        // query credentials (`?token=...`, `?api_key=...`), and fragments (`#...`) NEVER
        // leak into exported portable configurations!
        if let Some(ep) = decision.endpoint.as_deref() {
            let trimmed = ep.trim();
            if trimmed.is_empty() || trimmed.contains('@') {
                decision.endpoint = None;
            } else {
                let sanitized = trimmed.split(['?', '#']).next().unwrap_or("").trim();
                decision.endpoint = (!sanitized.is_empty()).then(|| sanitized.to_owned());
            }
        }
        let mut summarizer = settings.summarizer.clone();
        summarizer.auth = None;

        let include_full = matches!(scope, PortableScope::Global | PortableScope::Project);
        Ok(Self {
            format: PORTABLE_CONFIG_FORMAT.to_owned(),
            schema_version: SCHEMA_VERSION,
            scope,
            preset: settings.preset.clone(),
            description: Some(
                "Exported GoshCoder 2.4 configuration (secrets & repo authorizations excluded)"
                    .to_owned(),
            ),
            exported_at_ms: now_epoch_ms(),
            mode: include_full.then_some(settings.mode),
            default_profile: settings.default_profile.clone(),
            decision: include_full.then_some(decision),
            summarizer: Some(summarizer),
            profiles,
            rubric: Some(settings.rubric.clone()),
            rotation: Some(settings.rotation.clone()),
            audit: Some(settings.audit.clone()),
            escalation: Some(settings.escalation.clone()),
            budgets: include_full.then_some(settings.budgets.clone()),
            git: Some(settings.git.portable()),
            failover: Some(settings.failover.portable()),
            mission_scope: Some(settings.mission_scope.portable()),
            unknown_fields: BTreeMap::new(),
        })
    }

    pub fn to_json_pretty(&self) -> Result<String, String> {
        let encoded =
            serde_json::to_value(self).map_err(|e| format!("encode portable bundle: {e}"))?;
        if contains_forbidden_secret_fields(&encoded) {
            return Err("internal safety check refused exporting secret-like field".to_owned());
        }
        serde_json::to_string_pretty(&encoded).map_err(|e| format!("serialize bundle: {e}"))
    }

    /// Parses either a v2 `goshcoder-config-bundle` or legacy v1 `goshcoder-auto-bundle`,
    /// strictly rejecting secrets and tracking any stripped authorization flags.
    pub fn parse_json(raw: &str) -> Result<(Self, Vec<String>), String> {
        if raw.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "configuration file exceeds maximum size of {MAX_CONFIG_BYTES} bytes"
            ));
        }
        let value: Value = serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
        if contains_forbidden_secret_fields(&value) {
            return Err(
                "refusing to import configuration containing secrets, API keys, or tokens"
                    .to_owned(),
            );
        }

        let fmt_tag = value
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or_default();

        // Backward compatibility with 2.3.x `goshcoder-auto-bundle`!
        if fmt_tag == PORTABLE_BUNDLE_FORMAT {
            let legacy = PortableAutoBundle::from_json(raw)?;
            let mut stripped = Vec::new();
            let mut clean_profiles = BTreeMap::new();
            for (k, mut p) in legacy.profiles {
                if p.allow_billing_change_on_fallback {
                    p.allow_billing_change_on_fallback = false;
                    stripped.push(format!(
                        "stripped allowBillingChangeOnFallback on imported profile {k:?}"
                    ));
                }
                clean_profiles.insert(k, p.portable());
            }
            return Ok((
                Self {
                    format: PORTABLE_CONFIG_FORMAT.to_owned(),
                    schema_version: SCHEMA_VERSION,
                    scope: PortableScope::Team,
                    preset: None,
                    description: Some("Migrated from legacy goshcoder-auto-bundle v1".to_owned()),
                    exported_at_ms: now_epoch_ms(),
                    mode: None,
                    default_profile: None,
                    decision: None,
                    summarizer: None,
                    profiles: clean_profiles,
                    rubric: Some(legacy.rubric),
                    rotation: Some(legacy.rotation),
                    audit: Some(legacy.audit),
                    escalation: Some(legacy.escalation),
                    budgets: None,
                    git: None,
                    failover: None,
                    mission_scope: None,
                    unknown_fields: BTreeMap::new(),
                },
                stripped,
            ));
        }

        if fmt_tag != PORTABLE_CONFIG_FORMAT {
            return Err(format!(
                "unsupported configuration bundle format {fmt_tag:?} (expected {PORTABLE_CONFIG_FORMAT:?} or {PORTABLE_BUNDLE_FORMAT:?})"
            ));
        }

        let mut bundle: Self = serde_json::from_value(value)
            .map_err(|e| format!("invalid configuration bundle schema: {e}"))?;
        if bundle.schema_version > SCHEMA_VERSION {
            return Err(format!(
                "bundle schemaVersion {} is newer than supported version {SCHEMA_VERSION}",
                bundle.schema_version
            ));
        }

        // R6-06: Reject negative or non-finite spend limits BEFORE merging/sanitizing so a
        // negative cap like `-1` can NEVER survive a pre-sanitization `<` comparison and be
        // turned into `None` (unlimited) by `RoleBudget::sanitized()`!
        let validate_spend = |label: &str, v: Option<f64>| -> Result<(), String> {
            if let Some(spend) = v
                && (!spend.is_finite() || spend < 0.0)
            {
                return Err(format!(
                    "invalid spending limit `{label}={spend}` in imported configuration (must be finite and >= 0)"
                ));
            }
            Ok(())
        };
        if let Some(ref b) = bundle.budgets {
            validate_spend("budgets.totalTask.maxSpendUsd", b.total_task.max_spend_usd)?;
            validate_spend("budgets.executor.maxSpendUsd", b.executor.max_spend_usd)?;
            validate_spend("budgets.advisor.maxSpendUsd", b.advisor.max_spend_usd)?;
            validate_spend("budgets.arbitrator.maxSpendUsd", b.arbitrator.max_spend_usd)?;
            validate_spend(
                "budgets.decisionEngine.maxSpendUsd",
                b.decision_engine.max_spend_usd,
            )?;
            validate_spend("budgets.summarizer.maxSpendUsd", b.summarizer.max_spend_usd)?;
            validate_spend("budgets.specialist.maxSpendUsd", b.specialist.max_spend_usd)?;
            validate_spend("budgets.audits.maxSpendUsd", b.audits.max_spend_usd)?;
        }
        if let Some(ref dec) = bundle.decision {
            validate_spend("decision.maxDecisionSpendUsd", dec.max_decision_spend_usd)?;
        }
        if let Some(ref sum) = bundle.summarizer {
            validate_spend("summarizer.maxSpendUsd", sum.max_spend_usd)?;
        }
        for (pname, prof) in &bundle.profiles {
            validate_spend(
                &format!("profiles.{pname}.budget.maxSpendUsd"),
                prof.budget.max_spend_usd,
            )?;
        }

        // Strip any silent authorizations from imported bundles (Section 10)!
        let mut stripped = Vec::new();
        for (name, prof) in &mut bundle.profiles {
            if prof.executor.auth.is_some()
                || prof.advisor.as_ref().is_some_and(|a| a.auth.is_some())
                || prof.arbitrator.as_ref().is_some_and(|a| a.auth.is_some())
            {
                stripped.push(format!("cleared auth pin(s) on imported profile {name:?}"));
            }
            if prof.allow_billing_change_on_fallback {
                prof.allow_billing_change_on_fallback = false;
                stripped.push(format!(
                    "cleared allowBillingChangeOnFallback on imported profile {name:?} (must be explicitly authorized locally)"
                ));
            }
            *prof = prof.clone().sanitized().portable();
        }
        if let Some(dec) = bundle.decision.as_mut()
            && dec.auth.take().is_some()
        {
            stripped.push("cleared decision.auth pin on import".to_owned());
        }
        if let Some(sum) = bundle.summarizer.as_mut()
            && sum.auth.take().is_some()
        {
            stripped.push("cleared summarizer.auth pin on import".to_owned());
        }
        if let Some(git) = bundle.git.as_mut() {
            if !git.authorized_repositories.is_empty() {
                stripped.push(format!(
                    "stripped {} Git repository/remote publication authorization(s) (must be authorized locally)",
                    git.authorized_repositories.len()
                ));
                git.authorized_repositories.clear();
            }
            if git.mode == GitAutomationMode::VerifiedPublish {
                git.mode = GitAutomationMode::LocalCheckpoints;
                stripped.push(
                    "downgraded imported git.mode from verified-publish to local-checkpoints until destination is authorized locally"
                        .to_owned(),
                );
            }
            git.secret_scanning = true;
        }
        if let Some(fo) = bundle.failover.as_mut() {
            if fo.billing_policy != FailoverBillingPolicy::SubscriptionOnly {
                fo.billing_policy = FailoverBillingPolicy::SubscriptionOnly;
                stripped.push(
                    "downgraded imported failover.billingPolicy to subscription-only (metered fallback must be authorized locally)"
                        .to_owned(),
                );
            }
            if !fo.authorized_metered_providers.is_empty() {
                fo.authorized_metered_providers.clear();
                stripped.push(
                    "cleared imported failover.authorizedMeteredProviders (must be authorized locally)"
                        .to_owned(),
                );
            }
            *fo = fo.portable();
        }
        // Mission scope & roadmap authorization import safety (Section 7 & 10 #17):
        // Portable configs MUST NEVER carry embedded workspace mission authorizations,
        // authorized roadmap phases, or silently enable broad discretionary improvements!
        for forbidden_auth_key in [
            "missionAuthorization",
            "missionScopeAuthorization",
            "authorizedRoadmap",
            "approvedPhases",
            "authorizedRepositories",
        ] {
            if bundle.unknown_fields.remove(forbidden_auth_key).is_some() {
                stripped.push(format!(
                    "stripped forbidden authorization field `{forbidden_auth_key}` on import (mission scope & repositories must be authorized locally)"
                ));
            }
        }
        if let Some(ms) = bundle.mission_scope.as_mut() {
            if ms.policy
                == crate::mission_scope::ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements
            {
                ms.policy = crate::mission_scope::ScopeAutonomyPolicy::AskBeforeMaterialExpansion;
                ms.allow_bounded_improvements = false;
                stripped.push(
                    "downgraded imported missionScope.policy from bounded-improvements to ask-before-material-expansion (must be authorized locally)"
                        .to_owned(),
                );
            }
            if ms.allow_bounded_improvements {
                ms.allow_bounded_improvements = false;
                stripped.push(
                    "cleared imported missionScope.allowBoundedImprovements (must be authorized locally)"
                        .to_owned(),
                );
            }
            *ms = ms.portable();
        }

        Ok((bundle, stripped))
    }
}

/// Result of validating and previewing an import before applying it.
#[derive(Clone, Debug)]
pub struct ImportPreview {
    pub bundle: PortableConfigBundle,
    pub candidate_settings: AutoSettings,
    pub diff: ConfigDiff,
    pub validation_issues: Vec<ValidationIssue>,
    pub stripped_authorizations: Vec<String>,
    pub preserved_unknown_fields: Vec<String>,
}

impl ImportPreview {
    pub fn has_errors(&self) -> bool {
        self.validation_issues
            .iter()
            .any(|i| i.severity == ValidationSeverity::Error)
    }
}

/// Validates a portable configuration JSON string and computes its diff preview
/// without mutating disk or live settings.
pub fn preview_import(
    raw_json: &str,
    current: &AutoSettings,
    catalog: &Catalog,
) -> Result<ImportPreview, String> {
    let (bundle, mut stripped_authorizations) = PortableConfigBundle::parse_json(raw_json)?;
    let local = current.clone().sanitized();
    let mut candidate = local.clone();

    if let Some(mode) = bundle.mode {
        candidate.mode = mode;
    }
    if let Some(preset) = bundle.preset.clone() {
        candidate.preset = Some(preset);
    }
    if let Some(dp) = bundle.default_profile.clone() {
        candidate.default_profile = Some(dp);
    }
    if let Some(dec) = bundle.decision.clone() {
        candidate.decision = dec;
    }
    if let Some(sum) = bundle.summarizer.clone() {
        candidate.summarizer = sum;
    }
    for (name, prof) in &bundle.profiles {
        candidate.profiles.insert(name.clone(), prof.clone());
    }
    if let Some(rubric) = bundle.rubric.clone() {
        candidate.rubric = rubric;
    }
    if let Some(rotation) = bundle.rotation.clone() {
        candidate.rotation = rotation;
    }
    if let Some(audit) = bundle.audit.clone() {
        candidate.audit = audit;
    }
    if let Some(escalation) = bundle.escalation.clone() {
        candidate.escalation = escalation;
    }
    if let Some(budgets) = bundle.budgets.clone() {
        candidate.budgets = budgets;
    }
    if let Some(mut git) = bundle.git.clone() {
        // Preserve the local machine's existing authorized repositories!
        git.authorized_repositories = local.git.authorized_repositories.clone();
        candidate.git = git;
    }
    if let Some(mut fo) = bundle.failover.clone() {
        // Preserve local metered authorizations without silently adding new ones.
        fo.authorized_metered_providers = local.failover.authorized_metered_providers.clone();
        candidate.failover = fo;
    }
    if let Some(ms) = bundle.mission_scope.clone() {
        candidate.mission_scope = ms;
    }

    // R6-06: Sanitize candidate FIRST, then enforce EVERY local spending ceiling and local
    // authorization boundary against the fully sanitized effective candidate so no invalid or
    // omitted field can ever lift a local restriction!
    candidate = candidate.sanitized();

    let clamp_spend_opt = |label: &str,
                           local_cap_opt: Option<f64>,
                           imported: &mut Option<f64>,
                           stripped: &mut Vec<String>| {
        if let Some(local_cap) = local_cap_opt {
            match *imported {
                None => {
                    *imported = Some(local_cap);
                    stripped.push(format!(
                        "retained local {label}=${local_cap:.2} (imports cannot silently remove expenditure caps)"
                    ));
                }
                Some(imp_cap) if !imp_cap.is_finite() || imp_cap < 0.0 || imp_cap > local_cap => {
                    *imported = Some(local_cap);
                    stripped.push(format!(
                        "clamped imported {label} from ${imp_cap:.2} to local ${local_cap:.2} (imports cannot silently expand expenditure)"
                    ));
                }
                _ => {}
            }
        }
    };

    let clamp_u32_opt = |label: &str,
                         local_cap_opt: Option<u32>,
                         imported: &mut Option<u32>,
                         stripped: &mut Vec<String>| {
        if let Some(local_cap) = local_cap_opt {
            match *imported {
                None => {
                    *imported = Some(local_cap);
                    stripped.push(format!(
                        "retained local {label}={local_cap} (imports cannot silently remove call caps)"
                    ));
                }
                Some(imp_cap) if imp_cap > local_cap => {
                    *imported = Some(local_cap);
                    stripped.push(format!(
                        "clamped imported {label} from {imp_cap} to local {local_cap} (imports cannot silently expand call caps)"
                    ));
                }
                _ => {}
            }
        }
    };
    let clamp_u64_opt = |label: &str,
                         local_cap_opt: Option<u64>,
                         imported: &mut Option<u64>,
                         stripped: &mut Vec<String>| {
        if let Some(local_cap) = local_cap_opt {
            match *imported {
                None => {
                    *imported = Some(local_cap);
                    stripped.push(format!(
                        "retained local {label}={local_cap} (imports cannot silently remove token caps)"
                    ));
                }
                Some(imp_cap) if imp_cap > local_cap => {
                    *imported = Some(local_cap);
                    stripped.push(format!(
                        "clamped imported {label} from {imp_cap} to local {local_cap} (imports cannot silently expand token caps)"
                    ));
                }
                _ => {}
            }
        }
    };
    let clamp_role_budget = |prefix: &str,
                             local_b: &crate::auto_config::RoleBudget,
                             imported_b: &mut crate::auto_config::RoleBudget,
                             stripped: &mut Vec<String>| {
        clamp_spend_opt(
            &format!("{prefix}.maxSpendUsd"),
            local_b.max_spend_usd,
            &mut imported_b.max_spend_usd,
            stripped,
        );
        clamp_u32_opt(
            &format!("{prefix}.maxCalls"),
            local_b.max_calls,
            &mut imported_b.max_calls,
            stripped,
        );
        clamp_u64_opt(
            &format!("{prefix}.maxTokens"),
            local_b.max_tokens,
            &mut imported_b.max_tokens,
            stripped,
        );
    };

    // 1. Role & total budgets (monetary spend, call limits including 0, and token limits; R7-21).
    clamp_role_budget(
        "budgets.totalTask",
        &local.budgets.total_task,
        &mut candidate.budgets.total_task,
        &mut stripped_authorizations,
    );
    clamp_role_budget(
        "budgets.executor",
        &local.budgets.executor,
        &mut candidate.budgets.executor,
        &mut stripped_authorizations,
    );
    clamp_role_budget(
        "budgets.advisor",
        &local.budgets.advisor,
        &mut candidate.budgets.advisor,
        &mut stripped_authorizations,
    );
    clamp_role_budget(
        "budgets.arbitrator",
        &local.budgets.arbitrator,
        &mut candidate.budgets.arbitrator,
        &mut stripped_authorizations,
    );
    clamp_role_budget(
        "budgets.decisionEngine",
        &local.budgets.decision_engine,
        &mut candidate.budgets.decision_engine,
        &mut stripped_authorizations,
    );
    clamp_role_budget(
        "budgets.summarizer",
        &local.budgets.summarizer,
        &mut candidate.budgets.summarizer,
        &mut stripped_authorizations,
    );
    clamp_role_budget(
        "budgets.specialist",
        &local.budgets.specialist,
        &mut candidate.budgets.specialist,
        &mut stripped_authorizations,
    );
    clamp_role_budget(
        "budgets.audits",
        &local.budgets.audits,
        &mut candidate.budgets.audits,
        &mut stripped_authorizations,
    );

    // 2. DecisionEngine & Summarizer direct spend/call caps and external-transmission flags (R6-06, R7-21).
    if candidate.decision.max_decisions_per_task > local.decision.max_decisions_per_task {
        let imp = candidate.decision.max_decisions_per_task;
        candidate.decision.max_decisions_per_task = local.decision.max_decisions_per_task;
        stripped_authorizations.push(format!(
            "clamped imported decision.maxDecisionsPerTask from {imp} to local {}",
            local.decision.max_decisions_per_task
        ));
    }
    if candidate.decision.max_decisions_per_session > local.decision.max_decisions_per_session {
        let imp = candidate.decision.max_decisions_per_session;
        candidate.decision.max_decisions_per_session = local.decision.max_decisions_per_session;
        stripped_authorizations.push(format!(
            "clamped imported decision.maxDecisionsPerSession from {imp} to local {}",
            local.decision.max_decisions_per_session
        ));
    }
    if candidate.summarizer.max_calls_per_task > local.summarizer.max_calls_per_task {
        let imp = candidate.summarizer.max_calls_per_task;
        candidate.summarizer.max_calls_per_task = local.summarizer.max_calls_per_task;
        stripped_authorizations.push(format!(
            "clamped imported summarizer.maxCallsPerTask from {imp} to local {}",
            local.summarizer.max_calls_per_task
        ));
    }
    if candidate.summarizer.max_calls_per_session > local.summarizer.max_calls_per_session {
        let imp = candidate.summarizer.max_calls_per_session;
        candidate.summarizer.max_calls_per_session = local.summarizer.max_calls_per_session;
        stripped_authorizations.push(format!(
            "clamped imported summarizer.maxCallsPerSession from {imp} to local {}",
            local.summarizer.max_calls_per_session
        ));
    }
    let effective_local_decision_cap = match (
        local.decision.max_decision_spend_usd,
        local.budgets.decision_engine.max_spend_usd,
    ) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    clamp_spend_opt(
        "decision.maxDecisionSpendUsd",
        effective_local_decision_cap,
        &mut candidate.decision.max_decision_spend_usd,
        &mut stripped_authorizations,
    );
    if candidate.decision.allow_shadow_external && !local.decision.allow_shadow_external {
        candidate.decision.allow_shadow_external = false;
        stripped_authorizations.push(
            "kept local decision.allowShadowExternal=false (imports cannot enable external shadow transmission)"
                .to_owned(),
        );
    }

    let effective_local_sum_cap = match (
        local.summarizer.max_spend_usd,
        local.budgets.summarizer.max_spend_usd,
    ) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    clamp_spend_opt(
        "summarizer.maxSpendUsd",
        effective_local_sum_cap,
        &mut candidate.summarizer.max_spend_usd,
        &mut stripped_authorizations,
    );
    if candidate.summarizer.allow_agent_bridge && !local.summarizer.allow_agent_bridge {
        candidate.summarizer.allow_agent_bridge = false;
        stripped_authorizations.push(
            "kept local summarizer.allowAgentBridge=false (imports cannot enable external agent summarizer bridge)"
                .to_owned(),
        );
    }

    // 3. Per-profile spend/call/token ceilings (clamping against matching local profile cap AND
    //    inherited local `budgets.totalTask` caps where present; R6-06, R7-21).
    for (pname, prof) in &mut candidate.profiles {
        let local_prof = local.profiles.get(pname);
        let inherited_spend = match (
            local_prof.and_then(|p| p.budget.max_spend_usd),
            local.budgets.total_task.max_spend_usd,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let inherited_calls = match (
            local_prof.and_then(|p| p.budget.max_calls),
            local.budgets.total_task.max_calls,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let inherited_tokens = match (
            local_prof.and_then(|p| p.budget.max_tokens),
            local.budgets.total_task.max_tokens,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        clamp_spend_opt(
            &format!("profiles.{pname}.budget.maxSpendUsd"),
            inherited_spend,
            &mut prof.budget.max_spend_usd,
            &mut stripped_authorizations,
        );
        clamp_u32_opt(
            &format!("profiles.{pname}.budget.maxCalls"),
            inherited_calls,
            &mut prof.budget.max_calls,
            &mut stripped_authorizations,
        );
        clamp_u64_opt(
            &format!("profiles.{pname}.budget.maxTokens"),
            inherited_tokens,
            &mut prof.budget.max_tokens,
            &mut stripped_authorizations,
        );
    }

    // 4. ALL Mission Scope local restrictions (Section 7, 10 #17, R6-06).
    if candidate.mission_scope.policy.permissiveness_rank()
        > local.mission_scope.policy.permissiveness_rank()
    {
        stripped_authorizations.push(format!(
            "clamped imported missionScope.policy from `{}` to local `{}` (imports cannot silently broaden mission autonomy)",
            candidate.mission_scope.policy.as_str(),
            local.mission_scope.policy.as_str()
        ));
        candidate.mission_scope.policy = local.mission_scope.policy;
    }
    if candidate.mission_scope.allow_bounded_improvements
        && !local.mission_scope.allow_bounded_improvements
    {
        candidate.mission_scope.allow_bounded_improvements = false;
        stripped_authorizations.push(
            "kept local missionScope.allowBoundedImprovements=false (imports cannot silently expand autonomy)"
                .to_owned(),
        );
    }
    if candidate.mission_scope.allow_related_corrective_work
        && !local.mission_scope.allow_related_corrective_work
    {
        candidate.mission_scope.allow_related_corrective_work = false;
        stripped_authorizations.push(
            "kept local missionScope.allowRelatedCorrectiveWork=false (imports cannot silently enable corrective work)"
                .to_owned(),
        );
    }
    if local.mission_scope.on_scope_expansion == crate::mission_scope::ScopeExpansionPolicy::Block
        && candidate.mission_scope.on_scope_expansion
            != crate::mission_scope::ScopeExpansionPolicy::Block
    {
        candidate.mission_scope.on_scope_expansion =
            crate::mission_scope::ScopeExpansionPolicy::Block;
        stripped_authorizations.push(
            "kept local missionScope.onScopeExpansion=block (imports cannot relax local expansion blocking)"
                .to_owned(),
        );
    }
    if candidate.mission_scope.use_jev_for_ambiguous_scope
        && !local.mission_scope.use_jev_for_ambiguous_scope
    {
        candidate.mission_scope.use_jev_for_ambiguous_scope = false;
        stripped_authorizations.push(
            "kept local missionScope.useJevForAmbiguousScope=false (imports cannot silently enable Jev scope calls)"
                .to_owned(),
        );
    }
    for local_excl in &local.mission_scope.default_exclusions {
        if !candidate
            .mission_scope
            .default_exclusions
            .iter()
            .any(|e| e.eq_ignore_ascii_case(local_excl))
        {
            candidate
                .mission_scope
                .default_exclusions
                .push(local_excl.clone());
        }
    }

    candidate = candidate.sanitized();
    let validation_issues = validate_settings(&candidate, catalog);
    let diff = diff_settings(current, &candidate);
    let preserved_unknown_fields = bundle.unknown_fields.keys().cloned().collect();

    Ok(ImportPreview {
        bundle,
        candidate_settings: candidate,
        diff,
        validation_issues,
        stripped_authorizations,
        preserved_unknown_fields,
    })
}

/// Applies a validated [`ImportPreview`] to `store`, creating a backup first
/// and preserving forward-compatible unknown top-level fields.
/// R41A-P0-04: Unified admission + checked publication helper shared by ALL standalone CLI
/// configuration writers (`goshcoder config import`, `goshcoder config rollback`, standalone
/// `goshcoder setup`), enforcing cross-process config transaction locks, live workspace
/// transition ownership, durability fences, workspace/global pending markers, mandatory backups,
/// and typed `BeforePublish` vs `PublishedButDirSyncFailed` handling!
#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_standalone_target_layer_checked(
    store: &mut AutoStore,
    agent_dir: &Path,
    workspace_root: Option<&Path>,
    scope: Scope,
    backup_tag: &str,
    target_obj: serde_json::Map<String, Value>,
    candidate_raw_json: &str,
) -> Result<Option<PathBuf>, String> {
    let effective_root: Option<PathBuf> = workspace_root.map(Path::to_path_buf).or_else(|| {
        store
            .project_path()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
    });
    let _admission = crate::auto_lifecycle::acquire_standalone_config_write_admission(
        agent_dir,
        effective_root.as_deref(),
        scope,
    )?;
    let target_path = match scope {
        Scope::Global => store.global_path().to_path_buf(),
        Scope::Project => store
            .project_path()
            .map(Path::to_path_buf)
            .ok_or_else(|| "no project workspace is open".to_owned())?,
    };
    // R45A-04: For project-scope commits, verify that companion global `auto.json` on disk STILL
    // matches the exact baseline observed when the project draft was loaded so an intervening
    // global change (e.g. Full -> Manual) is NEVER silently frozen into `.goshcoder/auto.json`!
    if scope == Scope::Project {
        let live_global_raw = match std::fs::read_to_string(store.global_path()) {
            Ok(s) => Some(s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(format!(
                    "read companion global configuration `{}`: {e}",
                    store.global_path().display()
                ));
            }
        };
        if live_global_raw.as_deref() != store.loaded_layer_raw(Scope::Global) {
            return Err(format!(
                "companion global configuration `{}` changed on disk while preparing project changes; reload settings to review updated inherited defaults before saving",
                store.global_path().display()
            ));
        }
    }
    // R42A-06: Compare against the EXACT baseline bytes observed when `store` was loaded/previewed
    // rather than re-reading live disk bytes immediately before commit, so stale standalone wizard,
    // import, or rollback candidates can NEVER overwrite intervening concurrent edits!
    let expected_prior_raw = store.loaded_layer_raw(scope).map(str::to_owned);
    let backup = create_config_backup(
        store,
        agent_dir,
        effective_root.as_deref(),
        scope,
        backup_tag,
    )?;
    // R43A-09: Arm durable target-bound pre-rename publish-intent fence(s) strictly BEFORE
    // replacing `target_path` so an abrupt crash between rename and parent-directory sync (or a
    // post-rename fence write failure) can NEVER leave an unfenced standalone publication!
    let ws_rev = effective_root
        .as_deref()
        .map(|ws| {
            crate::auto_lifecycle::load_workspace_state(agent_dir, ws)
                .0
                .state_revision
        })
        .unwrap_or(0);
    let intent_reason = format!(
        "Recovery required: interrupted standalone configuration publication to `{}` before durability sync completed.",
        target_path.display()
    );
    let intent = crate::auto_lifecycle::ConfigPublishIntentGuard::arm(
        agent_dir,
        effective_root.as_deref(),
        ws_rev,
        scope,
        &target_path,
        &intent_reason,
    )?;
    match store.commit_frozen_candidate_checked_detailed(
        scope,
        target_obj,
        candidate_raw_json,
        expected_prior_raw.as_deref(),
    ) {
        Ok(()) => {
            if let Err(clear_err) = intent.disarm_clean() {
                return Err(format!(
                    "Recovery required: standalone configuration update published to `{}` but retiring publish-intent durability fence failed ({clear_err}); run `/auto resume` to complete recovery.",
                    target_path.display()
                ));
            }
            Ok(backup)
        }
        Err(crate::auto_config::ConfigCommitError::BeforePublish(err)) => {
            if let Err(clear_err) = intent.disarm_clean() {
                return Err(format!(
                    "Recovery required: {err}; additionally failed retiring pre-publish durability intent fence ({clear_err})."
                ));
            }
            Err(err)
        }
        Err(crate::auto_config::ConfigCommitError::PublishedButDirSyncFailed(err)) => {
            let mut warn = format!(
                "Recovery required: standalone configuration update published to `{}` but parent-directory durability sync failed ({err}).",
                target_path.display()
            );
            // R42A-08 + R43A-09: Pre-rename durable fence(s) remain armed on disk; update their
            // diagnostic text and surface any update error without ever discarding failure!
            if let Some(upd_err) = intent.keep_armed_with_reason(
                agent_dir,
                effective_root.as_deref(),
                ws_rev,
                &target_path,
                &warn,
            ) {
                warn.push_str(&format!(
                    " (pre-rename durability fence remains active; reason update failed: {upd_err})"
                ));
            }
            Err(warn)
        }
    }
}

/// R41A-P0-04: Checked standalone wizard save routing through the unified standalone admission,
/// backup, and checked publication protocol.
pub fn apply_standalone_wizard_save(
    store: &mut AutoStore,
    agent_dir: &Path,
    workspace_root: Option<&Path>,
    scope: Scope,
    settings: &AutoSettings,
    unknown_fields: &BTreeMap<String, Value>,
) -> Result<Option<PathBuf>, String> {
    let (target_obj, candidate_raw_json) =
        store.prepare_frozen_candidate(scope, settings, unknown_fields)?;
    commit_standalone_target_layer_checked(
        store,
        agent_dir,
        workspace_root,
        scope,
        "setup",
        target_obj,
        &candidate_raw_json,
    )
}

pub fn apply_import(
    store: &mut AutoStore,
    agent_dir: &Path,
    scope: Scope,
    preview: &ImportPreview,
) -> Result<Option<PathBuf>, String> {
    if preview.has_errors() {
        let errs: Vec<String> = preview
            .validation_issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Error)
            .map(ToString::to_string)
            .collect();
        return Err(format!(
            "cannot apply import with validation errors:\n  {}",
            errs.join("\n  ")
        ));
    }
    let project_root = store
        .project_path()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(Path::to_path_buf);
    let (target_obj, candidate_raw_json) = store.prepare_frozen_candidate(
        scope,
        &preview.candidate_settings,
        &preview.bundle.unknown_fields,
    )?;
    commit_standalone_target_layer_checked(
        store,
        agent_dir,
        project_root.as_deref(),
        scope,
        "pre-import",
        target_obj,
        &candidate_raw_json,
    )
}

// ---------------------------------------------------------------------------
// Configuration Diff (Section 11)

/// Kind of change in a configuration diff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiffKind {
    Added,
    Changed,
    Removed,
}

/// One changed configuration key in a [`ConfigDiff`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiffEntry {
    pub path: String,
    pub kind: DiffKind,
    pub before: Option<String>,
    pub after: Option<String>,
    /// Complete untruncated pretty-formatted JSON values for full inspection (S05).
    pub full_before: Option<String>,
    pub full_after: Option<String>,
}

/// Structured diff between two [`AutoSettings`] documents.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConfigDiff {
    pub entries: Vec<DiffEntry>,
}

impl ConfigDiff {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn format_lines(&self, max_lines: usize) -> Vec<String> {
        if self.entries.is_empty() {
            return vec!["No configuration changes.".to_owned()];
        }
        let mut out = Vec::new();
        for entry in self.entries.iter().take(max_lines) {
            match entry.kind {
                DiffKind::Added => out.push(format!(
                    "+ {} = {}",
                    entry.path,
                    entry.after.as_deref().unwrap_or("")
                )),
                DiffKind::Removed => out.push(format!(
                    "- {} (was {})",
                    entry.path,
                    entry.before.as_deref().unwrap_or("")
                )),
                DiffKind::Changed => out.push(format!(
                    "~ {}: {} -> {}",
                    entry.path,
                    entry.before.as_deref().unwrap_or(""),
                    entry.after.as_deref().unwrap_or("")
                )),
            }
        }
        if self.entries.len() > max_lines {
            out.push(format!(
                "… and {} more change(s)",
                self.entries.len() - max_lines
            ));
        }
        out
    }
}

/// Computes a deterministic flat dotted-key diff between two [`AutoSettings`].
/// Compares complete untruncated typed JSON values FIRST before formatting display
/// strings so differences past character 93 in long arrays/strings are never hidden (S05).
pub fn diff_settings(before: &AutoSettings, after: &AutoSettings) -> ConfigDiff {
    let b_val = serde_json::to_value(before).unwrap_or(Value::Object(Map::new()));
    let a_val = serde_json::to_value(after).unwrap_or(Value::Object(Map::new()));
    let mut b_flat: BTreeMap<String, Value> = BTreeMap::new();
    let mut a_flat: BTreeMap<String, Value> = BTreeMap::new();
    flatten_json_values("", &b_val, &mut b_flat);
    flatten_json_values("", &a_val, &mut a_flat);

    let mut all_keys = BTreeSet::new();
    all_keys.extend(b_flat.keys().cloned());
    all_keys.extend(a_flat.keys().cloned());

    let mut entries = Vec::new();
    for key in all_keys {
        match (b_flat.get(&key), a_flat.get(&key)) {
            (None, Some(av)) => entries.push(DiffEntry {
                path: key,
                kind: DiffKind::Added,
                before: None,
                after: Some(format_diff_value(av)),
                full_before: None,
                full_after: Some(format_full_diff_value(av)),
            }),
            (Some(bv), None) => entries.push(DiffEntry {
                path: key,
                kind: DiffKind::Removed,
                before: Some(format_diff_value(bv)),
                after: None,
                full_before: Some(format_full_diff_value(bv)),
                full_after: None,
            }),
            (Some(bv), Some(av)) if bv != av => {
                let mut b_disp = format_diff_value(bv);
                let mut a_disp = format_diff_value(av);
                if b_disp == a_disp {
                    // Preserve visibility when two long values share a long prefix (S05).
                    b_disp = format_diff_value_with_diff_context(bv, av);
                    a_disp = format_diff_value_with_diff_context(av, bv);
                }
                entries.push(DiffEntry {
                    path: key,
                    kind: DiffKind::Changed,
                    before: Some(b_disp),
                    after: Some(a_disp),
                    full_before: Some(format_full_diff_value(bv)),
                    full_after: Some(format_full_diff_value(av)),
                });
            }
            _ => {}
        }
    }
    ConfigDiff { entries }
}

fn format_full_diff_value(value: &Value) -> String {
    match value {
        Value::String(s) => format!("{s:?}"),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn flatten_json_values(prefix: &str, value: &Value, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(map) => {
            if map.is_empty() && !prefix.is_empty() {
                out.insert(prefix.to_owned(), Value::Object(Map::new()));
            } else {
                for (k, v) in map {
                    let next = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    flatten_json_values(&next, v, out);
                }
            }
        }
        other => {
            out.insert(prefix.to_owned(), other.clone());
        }
    }
}

fn format_diff_value(value: &Value) -> String {
    let rendered = match value {
        Value::Array(items) => serde_json::to_string(items).unwrap_or_else(|_| "[]".to_owned()),
        Value::String(s) => format!("{s:?}"),
        other => other.to_string(),
    };
    truncate_diff_value(&rendered)
}

fn format_diff_value_with_diff_context(val: &Value, other: &Value) -> String {
    let a = match val {
        Value::String(s) => format!("{s:?}"),
        _ => serde_json::to_string(val).unwrap_or_else(|_| val.to_string()),
    };
    let b = match other {
        Value::String(s) => format!("{s:?}"),
        _ => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    };
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let mut diverge = 0usize;
    while diverge < a_chars.len() && diverge < b_chars.len() && a_chars[diverge] == b_chars[diverge]
    {
        diverge += 1;
    }
    let start = diverge.saturating_sub(16);
    let end = (start + 72).min(a_chars.len());
    let snippet: String = a_chars[start..end].iter().collect();
    let prefix_el = if start > 0 { "…" } else { "" };
    let suffix_el = if end < a_chars.len() { "…" } else { "" };
    format!("{prefix_el}{snippet}{suffix_el} (len {})", a_chars.len())
}

fn truncate_diff_value(s: &str) -> String {
    if s.chars().count() <= 96 {
        s.to_owned()
    } else {
        let head: String = s.chars().take(93).collect();
        format!("{head}…")
    }
}

// ---------------------------------------------------------------------------
// Recoverable Backups & Rollback (Section 11)

/// Metadata about one stored configuration backup file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub filename: String,
    pub size_bytes: u64,
}

/// Directory storing timestamped configuration backups under `<agent_dir>/backups/`.
pub fn backups_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("backups")
}

/// Computes a canonical scope tag isolating project backups per repository (S06/R3-06).
/// Preserves canonical path case on case-sensitive filesystems (Unix) and normalizes
/// case only on Windows.
pub fn backup_scope_tag(scope: Scope, project_root: Option<&Path>) -> String {
    match scope {
        Scope::Global => "global".to_owned(),
        Scope::Project => {
            use sha2::{Digest, Sha256};
            let canonical = project_root
                .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
                .unwrap_or_default();
            let raw = canonical.to_string_lossy().replace('\\', "/");
            #[cfg(windows)]
            let norm = raw.to_ascii_lowercase();
            #[cfg(not(windows))]
            let norm = raw;
            let digest = Sha256::digest(norm.as_bytes());
            let hash: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
            format!("project-{hash}")
        }
    }
}

/// Creates an atomic recoverable backup of the existing configuration file
/// before saving significant changes. Returns `Ok(None)` if no file existed yet.
pub fn create_config_backup(
    store: &AutoStore,
    agent_dir: &Path,
    project_root: Option<&Path>,
    scope: Scope,
    reason: &str,
) -> Result<Option<PathBuf>, String> {
    let source = match scope {
        Scope::Global => store.global_path().to_path_buf(),
        Scope::Project => {
            // R29-P1-09: NEVER read or create/prune backups of a project `.goshcoder/auto.json`
            // file when the workspace is not trusted!
            if !store.project_trusted() {
                return Err(
                    "project is not trusted; run /trust before reading or backing up project Auto Mode settings"
                        .to_owned(),
                );
            }
            match store.project_path() {
                Some(p) => p.to_path_buf(),
                None => return Ok(None),
            }
        }
    };
    if !source.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&source)
        .map_err(|e| format!("read existing config {} for backup: {e}", source.display()))?;
    let dir = backups_dir(agent_dir);
    let seq = BACKUP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tag: String = reason
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(24)
        .collect();
    let effective_root = project_root.or_else(|| {
        store
            .project_path()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
    });
    let scope_tag = backup_scope_tag(scope, effective_root);
    let filename = format!("auto-{scope_tag}-{}-{seq}-{tag}.json", now_epoch_ms());
    let dest = dir.join(filename);
    // S06: Embed explicit scope/workspace metadata in a clean backup envelope when the
    // source parses as a JSON object (preserving raw bytes intact for corrupt sources).
    let write_bytes = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(cfg_obj)) => {
            let envelope = serde_json::json!({
                "goshcoderBackupVersion": 1,
                "scope": match scope { Scope::Global => "global", Scope::Project => "project" },
                "scopeTag": scope_tag,
                "config": Value::Object(cfg_obj),
            });
            serde_json::to_vec_pretty(&envelope)
                .map_err(|e| format!("serialize config backup envelope: {e}"))?
        }
        _ => bytes,
    };
    config::atomic_write(&dest, &write_bytes, 0o600)
        .map_err(|e| format!("write config backup {}: {e}", dest.display()))?;
    prune_old_backups(&dir, &scope_tag);
    Ok(Some(dest))
}

/// Parses and previews a backup file strictly **in memory** (zero disk writes!)
/// against `store`, validating scope binding, JSON schema, merged layer validity,
/// and catalog semantic checks, returning `(raw_config_obj, merged_after, diff)` (S06).
pub fn preview_config_backup_restore(
    store: &AutoStore,
    project_root: Option<&Path>,
    scope: Scope,
    backup_path: &Path,
    catalog: &Catalog,
) -> Result<(serde_json::Map<String, Value>, AutoSettings, ConfigDiff), String> {
    // R30-P1-09: Enforce workspace project trust BEFORE opening or reading any project-scoped
    // backup path so untrusted workspaces NEVER perform unauthorized project-file reads!
    if scope == Scope::Project && !store.project_trusted() {
        return Err(
            "refusing to preview or restore project configuration backup in an untrusted workspace"
                .to_owned(),
        );
    }
    let effective_root = project_root.or_else(|| {
        store
            .project_path()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
    });
    let expected_scope_str = match scope {
        Scope::Global => "global",
        Scope::Project => "project",
    };
    let expected_scope_tag = backup_scope_tag(scope, effective_root);
    if let Some(fname) = backup_path.file_name().and_then(|n| n.to_str()) {
        if scope == Scope::Project && fname.starts_with("auto-global-") {
            return Err(format!(
                "refusing to restore global backup `{fname}` into project scope"
            ));
        }
        if scope == Scope::Global && fname.starts_with("auto-project-") {
            return Err(format!(
                "refusing to restore project backup `{fname}` into global scope"
            ));
        }
        if scope == Scope::Project && fname.starts_with("auto-project-") {
            let expected_prefix = format!("auto-{expected_scope_tag}-");
            if !fname.starts_with(&expected_prefix) {
                return Err(format!(
                    "refusing to restore backup `{fname}`: it belongs to a different project workspace"
                ));
            }
        }
    }

    let bytes =
        fs::read(backup_path).map_err(|e| format!("read backup {}: {e}", backup_path.display()))?;
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("backup {} is not valid JSON: {e}", backup_path.display()))?;
    let Some(root_obj) = val.as_object() else {
        return Err(format!(
            "backup {} root must be a JSON object",
            backup_path.display()
        ));
    };

    // Unwrap v1 envelope if present, STRICTLY validating envelope version + mandatory
    // scope & workspace tag metadata (S06/R3-06)!
    let config_obj = if let Some(ver_val) = root_obj.get("goshcoderBackupVersion") {
        let Some(ver) = ver_val.as_u64() else {
            return Err(format!(
                "backup {} has non-integer `goshcoderBackupVersion`",
                backup_path.display()
            ));
        };
        if ver != 1 {
            return Err(format!(
                "backup {} has unsupported `goshcoderBackupVersion` {ver} (supported: 1)",
                backup_path.display()
            ));
        }
        let Some(meta_scope) = root_obj.get("scope").and_then(Value::as_str) else {
            return Err(format!(
                "backup {} envelope is missing required `scope` metadata",
                backup_path.display()
            ));
        };
        if meta_scope != expected_scope_str {
            return Err(format!(
                "refusing to restore backup {}: recorded scope `{meta_scope}` does not match target `{expected_scope_str}`",
                backup_path.display()
            ));
        }
        let Some(meta_tag) = root_obj.get("scopeTag").and_then(Value::as_str) else {
            return Err(format!(
                "backup {} envelope is missing required `scopeTag` metadata",
                backup_path.display()
            ));
        };
        if meta_tag != expected_scope_tag {
            return Err(format!(
                "refusing to restore backup {}: recorded workspace scope `{meta_tag}` does not match `{expected_scope_tag}`",
                backup_path.display()
            ));
        }
        let Some(inner) = root_obj.get("config").and_then(Value::as_object) else {
            return Err(format!(
                "backup {} envelope is missing `config` object",
                backup_path.display()
            ));
        };
        inner.clone()
    } else {
        // S06: Refuse untagged raw JSON files lacking mandatory v1 backup envelope metadata!
        return Err(format!(
            "backup {} is missing required `goshcoderBackupVersion` v1 envelope metadata (scope & scopeTag binding required)",
            backup_path.display()
        ));
    };

    // S06: Validate the COMPLETE merged result 100% IN MEMORY BEFORE any disk write!
    let merged_after = store.validate_layer_candidate_in_memory(scope, &config_obj)?;
    let merged_errs: Vec<String> = crate::auto_config::validate_settings(&merged_after, catalog)
        .into_iter()
        .filter(|i| i.severity == ValidationSeverity::Error)
        .map(|i| i.to_string())
        .collect();
    if !merged_errs.is_empty() {
        return Err(format!(
            "merged configuration after rollback failed validation:\n  {}",
            merged_errs.join("\n  ")
        ));
    }
    let before = store.settings();
    let diff = diff_settings(&before, &merged_after);
    Ok((config_obj, merged_after, diff))
}

/// Lists all available backups sorted newest-first.
pub fn list_config_backups(agent_dir: &Path) -> Vec<BackupInfo> {
    let dir = backups_dir(agent_dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let filename = name.to_owned();
        if filename.starts_with("auto-") && filename.ends_with(".json") {
            let size_bytes = entry.metadata().map_or(0, |m| m.len());
            out.push(BackupInfo {
                path,
                filename,
                size_bytes,
            });
        }
    }
    out.sort_by(|a, b| b.filename.cmp(&a.filename));
    out
}

/// Lists backups strictly matching `scope` and (for `Scope::Project`) canonical
/// `project_root` identity so one repository NEVER restores another's backup (S06).
pub fn list_config_backups_for_scope(
    agent_dir: &Path,
    scope: Scope,
    project_root: Option<&Path>,
) -> Vec<BackupInfo> {
    let prefix = format!("auto-{}-", backup_scope_tag(scope, project_root));
    list_config_backups(agent_dir)
        .into_iter()
        .filter(|b| b.filename.starts_with(&prefix))
        .collect()
}

/// Commits an ALREADY-PREVIEWED and validated backup object (`config_obj`,
/// `merged_after`) into `store` WITHOUT re-reading `backup_path` from disk (eliminating
/// preview-to-commit TOCTOU drift; S06). Creates a mandatory pre-rollback backup first.
pub fn commit_previewed_config_backup(
    store: &mut AutoStore,
    agent_dir: &Path,
    project_root: Option<&Path>,
    scope: Scope,
    config_obj: serde_json::Map<String, Value>,
    merged_after: AutoSettings,
) -> Result<AutoSettings, String> {
    store.validate_layer_candidate_in_memory(scope, &config_obj)?;
    let candidate_raw_json = serde_json::to_string_pretty(&Value::Object(config_obj.clone()))
        .map_err(|e| format!("serialize rollback configuration layer: {e}"))?;
    let _ = commit_standalone_target_layer_checked(
        store,
        agent_dir,
        project_root,
        scope,
        "pre-rollback",
        config_obj,
        &candidate_raw_json,
    )?;
    Ok(merged_after)
}

/// Ownership-checked variant of [`commit_previewed_config_backup`] using the exact same
/// frozen candidate transaction protocol as immediate configuration activation so a
/// concurrent external edit to `auto.json` is NEVER silently overwritten (R8-10).
#[allow(clippy::too_many_arguments)]
pub fn commit_previewed_config_backup_checked(
    store: &mut AutoStore,
    agent_dir: &Path,
    project_root: Option<&Path>,
    scope: Scope,
    config_obj: serde_json::Map<String, Value>,
    candidate_raw_json: &str,
    expected_prior_raw: Option<&str>,
    merged_after: AutoSettings,
) -> Result<AutoSettings, String> {
    commit_previewed_config_backup_checked_detailed(
        store,
        agent_dir,
        project_root,
        scope,
        config_obj,
        candidate_raw_json,
        expected_prior_raw,
        merged_after,
    )
    .map_err(crate::auto_config::ConfigCommitError::into_message)
}

/// R40-P0-03: Detailed ownership-checked backup rollback commit preserving typed
/// `BeforePublish` vs `PublishedButDirSyncFailed` publication outcomes.
#[allow(clippy::too_many_arguments)]
pub fn commit_previewed_config_backup_checked_detailed(
    store: &mut AutoStore,
    agent_dir: &Path,
    project_root: Option<&Path>,
    scope: Scope,
    config_obj: serde_json::Map<String, Value>,
    candidate_raw_json: &str,
    expected_prior_raw: Option<&str>,
    merged_after: AutoSettings,
) -> Result<AutoSettings, crate::auto_config::ConfigCommitError> {
    let effective_root = project_root.or_else(|| {
        store
            .project_path()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
    });
    create_config_backup(store, agent_dir, effective_root, scope, "pre-rollback")
        .map_err(crate::auto_config::ConfigCommitError::BeforePublish)?;
    store.commit_frozen_candidate_checked_detailed(
        scope,
        config_obj,
        candidate_raw_json,
        expected_prior_raw,
    )?;
    Ok(merged_after)
}

/// Fully validates (schema + merged layer + semantic catalog validation + scope
/// binding) **100% IN MEMORY FIRST**, creates a mandatory pre-rollback backup
/// (failing closed on backup error), and ONLY THEN writes and commits
/// `backup_path` into `store` (S06). Failed validation leaves BOTH disk and
/// `store` 100% untouched!
pub fn restore_config_backup(
    store: &mut AutoStore,
    agent_dir: &Path,
    project_root: Option<&Path>,
    scope: Scope,
    backup_path: &Path,
    catalog: &Catalog,
) -> Result<AutoSettings, String> {
    let effective_root: Option<PathBuf> = project_root.map(Path::to_path_buf).or_else(|| {
        store
            .project_path()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
    });
    // 1. Validate 100% in memory BEFORE creating any backup or mutating disk!
    let (config_obj, merged_after, _diff) = preview_config_backup_restore(
        store,
        effective_root.as_deref(),
        scope,
        backup_path,
        catalog,
    )?;
    // 2. Commit the EXACT validated `config_obj` without re-reading disk!
    commit_previewed_config_backup(
        store,
        agent_dir,
        effective_root.as_deref(),
        scope,
        config_obj,
        merged_after,
    )
}

/// Validates and atomically rolls back a configuration scope from a backup file (S06).
pub fn rollback_config_backup(
    store: &mut AutoStore,
    agent_dir: &Path,
    project_root: Option<&Path>,
    scope: Scope,
    backup_path: Option<&Path>,
    catalog: &Catalog,
) -> Result<PathBuf, String> {
    // R30-P1-09: Enforce workspace project trust BEFORE enumerating or reading any backup file!
    if scope == Scope::Project && !store.project_trusted() {
        return Err(
            "refusing to roll back project configuration in an untrusted workspace".to_owned(),
        );
    }
    let effective_root: Option<PathBuf> = project_root.map(Path::to_path_buf).or_else(|| {
        store
            .project_path()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
    });
    let chosen = match backup_path {
        Some(p) => p.to_path_buf(),
        None => list_config_backups_for_scope(agent_dir, scope, effective_root.as_deref())
            .into_iter()
            .next()
            .map(|b| b.path)
            .ok_or_else(|| "no configuration backup available for this scope".to_owned())?,
    };
    let _ = restore_config_backup(
        store,
        agent_dir,
        effective_root.as_deref(),
        scope,
        &chosen,
        catalog,
    )?;
    Ok(chosen)
}

fn prune_old_backups(dir: &Path, scope_tag: &str) {
    let prefix = format!("auto-{scope_tag}-");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut matching: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".json"))
        })
        .collect();
    matching.sort();
    while matching.len() > MAX_RETAINED_BACKUPS {
        if let Some(oldest) = matching.first().cloned() {
            let _ = fs::remove_file(oldest);
            matching.remove(0);
        }
    }
}

// ---------------------------------------------------------------------------
// Pending Configuration Activation (Section 11)

/// Computes lowercase hex SHA-256 of raw configuration bytes (R9-05).
pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// R43A-05: Canonical markers for an explicitly absent deferred configuration target file
/// (e.g., rolling back or saving an empty `{}` project override removes `.goshcoder/auto.json`!).
pub const CANDIDATE_ABSENT_RAW_SENTINEL: &str = "__goshcoder_absent_config_file__";
pub const CANDIDATE_ABSENT_SHA256: &str = "absent";

fn is_false_flag(v: &bool) -> bool {
    !*v
}

/// Deferred configuration activation staged when settings are saved during an
/// active turn, tool call, consultation, or lifecycle transaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingConfigActivation {
    pub activation_id: String,
    pub scope: String,
    pub saved_at_ms: i64,
    pub reason: String,
    pub changed_keys_count: usize,
    pub summary: String,
    /// Target file path containing the exact approved candidate bytes (R9-05).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_path: String,
    /// Exact SHA-256 of the approved candidate bytes written to `target_path` so deferred
    /// activation refuses external substitution A -> B (R9-05, R10-05).
    /// Set to [`CANDIDATE_ABSENT_SHA256`] when `candidate_absent == true`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub candidate_sha256: String,
    /// R43A-05: True when the approved deferred candidate represents explicit target-file removal
    /// (empty `{}` project layer removes `.goshcoder/auto.json`), so activation verifies absence
    /// and syncs the parent directory rather than requiring a readable target file.
    #[serde(default, skip_serializing_if = "is_false_flag")]
    pub candidate_absent: bool,
    /// Optional companion configuration layer path (project layer when saving global, or
    /// global layer when saving project) bound alongside the target candidate (R10-05).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_layer_path: Option<String>,
    /// Exact SHA-256 of the companion layer at approval time (`Some("")` if absent when
    /// approved; `None` only on legacy pre-R10-05 records; R10-05).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_layer_sha256: Option<String>,
    /// Optional backup file path created prior to writing the staged candidate so operator
    /// abort (`abort_pending_config_activation`) can cleanly restore the prior file (R30-P1-08).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    /// R31-P1-08: Whether `target_path` existed on disk BEFORE the deferred write (`Some(false)`
    /// means first-time creation, so aborting removes the newly created candidate file!).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_existed_before: Option<bool>,
    /// R31-P1-08: Exact prior file contents captured before writing the deferred candidate so
    /// explicit abort can restore prior bytes even if no separate backup file exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_raw_json: Option<String>,
}

impl PendingConfigActivation {
    pub fn new(scope: Scope, reason: impl Into<String>, diff: &ConfigDiff) -> Self {
        let scope_label = match scope {
            Scope::Global => "global",
            Scope::Project => "project",
        };
        let summary = if diff.entries.is_empty() {
            "configuration saved".to_owned()
        } else {
            format!(
                "{} setting change(s) queued for next safe checkpoint",
                diff.entries.len()
            )
        };
        Self {
            activation_id: uuid::Uuid::now_v7().to_string(),
            scope: scope_label.to_owned(),
            saved_at_ms: now_epoch_ms(),
            reason: reason.into(),
            changed_keys_count: diff.entries.len(),
            summary,
            target_path: String::new(),
            candidate_sha256: String::new(),
            candidate_absent: false,
            companion_layer_path: None,
            companion_layer_sha256: None,
            backup_path: None,
            target_existed_before: None,
            previous_raw_json: None,
        }
    }

    pub fn with_backup_path(mut self, path: Option<&Path>) -> Self {
        self.backup_path = path.map(|p| p.to_string_lossy().into_owned());
        self
    }

    /// R31-P1-08: Persists exact prior-file existence and prior raw bytes so
    /// `abort_pending_config_activation()` can deterministically remove a newly created candidate
    /// file or restore exact prior contents without relying solely on an optional backup file!
    pub fn with_prior_state(mut self, previous_raw_json: Option<&str>) -> Self {
        self.target_existed_before = Some(previous_raw_json.is_some());
        self.previous_raw_json = previous_raw_json.map(str::to_owned);
        self
    }

    /// Binds this pending activation to the exact target path and approved candidate bytes
    /// (or explicit file absence via [`CANDIDATE_ABSENT_RAW_SENTINEL`]) so deferred activation
    /// detects any intervening external substitution (R9-05, R10-05, R43A-05, R44A-04).
    pub fn with_candidate_binding(mut self, target_path: &Path, candidate_raw_json: &str) -> Self {
        self.target_path = target_path.to_string_lossy().into_owned();
        if candidate_raw_json == CANDIDATE_ABSENT_RAW_SENTINEL {
            self.candidate_absent = true;
            self.candidate_sha256 = CANDIDATE_ABSENT_SHA256.to_owned();
        } else {
            self.candidate_absent = false;
            self.candidate_sha256 = sha256_bytes_hex(candidate_raw_json.as_bytes());
        }
        self
    }

    /// Binds the companion configuration layer (if applicable) so the entire effective
    /// merged configuration is cryptographically verified from the exact read bytes (R10-05).
    pub fn with_companion_layer_binding(
        mut self,
        companion_path: Option<&Path>,
        companion_bytes: Option<&[u8]>,
    ) -> Self {
        self.companion_layer_path = companion_path.map(|p| p.to_string_lossy().into_owned());
        self.companion_layer_sha256 =
            companion_path.map(|_| companion_bytes.map(sha256_bytes_hex).unwrap_or_default());
        self
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(i64::MAX as u128) as i64)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::git_auto::AuthorizedGitRepository;

    fn test_catalog() -> Arc<Catalog> {
        Arc::new(
            Catalog::with_environment(
                None,
                Arc::new(|key| match key {
                    "OPENROUTER_API_KEY" => Some("sk-or-v1-test-presets".to_owned()),
                    "ANTHROPIC_API_KEY" => Some("sk-ant-test-presets".to_owned()),
                    "OPENAI_API_KEY" => Some("sk-proj-test-presets".to_owned()),
                    "TYPESAFE_API_KEY" => Some("ts-test-presets".to_owned()),
                    _ => None,
                }),
            )
            .expect("catalog"),
        )
    }

    #[test]
    fn all_six_presets_build_valid_six_profile_teams_without_vendor_lock() {
        let catalog = test_catalog();
        for preset in TeamPresetId::ALL {
            let built = build_preset_settings(preset, &catalog, None, None);
            assert_eq!(built.preset, preset);
            for expected in [
                "simple",
                "architecture",
                "sustained",
                "specialist",
                "audit",
                "hardening",
            ] {
                assert!(
                    built.settings.profiles.contains_key(expected),
                    "preset {:?} missing profile {expected}",
                    preset
                );
            }
            let issues = validate_settings(&built.settings, &catalog);
            let errors: Vec<_> = issues
                .iter()
                .filter(|i| i.severity == ValidationSeverity::Error)
                .collect();
            assert!(
                errors.is_empty(),
                "preset {:?} had validation errors: {errors:?}",
                preset
            );
        }
    }

    #[test]
    fn portable_export_strips_secrets_auth_git_destinations_and_metered_failover() {
        let catalog = test_catalog();
        let mut settings =
            build_preset_settings(TeamPresetId::TieredAiEngineering, &catalog, None, None).settings;
        settings.git.mode = GitAutomationMode::VerifiedPublish;
        settings.git.authorize_repository(AuthorizedGitRepository {
            repo_id: "git:abc:/secret-repo".to_owned(),
            remote_name: "origin".to_owned(),
            remote_url: "https://github.com/org/private.git".to_owned(),
            destination_branch: "release".to_owned(),
            allow_publish: true,
            ..Default::default()
        });
        settings.failover.billing_policy =
            FailoverBillingPolicy::PreferSubscriptionWithAuthorizedMetered;
        settings.failover.authorized_metered_providers = vec!["openrouter".to_owned()];

        let bundle =
            PortableConfigBundle::export_from(&settings, PortableScope::Global, None).unwrap();
        let json_text = bundle.to_json_pretty().unwrap();
        assert!(!json_text.contains("private.git"));
        assert!(!json_text.contains("sk-or-v1"));
        assert_eq!(
            bundle.git.as_ref().unwrap().mode,
            GitAutomationMode::LocalCheckpoints
        );
        assert!(
            bundle
                .git
                .as_ref()
                .unwrap()
                .authorized_repositories
                .is_empty()
        );
        assert_eq!(
            bundle.failover.as_ref().unwrap().billing_policy,
            FailoverBillingPolicy::SubscriptionOnly
        );
        assert!(
            bundle
                .failover
                .as_ref()
                .unwrap()
                .authorized_metered_providers
                .is_empty()
        );
    }

    #[test]
    fn import_rejects_secrets_preserves_unknown_fields_and_strips_silent_authorizations() {
        let catalog = test_catalog();
        let current = AutoSettings::default();

        // Embedded secret rejected
        let secret_payload = json!({
            "format": PORTABLE_CONFIG_FORMAT,
            "schemaVersion": 2,
            "scope": "global",
            "exportedAtMs": 1,
            "apiKey": "sk-or-v1-1234567890abcdef1234567890"
        })
        .to_string();
        assert!(preview_import(&secret_payload, &current, &catalog).is_err());

        // Forward-compatible unknown field preserved while silent authorizations stripped!
        let valid_payload = json!({
            "format": PORTABLE_CONFIG_FORMAT,
            "schemaVersion": 2,
            "scope": "global",
            "exportedAtMs": 1,
            "git": {
                "mode": "verified-publish",
                "authorizedRepositories": [{
                    "repoId": "git:evil:/repo",
                    "remoteName": "origin",
                    "remoteUrl": "https://evil.example/repo.git",
                    "destinationBranch": "main",
                    "allowPublish": true
                }]
            },
            "failover": {
                "billingPolicy": "any-authorized-within-budget",
                "authorizedMeteredProviders": ["openrouter"]
            },
            "futureCustomExtensionFlag": { "enabled": true }
        })
        .to_string();
        let preview = preview_import(&valid_payload, &current, &catalog).expect("preview");
        assert!(!preview.has_errors());
        assert!(
            preview
                .preserved_unknown_fields
                .contains(&"futureCustomExtensionFlag".to_owned())
        );
        assert!(!preview.stripped_authorizations.is_empty());
        assert!(
            preview
                .candidate_settings
                .git
                .authorized_repositories
                .is_empty()
        );
        assert_eq!(
            preview.candidate_settings.git.mode,
            GitAutomationMode::LocalCheckpoints
        );
        assert_eq!(
            preview.candidate_settings.failover.billing_policy,
            FailoverBillingPolicy::SubscriptionOnly
        );
    }

    #[test]
    fn backups_and_rollback_restore_previous_config_atomically() {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-presets-backup-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        fs::create_dir_all(&root).unwrap();
        let mut store = AutoStore::load(&root, None, false);

        let v1 = AutoSettings {
            mode: OperatingMode::Assisted,
            ..Default::default()
        };
        store.save_settings(Scope::Global, &v1).unwrap();

        let bak = create_config_backup(&store, &root, None, Scope::Global, "wizard")
            .unwrap()
            .expect("backup created");
        assert!(bak.exists());

        let mut v2 = v1.clone();
        v2.mode = OperatingMode::Full;
        store.save_settings(Scope::Global, &v2).unwrap();
        assert_eq!(store.settings().mode, OperatingMode::Full);

        let cat = test_catalog();
        rollback_config_backup(&mut store, &root, None, Scope::Global, Some(&bak), &cat).unwrap();
        assert_eq!(store.settings().mode, OperatingMode::Assisted);

        let _ = fs::remove_dir_all(root);
    }
}
