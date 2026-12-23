//! Non-destructive migration from GoshCoder 2.3.x and 2.4.x.
//!
//! The old engine kept a six-profile `auto.json`, a separate `advisor.json`
//! with its own limits, and a per-workspace `auto/state-<key>.json` with
//! everything else. The migration reads those (and the workspace's `.ralph`
//! loops), shows a preview, and on `apply` writes `team.json` and a 3.0
//! mission record. The originals are left where they are; the complete legacy
//! state goes into the mission journal so nothing is lost; fields with no 3.0
//! meaning are archived on the new records.
//!
//! Mapping: the active profile's executor becomes the Coder, its advisor the
//! Advisor, its arbitrator the Engineering Lead. Conflicting profile
//! definitions are reported, never silently resolved toward a more expensive
//! provider, and no billing method is authorized that was not already
//! configured.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::{
    catalog::AuthMechanism,
    mission::{
        Accounting, Assignment, AssignmentKind, AssignmentOrigin, AssignmentStatus, Finding,
        FindingSeverity, FindingStatus, GitMode, Metrics, Mission, Roadmap, RoadmapDocument,
        RoadmapPhase, RoadmapPhaseStatus, Role, RoleLimits, RoleUsage, ScopePolicy, SessionRecord,
        TemporaryKind, clip, fingerprint,
    },
    mission_store::MissionStore,
    team::{self, RoleConfig, RoleModel, TeamSettings},
};

/// Where the legacy files were found.
#[derive(Clone, Debug, Default)]
pub struct LegacySources {
    pub auto_json: Option<PathBuf>,
    pub advisor_json: Option<PathBuf>,
    pub state_json: Option<PathBuf>,
    pub ralph_dir: Option<PathBuf>,
}

impl LegacySources {
    pub fn any(&self) -> bool {
        self.auto_json.is_some() || self.advisor_json.is_some() || self.state_json.is_some()
    }
}

/// What `apply` would write.
#[derive(Clone, Debug)]
pub struct MigrationPreview {
    pub team: TeamSettings,
    pub team_issues: Vec<team::Issue>,
    pub mission: Option<Mission>,
    /// The complete legacy state, journaled on apply.
    pub legacy_state: Option<Value>,
    pub notes: Vec<String>,
    pub conflicts: Vec<String>,
    pub sources: LegacySources,
    pub existing_team: bool,
    pub existing_mission: bool,
}

/// Finds the legacy files for a workspace.
pub fn locate(agent_dir: &Path, workspace: &Path, state_override: Option<&Path>) -> LegacySources {
    let existing = |path: PathBuf| path.is_file().then_some(path);
    let state_json = match state_override {
        Some(path) => existing(path.to_path_buf()),
        None => existing(legacy_state_path(agent_dir, workspace)),
    };
    LegacySources {
        auto_json: existing(agent_dir.join("auto.json")),
        advisor_json: existing(agent_dir.join("advisor.json")),
        state_json,
        ralph_dir: workspace
            .join(".ralph")
            .is_dir()
            .then(|| workspace.join(".ralph")),
    }
}

/// The 2.x workspace state path: `auto/state-<sha256(canonical path)[..16]>.json`.
fn legacy_state_path(agent_dir: &Path, workspace: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let canonical = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let digest = canonical
        .to_str()
        .map(|s| Sha256::digest(s.as_bytes()))
        .unwrap_or_else(|| Sha256::digest(canonical.to_string_lossy().as_bytes()));
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    agent_dir.join("auto").join(format!("state-{hex}.json"))
}

fn read_json(path: &Path) -> Result<Value, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{} is not valid JSON: {e}", path.display()))
}

fn str_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn role_model(target: &Value) -> Option<RoleModel> {
    let provider = str_of(target, "provider");
    let model = str_of(target, "model");
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let auth = target
        .get("auth")
        .and_then(Value::as_str)
        .and_then(AuthMechanism::parse);
    let metered_allowed = !crate::agents::is_agent_provider(&provider)
        && matches!(
            auth,
            Some(AuthMechanism::StoredKey | AuthMechanism::Environment | AuthMechanism::Override)
        );
    Some(RoleModel {
        provider,
        model,
        reasoning: str_of(target, "thinking"),
        auth,
        metered_allowed,
        rotate_at_context_percent: None,
        timeout_seconds: None,
        limits: RoleLimits::default(),
    })
}

