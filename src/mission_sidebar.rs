//! The Engineering Team sidebar for the 3.0 engine: the three roles, the
//! mission's phase and current assignment, verification jobs, Git
//! checkpoints and provider usage, all read from the mission record and the
//! live activity tracker. Nothing here consults a model.

use crate::{
    activity::{ActivityState, RoleId},
    advisor::{self, BillingKind},
    agent, agents, catalog,
    mission::{Mission, Phase, Role},
    provider_usage::{
        BudgetSnapshot, ConfiguredProviderTarget, ProviderUsageInput, RoleUsageCounter,
        build_provider_usage, short_model_display,
    },
    providers, runtime,
    state::{
        BackgroundCard, GitStatusCard, LifecycleCard, SidebarKind, SidebarLine, TeamRoleCard,
        TeamSidebarView,
    },
    team::RoleModel,
};

/// Builds the sidebar view and the one-line hint shown under it.
pub fn build(
    prepared: &runtime::PreparedSession,
    catalog: &catalog::Catalog,
    state: &agent::State,
    context_percent: Option<u8>,
    context_summary: &str,
    session_title: Option<&str>,
    plan_items: Vec<(bool, String)>,
) -> (TeamSidebarView, String) {
    let now_ms = crate::activity::now_ms();
    let team = prepared.mission.team();
    let mission = prepared.mission.snapshot();
    let activity = prepared.activity.snapshot();
    let active = mission.as_ref().is_some_and(|m| !m.phase.is_terminal());

    let mut roles = Vec::with_capacity(3);
    for role in Role::ALL {
        let configured = team.role(role);
        let current = prepared
            .mission
            .current_model(role)
            .unwrap_or_else(|| configured.primary.clone());
        let fallback_index = mission
            .as_ref()
            .and_then(|m| m.roles.fallback_index.get(&role).copied())
            .unwrap_or(0);
        roles.push(role_card(
            role,
            &current,
            fallback_index,
            configured.fallbacks.len(),
            mission.as_ref(),
            &activity,
            catalog,
            now_ms,
        ));
    }

    let lifecycle = lifecycle_card(mission.as_ref(), prepared, now_ms);
    let background = background_card(prepared, now_ms);
    let git_status = mission.as_ref().and_then(|m| git_card(m, &team));
    let provider_usage = build_provider_usage(&ProviderUsageInput {
        auto_mode_active: active,
        configured_targets: Role::ALL
            .iter()
            .filter_map(|role| {
                let model = prepared.mission.current_model(*role)?;
                model
                    .is_configured()
                    .then(|| configured_target(*role, &model, catalog))
            })
            .collect(),
        persisted_budgets: mission
            .as_ref()
            .map(|mission| budget_snapshot(mission, |role| prepared.mission.current_model(role)))
            .unwrap_or_default(),
        pending_task_deltas: Vec::new(),
        current_session_deltas: Vec::new(),
        configured_task_budget_usd: mission
            .as_ref()
            .and_then(|m| m.authorization.budget.max_spend_usd)
            .or(team.budget.max_spend_usd),
        now_ms,
    });

    let storage_note = if prepared.runtime.recording() {
        "recording".to_owned()
    } else if prepared.runtime.read_only() {
        "read-only session".to_owned()
    } else {
        "not recording".to_owned()
    };
    let mode_badge = match mission.as_ref() {
        Some(m) if m.paused_by_operator => "MISSION · PAUSED".to_owned(),
        Some(m) if !m.phase.is_terminal() => {
            format!("MISSION · {}", m.phase.title().to_ascii_uppercase())
        }
        Some(m) => format!("MISSION · {}", m.phase.title().to_ascii_uppercase()),
        None => "TEAM".to_owned(),
    };
    let hint = hint_for(mission.as_ref(), &team, state);
    let view = TeamSidebarView {
        enabled: true,
        mode_badge,
        session_title: session_title.unwrap_or("interactive session").to_owned(),
        storage_note,
        context_percent,
        context_summary: context_summary.to_owned(),
        roles,
        lifecycle,
        background,
        failover: None,
        git_status,
        pending_config: None,
        provider_usage,
        workspace_path: prepared.mission.workspace_root().display().to_string(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        plan_items,
    };
    (view, hint)
}

/// The mission's lines for the compact sidebar.
pub fn compact_lines(prepared: &runtime::PreparedSession) -> Vec<SidebarLine> {
    let Some(mission) = prepared.mission.snapshot() else {
        return Vec::new();
    };
    let mut lines = vec![
        SidebarLine::section("Mission"),
        SidebarLine::accent(mission.title.clone()),
    ];
    let mut phase = mission.phase.title().to_owned();
    if mission.paused_by_operator {
        phase.push_str(" · paused");
    }
    lines.push(SidebarLine {
        kind: if mission.is_active() {
            SidebarKind::Active
        } else {
            SidebarKind::Meta
        },
        value: phase,
    });
    if let Some(current) = mission.current() {
        lines.push(SidebarLine::meta(format!(
            "#{} {}{}",
            current.id,
            current.title,
            if current.is_temporary() {
                " (temporary)"
            } else {
                ""
            }
        )));
    }
    if let Some(roadmap) = mission.roadmap.as_ref() {
        lines.push(SidebarLine::meta(format!(
            "roadmap {}/{} phases",
            roadmap.completed_count(),
            roadmap.phases.len()
        )));
    }
    let m = &mission.metrics;
    lines.push(SidebarLine::meta(format!(
        "{} turns · {} reviews · {} decisions",
        m.coder_turns + mission.inherited_iterations,
        m.advisor_reviews,
        m.lead_decisions
    )));
    if m.human_requests > 0 || mission.human_request.is_some() {
        lines.push(SidebarLine::meta(format!(
            "{} human request(s){}",
            m.human_requests,
            if mission.human_request.is_some() {
                " · one open"
            } else {
                ""
            }
        )));
    }
    let spent = mission.accounting.total_metered_usd();
    if spent > 0.0 {
        lines.push(SidebarLine::meta(format!("${spent:.2} metered")));
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn role_card(
    role: Role,
    model: &RoleModel,
    fallback_index: usize,
    fallbacks: usize,
    mission: Option<&Mission>,
    activity: &crate::activity::ActivitySnapshot,
    catalog: &catalog::Catalog,
    now_ms: i64,
) -> TeamRoleCard {
    let role_id = role_id(role);
    let act = activity.role(role_id);
    let (billing, provider_name) = billing_for(catalog, model);
    let provider_subtitle = if model.is_configured() {
        format!("{provider_name} · {}", billing.label)
    } else {
        "not configured".to_owned()
    };
    let mut details = Vec::new();
    if model.is_configured() {
        details.push(("Model".to_owned(), model.reference()));
    }
    if !model.reasoning.is_empty() {
        details.push(("Reasoning".to_owned(), model.reasoning.clone()));
    }
    if fallback_index > 0 {
        details.push((
            "Fallback".to_owned(),
            format!("{fallback_index} of {fallbacks} in use"),
        ));
    } else if fallbacks > 0 {
        details.push(("Fallbacks".to_owned(), fallbacks.to_string()));
    }
    let usage = mission.and_then(|m| m.accounting.roles.get(&role));
    if let Some(usage) = usage {
        let mut calls = format!("{}", usage.calls);
        if usage.failed_calls > 0 {
            calls.push_str(&format!(" ({} failed)", usage.failed_calls));
        }
        details.push(("Calls".to_owned(), calls));
        if usage.input_tokens + usage.output_tokens > 0 {
            details.push((
                "Tokens".to_owned(),
                format!(
                    "{} in · {} out",
                    compact(usage.input_tokens),
                    compact(usage.output_tokens)
                ),
            ));
        }
        if usage.metered_cost_usd > 0.0 {
            details.push((
                "Spend".to_owned(),
                format!("${:.4}", usage.metered_cost_usd),
            ));
        }
    }
    if let Some(m) = mission {
        match role {
            Role::Coder => {
                if let Some(current) = m.current() {
                    details.push((
                        "Assignment".to_owned(),
                        format!(
                            "#{} {} · {} turns",
                            current.id, current.title, current.coder_turns
                        ),
                    ));
                }
                if !m.waiting_for_jobs.is_empty() {
                    details.push((
                        "Waiting".to_owned(),
                        format!("{} verification job(s)", m.waiting_for_jobs.len()),
                    ));
                }
            }
            Role::Advisor => {
                if let Some(review) = m.reviews.last() {
                    details.push((
                        "Last review".to_owned(),
                        format!(
                            "{} · {}",
                            review.verdict.as_str(),
                            purpose_label(review.purpose)
                        ),
                    ));
                }
                let open = m.open_blocking_count();
                if open > 0 {
                    details.push(("Blocking findings".to_owned(), open.to_string()));
                }
                details.push(("Audits".to_owned(), m.metrics.audits.to_string()));
            }
            Role::Lead => {
                if let Some(decision) = m.decisions.last() {
                    details.push((
                        "Last decision".to_owned(),
                        decision.verdict.as_str().to_owned(),
                    ));
                }
                details.push((
                    "Disputes".to_owned(),
                    format!(
                        "{} · {} settled",
                        m.metrics.disputes, m.metrics.disputes_resolved_autonomously
                    ),
                ));
            }
        }
    }
    let (status_line, active, waiting, warning, error, elapsed) = match act {
        Some(act) if act.state != ActivityState::Idle => (
            act.display_summary_at(now_ms),
            !act.state.is_waiting() && act.state != ActivityState::Failed,
            act.state.is_waiting(),
            act.retry_attempt.is_some(),
            act.state == ActivityState::Failed,
            act.elapsed_ms(now_ms)
                .map(crate::activity::format_elapsed_ms),
        ),
        _ if !model.is_configured() => {
            ("Not configured".to_owned(), false, false, true, false, None)
        }
        _ => (
            if mission.is_some_and(|m| m.is_active()) {
                "Standby".to_owned()
            } else {
                "Idle".to_owned()
            },
            false,
            false,
            false,
            false,
            None,
        ),
    };
    TeamRoleCard {
        role: role_id,
        role_label: role.title().to_owned(),
        reasoning_badge: model.reasoning.trim().to_ascii_uppercase(),
        model_short: if model.is_configured() {
            short_model_display(&model.model)
        } else {
            "—".to_owned()
        },
        provider_subtitle,
        elapsed,
        status_line,
        active,
        waiting,
        warning,
        error,
        details,
    }
}

fn lifecycle_card(
    mission: Option<&Mission>,
    prepared: &runtime::PreparedSession,
    now_ms: i64,
) -> LifecycleCard {
    let Some(m) = mission else {
        return LifecycleCard {
            phase_label: "No mission".to_owned(),
            profile_label: "/mission start".to_owned(),
            ..LifecycleCard::default()
        };
    };
    let mut details = Vec::new();
    details.push(("Objective".to_owned(), first_line(&m.objective)));
    details.push((
        "Scope".to_owned(),
        m.authorization.scope_policy.as_str().to_owned(),
    ));
    if let Some(roadmap) = m.roadmap.as_ref() {
        details.push((
            "Roadmap".to_owned(),
            format!(
                "{}/{} phases complete",
                roadmap.completed_count(),
                roadmap.phases.len()
            ),
        ));
        if let Some(next) = roadmap.next_pending() {
            details.push(("Next phase".to_owned(), next.title.clone()));
        }
    }
    if let Some(parent) = m.parent_assignment() {
        details.push((
            "Parent".to_owned(),
            format!(
                "#{} {} [{}]",
                parent.id,
                parent.title,
                parent.status.as_str()
            ),
        ));
    }
    if let Some(dispute) = m.open_dispute() {
        details.push(("Dispute".to_owned(), first_line(&dispute.advisor_position)));
    }
    if let Some(request) = m.human_request.as_ref() {
        details.push(("Needs you".to_owned(), first_line(&request.summary)));
    }
    if let Some(note) = m.recovery_note.as_deref() {
        details.push(("Recovering".to_owned(), first_line(note)));
    }
    let metrics = &m.metrics;
    details.push((
        "Progress".to_owned(),
        format!(
            "{} assignments · {} checkpoints · {} rotations",
            metrics.assignments_completed, metrics.checkpoints, metrics.session_rotations
        ),
    ));
    details.push((
        "Reviews".to_owned(),
        format!(
            "{} reviews · {} objections · {} disputes ({} settled by the Lead)",
            metrics.advisor_reviews,
            metrics.advisor_objections,
            metrics.disputes,
            metrics.disputes_resolved_autonomously
        ),
    ));
    details.push((
        "Verification".to_owned(),
        format!(
            "{} runs · {} failures",
            metrics.verification_runs, metrics.verification_failures
        ),
    ));
    if let Some(blocker) = m
        .current()
        .and_then(|a| m.last_verification(a.id))
        .filter(|v| v.finished_at_ms.is_some())
        .and_then(|v| m.blockers_of(v).first().map(|b| b.describe()))
    {
        details.push(("Held up by".to_owned(), first_line(&blocker)));
    }
    if metrics.human_requests > 0 {
        details.push((
            "Human".to_owned(),
            format!(
                "{} requests · {} decisions",
                metrics.human_requests, metrics.human_decisions
            ),
        ));
    }
    let spent = m.accounting.total_metered_usd();
    let budget = m
        .authorization
        .budget
        .max_spend_usd
        .map(|b| format!(" of ${b:.2}"))
        .unwrap_or_default();
    details.push((
        "Spend".to_owned(),
        format!("${spent:.2}{budget} · {} calls", m.accounting.total_calls()),
    ));
    let started = now_ms.saturating_sub(m.created_at_ms).max(0) as u64;
    details.push((
        "Running for".to_owned(),
        crate::activity::format_elapsed_ms(started),
    ));
    let jobs_running = prepared
        .background
        .list()
        .iter()
        .filter(|j| j.status.is_active())
        .count();
    let profile_label = m
        .current()
        .map(|a| format!("#{} {}", a.id, a.title))
        .unwrap_or_else(|| m.title.clone());
    LifecycleCard {
        phase_label: if m.paused_by_operator {
            format!("{} · paused", m.phase.title())
        } else {
            m.phase.title().to_owned()
        },
        profile_label,
        findings_open: m
            .findings
            .iter()
            .filter(|f| f.status == crate::mission::FindingStatus::Open)
            .count(),
        blocking_open: m.open_blocking_count(),
        jobs_running,
        paused: m.paused_by_operator || m.phase == Phase::AwaitingHuman,
        active: m.is_active() && !m.paused_by_operator,
        details,
    }
}

fn background_card(prepared: &runtime::PreparedSession, now_ms: i64) -> Option<BackgroundCard> {
    let jobs = prepared.background.list();
    if jobs.is_empty() {
        return None;
    }
    let running: Vec<_> = jobs.iter().filter(|j| j.status.is_active()).collect();
    let completed = jobs.len() - running.len();
    let latest = running.first().copied().or_else(|| jobs.last())?;
    let mut details = Vec::new();
    for job in jobs.iter().rev().take(4) {
        details.push((
            job.display_label(),
            format!(
                "{}{}",
                job.status.as_str(),
                job.exit_code
                    .map(|c| format!(" · exit {c}"))
                    .unwrap_or_default()
            ),
        ));
    }
    Some(BackgroundCard {
        running_count: running.len(),
        completed_count: completed,
        elapsed: running
            .first()
            .map(|j| crate::activity::format_elapsed_ms(j.elapsed_ms(now_ms))),
        headline: if running.is_empty() {
            "Verification".to_owned()
        } else {
            format!("{} running", running.len())
        },
        status_line: format!("{} [{}]", latest.display_label(), latest.status.as_str()),
        active: !running.is_empty(),
        warning: jobs
            .iter()
            .any(|j| matches!(j.status, crate::background::BackgroundJobStatus::Failed)),
        details,
    })
}

fn git_card(mission: &Mission, team: &crate::team::TeamSettings) -> Option<GitStatusCard> {
    let mode = mission.authorization.git_mode;
    if mode == crate::mission::GitMode::Manual && mission.checkpoints.is_empty() {
        return None;
    }
    let last = mission.checkpoints.last();
    let mut details = vec![("Mode".to_owned(), mode.as_str().to_owned())];
    details.push((
        "Checkpoints".to_owned(),
        mission.checkpoints.len().to_string(),
    ));
    if let Some(last) = last {
        details.push((
            "Last".to_owned(),
            format!("{} {}", last.short_sha, first_line(&last.message)),
        ));
    }
    let authorized = team
        .git
        .authorized_repositories
        .iter()
        .map(|r| format!("{}/{}", r.remote_name, r.destination_branch))
        .collect::<Vec<_>>();
    if !authorized.is_empty() {
        details.push(("Publish to".to_owned(), authorized.join(", ")));
    }
    let needs_publish = mode == crate::mission::GitMode::VerifiedPublish;
    Some(GitStatusCard {
        mode_label: mode.as_str().to_owned(),
        summary_line: match last {
            Some(last) => format!(
                "{} checkpoint(s) · last {}",
                mission.checkpoints.len(),
                last.short_sha
            ),
            None => "no checkpoint yet".to_owned(),
        },
        last_checkpoint: last.map(|l| l.short_sha.clone()),
        last_publication: mission
            .checkpoints
            .iter()
            .rev()
            .find(|c| c.published)
            .map(|c| c.short_sha.clone()),
        pending_publication: needs_publish
            .then(|| {
                mission
                    .checkpoints
                    .iter()
                    .rev()
                    .find(|c| !c.published)
                    .map(|c| c.short_sha.clone())
            })
            .flatten(),
        failure_note: None,
        warning: needs_publish && authorized.is_empty(),
        error: false,
        details,
    })
}

fn hint_for(
    mission: Option<&Mission>,
    team: &crate::team::TeamSettings,
    state: &agent::State,
) -> String {
    if !team.is_complete() {
        return "Configure the three roles with /setup before starting a mission.".to_owned();
    }
    match mission {
        None => "No mission. /mission start <objective> puts the team to work.".to_owned(),
        Some(m) if m.paused_by_operator => {
            "Mission paused. /mission resume continues it.".to_owned()
        }
        Some(m) if m.phase == Phase::AwaitingHuman => match m.human_request.as_ref() {
            Some(request) => format!(
                "The team needs your decision: /mission decide {} <option>.",
                request.id
            ),
            None => "The team needs your decision: /mission status shows it.".to_owned(),
        },
        Some(m) if m.phase.is_terminal() => format!(
            "Mission {}. /mission archive clears it; /mission start begins another.",
            m.phase.title().to_ascii_lowercase()
        ),
        Some(_) if state.is_streaming => {
            "The Coder is working. /mission status shows the record.".to_owned()
        }
        Some(_) => "Mission running. /mission pause takes over; /mission status shows the record."
            .to_owned(),
    }
}

fn configured_target(
    role: Role,
    model: &RoleModel,
    catalog: &catalog::Catalog,
) -> ConfiguredProviderTarget {
    let (billing, _) = billing_for(catalog, model);
    let allowance = allowance_for(catalog, &model.provider, &model.model);
    ConfiguredProviderTarget {
        role_label: role.title().to_owned(),
        provider_id: model.provider.clone(),
        model_id: model.model.clone(),
        model_short: short_model_display(&model.model),
        billing_kind: billing.kind,
        billing_detail: Some(billing.label.clone()),
        auth_scope: allowance
            .as_ref()
            .map(|a| a.auth_scope.clone())
            .unwrap_or_default(),
        allowance,
        openrouter_balance: None,
        is_active_role: true,
    }
}

/// What each role has used, and with which model: what was spent before a
/// role moved to a fallback counts for the model it has now.
fn budget_snapshot(
    mission: &Mission,
    current_model: impl Fn(Role) -> Option<RoleModel>,
) -> BudgetSnapshot {
    let counter = |role: Role| -> RoleUsageCounter {
        mission
            .accounting
            .roles
            .get(&role)
            .map(|u| RoleUsageCounter {
                calls: u.calls.min(u32::MAX as u64) as u32,
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                metered_cost_usd: u.metered_cost_usd,
                is_subscription_or_agent: u.subscription,
            })
            .unwrap_or_default()
    };
    let mut snapshot = BudgetSnapshot {
        executor: counter(Role::Coder),
        advisor: counter(Role::Advisor),
        arbitrator: counter(Role::Lead),
        ..BudgetSnapshot::default()
    };
    for role in Role::ALL {
        if let Some(usage) = mission.accounting.roles.get(&role)
            && let Some(model) = current_model(role)
        {
            snapshot.record_model_usage(
                &model.provider,
                &model.model,
                role.title(),
                usage.calls.min(u32::MAX as u64) as u32,
                usage.input_tokens,
                usage.output_tokens,
                usage.metered_cost_usd,
                0,
            );
        }
    }
    snapshot
}

/// How a role's model is paid for, and its provider's display name.
fn billing_for(catalog: &catalog::Catalog, model: &RoleModel) -> (advisor::Billing, String) {
    let provider_name = catalog
        .provider(&model.provider)
        .map(|p| p.name)
        .unwrap_or_else(|| model.provider.clone());
    if agents::is_agent_provider(&model.provider) {
        return (
            advisor::Billing {
                kind: BillingKind::AgentSignIn,
                label: "coding agent sign-in".to_owned(),
            },
            provider_name,
        );
    }
    let reference = model.reference();
    let billing = catalog
        .resolve_model(&reference)
        .ok()
        .map(|resolved| {
            let env_names: Vec<String> = resolved.auth().environment().keys().cloned().collect();
            advisor::billing(&model.provider, resolved.auth().mechanism(), &env_names)
        })
        .unwrap_or(advisor::Billing {
            kind: BillingKind::ApiUsage,
            label: "metered API".to_owned(),
        });
    (billing, provider_name)
}

fn allowance_for(
    catalog: &catalog::Catalog,
    provider: &str,
    model_id: &str,
) -> Option<agents::AllowanceSnapshot> {
    if provider.is_empty() || model_id.is_empty() {
        return None;
    }
    if let Some(bridge) = agents::bridge()
        && bridge.handles_provider(provider)
    {
        return Some(bridge.allowance(provider));
    }
    let resolved = catalog
        .resolve_model(&format!("{provider}/{model_id}"))
        .ok()?;
    let scope = providers::auth_scope_for_resolved(&resolved);
    providers::rate_limits(provider, &scope)
}

fn purpose_label(purpose: crate::mission::ReviewPurpose) -> &'static str {
    use crate::mission::ReviewPurpose::*;
    match purpose {
        Completion => "completion review",
        Revision => "revision review",
        DecisionVerification => "decision verification",
        Audit => "audit",
        Consultation => "consultation",
        Diagnostic => "diagnostic review",
    }
}

fn role_id(role: Role) -> RoleId {
    match role {
        Role::Coder => RoleId::Executor,
        Role::Advisor => RoleId::Advisor,
        Role::Lead => RoleId::Arbitrator,
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_owned()
}

fn compact(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}
