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

    // Configure inexpensive independent summarizer if available.
    if let Some(sum) = pool.summarizers.first() {
        settings.summarizer.enabled = preset != TeamPresetId::SingleAgent;
        settings.summarizer.provider = sum.provider.clone();
        settings.summarizer.model = sum.model.clone();
        settings.summarizer.thinking = "off".to_owned();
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
        build_six_profiles_for_preset(preset, catalog, &pool, &mut notes);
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
    let has_muse = catalog.auth_overview("muse-code").active.is_some();
    let has_codex = catalog.auth_overview("codex-cli").active.is_some();
    let has_claude = catalog.auth_overview("claude-code").active.is_some();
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
    pool: &CapabilityPool,
    notes: &mut Vec<String>,
) -> (BTreeMap<String, EngineeringProfile>, bool) {
    // If TAIE/MaximumAssurance/Balanced and the multi-subscription host stack is available,
    // use the resolved multi-subscription layout cleanly as an editable starting point,
    // tailoring advisor/arbitrator policies to the selected preset!
    if matches!(
        preset,
        TeamPresetId::TieredAiEngineering | TeamPresetId::MaximumAssurance | TeamPresetId::Balanced
    ) && let Some(mut example) = resolve_example_multi_subscription_team(catalog, None)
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
            "Resolved 6-profile team across installed Muse Code, Codex CLI, and Claude Code subscriptions."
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
        if catalog.auth_overview(prov).active.is_none() {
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
            && catalog.model(prov, mid).is_some()
            && !agents::is_agent_provider(prov)
        {
            pool.summarizers
                .push(RoleTarget::new(prov, mid, "off", None));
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
        // Strip any embedded credentials from custom endpoints.
        if let Some(ep) = decision.endpoint.as_deref()
            && ep.contains('@')
        {
            decision.endpoint = None;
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
    let (bundle, stripped_authorizations) = PortableConfigBundle::parse_json(raw_json)?;
    let mut candidate = current.clone();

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
        git.authorized_repositories = current.git.authorized_repositories.clone();
        candidate.git = git;
    }
    if let Some(mut fo) = bundle.failover.clone() {
        // Preserve local metered authorizations without silently adding new ones.
        fo.authorized_metered_providers = current.failover.authorized_metered_providers.clone();
        candidate.failover = fo;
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
    let backup = create_config_backup(store, agent_dir, scope, "pre-import")?;
    store.save_settings_preserving_unknown(
        scope,
        &preview.candidate_settings,
        &preview.bundle.unknown_fields,
    )?;
    Ok(backup)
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
pub fn diff_settings(before: &AutoSettings, after: &AutoSettings) -> ConfigDiff {
    let b_val = serde_json::to_value(before).unwrap_or(Value::Object(Map::new()));
    let a_val = serde_json::to_value(after).unwrap_or(Value::Object(Map::new()));
    let mut b_flat = BTreeMap::new();
    let mut a_flat = BTreeMap::new();
    flatten_json("", &b_val, &mut b_flat);
    flatten_json("", &a_val, &mut a_flat);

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
                after: Some(av.clone()),
            }),
            (Some(bv), None) => entries.push(DiffEntry {
                path: key,
                kind: DiffKind::Removed,
                before: Some(bv.clone()),
                after: None,
            }),
            (Some(bv), Some(av)) if bv != av => entries.push(DiffEntry {
                path: key,
                kind: DiffKind::Changed,
                before: Some(bv.clone()),
                after: Some(av.clone()),
            }),
            _ => {}
        }
    }
    ConfigDiff { entries }
}

fn flatten_json(prefix: &str, value: &Value, out: &mut BTreeMap<String, String>) {
    match value {
        Value::Object(map) => {
            if map.is_empty() && !prefix.is_empty() {
                out.insert(prefix.to_owned(), "{}".to_owned());
            } else {
                for (k, v) in map {
                    let next = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    flatten_json(&next, v, out);
                }
            }
        }
        Value::Array(items) => {
            let rendered = serde_json::to_string(items).unwrap_or_else(|_| "[]".to_owned());
            out.insert(prefix.to_owned(), truncate_diff_value(&rendered));
        }
        other => {
            let rendered = match other {
                Value::String(s) => format!("{s:?}"),
                _ => other.to_string(),
            };
            out.insert(prefix.to_owned(), truncate_diff_value(&rendered));
        }
    }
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

/// Creates an atomic recoverable backup of the existing configuration file
/// before saving significant changes. Returns `Ok(None)` if no file existed yet.
pub fn create_config_backup(
    store: &AutoStore,
    agent_dir: &Path,
    scope: Scope,
    reason: &str,
) -> Result<Option<PathBuf>, String> {
    let source = match scope {
        Scope::Global => store.global_path().to_path_buf(),
        Scope::Project => match store.project_path() {
            Some(p) => p.to_path_buf(),
            None => return Ok(None),
        },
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
    let scope_tag = match scope {
        Scope::Global => "global",
        Scope::Project => "project",
    };
    let filename = format!("auto-{scope_tag}-{}-{seq}-{tag}.json", now_epoch_ms());
    let dest = dir.join(filename);
    config::atomic_write(&dest, &bytes, 0o600)
        .map_err(|e| format!("write config backup {}: {e}", dest.display()))?;
    prune_old_backups(&dir, scope_tag);
    Ok(Some(dest))
}

/// Lists available backups sorted newest-first.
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

/// Validates and atomically rolls back a configuration scope from a backup file.
pub fn rollback_config_backup(
    store: &mut AutoStore,
    agent_dir: &Path,
    scope: Scope,
    backup_path: Option<&Path>,
) -> Result<PathBuf, String> {
    let chosen = match backup_path {
        Some(p) => p.to_path_buf(),
        None => {
            let scope_prefix = match scope {
                Scope::Global => "auto-global-",
                Scope::Project => "auto-project-",
            };
            list_config_backups(agent_dir)
                .into_iter()
                .find(|b| b.filename.starts_with(scope_prefix))
                .map(|b| b.path)
                .ok_or_else(|| "no configuration backup available to roll back".to_owned())?
        }
    };

    let bytes = fs::read(&chosen).map_err(|e| format!("read backup {}: {e}", chosen.display()))?;
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("backup {} is not valid JSON: {e}", chosen.display()))?;
    let Some(obj) = val.as_object() else {
        return Err(format!(
            "backup {} root must be a JSON object",
            chosen.display()
        ));
    };
    // Validate backup parses cleanly as AutoSettings before mutating disk!
    let _ = serde_json::from_value::<AutoSettings>(Value::Object(obj.clone()))
        .map_err(|e| format!("backup {} failed schema validation: {e}", chosen.display()))?;

    let _ = create_config_backup(store, agent_dir, scope, "pre-rollback");
    store.replace_raw_layer(scope, obj.clone())?;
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
        }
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

        let bak = create_config_backup(&store, &root, Scope::Global, "wizard")
            .unwrap()
            .expect("backup created");
        assert!(bak.exists());

        let mut v2 = v1.clone();
        v2.mode = OperatingMode::Full;
        store.save_settings(Scope::Global, &v2).unwrap();
        assert_eq!(store.settings().mode, OperatingMode::Full);

        rollback_config_backup(&mut store, &root, Scope::Global, Some(&bak)).unwrap();
        assert_eq!(store.settings().mode, OperatingMode::Assisted);

        let _ = fs::remove_dir_all(root);
    }
}