/// Builds the preview without writing anything.
pub fn preview(
    agent_dir: &Path,
    workspace: &Path,
    sources: &LegacySources,
    now_ms: i64,
) -> Result<MigrationPreview, String> {
    let mut notes = Vec::new();
    let mut conflicts = Vec::new();
    let auto = sources.auto_json.as_deref().map(read_json).transpose()?;
    let advisor = sources.advisor_json.as_deref().map(read_json).transpose()?;
    let state = sources.state_json.as_deref().map(read_json).transpose()?;

    let mut team = TeamSettings::default();
    let mut legacy_config = serde_json::Map::new();

    // --- Roles from the active profile, then advisor.json ---------------
    if let Some(auto) = &auto {
        legacy_config.insert("auto.json".into(), auto.clone());
        let profiles = auto.get("profiles").and_then(Value::as_object);
        let default_profile = str_of(auto, "defaultProfile");
        let chosen_name = profiles.and_then(|p| {
            if !default_profile.is_empty() && p.contains_key(&default_profile) {
                Some(default_profile.clone())
            } else if p.contains_key("sustained") {
                Some("sustained".to_owned())
            } else {
                p.iter()
                    .find(|(_, v)| v.get("ralphEnabled").and_then(Value::as_bool) == Some(true))
                    .or_else(|| p.iter().next())
                    .map(|(k, _)| k.clone())
            }
        });
        if let (Some(profiles), Some(name)) = (profiles, chosen_name.as_deref()) {
            let profile = &profiles[name];
            notes.push(format!(
                "Roles taken from profile `{name}` (of {} profiles).",
                profiles.len()
            ));
            if let Some(coder) = profile.get("executor").and_then(role_model) {
                team.coder.primary = coder;
            }
            if let Some(adv) = profile.get("advisor").and_then(role_model) {
                team.advisor.primary = adv;
            }
            if let Some(fb) = profile.get("advisorFallback").and_then(role_model) {
                team.advisor.fallbacks.push(fb);
            }
            if let Some(lead) = profile.get("arbitrator").and_then(role_model) {
                team.lead.primary = lead;
            }
            for (other_name, other) in profiles {
                if other_name == name {
                    continue;
                }
                for (field, mine) in [
                    ("executor", &team.coder.primary),
                    ("advisor", &team.advisor.primary),
                    ("arbitrator", &team.lead.primary),
                ] {
                    if let Some(theirs) = other.get(field).and_then(role_model)
                        && mine.is_configured()
                        && !theirs.same_model_as(mine)
                    {
                        conflicts.push(format!(
                            "profile `{other_name}` used {} for its {field} ({}); 3.0 has one {}: {} from `{name}`. Add it as a fallback in `goshcoder setup` (step 8) if you want it.",
                            theirs.reference(),
                            match field {
                                "executor" => "Coder",
                                "advisor" => "Advisor",
                                _ => "Engineering Lead",
                            },
                            match field {
                                "executor" => "Coder",
                                "advisor" => "Advisor",
                                _ => "Engineering Lead",
                            },
                            mine.reference()
                        ));
                    }
                }
            }
        }
        // Budgets: one place now.
        if let Some(budgets) = auto.get("budgets") {
            if let Some(max) = budgets
                .pointer("/totalTask/maxSpendUsd")
                .and_then(Value::as_f64)
            {
                team.budget.max_spend_usd = Some(max);
            }
            for (legacy, role) in [
                ("executor", Role::Coder),
                ("advisor", Role::Advisor),
                ("arbitrator", Role::Lead),
            ] {
                if let Some(calls) = budgets
                    .pointer(&format!("/{legacy}/maxCalls"))
                    .and_then(Value::as_u64)
                {
                    team.role_mut(role).primary.limits.max_calls = Some(calls);
                }
            }
            for removed in ["decisionEngine", "summarizer", "specialist", "audits"] {
                if budgets.get(removed).is_some() {
                    notes.push(format!(
                        "Budget for removed role `{removed}` archived (no 3.0 role)."
                    ));
                }
            }
        }
        if let Some(git) = auto.get("git") {
            if let Some(mode) = git
                .get("mode")
                .and_then(Value::as_str)
                .and_then(GitMode::parse)
            {
                team.git.mode = mode;
            }
            if let Some(repos) = git.get("authorizedRepositories")
                && let Ok(list) = serde_json::from_value::<
                    Vec<crate::git_auto::AuthorizedGitRepository>,
                >(repos.clone())
            {
                team.git.authorized_repositories = list;
            }
        }
        if let Some(audit) = auto.get("audit") {
            if let Some(every) = audit.get("everyNRalphIterations").and_then(Value::as_u64) {
                team.review.audit_every_assignments = every as u32;
            }
            if let Some(minutes) = audit.get("everyNMinutes").and_then(Value::as_u64) {
                team.review.audit_every_hours = (minutes / 60) as u32;
            }
        }
        if let Some(scope) = auto.get("missionScope") {
            if let Some(policy) = scope
                .get("policy")
                .and_then(Value::as_str)
                .and_then(ScopePolicy::parse)
            {
                team.authorization.scope_policy = policy;
            }
            if let Some(paths) = scope.get("defaultRoadmapPaths").and_then(Value::as_array) {
                let paths: Vec<String> = paths
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if !paths.is_empty() {
                    team.authorization.roadmap_paths = paths;
                }
            }
            if let Some(exclusions) = scope.get("defaultExclusions").and_then(Value::as_array) {
                team.authorization.exclusions = exclusions
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
        }
        for removed in [
            "decision",
            "summarizer",
            "rubric",
            "escalation",
            "rotation",
            "failover",
            "presets",
        ] {
            if auto.get(removed).is_some() {
                notes.push(format!(
                    "`{removed}` configuration has no 3.0 equivalent and is archived."
                ));
            }
        }
    }
    if let Some(advisor) = &advisor {
        legacy_config.insert("advisor.json".into(), advisor.clone());
        if !team.advisor.primary.is_configured()
            && let Some(adv) = role_model(advisor)
        {
            team.advisor.primary = adv;
            notes.push("Advisor taken from advisor.json.".to_owned());
        } else if let Some(adv) = role_model(advisor)
            && !adv.same_model_as(&team.advisor.primary)
        {
            conflicts.push(format!(
                "advisor.json names {} as the advisor; the active profile named {}. The profile wins; add the other as a fallback if wanted.",
                adv.reference(),
                team.advisor.primary.reference()
            ));
        }
        if let Some(fb) = advisor.get("fallback").and_then(role_model)
            && !team.advisor.fallbacks.iter().any(|f| f.same_model_as(&fb))
            && !fb.same_model_as(&team.advisor.primary)
        {
            team.advisor.fallbacks.push(fb);
        }
        if let Some(arb) = advisor.get("arbitrator") {
            if let Some(lead) = role_model(arb) {
                if !team.lead.primary.is_configured() {
                    team.lead.primary = lead;
                    notes.push(
                        "Engineering Lead taken from the advisor.json arbitrator.".to_owned(),
                    );
                } else if !lead.same_model_as(&team.lead.primary) {
                    conflicts.push(format!(
                        "advisor.json names {} as the arbitrator; the active profile named {}. The profile wins; add the other as a fallback if wanted.",
                        lead.reference(),
                        team.lead.primary.reference()
                    ));
                }
            }
            if let Some(max) = arb.get("maxPerTask").and_then(Value::as_u64) {
                let current = team.lead.primary.limits.max_calls;
                if current.is_some_and(|c| c != max) {
                    conflicts.push(format!(
                        "Engineering Lead call limit: advisor.json says {max}, auto.json says {}; the larger is kept.",
                        current.unwrap_or_default()
                    ));
                }
                team.lead.primary.limits.max_calls = Some(current.map_or(max, |c| c.max(max)));
            }
        }
        if let Some(max) = advisor.get("maxPerTask").and_then(Value::as_u64) {
            let current = team.advisor.primary.limits.max_calls;
            if current.is_some_and(|c| c != max) {
                conflicts.push(format!(
                    "Advisor call limit: advisor.json says {max}, auto.json says {}; the larger is kept so reviews are never refused mid-mission.",
                    current.unwrap_or_default()
                ));
            }
            team.advisor.primary.limits.max_calls = Some(current.map_or(max, |c| c.max(max)));
        }
    }
    if team.verification.commands.is_empty() {
        notes.push("No managed verification command is configured; the Coder's own foreground runs are the evidence until you set `verification.commands` in team.json.".to_owned());
    }
    team.archived_legacy = (!legacy_config.is_empty()).then_some(Value::Object(legacy_config));
    let team = team.sanitized();
    let team_issues = team::validate(&team, None);

    // --- The mission ------------------------------------------------------
    let mission = match &state {
        Some(state) => build_mission(state, &team, workspace, sources, now_ms, &mut notes)?,
        None => None,
    };

    let existing_team = team::global_path(agent_dir).is_file();
    let existing_mission = MissionStore::new(agent_dir, workspace).exists();
    Ok(MigrationPreview {
        team,
        team_issues,
        mission,
        legacy_state: state,
        notes,
        conflicts,
        sources: sources.clone(),
        existing_team,
        existing_mission,
    })
}

fn build_mission(
    state: &Value,
    team: &TeamSettings,
    workspace: &Path,
    sources: &LegacySources,
    now_ms: i64,
    notes: &mut Vec<String>,
) -> Result<Option<Mission>, String> {
    let phase = str_of(state, "phase");
    if matches!(phase.as_str(), "completed" | "cancelled") {
        notes.push(format!(
            "Legacy mission is {phase}; no active mission is migrated."
        ));
        return Ok(None);
    }
    // The chosen Ralph loop: the human's own mission loop over an
    // engine-created replacement, the furthest along first.
    let ralph = sources.ralph_dir.as_deref().and_then(choose_ralph_loop);
    let mut objective = str_of(state, "originalObjective");
    if let Some((name, section)) = sources
        .ralph_dir
        .as_deref()
        .and_then(longest_task_file_objective)
        && section.len() > objective.len()
    {
        notes.push(format!(
            "Objective taken from `.ralph/{name}` ({} chars) because the legacy state truncated it to {} chars.",
            section.len(),
            objective.len()
        ));
        objective = section;
    }
    if objective.trim().is_empty() {
        objective = str_of(state, "parentMissionSummary");
    }
    if objective.trim().is_empty() {
        notes.push("Legacy state has no objective; no mission is migrated.".to_owned());
        return Ok(None);
    }
    let mut mission = Mission::new(workspace.to_string_lossy(), objective, now_ms);
    mission.authorization.scope_policy = team.authorization.scope_policy;
    mission.authorization.git_mode = team.git.mode;
    mission.authorization.git_publication_repo_ids = team
        .git
        .authorized_repositories
        .iter()
        .map(|r| r.repo_id.clone())
        .collect();
    mission.authorization.budget = team.budget.clone();
    mission.authorization.revision = 1;

    if let Some(scope) = state.get("missionScope") {
        if let Some(policy) = scope
            .get("policy")
            .and_then(Value::as_str)
            .and_then(ScopePolicy::parse)
        {
            mission.authorization.scope_policy = policy;
        }
        mission.authorization.exclusions = scope
            .get("explicitExclusions")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        mission.authorization.workspace_boundaries = scope
            .get("workspaceBoundaries")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|b| relative_boundary(workspace, b))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(max) = scope.get("maxExpenditureUsd").and_then(Value::as_f64) {
            mission.authorization.budget.max_spend_usd = Some(
                mission
                    .authorization
                    .budget
                    .max_spend_usd
                    .map_or(max, |m| m.min(max)),
            );
        }
        for (key, map) in [
            (
                "approvedOneOffActions",
                &mut mission.authorization.approved_actions,
            ),
            (
                "rejectedExpansions",
                &mut mission.authorization.rejected_expansions,
            ),
        ] {
            if let Some(obj) = scope.get(key).and_then(Value::as_object) {
                for (k, v) in obj {
                    map.insert(k.clone(), v.as_str().unwrap_or("").to_owned());
                }
            }
        }
        if let Some(rev) = scope.get("authorizationRevision").and_then(Value::as_u64) {
            mission.authorization.revision = rev as u32 + 1;
        }
        // Roadmap.
        let mut roadmap = Roadmap::default();
        if let Some(docs) = scope.get("roadmapDocuments").and_then(Value::as_array) {
            for doc in docs {
                let path = str_of(doc, "path");
                if path.is_empty() {
                    continue;
                }
                roadmap.documents.push(RoadmapDocument {
                    path: path.clone(),
                    sha256: str_of(doc, "authorizedSha256"),
                    authorized_at_ms: doc
                        .get("authorizedAtMs")
                        .and_then(Value::as_i64)
                        .unwrap_or(now_ms),
                    ..RoadmapDocument::default()
                });
            }
        }
        if let Some(phases) = scope.get("approvedPhases").and_then(Value::as_array) {
            for phase in phases {
                let id = str_of(phase, "phaseId");
                if id.is_empty() {
                    continue;
                }
                roadmap.phases.push(RoadmapPhase {
                    id,
                    title: str_of(phase, "title"),
                    objectives: phase
                        .get("objectives")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default(),
                    status: match str_of(phase, "status").as_str() {
                        "completed" => RoadmapPhaseStatus::Completed,
                        "in-progress" => RoadmapPhaseStatus::InProgress,
                        "deferred" => RoadmapPhaseStatus::Deferred,
                        _ => RoadmapPhaseStatus::Pending,
                    },
                    completed_by_assignment: None,
                });
            }
        }
        if roadmap.phases.is_empty() && !roadmap.documents.is_empty() {
            // Phases were never pinned; read them from the documents.
            for doc in &roadmap.documents {
                if let Ok(content) = fs::read_to_string(workspace.join(&doc.path)) {
                    let parsed = crate::roadmap::parse_roadmap_markdown(&content, Some(&doc.path));
                    for phase in parsed.phases {
                        roadmap.phases.push(RoadmapPhase {
                            id: phase.phase_id,
                            title: phase.title,
                            objectives: phase.objectives,
                            status: match phase.status {
                                crate::roadmap::RoadmapPhaseStatus::Completed => {
                                    RoadmapPhaseStatus::Completed
                                }
                                crate::roadmap::RoadmapPhaseStatus::InProgress => {
                                    RoadmapPhaseStatus::InProgress
                                }
                                crate::roadmap::RoadmapPhaseStatus::Deferred => {
                                    RoadmapPhaseStatus::Deferred
                                }
                                crate::roadmap::RoadmapPhaseStatus::AuthorizedPending => {
                                    RoadmapPhaseStatus::Pending
                                }
                            },
                            completed_by_assignment: None,
                        });
                    }
                }
            }
        }
        if !roadmap.phases.is_empty() {
            mission.roadmap = Some(roadmap);
        }
    }

    // Findings: unresolved ones carry over; blocking high-severity ones
    // become the first assignment.
    let mut blocking = Vec::new();
    let mut carried = 0usize;
    if let Some(findings) = state.get("auditFindings").and_then(Value::as_array) {
        for finding in findings {
            if finding
                .get("resolved")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let severity_text = str_of(finding, "severity").to_ascii_lowercase();
            let legacy_blocking = finding
                .get("blocking")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let severity =
                if legacy_blocking && matches!(severity_text.as_str(), "critical" | "high") {
                    FindingSeverity::Blocking
                } else if severity_text == "info" {
                    FindingSeverity::Optional
                } else {
                    FindingSeverity::NonBlocking
                };
            let mut text = format!(
                "{} [{}]: {}",
                str_of(finding, "findingId"),
                severity_text,
                str_of(finding, "summary")
            );
            let corrective = str_of(finding, "requiredCorrectiveWork");
            if !corrective.is_empty() {
                text.push_str(&format!(" Required corrective work: {corrective}"));
            }
            if let Some(reqs) = finding
                .get("verificationRequirements")
                .and_then(Value::as_array)
                && !reqs.is_empty()
            {
                text.push_str(&format!(
                    " Verification: {}",
                    reqs.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ")
                ));
            }
            let id = mission.allocate_id();
            let record = Finding {
                id,
                severity,
                text: clip(&text, 4_000),
                fingerprint: fingerprint(&text),
                review_id: 0,
                assignment_id: None,
                status: FindingStatus::Open,
                created_at_ms: now_ms,
            };
            if severity == FindingSeverity::Blocking {
                blocking.push(record.clone());
            }
            mission.findings.push(record);
            carried += 1;
        }
    }
    if !blocking.is_empty() {
        let id = mission.allocate_id();
        let instructions = format!(
            "Resolve the blocking findings carried over from the 2.x independent audits. Each one, as recorded:\n{}\n\nVerify first whether a finding is already fixed in the current tree; if it is, say so with evidence and move on. The Advisor verifies the outcome.",
            blocking
                .iter()
                .map(|f| format!("- [blocking] {}", f.text))
                .collect::<Vec<_>>()
                .join("\n")
        );
        mission.assignments.push(Assignment {
            id,
            kind: Some(AssignmentKind::Temporary {
                temporary: TemporaryKind::AuditFindings,
            }),
            origin: Some(AssignmentOrigin::Operator),
            title: format!(
                "Resolve {} blocking audit findings carried over from 2.x",
                blocking.len()
            ),
            instructions,
            status: AssignmentStatus::Pending,
            created_at_ms: now_ms,
            open_blocking: blocking
                .iter()
                .cloned()
                .map(|mut f| {
                    f.assignment_id = Some(id);
                    f
                })
                .collect(),
            ..Assignment::default()
        });
        for finding in &mut mission.findings {
            if blocking.iter().any(|b| b.id == finding.id) {
                finding.assignment_id = Some(id);
            }
        }
        mission.current_assignment = Some(id);
        notes.push(format!(
            "{} unresolved findings carried over; {} blocking ones become the first assignment.",
            carried,
            blocking.len()
        ));
    } else if carried > 0 {
        notes.push(format!(
            "{carried} unresolved non-blocking findings carried over."
        ));
    }

    // Accounting.
    let mut accounting = Accounting::default();
    let mut legacy_spend = 0.0;
    let mut legacy_calls = 0u64;
    if let Some(budgets) = state.get("budgets").and_then(Value::as_object) {
        for (legacy, value) in budgets {
            let usage = RoleUsage {
                calls: value.get("calls").and_then(Value::as_u64).unwrap_or(0),
                failed_calls: 0,
                input_tokens: value
                    .get("inputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                output_tokens: value
                    .get("outputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                metered_cost_usd: value
                    .get("meteredCostUsd")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                subscription: value
                    .get("isSubscriptionOrAgent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            match legacy.as_str() {
                "executor" => {
                    accounting.roles.insert(Role::Coder, usage);
                }
                "advisor" => {
                    accounting.roles.insert(Role::Advisor, usage);
                }
                "arbitrator" => {
                    accounting.roles.insert(Role::Lead, usage);
                }
                "byModel" => {}
                _ => {
                    legacy_spend += usage.metered_cost_usd;
                    legacy_calls += usage.calls;
                }
            }
        }
    }
    if legacy_calls > 0 || legacy_spend > 0.0 {
        notes.push(format!(
            "Removed roles (decision engine, summarizer, specialist, audits) spent {legacy_calls} calls and ${legacy_spend:.4}; recorded in the archive, not charged to a 3.0 role."
        ));
    }
    mission.accounting = accounting;

    // Progress, sessions, jobs, Git.
    if let Some((name, iteration, task_file)) = &ralph {
        mission.inherited_iterations = *iteration;
        if task_file.is_file() {
            mission.progress_file = Some(format!(".ralph/{name}.md"));
        }
        notes.push(format!(
            "Ralph loop `{name}` at iteration {iteration} becomes the mission's progress notebook."
        ));
    }
    if let Some(sessions) = state.get("archivedSessions").and_then(Value::as_array) {
        for s in sessions {
            mission.sessions.push(SessionRecord {
                role: Some(Role::Coder),
                provider: String::new(),
                model: String::new(),
                session_id: str_of(s, "sessionId"),
                started_at_ms: 0,
                ended_at_ms: s.get("archivedAtMs").and_then(Value::as_i64),
                end_reason: str_of(s, "reason"),
            });
        }
    }
    if let Some(jobs) = state.get("backgroundJobs")
        && let Ok(list) =
            serde_json::from_value::<Vec<crate::background::BackgroundJobRecord>>(jobs.clone())
    {
        mission.jobs = list;
    }
    if let Some(git) = state.get("gitState")
        && let Ok(git_state) =
            serde_json::from_value::<crate::git_auto::GitAutomationState>(git.clone())
    {
        mission.git = git_state;
    }
    let metrics = Metrics {
        audits: state
            .get("auditsInTask")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        session_rotations: state
            .get("rotationsInTask")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        ..Metrics::default()
    };
    mission.metrics = metrics;

    // The old pause was technical; the new engine proceeds and records why
    // the old one stopped.
    let pause_reason = str_of(state, "pauseReason");
    if !pause_reason.is_empty() {
        notes.push(format!(
            "Legacy mission was paused ({}); 3.0 resumes it: technical objections go to the team, not the operator.",
            clip(&pause_reason, 160)
        ));
    }
    mission.archived_legacy = Some(json!({
        "legacyPhase": phase,
        "legacyPauseReason": clip(&pause_reason, 2_000),
        "legacyActiveProfile": str_of(state, "activeProfile"),
        "legacyTaskId": state.get("taskId").cloned().unwrap_or(Value::Null),
        "legacyStateRevision": state.get("stateRevision").cloned().unwrap_or(Value::Null),
        "legacyHistoryEntries": state.get("history").and_then(Value::as_array).map_or(0, Vec::len),
        "legacyFindings": state.get("auditFindings").and_then(Value::as_array).map_or(0, Vec::len),
        "legacySuspendedRalphLoop": str_of(state, "suspendedRalphLoop"),
        "legacySpendUsd": legacy_spend,
        "legacyCalls": legacy_calls,
        "fullStateInJournal": true,
    }));
    mission.note("Migrated from GoshCoder 2.x; the complete legacy state is journal event #1.");
    Ok(Some(mission))
}

/// `(name, iteration, task file)` of the loop to inherit: the human's own
/// loop over an engine-created one, then the furthest along.
fn choose_ralph_loop(dir: &Path) -> Option<(String, u64, PathBuf)> {
    let mut candidates: Vec<(bool, u64, String)> = Vec::new();
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let name = path.file_name()?.to_string_lossy().to_string();
        let Some(stem) = name.strip_suffix(".state.json") else {
            continue;
        };
        let Ok(value) = read_json(&path) else {
            continue;
        };
        let status = str_of(&value, "status");
        if matches!(status.as_str(), "completed" | "archived") {
            continue;
        }
        let auto_owned = value
            .get("autoOwned")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let iteration = value.get("iteration").and_then(Value::as_u64).unwrap_or(0);
        candidates.push((auto_owned, iteration, stem.to_owned()));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let (_, iteration, name) = candidates.into_iter().next()?;
    Some((name.clone(), iteration, dir.join(format!("{name}.md"))))
}

/// The longest `## Original User Objective` section among the workspace's
/// Ralph task files, with the file it came from. The engine-created loop
/// often holds the full text the state file truncated.
fn longest_task_file_objective(dir: &Path) -> Option<(String, String)> {
    let mut best: Option<(String, String)> = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "md") {
            continue;
        }
        if let Some(section) = objective_from_task_file(&path)
            && best.as_ref().is_none_or(|(_, b)| section.len() > b.len())
        {
            best = Some((path.file_name()?.to_string_lossy().to_string(), section));
        }
    }
    best
}

/// The `## Original User Objective` section of a 2.x Ralph task file.
fn objective_from_task_file(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let lower = text.to_ascii_lowercase();
    let start = lower.find("## original user objective")?;
    let body = &text[start..];
    let body = body.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    // Up to the next second-level heading that is not part of the objective.
    let mut out = String::new();
    for line in body.lines() {
        let trimmed = line.trim_start();
        if (trimmed.starts_with("## Checklist")
            || trimmed.starts_with("## Iteration")
            || trimmed.starts_with("## Progress"))
            && !out.trim().is_empty()
        {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    let out = out.trim().to_owned();
    (!out.is_empty()).then_some(out)
}

/// A legacy boundary (an absolute, possibly verbatim-prefixed path) relative
/// to the workspace; `None` when it is the workspace itself.
fn relative_boundary(workspace: &Path, boundary: &str) -> Option<String> {
    let plain = |path: &Path| {
        PathBuf::from(
            path.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_owned(),
        )
    };
    let slashed = |path: &Path| path.to_string_lossy().replace('\\', "/");
    // The same directory can be spelled several ways (a symlink, a Windows
    // short name), so compare the recorded and the resolved spellings.
    // `strip_prefix` compares whole components: `ws-other` is not in `ws`.
    let spellings = |path: &Path| {
        let recorded = plain(path);
        let resolved = recorded
            .is_absolute()
            .then(|| fs::canonicalize(&recorded).ok())
            .flatten()
            .map(|p| plain(&p));
        [Some(recorded), resolved]
    };
    let roots = spellings(workspace);
    let boundary = plain(Path::new(boundary));
    for candidate in spellings(&boundary).iter().flatten() {
        for root in roots.iter().flatten() {
            if let Ok(rel) = candidate.strip_prefix(root) {
                return (!rel.as_os_str().is_empty()).then(|| slashed(rel));
            }
            if slashed(candidate).eq_ignore_ascii_case(&slashed(root)) && cfg!(windows) {
                return None;
            }
        }
    }
    let rest = slashed(&boundary);
    (!rest.is_empty()).then_some(rest)
}

/// Writes the preview. The legacy files stay. Refuses to overwrite an
/// existing 3.0 mission unless `force`.
pub fn apply(
    agent_dir: &Path,
    workspace: &Path,
    preview: &MigrationPreview,
    force: bool,
    now_ms: i64,
) -> Result<Vec<String>, String> {
    let mut done = Vec::new();
    let store = MissionStore::new(agent_dir, workspace);
    // Refused before anything is written: a migration that does not happen
    // leaves the team as it was too.
    let _lock = if preview.mission.is_some() {
        let lock = store.lock().map_err(|e| e.to_string())?;
        if store.exists() && !force {
            return Err(format!(
                "a 3.0 mission already exists at {}; pass --force to replace it (the existing record is archived first)",
                store.dir().display()
            ));
        }
        Some(lock)
    } else {
        None
    };
    if preview.sources.auto_json.is_some() || preview.sources.advisor_json.is_some() {
        let team_path = team::global_path(agent_dir);
        let backup = team::save_file(&team_path, &preview.team).map_err(|e| e.to_string())?;
        done.push(format!(
            "Wrote {}{}",
            team_path.display(),
            backup
                .map(|b| format!(" (previous saved as {})", b.display()))
                .unwrap_or_default()
        ));
    } else {
        done.push(
            "Left team.json as it is: no auto.json or advisor.json to take a team from.".to_owned(),
        );
    }
    if let Some(mission) = &preview.mission {
        if let Ok(Some(existing)) = store.load() {
            let archived = store
                .archive(&existing.mission)
                .map_err(|e| e.to_string())?;
            done.push(format!(
                "Archived the existing mission to {}",
                archived.display()
            ));
        }
        let mut mission = mission.clone();
        if let Some(legacy) = &preview.legacy_state {
            store
                .append_event(&mut mission, "legacy-state", legacy.clone(), now_ms)
                .map_err(|e| e.to_string())?;
        }
        store
            .append_event(
                &mut mission,
                "migration",
                json!({ "notes": preview.notes, "conflicts": preview.conflicts }),
                now_ms,
            )
            .map_err(|e| e.to_string())?;
        store.save(&mission).map_err(|e| e.to_string())?;
        done.push(format!(
            "Wrote mission {} to {}",
            mission.id,
            store.record_path().display()
        ));
    }
    done.push("Legacy auto.json, advisor.json and workspace state were left in place.".to_owned());
    Ok(done)
}

/// The preview as text.
pub fn format_preview(preview: &MigrationPreview) -> String {
    let mut out = String::new();
    out.push_str("Legacy sources\n");
    for (label, path) in [
        ("auto.json", &preview.sources.auto_json),
        ("advisor.json", &preview.sources.advisor_json),
        ("workspace state", &preview.sources.state_json),
        (".ralph", &preview.sources.ralph_dir),
    ] {
        out.push_str(&format!(
            "  {label:<16} {}\n",
            path.as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found".to_owned())
        ));
    }
    out.push_str("\nTeam (3.0)\n");
    for role in Role::ALL {
        let config: &RoleConfig = preview.team.role(role);
        out.push_str(&format!(
            "  {:<17} {}{}\n",
            format!("{}:", role.title()),
            if config.primary.is_configured() {
                let mut s = config.primary.reference();
                if !config.primary.reasoning.is_empty() {
                    s.push_str(&format!(" ({})", config.primary.reasoning));
                }
                if config.primary.metered_allowed {
                    s.push_str(" [metered]");
                }
                s
            } else {
                "NOT CONFIGURED".to_owned()
            },
            if config.fallbacks.is_empty() {
                String::new()
            } else {
                format!(
                    "; fallbacks: {}",
                    config
                        .fallbacks
                        .iter()
                        .map(RoleModel::reference)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        ));
    }
    out.push_str(&format!(
        "  Budget: {}; Git: {}; audit every {} assignments{}\n",
        preview
            .team
            .budget
            .max_spend_usd
            .map(|v| format!("${v:.2} metered"))
            .unwrap_or_else(|| "no metered limit".to_owned()),
        preview.team.git.mode.as_str(),
        preview.team.review.audit_every_assignments,
        if preview.team.review.audit_every_hours > 0 {
            format!(" or {} hours", preview.team.review.audit_every_hours)
        } else {
            String::new()
        }
    ));
    for issue in &preview.team_issues {
        out.push_str(&format!(
            "  {}: {}: {}\n",
            match issue.severity {
                team::Severity::Error => "ERROR",
                team::Severity::Warning => "warning",
            },
            issue.path,
            issue.message
        ));
    }
    match &preview.mission {
        Some(mission) => {
            out.push_str(&format!("\nMission (3.0): {}\n", mission.title));
            out.push_str(&format!("  Objective: {} chars\n", mission.objective.len()));
            if let Some(roadmap) = &mission.roadmap {
                out.push_str(&format!(
                    "  Roadmap: {} phases ({} complete)\n",
                    roadmap.phases.len(),
                    roadmap.completed_count()
                ));
            }
            out.push_str(&format!(
                "  Findings carried: {} ({} blocking)\n",
                mission.findings.len(),
                mission.open_blocking_count()
            ));
            if let Some(current) = mission.current() {
                out.push_str(&format!("  First assignment: {}\n", current.title));
            }
            out.push_str(&format!(
                "  Inherited iterations: {}; notebook: {}\n",
                mission.inherited_iterations,
                mission.progress_file.as_deref().unwrap_or("none")
            ));
            out.push_str(&format!(
                "  Accounting carried: {} calls, ${:.4} metered\n",
                mission.accounting.total_calls(),
                mission.accounting.total_metered_usd()
            ));
            out.push_str(&format!(
                "  Exclusions: {}\n",
                if mission.authorization.exclusions.is_empty() {
                    "none".to_owned()
                } else {
                    mission.authorization.exclusions.join("; ")
                }
            ));
        }
        None => out.push_str("\nNo active legacy mission to migrate.\n"),
    }
    if !preview.conflicts.is_empty() {
        out.push_str("\nConflicts (decide before applying)\n");
        for conflict in &preview.conflicts {
            out.push_str(&format!("  - {conflict}\n"));
        }
    }
    if !preview.notes.is_empty() {
        out.push_str("\nNotes\n");
        for note in &preview.notes {
            out.push_str(&format!("  - {note}\n"));
        }
    }
    if preview.existing_team {
        out.push_str("\nA team.json already exists; apply backs it up before writing.\n");
    }
    if preview.existing_mission {
        out.push_str("A 3.0 mission already exists for this workspace; apply needs --force and archives it.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(root: &Path) -> (PathBuf, PathBuf) {
        let agent = root.join("agent");
        let workspace = root.join("ws");
        fs::create_dir_all(agent.join("auto")).unwrap();
        fs::create_dir_all(workspace.join(".ralph")).unwrap();
        fs::write(
            agent.join("auto.json"),
            serde_json::to_string(&json!({
                "version": 2,
                "mode": "full",
                "defaultProfile": "sustained",
                "profiles": {
                    "sustained": {
                        "name": "sustained",
                        "executor": {"provider": "muse-code", "model": "muse-ember-1.1", "thinking": "max", "auth": "agent-login"},
                        "advisor": {"provider": "claude-code", "model": "opus", "thinking": "xhigh", "auth": "agent-login"},
                        "arbitrator": {"provider": "codex-cli", "model": "default", "thinking": "xhigh", "auth": "agent-login"},
                        "ralphEnabled": true
                    },
                    "audit": {
                        "name": "audit",
                        "executor": {"provider": "codex-cli", "model": "default", "auth": "agent-login"},
                        "advisor": {"provider": "claude-code", "model": "opus", "auth": "agent-login"},
                        "arbitrator": {"provider": "muse-code", "model": "muse-wonder-full-1.0", "auth": "agent-login"}
                    }
                },
                "budgets": {"executor": {"maxCalls": 50000}, "advisor": {"maxCalls": 5000}, "arbitrator": {"maxCalls": 200},
                             "decisionEngine": {"maxCalls": 10000}, "totalTask": {"maxSpendUsd": 100}},
                "git": {"mode": "local-checkpoints"},
                "audit": {"everyNRalphIterations": 15, "everyNMinutes": 180},
                "decision": {"provider": "openrouter"},
                "summarizer": {"provider": "openrouter"}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            agent.join("advisor.json"),
            serde_json::to_string(&json!({
                "provider": "claude-code", "model": "opus", "thinking": "xhigh", "auth": "agent-login",
                "maxPerTask": 100,
                "fallback": {"provider": "openrouter", "model": "google/gemini-4-neon", "auth": "stored-key"},
                "arbitrator": {"provider": "openrouter", "model": "~google/gemini-neon-latest", "auth": "stored-key", "maxPerTask": 40}
            }))
            .unwrap(),
        )
        .unwrap();
        let state_path = legacy_state_path(&agent, &workspace);
        fs::write(
            &state_path,
            serde_json::to_string(&json!({
                "schemaVersion": 1, "phase": "paused", "paused": true,
                "pauseReason": "Technical advisor objection preserved (#99)",
                "activeProfile": "audit", "taskId": 1, "stateRevision": 296,
                "originalObjective": "# GoshDOS mission\nshort",
                "auditsInTask": 8, "rotationsInTask": 7,
                "suspendedRalphLoop": "auto-task-1",
                "missionScope": {
                    "policy": "approved-roadmap-with-bounded-improvements",
                    "explicitExclusions": ["Do not flash physical hardware"],
                    "workspaceBoundaries": [workspace.to_string_lossy()],
                    "roadmapDocuments": [{"path": "ROADMAP.md", "authorizedSha256": "abc"}],
                    "approvedPhases": [{"phaseId": "next", "title": "Next checkpoint", "status": "in-progress", "objectives": ["storage"]}],
                    "authorizationRevision": 3
                },
                "auditFindings": [
                    {"id": 26, "findingId": "F-01", "severity": "critical", "summary": "OOB write", "blocking": true, "resolved": true},
                    {"id": 27, "findingId": "F-02", "severity": "high", "summary": "Stale ROADMAP", "blocking": true, "resolved": false,
                     "requiredCorrectiveWork": "Update it", "verificationRequirements": ["Check it"]},
                    {"id": 28, "findingId": "F-03", "severity": "low", "summary": "Typo", "blocking": false, "resolved": false}
                ],
                "budgets": {
                    "executor": {"calls": 3425, "inputTokens": 78005208, "outputTokens": 179675, "meteredCostUsd": 0.0, "isSubscriptionOrAgent": true},
                    "advisor": {"calls": 319, "inputTokens": 9310862, "outputTokens": 638815, "meteredCostUsd": 0.0},
                    "arbitrator": {"calls": 3, "inputTokens": 126418, "outputTokens": 5261, "meteredCostUsd": 0.0},
                    "decisionEngine": {"calls": 35, "inputTokens": 60096, "outputTokens": 1901, "meteredCostUsd": 0.00222},
                    "summarizer": {"calls": 3, "meteredCostUsd": 0.5}
                },
                "archivedSessions": [{"sessionId": "s1", "archivedAtMs": 5, "reason": "rotation"}],
                "backgroundJobs": [],
                "history": [{"id": 1}]
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            workspace.join(".ralph/goshdos-next.state.json"),
            r#"{"name":"goshdos-next","iteration":16,"maxIterations":50,"status":"paused","active":false}"#,
        )
        .unwrap();
        fs::write(workspace.join(".ralph/goshdos-next.md"), "# Task\nnotes\n").unwrap();
        fs::write(
            workspace.join(".ralph/auto-task-1.state.json"),
            r#"{"name":"auto-task-1","iteration":5,"maxIterations":100,"status":"paused","active":false,"autoOwned":true}"#,
        )
        .unwrap();
        fs::write(
            workspace.join(".ralph/auto-task-1.md"),
            "# Auto Mode Engineering Task\n\n## Original User Objective\n# GoshDOS mission\nThe complete objective text, much longer than the truncated copy in the state file.\n\n## Checklist\n- [ ] x\n",
        )
        .unwrap();
        (agent, workspace)
    }

    #[test]
    fn a_boundary_beside_the_workspace_is_not_mistaken_for_one_inside_it() {
        let root =
            std::env::temp_dir().join(format!("goshcoder-boundary-{}", uuid::Uuid::now_v7()));
        let ws = root.join("ws");
        fs::create_dir_all(ws.join("src/deep")).unwrap();
        fs::create_dir_all(root.join("ws-other")).unwrap();
        let of = |p: &Path| relative_boundary(&ws, &p.to_string_lossy());
        assert_eq!(of(&ws), None);
        assert_eq!(of(&ws.join("src/deep")).as_deref(), Some("src/deep"));
        assert_eq!(
            of(&ws.join("not/yet/there")).as_deref(),
            Some("not/yet/there")
        );
        let sibling = of(&root.join("ws-other")).unwrap();
        assert!(sibling.ends_with("/ws-other"), "{sibling}");
        assert_eq!(relative_boundary(&ws, "src").as_deref(), Some("src"));
        let _ = fs::remove_dir_all(&root);
    }

    /// macOS keeps its temporary directory behind a symlink and Windows has
    /// 8.3 short names: the recorded spelling need not be the resolved one.
    #[cfg(unix)]
    #[test]
    fn a_workspace_recorded_through_a_symlink_is_not_its_own_boundary() {
        let root = std::env::temp_dir().join(format!("goshcoder-symlink-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(root.join("real/ws/src")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let ws = root.join("link/ws");
        let of = |p: &Path| relative_boundary(&ws, &p.to_string_lossy());
        assert_eq!(of(&ws), None);
        assert_eq!(of(&root.join("real/ws")), None);
        assert_eq!(of(&ws.join("src")).as_deref(), Some("src"));
        assert_eq!(of(&ws.join("missing")).as_deref(), Some("missing"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preview_maps_roles_budgets_findings_and_identity_without_writing() {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-migration-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let (agent, workspace) = fixture(&root);
        let sources = locate(&agent, &workspace, None);
        assert!(
            sources.state_json.is_some(),
            "state located by workspace key"
        );
        let preview = preview(&agent, &workspace, &sources, 1_000).unwrap();
        assert_eq!(
            preview.team.coder.primary.reference(),
            "muse-code/muse-ember-1.1"
        );
        assert_eq!(preview.team.advisor.primary.reference(), "claude-code/opus");
        assert_eq!(preview.team.lead.primary.reference(), "codex-cli/default");
        assert_eq!(
            preview.team.advisor.fallbacks.len(),
            1,
            "advisor.json fallback carried"
        );
        assert!(!preview.team.coder.primary.metered_allowed);
        assert!(
            preview.team.advisor.fallbacks[0].metered_allowed,
            "a stored key was already authorized"
        );
        assert_eq!(preview.team.budget.max_spend_usd, Some(100.0));
        assert_eq!(
            preview.team.budget.roles[&Role::Advisor].max_calls,
            Some(5000),
            "the larger of the conflicting limits"
        );
        assert_eq!(preview.team.git.mode, GitMode::LocalCheckpoints);
        assert_eq!(preview.team.review.audit_every_assignments, 15);
        assert_eq!(preview.team.review.audit_every_hours, 3);
        assert!(
            preview
                .conflicts
                .iter()
                .any(|c| c.contains("audit") && c.contains("Coder")),
            "{:?}",
            preview.conflicts
        );
        assert!(
            preview.conflicts.iter().any(|c| c.contains("arbitrator")),
            "{:?}",
            preview.conflicts
        );
        let mission = preview.mission.as_ref().expect("a mission");
        assert!(
            mission.objective.contains("complete objective text"),
            "objective from the task file"
        );
        assert_eq!(
            mission.authorization.scope_policy,
            ScopePolicy::ApprovedRoadmapWithBoundedImprovements
        );
        assert_eq!(
            mission.authorization.exclusions,
            vec!["Do not flash physical hardware"]
        );
        assert!(
            mission.authorization.workspace_boundaries.is_empty(),
            "the workspace itself is not a boundary"
        );
        assert_eq!(
            mission.roadmap.as_ref().unwrap().phases[0].status,
            RoadmapPhaseStatus::InProgress
        );
        assert_eq!(mission.findings.len(), 2, "resolved finding dropped");
        assert_eq!(mission.open_blocking_count(), 1);
        assert_eq!(
            mission.current().unwrap().kind(),
            AssignmentKind::Temporary {
                temporary: TemporaryKind::AuditFindings
            }
        );
        assert_eq!(
            mission.inherited_iterations, 16,
            "the human's loop, not the engine's replacement"
        );
        assert_eq!(
            mission.progress_file.as_deref(),
            Some(".ralph/goshdos-next.md")
        );
        assert_eq!(mission.accounting.roles[&Role::Coder].calls, 3425);
        assert_eq!(mission.accounting.roles.len(), 3);
        assert_eq!(mission.metrics.audits, 8);
        assert!(!mission.paused_by_operator);
        assert!(preview.notes.iter().any(|n| n.contains("Removed roles")));
        // Nothing written.
        assert!(!team::global_path(&agent).exists());
        assert!(!MissionStore::new(&agent, &workspace).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_writes_team_and_mission_and_leaves_legacy_files() {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-migration-apply-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let (agent, workspace) = fixture(&root);
        let sources = locate(&agent, &workspace, None);
        let before = fs::read_to_string(sources.state_json.as_ref().unwrap()).unwrap();
        let preview = preview(&agent, &workspace, &sources, 1_000).unwrap();
        let done = apply(&agent, &workspace, &preview, false, 1_001).unwrap();
        assert!(done.iter().any(|d| d.contains("team.json")));
        let team = team::load_file(&team::global_path(&agent))
            .unwrap()
            .unwrap();
        assert_eq!(team.lead.primary.reference(), "codex-cli/default");
        let store = MissionStore::new(&agent, &workspace);
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.mission.id, preview.mission.as_ref().unwrap().id);
        let events = store.read_events(0).unwrap();
        assert_eq!(events[0].kind, "legacy-state");
        assert_eq!(events[0].payload["stateRevision"], 296);
        assert_eq!(
            fs::read_to_string(sources.state_json.as_ref().unwrap()).unwrap(),
            before,
            "legacy state untouched"
        );
        assert!(sources.auto_json.as_ref().unwrap().is_file());
        assert!(
            apply(&agent, &workspace, &preview, false, 1_002).is_err(),
            "no silent overwrite"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
