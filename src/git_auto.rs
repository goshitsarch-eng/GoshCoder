//! Deterministic automated Git checkpointing, provenance tracking, secret
//! scanning, authorized remote publication, and crash-safe reconciliation for
//! GoshCoder 2.4.0.
//!
//! Design invariants:
//! - Default mode is [`GitAutomationMode::Manual`].
//! - Automatic remote publication strictly requires explicit repository,
//!   remote, URL, and destination-branch authorization — GoshCoder never
//!   assumes every repository publishes to `main`.
//! - All checkpoint and publication gates are enforced deterministically in
//!   Rust (never delegated to probabilistic Jev decisions and never requiring
//!   redundant advisor consultations when the applicable revision is already
//!   approved).
//! - Unrelated user modifications and dirty worktrees are preserved; GoshCoder
//!   never blindly runs `git add -A`, never force-pushes, never rewrites
//!   published history, never deletes branches, and never performs destructive
//!   resets.
//! - Interrupted pushes persist [`PendingGitPublication`] state and reconcile
//!   safely against remote refs on restart without duplicate commits or false
//!   success reporting.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static ACTIVE_GIT_READERS: AtomicUsize = AtomicUsize::new(0);

struct GitReaderGuard;
impl GitReaderGuard {
    fn enter() -> Self {
        ACTIVE_GIT_READERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for GitReaderGuard {
    fn drop(&mut self) {
        ACTIVE_GIT_READERS.fetch_sub(1, Ordering::AcqRel);
    }
}

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::agent::CancellationToken;

/// Maximum command timeout in seconds (10 minutes).
const MAX_GIT_TIMEOUT_SECS: u64 = 600;
/// Poll interval while waiting for a Git subprocess with a bounded timeout.
const GIT_WAIT_POLL: Duration = Duration::from_millis(20);
/// Maximum captured bytes per Git stream (stdout/stderr) before failing closed (B05/N09).
const MAX_GIT_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Configuration Schema

/// Primary Git automation operating mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitAutomationMode {
    /// Manual Git management only (default).
    #[default]
    Manual,
    /// Automatic recoverable local checkpoint commits according to policy.
    LocalCheckpoints,
    /// Automatic verified local commits and authorized remote publication.
    VerifiedPublish,
}

impl GitAutomationMode {
    pub const ALL: [Self; 3] = [Self::Manual, Self::LocalCheckpoints, Self::VerifiedPublish];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::LocalCheckpoints => "local-checkpoints",
            Self::VerifiedPublish => "verified-publish",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::LocalCheckpoints => "Auto local checkpoints",
            Self::VerifiedPublish => "Auto verified commits & publish",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "manual" | "off" | "disabled" => Some(Self::Manual),
            "local" | "local-checkpoints" | "checkpoint" | "checkpoints" => {
                Some(Self::LocalCheckpoints)
            }
            "publish" | "verified-publish" | "auto-publish" | "remote" => {
                Some(Self::VerifiedPublish)
            }
            _ => None,
        }
    }
}

/// Lifecycle checkpoint trigger kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitCheckpointTrigger {
    RalphIteration,
    VerifiedMilestone,
    CorrectiveWork,
    HardeningComplete,
    ContextRotation,
    Manual,
}

impl GitCheckpointTrigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RalphIteration => "ralph-iteration",
            Self::VerifiedMilestone => "verified-milestone",
            Self::CorrectiveWork => "corrective-work",
            Self::HardeningComplete => "hardening-complete",
            Self::ContextRotation => "context-rotation",
            Self::Manual => "manual",
        }
    }
}

/// Configurable triggers for automatic local Git checkpoints.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitCheckpointTriggers {
    pub on_ralph_iteration: bool,
    pub on_verified_milestone: bool,
    pub on_corrective_work: bool,
    pub on_hardening_complete: bool,
    pub on_context_rotation: bool,
}

impl Default for GitCheckpointTriggers {
    fn default() -> Self {
        Self {
            on_ralph_iteration: true,
            on_verified_milestone: true,
            on_corrective_work: true,
            on_hardening_complete: true,
            on_context_rotation: false,
        }
    }
}

impl GitCheckpointTriggers {
    pub const fn allows(&self, trigger: GitCheckpointTrigger) -> bool {
        match trigger {
            GitCheckpointTrigger::RalphIteration => self.on_ralph_iteration,
            GitCheckpointTrigger::VerifiedMilestone => self.on_verified_milestone,
            GitCheckpointTrigger::CorrectiveWork => self.on_corrective_work,
            GitCheckpointTrigger::HardeningComplete => self.on_hardening_complete,
            GitCheckpointTrigger::ContextRotation => self.on_context_rotation,
            GitCheckpointTrigger::Manual => true,
        }
    }
}

/// Explicit, repository-specific Git authorization record.
///
/// Never exported in portable bundles and never silently imported.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthorizedGitRepository {
    /// Stable repository identity (normalized canonical root or root-commit fingerprint).
    pub repo_id: String,
    /// Optional human-readable workspace root path recorded at authorization time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    /// Authorized Git remote name (e.g. `"origin"`).
    pub remote_name: String,
    /// Authorized remote destination URL / path identity verified against `git remote get-url`.
    pub remote_url: String,
    /// Explicitly authorized destination branch (never implicitly defaults to `"main"`).
    pub destination_branch: String,
    /// Must be true to permit automatic remote pushes to this destination.
    pub allow_publish: bool,
    /// Explicit permission allowing verified hardening branches to fast-forward
    /// into `destination_branch` without force-pushing.
    pub allow_hardening_fast_forward: bool,
    /// Require fresh passing verification checks prior to publication.
    pub require_verification: bool,
    /// Require a valid advisor approval bound to the applicable revision when
    /// the active profile enables an advisor.
    pub require_advisor_approval: bool,
    /// Unix epoch milliseconds when the user granted this authorization.
    pub authorized_at_ms: i64,
}

impl AuthorizedGitRepository {
    pub fn sanitized(mut self) -> Self {
        self.repo_id = self.repo_id.trim().to_owned();
        self.repo_root = self
            .repo_root
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.remote_name = self.remote_name.trim().to_owned();
        self.remote_url = normalize_remote_identity(&self.remote_url);
        self.destination_branch = self
            .destination_branch
            .trim()
            .trim_start_matches("refs/heads/")
            .to_owned();
        self
    }

    pub fn is_valid_for_publish(&self) -> bool {
        self.allow_publish
            && !self.repo_id.is_empty()
            && !self.remote_name.is_empty()
            && !self.remote_url.is_empty()
            && !self.destination_branch.is_empty()
    }
}

/// Complete Git automation settings embedded in [`crate::auto_config::AutoSettings`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitAutomationSettings {
    pub mode: GitAutomationMode,
    pub triggers: GitCheckpointTriggers,
    /// Permits recoverable local checkpoints for intermediate unverified work
    /// (clearly marked intermediate and never remotely published).
    pub allow_intermediate_local_checkpoints: bool,
    /// Scans staged diffs and unpushed commits for credentials/secrets.
    /// Always enforced for remote publication regardless of this toggle.
    pub secret_scanning: bool,
    /// Bounded timeout in seconds for Git CLI subprocesses.
    pub command_timeout_seconds: u64,
    /// Explicit per-repository destination authorizations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authorized_repositories: Vec<AuthorizedGitRepository>,
}

impl Default for GitAutomationSettings {
    fn default() -> Self {
        Self {
            mode: GitAutomationMode::Manual,
            triggers: GitCheckpointTriggers::default(),
            allow_intermediate_local_checkpoints: false,
            secret_scanning: true,
            command_timeout_seconds: 60,
            authorized_repositories: Vec::new(),
        }
    }
}

impl GitAutomationSettings {
    pub fn sanitized(mut self) -> Self {
        self.command_timeout_seconds = self.command_timeout_seconds.clamp(5, MAX_GIT_TIMEOUT_SECS);
        self.authorized_repositories = self
            .authorized_repositories
            .into_iter()
            .map(AuthorizedGitRepository::sanitized)
            .filter(|repo| !repo.repo_id.is_empty())
            .take(64)
            .collect();
        self
    }

    /// Strips repository/remote authorizations and downgrades `VerifiedPublish`
    /// so portable exports/imports never silently authorize remote publication.
    pub fn portable(&self) -> Self {
        Self {
            mode: match self.mode {
                GitAutomationMode::VerifiedPublish => GitAutomationMode::LocalCheckpoints,
                other => other,
            },
            triggers: self.triggers.clone(),
            allow_intermediate_local_checkpoints: self.allow_intermediate_local_checkpoints,
            secret_scanning: true,
            command_timeout_seconds: self.command_timeout_seconds,
            authorized_repositories: Vec::new(),
        }
    }

    /// Finds the explicit authorization matching an inspected repository.
    ///
    /// Strictly requires:
    /// 1. Exact repository identity match (never letting canonical path alone
    ///    override a mismatched root commit).
    /// 2. Matching remote name AND matching normalized **effective push URL**.
    /// 3. Non-detached branch matching destination branch (or hardening FF).
    pub fn find_authorization(&self, repo: &GitRepoSnapshot) -> Option<&AuthorizedGitRepository> {
        self.find_authorization_for_gate(repo, false)
    }

    /// Context-aware authorization lookup validating the complete
    /// `(repo_id, remote_name, effective_push_url, destination_branch)` tuple.
    pub fn find_authorization_for_gate(
        &self,
        repo: &GitRepoSnapshot,
        is_hardening_release: bool,
    ) -> Option<&AuthorizedGitRepository> {
        if !repo.is_git_repo || repo.inspection_error.is_some() {
            return None;
        }
        let repo_id = repo.repo_identity();
        let canonical_root = repo
            .repo_root
            .as_deref()
            .map(normalize_path_identity)
            .unwrap_or_default();
        let has_root_commit = repo.root_commit.as_deref().is_some_and(|c| !c.is_empty());

        let base_matches = |auth: &&AuthorizedGitRepository| -> bool {
            let id_matches = if auth.repo_id.is_empty() {
                false
            } else if has_root_commit && auth.repo_id.starts_with("git:") {
                // Both have a verified root commit: require exact repo_id match!
                auth.repo_id == repo_id
            } else {
                auth.repo_id == repo_id
                    || (!has_root_commit
                        && !canonical_root.is_empty()
                        && (normalize_path_identity(Path::new(&auth.repo_id)) == canonical_root
                            || auth.repo_root.as_deref().is_some_and(|r| {
                                normalize_path_identity(Path::new(r)) == canonical_root
                            })))
            };
            if !id_matches {
                return false;
            }
            let Some(push_url) = repo.effective_push_url(&auth.remote_name) else {
                return false;
            };
            normalize_remote_identity(push_url) == normalize_remote_identity(&auth.remote_url)
        };

        // B04: Unambiguous two-pass authorization selection!
        // Reject ambiguous duplicate authorizations rather than silently picking first-match.
        if let Some(cur_branch) = repo.current_branch.as_deref() {
            let exact: Vec<&AuthorizedGitRepository> = self
                .authorized_repositories
                .iter()
                .filter(|auth| base_matches(auth) && auth.destination_branch == cur_branch)
                .collect();
            if exact.len() == 1 {
                return Some(exact[0]);
            }
            if exact.len() > 1 {
                return None;
            }
            // Pass 2: only when no exact branch match exists and this is a hardening release,
            // match a single explicitly authorized hardening fast-forward destination.
            if is_hardening_release {
                let ff: Vec<&AuthorizedGitRepository> = self
                    .authorized_repositories
                    .iter()
                    .filter(|auth| base_matches(auth) && auth.allow_hardening_fast_forward)
                    .collect();
                if ff.len() == 1 {
                    return Some(ff[0]);
                }
                if ff.len() > 1 {
                    return None;
                }
            }
        }
        // Pass 3: fallback only when unambiguous (single repo+remote+push_url match) so callers report exact branch mismatch.
        let base_all: Vec<&AuthorizedGitRepository> = self
            .authorized_repositories
            .iter()
            .filter(|auth| base_matches(auth))
            .collect();
        (base_all.len() == 1).then(|| base_all[0])
    }

    /// Upserts an explicit repository authorization record.
    pub fn authorize_repository(&mut self, auth: AuthorizedGitRepository) {
        let clean = auth.sanitized();
        if clean.repo_id.is_empty() {
            return;
        }
        self.authorized_repositories.retain(|existing| {
            !(existing.repo_id == clean.repo_id
                && existing.remote_name == clean.remote_name
                && existing.destination_branch == clean.destination_branch)
        });
        self.authorized_repositories.push(clean);
    }

    /// Removes all explicit repository authorization records matching `repo_id`.
    pub fn revoke_repository(&mut self, repo_id: &str) -> bool {
        let before = self.authorized_repositories.len();
        self.authorized_repositories
            .retain(|existing| existing.repo_id != repo_id);
        self.authorized_repositories.len() != before
    }
}

// ---------------------------------------------------------------------------
// Persisted Runtime State & Provenance

/// Record of the most recent local Git checkpoint created by GoshCoder.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitCheckpointRecord {
    pub commit_sha: String,
    pub short_sha: String,
    pub tree_hash: String,
    pub branch: String,
    pub trigger: String,
    pub trigger_key: String,
    pub verified: bool,
    pub message: String,
    pub files_committed: usize,
    pub timestamp_ms: i64,
    /// B03: Bound engineering task ID that produced and verified this checkpoint.
    #[serde(default)]
    pub task_id: u64,
    /// B03: Bound lifecycle phase (`implementation`, `hardening`, etc.) when verified.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase: String,
    /// B03: Verification evidence identity bound to this checkpoint tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_fingerprint: Option<String>,
    /// B03: Advisor approval consultation ID bound to this checkpoint tree, if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_approval_id: Option<String>,
    /// B03: Canonical `(mode, kind, oid, path_bytes)` digest of the committed tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implementation_tree_digest: Option<String>,
}

/// Record of the most recent confirmed remote Git publication.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitPublicationRecord {
    pub commit_sha: String,
    pub short_sha: String,
    pub remote_name: String,
    pub remote_url: String,
    pub destination_branch: String,
    pub fast_forwarded_from_branch: Option<String>,
    pub timestamp_ms: i64,
}

/// Lifecycle stage of an in-flight or failed remote publication.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PendingPublicationStage {
    #[default]
    Prepared,
    Pushing,
    Reconciling,
    Paused,
    Failed,
}

impl PendingPublicationStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Pushing => "pushing",
            Self::Reconciling => "reconciling",
            Self::Paused => "paused",
            Self::Failed => "failed",
        }
    }
}

/// Durable journal for crash-safe remote publication and restart reconciliation.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PendingGitPublication {
    pub publication_id: String,
    /// S15: Complete repository identity bound to this pending push journal.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo_id: String,
    pub target_sha: String,
    pub remote_name: String,
    pub remote_url: String,
    pub destination_branch: String,
    pub source_branch: String,
    pub stage: PendingPublicationStage,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Upper bound on baseline dirty paths persisted inside `PersistedAutoState`
/// so huge repositories with thousands of untracked files can NEVER exceed
/// the 4 MiB workspace state ceiling or corrupt mission recovery (B12).
pub const MAX_TRACKED_BASELINE_PATHS: usize = 2_000;
/// Upper bound on tracked agent-owned paths persisted inside `PersistedAutoState`.
pub const MAX_AGENT_OWNED_PATHS: usize = 2_000;
/// Upper bound on outgoing commits individually scanned for secrets per push.
const MAX_OUTGOING_SECRET_SCAN_COMMITS: usize = 256;

/// Tracks ownership of modified paths so unrelated user changes are preserved.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitProvenanceTracker {
    /// Paths that were already dirty/untracked before agent edits (`rel_path -> fingerprint`).
    pub baseline_dirty: BTreeMap<String, String>,
    /// Normalized relative paths confirmed created/edited by GoshCoder agent work.
    pub agent_owned_paths: BTreeSet<String>,
    /// Expected post-edit raw worktree SHA-256 fingerprints for agent-owned paths so
    /// concurrent human edits to an agent-touched file are detected and paused safely (B01).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_expected_fingerprints: BTreeMap<String, String>,
    /// Expected post-edit Git-normalized blob object IDs (`git hash-object -- <path>`)
    /// so Windows CRLF/LF `text=auto` or clean-filter normalization does NOT trigger false
    /// content-drift failures while still detecting any real concurrent content change (R3-01).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_expected_blob_hashes: BTreeMap<String, String>,
    /// Paths where an intervening human modification was detected BEFORE a subsequent agent
    /// editing tool ran; kept permanently ambiguous until explicitly resolved so a second
    /// agent edit can NEVER absorb intervening human changes (B01).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ambiguous_paths: BTreeSet<String>,
    /// Transient clean preimage fingerprints captured at `ToolExecutionStart` for
    /// first-edit race detection against exact mutator-consumed preimages (R6-10).
    #[serde(skip)]
    pub pre_edit_clean_fingerprints: BTreeMap<String, String>,
    /// True once baseline capture has been initialized for the active workspace.
    pub baseline_captured: bool,
    /// True if repository dirty/tracked file count exceeded bounded persistence limits (B12).
    /// When set, automated checkpoints pause cleanly instead of risking mission-state overflow.
    #[serde(default)]
    pub provenance_overflow: bool,
}

impl GitProvenanceTracker {
    /// Validates pre-edit ownership right BEFORE an agent editing tool mutates `path` (B01, R6-10).
    /// - If `path` is already agent-owned, verifies raw worktree contents + executable mode
    ///   still match the last recorded agent fingerprint (catching intervening human edits or
    ///   mode-only changes).
    /// - If `path` is NOT yet agent-owned (first edit in a turn or after a checkpoint commit):
    ///   - If it was pre-existing dirty at baseline, marks `ambiguous_paths` (mixed ownership).
    ///   - Inspects Git `HEAD` (blob OID AND executable mode):
    ///     - If `HEAD` exists and tracks `rel`, both Git-normalized blob OID AND executable
    ///       mode MUST match `HEAD`, otherwise marks `ambiguous_paths`.
    ///     - If `HEAD` exists and does NOT track `rel` (or repo has an unborn branch), any
    ///       pre-existing file on disk marks `ambiguous_paths`.
    ///     - If `HEAD` inspection fails for any non-unborn reason, fails closed into
    ///       `ambiguous_paths`!
    ///   - Records the verified clean preimage fingerprint in `pre_edit_clean_fingerprints` so
    ///     exact-mutation capture (`record_exact_agent_edit`) detects external writes racing
    ///     between `ToolExecutionStart` and the mutator's file read!
    pub fn validate_pre_edit(&mut self, repo_root: &Path, path: &Path) {
        self.validate_pre_edit_cancellable(repo_root, path, None);
    }

    pub fn validate_pre_edit_cancellable(
        &mut self,
        repo_root: &Path,
        path: &Path,
        cancel: Option<&CancellationToken>,
    ) {
        let Some(rel) = relative_git_path(repo_root, path) else {
            return;
        };
        if is_internal_ralph_rel_path(&rel) {
            return;
        }
        let current_fp = file_fingerprint(repo_root, Some(repo_root), &rel);
        if self.agent_owned_paths.contains(&rel) {
            let matches_last_agent = self
                .agent_expected_fingerprints
                .get(&rel)
                .is_some_and(|exp| exp == &current_fp);
            if !matches_last_agent {
                self.ambiguous_paths.insert(rel);
            }
            return;
        }
        if self.baseline_dirty.contains_key(&rel) {
            self.ambiguous_paths.insert(rel);
            return;
        }
        // R6-10: Inspect Git HEAD with strict fail-closed handling on BOTH failed HEAD
        // inspection and unborn branches!
        match run_git_cancellable(
            repo_root,
            &["rev-parse", "--verify", "HEAD"],
            Duration::from_secs(5),
            cancel,
        ) {
            Ok(head_ok) if head_ok.success => {
                let head_spec = format!("HEAD:{rel}");
                match run_git_cancellable(
                    repo_root,
                    &["rev-parse", "--verify", &head_spec],
                    Duration::from_secs(5),
                    cancel,
                ) {
                    Ok(ho) if ho.success => {
                        let expected_head_oid = ho.stdout.trim();
                        let actual_blob_oid = git_normalized_blob_oid_bounded(
                            repo_root,
                            &rel,
                            Duration::from_secs(5),
                            cancel,
                        );
                        let blob_matches = !expected_head_oid.is_empty()
                            && actual_blob_oid.as_deref() == Some(expected_head_oid);
                        // R6-10: Also verify executable/symlink mode against HEAD tree entry
                        // so mode-only external changes (`chmod +x`) mark ambiguity!
                        let mode_matches = match run_git_cancellable(
                            repo_root,
                            &["ls-tree", "-z", "HEAD", "--", &rel],
                            Duration::from_secs(5),
                            cancel,
                        ) {
                            Ok(ls) if ls.success => parse_ls_tree_entries(&ls.stdout_bytes)
                                .and_then(|map| {
                                    let key = rel.as_bytes();
                                    map.get(key).map(|(m, _, _)| m.clone())
                                })
                                .is_some_and(|head_mode| {
                                    let wt_mode =
                                        git_worktree_mode_str(repo_root, &rel, Some(&head_mode));
                                    wt_mode == head_mode
                                }),
                            _ => false,
                        };
                        if !blob_matches || !mode_matches {
                            self.ambiguous_paths.insert(rel);
                            return;
                        }
                        self.pre_edit_clean_fingerprints.insert(rel, current_fp);
                    }
                    Ok(_) => {
                        // Path is not tracked in HEAD; if it already exists on disk, a human
                        // created it outside agent provenance before the agent's first edit!
                        if repo_root.join(&rel).exists()
                            || std::fs::symlink_metadata(repo_root.join(&rel)).is_ok()
                        {
                            self.ambiguous_paths.insert(rel);
                            return;
                        }
                        self.pre_edit_clean_fingerprints.insert(rel, current_fp);
                    }
                    Err(_) => {
                        self.ambiguous_paths.insert(rel);
                    }
                }
            }
            Ok(head_err) => {
                // R9-15: Distinguish genuine unborn repository (symbolic-ref HEAD -> refs/heads/*
                // AND `show-ref --verify --quiet` exits with EXACT status 1 and empty stderr!)
                // from corrupt/failed Git inspection!
                let is_unborn = head_err.exit_code == Some(128)
                    && confirm_unborn_head_via_git(repo_root, Duration::from_secs(5), cancel);
                if is_unborn {
                    if repo_root.join(&rel).exists()
                        || std::fs::symlink_metadata(repo_root.join(&rel)).is_ok()
                    {
                        // Pre-existing human file in an unborn repo before first agent edit!
                        self.ambiguous_paths.insert(rel);
                        return;
                    }
                    self.pre_edit_clean_fingerprints.insert(rel, current_fp);
                } else {
                    // Fail closed whenever HEAD inspection failed for any non-unborn reason!
                    self.ambiguous_paths.insert(rel);
                }
            }
            Err(_) => {
                self.ambiguous_paths.insert(rel);
            }
        }
    }

    /// Validates pre-edit provenance for an **external coding agent** (`muse-code`, `claude-code`,
    /// `codex-cli`, etc.) whose `ToolExecutionStart` JSON events arrive asynchronously over stdio
    /// concurrently with or after the external agent writes to disk (2.4.3).
    ///
    /// Uses the synchronous `AgentStart` pre-turn snapshot (`turn_before`) captured strictly BEFORE
    /// the external agent began its turn:
    /// - Untracked internal `.ralph/*` loop state is ignored (never staged, never blocks commits).
    /// - Any path dirty in `baseline_dirty` or `turn_before` (pre-existing human edit) is STILL
    ///   permanently marked ambiguous.
    /// - Any previously agent-owned path whose pre-turn fingerprint diverged from its last recorded
    ///   agent fingerprint (intervening human edit between turns) is STILL permanently marked
    ///   ambiguous.
    /// - Paths verified clean at `AgentStart` are NOT falsely flagged ambiguous solely because the
    ///   external agent wrote them before its stdio `ToolExecutionStart` event was parsed.
    pub fn validate_pre_edit_external_turn(
        &mut self,
        repo_root: &Path,
        path: &Path,
        turn_before: &BTreeMap<String, String>,
    ) {
        let Some(rel) = relative_git_path(repo_root, path) else {
            return;
        };
        if is_internal_ralph_rel_path(&rel) {
            return;
        }
        if self.baseline_dirty.contains_key(&rel) {
            self.ambiguous_paths.insert(rel);
            return;
        }
        if self.agent_owned_paths.contains(&rel) {
            if let Some(before_fp) = turn_before.get(&rel)
                && self
                    .agent_expected_fingerprints
                    .get(&rel)
                    .is_some_and(|exp| exp != before_fp)
            {
                self.ambiguous_paths.insert(rel);
            }
            return;
        }
        if turn_before.contains_key(&rel) {
            // Dirty or untracked before the external agent's turn started: pre-existing human edit!
            self.ambiguous_paths.insert(rel);
        }
    }

    /// Validates the EXACT preimage consumed by a mutator (`pre_fp`) and records the
    /// EXACT result written by that mutator (`post_fp`) without re-reading disk after
    /// the write, closing both pre-read and post-write external edit race windows (R6-10).
    pub fn record_exact_agent_edit(
        &mut self,
        repo_root: &Path,
        path: &Path,
        pre_fp: &str,
        pre_existed: bool,
        post_fp: &str,
    ) {
        self.record_exact_agent_edit_cancellable(
            repo_root,
            path,
            pre_fp,
            pre_existed,
            post_fp,
            None,
        );
    }

    pub fn record_exact_agent_edit_cancellable(
        &mut self,
        repo_root: &Path,
        path: &Path,
        pre_fp: &str,
        pre_existed: bool,
        post_fp: &str,
        cancel: Option<&CancellationToken>,
    ) {
        let Some(rel) = relative_git_path(repo_root, path) else {
            return;
        };
        if is_internal_ralph_rel_path(&rel) {
            return;
        }
        let cached_clean_fp = self.pre_edit_clean_fingerprints.remove(&rel);
        if self.ambiguous_paths.contains(&rel) {
            return;
        }
        if self.agent_owned_paths.contains(&rel) {
            let matches_last_agent = self
                .agent_expected_fingerprints
                .get(&rel)
                .is_some_and(|exp| exp == pre_fp);
            if !matches_last_agent {
                self.ambiguous_paths.insert(rel);
                return;
            }
        } else {
            if self.baseline_dirty.contains_key(&rel) {
                self.ambiguous_paths.insert(rel);
                return;
            }
            match cached_clean_fp {
                Some(ref clean_fp) => {
                    if clean_fp != pre_fp {
                        // External edit raced between ToolExecutionStart and mutator read!
                        self.ambiguous_paths.insert(rel);
                        return;
                    }
                }
                None => {
                    // Direct tool call without prior `validate_pre_edit`: fail closed if
                    // an existing file wasn't verified clean before mutation!
                    if pre_existed {
                        self.ambiguous_paths.insert(rel);
                        return;
                    }
                }
            }
        }
        if self.agent_owned_paths.len() >= MAX_AGENT_OWNED_PATHS
            && !self.agent_owned_paths.contains(&rel)
        {
            self.provenance_overflow = true;
            return;
        }
        self.agent_owned_paths.insert(rel.clone());
        self.agent_expected_fingerprints
            .insert(rel.clone(), post_fp.to_owned());
        // Only record blob OID if disk still matches `post_fp` (if a human modified the
        // file immediately after write_file_atomic, do NOT absorb the human's blob OID!).
        let disk_fp = file_fingerprint(repo_root, Some(repo_root), &rel);
        if disk_fp == post_fp {
            if let Some(oid) =
                git_normalized_blob_oid_bounded(repo_root, &rel, Duration::from_secs(10), cancel)
            {
                self.agent_expected_blob_hashes.insert(rel, oid);
            } else {
                self.agent_expected_blob_hashes.remove(&rel);
            }
        } else {
            self.agent_expected_blob_hashes.remove(&rel);
            self.ambiguous_paths.insert(rel);
        }
    }

    pub fn record_agent_path(&mut self, repo_root: &Path, path: &Path) {
        self.record_agent_path_cancellable(repo_root, path, None);
    }

    pub fn record_agent_path_cancellable(
        &mut self,
        repo_root: &Path,
        path: &Path,
        cancel: Option<&CancellationToken>,
    ) {
        if let Some(rel) = relative_git_path(repo_root, path) {
            if is_internal_ralph_rel_path(&rel) {
                return;
            }
            if self.ambiguous_paths.contains(&rel) {
                // B01: Preserve ambiguity detected before this edit — never absorb human edits!
                return;
            }
            if self.agent_owned_paths.len() >= MAX_AGENT_OWNED_PATHS
                && !self.agent_owned_paths.contains(&rel)
            {
                self.provenance_overflow = true;
                return;
            }
            let fp = file_fingerprint(repo_root, Some(repo_root), &rel);
            let blob_oid =
                git_normalized_blob_oid_bounded(repo_root, &rel, Duration::from_secs(10), cancel);
            self.agent_owned_paths.insert(rel.clone());
            self.agent_expected_fingerprints.insert(rel.clone(), fp);
            if let Some(oid) = blob_oid {
                self.agent_expected_blob_hashes.insert(rel, oid);
            } else {
                self.agent_expected_blob_hashes.remove(&rel);
            }
        }
    }

    pub fn record_agent_rel_path(&mut self, rel_path: &str) {
        let norm = normalize_git_rel_path(rel_path);
        if !norm.is_empty() {
            if self.agent_owned_paths.len() >= MAX_AGENT_OWNED_PATHS
                && !self.agent_owned_paths.contains(&norm)
            {
                self.provenance_overflow = true;
                return;
            }
            self.agent_owned_paths.insert(norm);
        }
    }

    /// Captures pre-existing dirty/untracked worktree entries and their content
    /// fingerprints without overwriting paths already owned by the agent.
    ///
    /// Bounded strictly to [`MAX_TRACKED_BASELINE_PATHS`] so huge dirty trees
    /// can never push `PersistedAutoState` over the 4 MiB state ceiling.
    pub fn capture_baseline(&mut self, workspace: &Path, snapshot: &GitRepoSnapshot) {
        self.baseline_dirty.clear();
        self.provenance_overflow = false;
        if snapshot.worktree_entries.len() > MAX_TRACKED_BASELINE_PATHS {
            self.provenance_overflow = true;
            self.baseline_captured = true;
            return;
        }
        for entry in &snapshot.worktree_entries {
            if !self.agent_owned_paths.contains(&entry.path) {
                let fp = file_fingerprint(workspace, snapshot.repo_root.as_deref(), &entry.path);
                self.baseline_dirty.insert(entry.path.clone(), fp);
            }
        }
        self.baseline_captured = true;
    }

    /// Attempts bounded automatic recovery from a previous provenance overflow
    /// once the user cleans up the repository below half the tracked path cap (N07).
    pub fn try_recover_from_overflow(
        &mut self,
        workspace: &Path,
        snapshot: &GitRepoSnapshot,
    ) -> bool {
        if !self.provenance_overflow {
            return false;
        }
        if snapshot.worktree_entries.len() <= MAX_TRACKED_BASELINE_PATHS / 2 {
            self.agent_owned_paths.clear();
            self.agent_expected_fingerprints.clear();
            self.agent_expected_blob_hashes.clear();
            self.ambiguous_paths.clear();
            self.capture_baseline(workspace, snapshot);
            return !self.provenance_overflow;
        }
        false
    }

    /// Validates post-turn worktree state against positively recorded agent-edit
    /// fingerprints without EVER overwriting an editing tool's expected
    /// fingerprint with subsequent concurrent human edits (B01, N07).
    pub fn attribute_turn_changes(
        &mut self,
        workspace: &Path,
        before: &BTreeMap<String, String>,
        after_snapshot: &GitRepoSnapshot,
    ) {
        if self.provenance_overflow {
            // N07: Skip per-file fingerprinting while overflowed; recover cleanly
            // if the repository has been cleaned below the safe watermark.
            let _ = self.try_recover_from_overflow(workspace, after_snapshot);
            return;
        }
        if after_snapshot.worktree_entries.len() > MAX_TRACKED_BASELINE_PATHS {
            self.provenance_overflow = true;
            return;
        }
        // B01: Preserve any non-agent dirty path already present before the turn so
        // human modifications introduced between turns are tracked as non-agent dirty.
        for (path, fp) in before {
            if !self.agent_owned_paths.contains(path)
                && self.baseline_dirty.len() < MAX_TRACKED_BASELINE_PATHS
            {
                self.baseline_dirty
                    .entry(path.clone())
                    .or_insert_with(|| fp.clone());
            }
        }
        // B01: Positive ownership evidence and expected fingerprints are recorded
        // strictly at the moment an agent editing tool completes (`record_agent_path`).
        // Never refresh or overwrite `agent_expected_fingerprints` here: if a human
        // modified an agent-edited file before `AgentEnd`, keeping the tool's
        // recorded fingerprint ensures `plan_checkpoint_staging` detects the mismatch
        // and pauses safely as `PausedAmbiguousOwnership`!
        let _ = workspace;
    }

    pub fn clear_committed_paths(&mut self, committed: &[String]) {
        for p in committed {
            self.agent_owned_paths.remove(p);
            self.agent_expected_fingerprints.remove(p);
            self.agent_expected_blob_hashes.remove(p);
            self.ambiguous_paths.remove(p);
        }
    }
}

/// Complete persisted Git automation state stored inside [`crate::auto_lifecycle::PersistedAutoState`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitAutomationState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checkpoint: Option<GitCheckpointRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_published: Option<GitPublicationRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_publication: Option<PendingGitPublication>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<String>,
    pub provenance: GitProvenanceTracker,
    pub checkpoints_in_task: u32,
    pub publications_in_task: u32,
}

// ---------------------------------------------------------------------------
// Repository Inspection

/// One entry parsed from `git -c core.quotepath=false status --porcelain=v2 -z`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorktreeEntry {
    /// Normalized forward-slash path relative to repo root.
    pub path: String,
    /// Index (staged) status byte (`'.'` = unchanged, `'?'` = untracked).
    pub staged: char,
    /// Worktree (unstaged) status byte (`'.'` = unchanged, `'?'` = untracked).
    pub unstaged: char,
    pub untracked: bool,
    pub unmerged: bool,
}

impl WorktreeEntry {
    pub const fn has_staged_change(&self) -> bool {
        !self.untracked && self.staged != '.' && self.staged != ' '
    }

    pub const fn has_unstaged_change(&self) -> bool {
        self.untracked || (self.unstaged != '.' && self.unstaged != ' ')
    }
}

/// Explicit tri-state representation of repository `HEAD` inspection (R8-07):
/// distinguishes a valid commit OID, a positively confirmed unborn branch, and
/// a failed/ambiguous `HEAD` inspection so transient Git errors NEVER collapse
/// into an empty-tree implementation digest!
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum HeadInspectState {
    /// Positively confirmed unborn branch (valid symbolic-ref `HEAD`, zero commits).
    #[default]
    Unborn,
    /// Verified `HEAD` commit object ID.
    Commit(String),
    /// `HEAD` could not be verified as either a commit or an unborn branch.
    InspectionFailed(String),
}

/// Complete non-mutating inspection snapshot of a Git repository.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GitRepoSnapshot {
    pub is_git_repo: bool,
    pub repo_root: Option<PathBuf>,
    pub root_commit: Option<String>,
    pub current_branch: Option<String>,
    pub detached_head: bool,
    pub head_state: HeadInspectState,
    pub head_sha: Option<String>,
    pub head_short: Option<String>,
    /// Fetch remote URLs (`remote_name -> fetch_url`).
    pub remotes: BTreeMap<String, String>,
    /// Effective SINGLE push remote URLs (`remote_name -> push_url`, populated ONLY
    /// when a remote resolves to exactly one push destination; R8-08).
    pub push_remotes: BTreeMap<String, String>,
    /// Structured list of ALL push URLs per remote (`remote_name -> Vec<raw_push_url>`),
    /// kept separate so secondary push URLs can be individually sanitized and multi-URL
    /// remotes can be rejected BEFORE authorization or display (R8-08).
    pub push_remote_urls: BTreeMap<String, Vec<String>>,
    pub worktree_entries: Vec<WorktreeEntry>,
    /// Populated whenever a mandatory Git inspection command failed or timed out (B05).
    /// Fail-closed: checkpoints and publication refuse to proceed while `Some`.
    pub inspection_error: Option<String>,
}

impl GitRepoSnapshot {
    /// Computes a deterministic repository identity combining root commit (if
    /// history exists) and canonical repository root path.
    pub fn repo_identity(&self) -> String {
        let root_str = self
            .repo_root
            .as_deref()
            .map(normalize_path_identity)
            .unwrap_or_default();
        match self.root_commit.as_deref() {
            Some(commit) if !commit.is_empty() => format!("git:{commit}:{root_str}"),
            _ => format!("path:{root_str}"),
        }
    }

    /// Returns true when `remote_name` resolves to multiple push destinations (ambiguous
    /// for single-destination automated publication; R8-08).
    pub fn has_multiple_push_urls(&self, remote_name: &str) -> bool {
        self.push_remote_urls
            .get(remote_name)
            .is_some_and(|urls| urls.len() > 1)
    }

    /// Returns individually credential-sanitized push destinations for `remote_name` (R8-08).
    pub fn sanitized_push_urls(&self, remote_name: &str) -> Vec<String> {
        if let Some(urls) = self.push_remote_urls.get(remote_name) {
            return urls.iter().map(|u| normalize_remote_identity(u)).collect();
        }
        self.remotes
            .get(remote_name)
            .map(|u| vec![normalize_remote_identity(u)])
            .unwrap_or_default()
    }

    /// Returns the effective SINGLE push destination URL for `remote_name` (strictly
    /// using `git remote get-url --push --all` resolution; returns `None` when multiple
    /// push destinations exist so callers NEVER authorize an ambiguous multi-URL remote; R8-08).
    pub fn effective_push_url(&self, remote_name: &str) -> Option<&str> {
        if self.has_multiple_push_urls(remote_name) {
            return None;
        }
        self.push_remotes
            .get(remote_name)
            .or_else(|| self.remotes.get(remote_name))
            .map(String::as_str)
    }

    pub fn is_dirty(&self) -> bool {
        !self.worktree_entries.is_empty()
    }
}

/// Inspects `workspace` without mutating any repository state.
pub fn inspect_repository(workspace: &Path, timeout_secs: u64) -> GitRepoSnapshot {
    inspect_repository_cancellable(workspace, timeout_secs, None)
}

/// Inspects `workspace` without mutating any repository state, honoring cooperative cancellation (W01/W07).
pub fn inspect_repository_cancellable(
    workspace: &Path,
    timeout_secs: u64,
    cancel: Option<&CancellationToken>,
) -> GitRepoSnapshot {
    let timeout = Duration::from_secs(timeout_secs.clamp(5, MAX_GIT_TIMEOUT_SECS));
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return GitRepoSnapshot {
            inspection_error: Some("Git inspection cancelled".to_owned()),
            ..GitRepoSnapshot::default()
        };
    }
    let top = match run_git_cancellable(
        workspace,
        &["rev-parse", "--show-toplevel"],
        timeout,
        cancel,
    ) {
        Ok(o) => o,
        Err(err) if cancel.is_some_and(CancellationToken::is_cancelled) => {
            return GitRepoSnapshot {
                inspection_error: Some(err),
                ..GitRepoSnapshot::default()
            };
        }
        Err(_) => return GitRepoSnapshot::default(),
    };
    if !top.success {
        return GitRepoSnapshot::default();
    }
    let root_raw = top.stdout.trim();
    if root_raw.is_empty() {
        return GitRepoSnapshot::default();
    }
    let root_path = PathBuf::from(root_raw);
    let repo_root = root_path.canonicalize().unwrap_or(root_path);
    let mut inspection_errors: Vec<String> = Vec::new();

    // R8-07: Distinguish established HEAD commit, POSITIVELY confirmed unborn branch,
    // and failed HEAD inspection! Never flatten a transient HEAD error into an empty tree!
    let head_state = match run_git_cancellable(
        &repo_root,
        &["rev-parse", "--verify", "HEAD"],
        timeout,
        cancel,
    ) {
        Ok(o) if o.success => {
            let sha = o.stdout.trim();
            if sha.is_empty() {
                let err = "git rev-parse --verify HEAD succeeded with empty output".to_owned();
                inspection_errors.push(err.clone());
                HeadInspectState::InspectionFailed(err)
            } else {
                HeadInspectState::Commit(sha.to_owned())
            }
        }
        Ok(o) => {
            // R9-15: Confirm unborn branch POSITIVELY using subprocess exit statuses:
            // 1. `rev-parse --verify HEAD` exited with 128 (missing revision) + missing-HEAD text,
            // 2. `symbolic-ref --quiet HEAD` exited 0 returning `refs/heads/...`, AND
            // 3. `show-ref --verify --quiet <symref>` exited with EXACT code `Some(1)` and empty
            //    stderr (ordinary ref absence, NEVER corrupt refs/locks/fatal exit 128!).
            let err_low = o.combined_error().to_ascii_lowercase();
            let missing_head_msg = err_low.contains("needed a single revision")
                || err_low.contains("not a valid object name")
                || err_low.contains("unknown revision");
            let confirmed_unborn = o.exit_code == Some(128)
                && missing_head_msg
                && confirm_unborn_head_via_git(&repo_root, timeout, cancel);
            if confirmed_unborn {
                HeadInspectState::Unborn
            } else {
                let err = format!("git rev-parse --verify HEAD failed: {}", o.combined_error());
                inspection_errors.push(err.clone());
                HeadInspectState::InspectionFailed(err)
            }
        }
        Err(err) => {
            let msg = format!("git rev-parse --verify HEAD error: {err}");
            inspection_errors.push(msg.clone());
            HeadInspectState::InspectionFailed(msg)
        }
    };
    let head_sha = match &head_state {
        HeadInspectState::Commit(sha) => Some(sha.clone()),
        _ => None,
    };
    let head_short = head_sha
        .as_deref()
        .map(|s| s.chars().take(12).collect::<String>());

    let root_commit = if head_sha.is_some() {
        match run_git_cancellable(
            &repo_root,
            &["rev-list", "--max-parents=0", "HEAD"],
            timeout,
            cancel,
        ) {
            Ok(o) if o.success => o
                .stdout
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_owned),
            Ok(o) => {
                inspection_errors.push(format!("git rev-list root failed: {}", o.combined_error()));
                None
            }
            Err(e) => {
                inspection_errors.push(format!("git rev-list root error: {e}"));
                None
            }
        }
    } else {
        None
    };

    let branch_out = run_git_cancellable(
        &repo_root,
        &["symbolic-ref", "--short", "HEAD"],
        timeout,
        cancel,
    )
    .ok();
    let (current_branch, detached_head) = match branch_out {
        Some(o) if o.success && !o.stdout.trim().is_empty() => {
            (Some(o.stdout.trim().to_owned()), false)
        }
        _ => (None, head_sha.is_some()),
    };

    let mut remotes = BTreeMap::new();
    let mut push_remotes = BTreeMap::new();
    let mut push_remote_urls: BTreeMap<String, Vec<String>> = BTreeMap::new();
    match run_git_cancellable(&repo_root, &["remote"], timeout, cancel) {
        Ok(rem_out) if rem_out.success => {
            for name in rem_out
                .stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
            {
                if let Ok(url_out) =
                    run_git_cancellable(&repo_root, &["remote", "get-url", name], timeout, cancel)
                    && url_out.success
                {
                    let url = url_out.stdout.trim();
                    if !url.is_empty() {
                        remotes.insert(name.to_owned(), url.to_owned());
                    }
                }
                match run_git_cancellable(
                    &repo_root,
                    &["remote", "get-url", "--push", "--all", name],
                    timeout,
                    cancel,
                ) {
                    Ok(push_out) if push_out.success => {
                        let urls: Vec<String> = push_out
                            .stdout
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .map(str::to_owned)
                            .collect();
                        if !urls.is_empty() {
                            if urls.len() == 1 {
                                push_remotes.insert(name.to_owned(), urls[0].clone());
                            }
                            // R8-08: Keep push URLs as structured separate entries (NEVER join
                            // multiple raw push URLs with `" + "` where secondary credentials
                            // could evade single-URI sanitization!).
                            push_remote_urls.insert(name.to_owned(), urls);
                        }
                    }
                    Ok(push_out) => {
                        inspection_errors.push(format!(
                            "git remote get-url --push {name} failed: {}",
                            push_out.combined_error()
                        ));
                    }
                    Err(e) => {
                        inspection_errors
                            .push(format!("git remote get-url --push {name} error: {e}"));
                    }
                }
            }
        }
        Ok(rem_out) => {
            inspection_errors.push(format!("git remote failed: {}", rem_out.combined_error()));
        }
        Err(e) => {
            inspection_errors.push(format!("git remote error: {e}"));
        }
    }

    let worktree_entries = match run_git_cancellable(
        &repo_root,
        &[
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v2",
            "-z",
            "-uall",
        ],
        timeout,
        cancel,
    ) {
        Ok(o) if o.success => parse_porcelain_v2_z(&o.stdout_bytes),
        Ok(o) => {
            inspection_errors.push(format!("git status failed: {}", o.combined_error()));
            Vec::new()
        }
        Err(e) => {
            inspection_errors.push(format!("git status error: {e}"));
            Vec::new()
        }
    };

    let inspection_error = (!inspection_errors.is_empty()).then(|| inspection_errors.join("; "));
    GitRepoSnapshot {
        is_git_repo: true,
        repo_root: Some(repo_root),
        root_commit,
        current_branch,
        detached_head,
        head_state,
        head_sha,
        head_short,
        remotes,
        push_remotes,
        push_remote_urls,
        worktree_entries,
        inspection_error,
    }
}

/// Captures a worktree content-fingerprint map for pre/post turn change attribution.
pub fn snapshot_worktree_fingerprints(
    workspace: &Path,
    snapshot: &GitRepoSnapshot,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    // N07: Never perform unbounded per-file fingerprinting on overflowed worktrees.
    if snapshot.worktree_entries.len() > MAX_TRACKED_BASELINE_PATHS {
        return map;
    }
    for entry in &snapshot.worktree_entries {
        let fp = file_fingerprint(workspace, snapshot.repo_root.as_deref(), &entry.path);
        map.insert(entry.path.clone(), fp);
    }
    map
}

/// The files of a worktree as they were at one moment, as far as they differ
/// from the commit it was on. Cheap enough to take after every check: one
/// look at the repository, and the contents of the changed files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorktreeState {
    head: Option<String>,
    files: BTreeMap<String, String>,
    /// Stands in for `files` when there are too many to follow one by one.
    digest: Option<String>,
}

/// `None` outside a repository, or when Git gave no answer.
pub fn worktree_state(workspace: &Path, timeout_secs: u64) -> Option<WorktreeState> {
    let snapshot = inspect_repository(workspace, timeout_secs);
    if !snapshot.is_git_repo || snapshot.inspection_error.is_some() {
        return None;
    }
    let digest = if snapshot.worktree_entries.len() > MAX_TRACKED_BASELINE_PATHS {
        Some(compute_workspace_implementation_digest(
            workspace,
            timeout_secs,
        )?)
    } else {
        None
    };
    Some(WorktreeState {
        files: snapshot_worktree_fingerprints(workspace, &snapshot),
        head: snapshot.head_sha,
        digest,
    })
}

/// The files that differ between two moments, whatever was committed in
/// between: committing a file does not change it. `None` when Git cannot say.
pub fn files_changed_between(
    workspace: &Path,
    before: &WorktreeState,
    after: &WorktreeState,
    timeout_secs: u64,
) -> Option<Vec<String>> {
    if before == after {
        return Some(Vec::new());
    }
    if before.digest.is_some() || after.digest.is_some() {
        return Some(if before.digest == after.digest {
            Vec::new()
        } else {
            vec![".".to_owned()]
        });
    }
    let snapshot = inspect_repository(workspace, timeout_secs);
    let root = snapshot.repo_root.as_deref()?;
    let mut candidates: BTreeSet<String> = before
        .files
        .keys()
        .chain(after.files.keys())
        .cloned()
        .collect();
    if before.head != after.head {
        let (Some(from), Some(to)) = (before.head.as_deref(), after.head.as_deref()) else {
            // The first commit: every file in it was untracked before.
            return Some(
                candidates
                    .into_iter()
                    .filter(|path| {
                        before.files.get(path).is_none_or(|known| {
                            *known != file_fingerprint(workspace, Some(root), path)
                        })
                    })
                    .collect(),
            );
        };
        let out = run_git_cancellable(
            root,
            &["diff", "--name-only", "--no-renames", "-z", from, to],
            Duration::from_secs(timeout_secs.clamp(5, MAX_GIT_TIMEOUT_SECS)),
            None,
        )
        .ok()
        .filter(|out| out.success)?;
        candidates.extend(
            out.stdout_bytes
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| normalize_git_rel_path(&String::from_utf8_lossy(path))),
        );
    }
    Some(
        candidates
            .into_iter()
            .filter(|path| {
                let now = after
                    .files
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| file_fingerprint(workspace, Some(root), path));
                // A file not listed before was as committed then.
                before.files.get(path).is_none_or(|known| *known != now)
            })
            .collect(),
    )
}

fn parse_porcelain_v2_z(raw: &[u8]) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let tokens: Vec<&[u8]> = raw.split(|&b| b == 0).filter(|t| !t.is_empty()).collect();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let rec = String::from_utf8_lossy(tokens[idx]);
        if let Some(rest) = rec.strip_prefix("? ") {
            entries.push(WorktreeEntry {
                path: normalize_git_rel_path(rest),
                staged: '?',
                unstaged: '?',
                untracked: true,
                unmerged: false,
            });
            idx += 1;
        } else if rec.starts_with("1 ") {
            // `1 XY sub mH mI mW hH hI path` (8 space-separated header fields before path)
            if let Some((xy, path)) = parse_v2_ordinary_record(&rec) {
                let mut chars = xy.chars();
                let staged = chars.next().unwrap_or('.');
                let unstaged = chars.next().unwrap_or('.');
                entries.push(WorktreeEntry {
                    path: normalize_git_rel_path(path),
                    staged,
                    unstaged,
                    untracked: false,
                    unmerged: false,
                });
            }
            idx += 1;
        } else if rec.starts_with("2 ") {
            // Rename/copy: `2 XY sub mH mI mW hH hI Xscore path\0origPath\0`
            if let Some((xy, path)) = parse_v2_rename_record(&rec) {
                let mut chars = xy.chars();
                let staged = chars.next().unwrap_or('.');
                let unstaged = chars.next().unwrap_or('.');
                entries.push(WorktreeEntry {
                    path: normalize_git_rel_path(path),
                    staged,
                    unstaged,
                    untracked: false,
                    unmerged: false,
                });
            }
            idx += 2; // Skip origPath token
        } else if rec.starts_with("u ") {
            // Unmerged: `u XY sub m1 m2 m3 mW h1 h2 h3 path` (10 header fields)
            if let Some((xy, path)) = parse_v2_unmerged_record(&rec) {
                let mut chars = xy.chars();
                let staged = chars.next().unwrap_or('U');
                let unstaged = chars.next().unwrap_or('U');
                entries.push(WorktreeEntry {
                    path: normalize_git_rel_path(path),
                    staged,
                    unstaged,
                    untracked: false,
                    unmerged: true,
                });
            }
            idx += 1;
        } else {
            idx += 1;
        }
    }
    entries
}

fn split_after_n_spaces(s: &str, n: usize) -> Option<(&str, &str)> {
    let mut count = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if ch == ' ' {
            count += 1;
            if count == n {
                return Some((&s[..byte_idx], &s[byte_idx + 1..]));
            }
        }
    }
    None
}

fn parse_v2_ordinary_record(rec: &str) -> Option<(&str, &str)> {
    let (header, path) = split_after_n_spaces(rec, 8)?;
    let xy = header.split(' ').nth(1)?;
    Some((xy, path))
}

fn parse_v2_rename_record(rec: &str) -> Option<(&str, &str)> {
    let (header, path) = split_after_n_spaces(rec, 9)?;
    let xy = header.split(' ').nth(1)?;
    Some((xy, path))
}

fn parse_v2_unmerged_record(rec: &str) -> Option<(&str, &str)> {
    let (header, path) = split_after_n_spaces(rec, 10)?;
    let xy = header.split(' ').nth(1)?;
    Some((xy, path))
}

// ---------------------------------------------------------------------------
// Staging Classification & Ownership Safety

/// Result of evaluating worktree ownership prior to staging a checkpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StagingPlan {
    /// Safe to stage strictly these verified agent-owned paths.
    Ready {
        agent_paths: Vec<String>,
        preserved_user_paths: Vec<String>,
    },
    /// Nothing owned by the agent needs to be committed.
    NothingToCommit { preserved_user_paths: Vec<String> },
    /// Ownership is ambiguous or unrelated staged changes exist — MUST pause!
    PausedAmbiguous {
        unrelated_staged: Vec<String>,
        ambiguous_paths: Vec<String>,
        unmerged_paths: Vec<String>,
        reason: String,
    },
}

/// Determines which files may be safely staged without touching unrelated user edits.
pub fn plan_checkpoint_staging(
    workspace: &Path,
    snapshot: &GitRepoSnapshot,
    tracker: &GitProvenanceTracker,
) -> StagingPlan {
    if tracker.provenance_overflow {
        return StagingPlan::PausedAmbiguous {
            unrelated_staged: Vec::new(),
            ambiguous_paths: Vec::new(),
            unmerged_paths: Vec::new(),
            reason: format!(
                "worktree provenance limit ({MAX_TRACKED_BASELINE_PATHS} paths) exceeded; clean untracked files or commit manually before automated checkpoints"
            ),
        };
    }
    let mut agent_paths = Vec::new();
    let mut preserved_user_paths = Vec::new();
    let mut unrelated_staged = Vec::new();
    let mut ambiguous_paths = Vec::new();
    let mut unmerged_paths = Vec::new();

    for entry in &snapshot.worktree_entries {
        if entry.unmerged {
            unmerged_paths.push(entry.path.clone());
            continue;
        }
        let is_agent_owned = tracker.agent_owned_paths.contains(&entry.path);
        if entry.has_staged_change() && !is_agent_owned {
            unrelated_staged.push(entry.path.clone());
            continue;
        }
        // 2.4.3: Untracked, unstaged `.ralph/` files are GoshCoder's own internal Ralph
        // loop state — NEVER stage/commit them, and NEVER treat them as ambiguous human
        // edits that block verified local checkpoints in repositories without `/.ralph/`
        // in `.gitignore`! Checked before `ambiguous_paths` and `is_agent_owned` so agent
        // checklist updates to `.ralph/<loop>.md` can neither leak into commits nor block
        // checkpoints (explicitly staged or tracked `.ralph/` files still fail safely above).
        let is_internal_ralph_untracked = entry.untracked
            && !entry.has_staged_change()
            && is_internal_ralph_rel_path(&entry.path);
        if is_internal_ralph_untracked {
            preserved_user_paths.push(entry.path.clone());
            continue;
        }
        // B01: Any worktree path explicitly marked ambiguous (e.g. human edit prior
        // to first agent mutation or interleaved human mutation) MUST ALWAYS pause
        // as ambiguous — never silently fall through to `preserved_user_paths`!
        if tracker.ambiguous_paths.contains(&entry.path) {
            ambiguous_paths.push(entry.path.clone());
            continue;
        }
        if is_agent_owned {
            // B01: Require absence of pre-existing baseline dirtiness, absence of
            // pre-edit intervening human-modification ambiguity, AND a matching
            // post-edit content fingerprint recorded when the agent tool wrote the file!
            if tracker.baseline_dirty.contains_key(&entry.path)
                || tracker.ambiguous_paths.contains(&entry.path)
            {
                ambiguous_paths.push(entry.path.clone());
            } else if let Some(expected_fp) = tracker.agent_expected_fingerprints.get(&entry.path) {
                let current_fp =
                    file_fingerprint(workspace, snapshot.repo_root.as_deref(), &entry.path);
                if &current_fp != expected_fp {
                    ambiguous_paths.push(entry.path.clone());
                } else {
                    agent_paths.push(entry.path.clone());
                }
            } else {
                ambiguous_paths.push(entry.path.clone());
            }
            continue;
        }
        // Not marked agent-owned. Check whether it is an unchanged pre-existing
        // dirty user file (preserve untouched) or an unexpected new modification
        // whose ownership cannot be safely established.
        if let Some(baseline_fp) = tracker.baseline_dirty.get(&entry.path) {
            let current_fp =
                file_fingerprint(workspace, snapshot.repo_root.as_deref(), &entry.path);
            if &current_fp == baseline_fp {
                preserved_user_paths.push(entry.path.clone());
            } else {
                // Pre-existing user dirty file changed concurrently — preserve safely,
                // do NOT stage it.
                preserved_user_paths.push(entry.path.clone());
            }
        } else if tracker.baseline_captured {
            // File became dirty after baseline without recorded agent ownership:
            // ownership cannot be safely established — pause and explain!
            ambiguous_paths.push(entry.path.clone());
        } else {
            // Baseline was never captured and agent never claimed this file: ambiguous!
            ambiguous_paths.push(entry.path.clone());
        }
    }

    if !unmerged_paths.is_empty() || !unrelated_staged.is_empty() || !ambiguous_paths.is_empty() {
        let mut reasons = Vec::new();
        if !unmerged_paths.is_empty() {
            reasons.push(format!(
                "unmerged conflict files: {}",
                unmerged_paths.join(", ")
            ));
        }
        if !unrelated_staged.is_empty() {
            reasons.push(format!(
                "unrelated staged changes in Git index: {}",
                unrelated_staged.join(", ")
            ));
        }
        if !ambiguous_paths.is_empty() {
            reasons.push(format!(
                "ambiguous file ownership (cannot confirm agent vs user edit): {}",
                ambiguous_paths.join(", ")
            ));
        }
        return StagingPlan::PausedAmbiguous {
            unrelated_staged,
            ambiguous_paths,
            unmerged_paths,
            reason: reasons.join("; "),
        };
    }

    if agent_paths.is_empty() {
        StagingPlan::NothingToCommit {
            preserved_user_paths,
        }
    } else {
        agent_paths.sort();
        agent_paths.dedup();
        StagingPlan::Ready {
            agent_paths,
            preserved_user_paths,
        }
    }
}

// ---------------------------------------------------------------------------
// Secret Scanner (Never logs or returns secret values!)

/// One detected secret finding without leaking the secret value itself.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretFinding {
    pub path: String,
    pub rule: String,
    pub line_number: usize,
}

impl fmt::Display for SecretFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{} ({})", self.path, self.line_number, self.rule)
    }
}

/// Scans unified Git diff output (added `+` lines and sensitive filenames) for secrets.
pub fn scan_unified_diff_for_secrets(diff_text: &str) -> Vec<SecretFinding> {
    let mut findings = Vec::new();
    let mut current_file = String::new();
    let mut line_no = 0usize;

    for raw_line in diff_text.lines() {
        if let Some(rest) = raw_line.strip_prefix("+++ b/") {
            current_file = rest.trim().to_owned();
            line_no = 0;
            if is_sensitive_credential_filename(&current_file) {
                findings.push(SecretFinding {
                    path: current_file.clone(),
                    rule: "sensitive-credential-filename".to_owned(),
                    line_number: 1,
                });
            }
            continue;
        }
        if raw_line.starts_with("@@ ") {
            // Parse `+start` hunk header if available
            if let Some(plus_part) = raw_line.split('+').nth(1) {
                let num_str = plus_part.split([',', ' ']).next().unwrap_or_default();
                line_no = num_str.parse::<usize>().unwrap_or(1).saturating_sub(1);
            }
            continue;
        }
        if raw_line.starts_with("+++") || raw_line.starts_with("---") {
            continue;
        }
        if let Some(added) = raw_line.strip_prefix('+') {
            line_no += 1;
            if let Some(rule) = detect_secret_in_line(added) {
                findings.push(SecretFinding {
                    path: if current_file.is_empty() {
                        "<staged-diff>".to_owned()
                    } else {
                        current_file.clone()
                    },
                    rule: rule.to_owned(),
                    line_number: line_no.max(1),
                });
            }
        } else if !raw_line.starts_with('-') {
            line_no += 1;
        }
    }
    findings
}

fn is_sensitive_credential_filename(path: &str) -> bool {
    let norm = normalize_git_rel_path(path).to_ascii_lowercase();
    let base = norm.rsplit('/').next().unwrap_or(&norm);
    matches!(
        base,
        ".env"
            | ".env.local"
            | ".env.production"
            | ".env.secret"
            | "auth.json"
            | "credentials.json"
            | "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
    ) || base.ends_with(".pem")
        || base.ends_with(".p12")
        || base.ends_with(".pfx")
}

fn detect_secret_in_line(line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let known_prefixes: [(&str, &str); 14] = [
        ("sk-ant-", "anthropic-api-key"),
        ("sk-proj-", "openai-project-key"),
        ("sk-or-v1-", "openrouter-api-key"),
        ("ghp_", "github-personal-token"),
        ("gho_", "github-oauth-token"),
        ("github_pat_", "github-fine-grained-pat"),
        ("xai-", "xai-api-key"),
        ("gsk_", "groq-api-key"),
        ("BEGIN PRIVATE KEY", "private-key-pem"),
        ("BEGIN RSA PRIVATE KEY", "rsa-private-key-pem"),
        ("BEGIN EC PRIVATE KEY", "ec-private-key-pem"),
        ("BEGIN OPENSSH PRIVATE KEY", "openssh-private-key"),
        ("BEGIN PGP PRIVATE KEY BLOCK", "pgp-private-key"),
        ("Authorization: Bearer ", "bearer-token-header"),
    ];
    for (needle, rule) in known_prefixes {
        if let Some(pos) = trimmed.find(needle) {
            // A prefix in prose, or before a placeholder (`Bearer $TOKEN`), is no secret: a
            // token follows one directly. PEM headers always are.
            let token = trimmed[pos + needle.len()..]
                .bytes()
                .take_while(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=' | b'~')
                })
                .count();
            if needle.starts_with("BEGIN ") || token >= 16 {
                return Some(rule);
            }
        }
    }
    // AWS Access Key ID: AKIA + 16 uppercase alphanumerics.
    if let Some(pos) = trimmed.find("AKIA") {
        let rest = &trimmed[pos + 4..];
        let count = rest
            .chars()
            .take(16)
            .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            .count();
        if count == 16 {
            return Some("aws-access-key-id");
        }
    }
    // Google API key: AIza + >=20 URL-safe chars.
    if let Some(pos) = trimmed.find("AIza") {
        let rest = &trimmed[pos + 4..];
        let count = rest
            .chars()
            .take(24)
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .count();
        if count >= 20 {
            return Some("google-api-key");
        }
    }
    // TypeSafe key (`ts-` followed by >= 20 alnum/dash/underscore chars).
    if let Some(pos) = trimmed.find("ts-") {
        let prev_ok = pos == 0
            || !trimmed[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if prev_ok {
            let rest = &trimmed[pos + 3..];
            let count = rest
                .chars()
                .take(24)
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                .count();
            if count >= 20 {
                return Some("typesafe-api-key");
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Checkpoint Execution & Publication Gates

/// Deterministic inputs for evaluating checkpoint and remote-publication gates.
#[derive(Clone, Debug, Default)]
pub struct GitGateContext {
    pub in_read_only_audit: bool,
    pub verification_passed: bool,
    pub failed_verification_checks: usize,
    pub advisor_required: bool,
    pub advisor_approval_valid: bool,
    pub open_blocking_findings: usize,
    pub pending_background_jobs: usize,
    pub is_hardening_release: bool,
    /// B03: Current task ID for binding verified checkpoints to the active mission.
    pub task_id: u64,
    /// B03: Current lifecycle phase (`implementation`, `hardening`, etc.).
    pub phase: String,
    /// B03: Verification evidence identity for the current verified tree.
    pub verification_fingerprint: Option<String>,
    /// B03: Advisor approval ID covering the current verified revision.
    pub advisor_approval_id: Option<String>,
    /// B03: Canonical `(mode, kind, oid, path_bytes)` implementation tree digest
    /// captured when passing verification executed and completed.
    pub verified_implementation_digest: Option<String>,
    /// B03/B06: Canonical `(mode, kind, oid, path_bytes)` implementation tree digest
    /// covered by the independent advisor approval, when applicable.
    pub approved_implementation_digest: Option<String>,
}

/// Outcome of a deterministic Git checkpoint, publication, or reconciliation action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GitOperationOutcome {
    Disabled,
    SkippedNotGitRepo,
    SkippedTriggerDisabled(GitCheckpointTrigger),
    SkippedNoChanges,
    SkippedDuplicateCheckpoint {
        existing_sha: String,
    },
    AlreadyPublished {
        commit_sha: String,
        remote: String,
        branch: String,
    },
    Committed {
        record: GitCheckpointRecord,
        preserved_user_paths: Vec<String>,
    },
    Published {
        record: GitPublicationRecord,
    },
    ReconciledAlreadyPublished {
        record: GitPublicationRecord,
    },
    PausedReadOnlyAudit,
    PausedVerificationRequired {
        reason: String,
    },
    PausedAmbiguousOwnership {
        reason: String,
        unrelated_staged: Vec<String>,
        ambiguous_paths: Vec<String>,
    },
    PausedSecretsDetected {
        findings: Vec<SecretFinding>,
    },
    BlockedPublicationGates {
        reasons: Vec<String>,
    },
    PausedUnauthorizedDestination {
        reason: String,
    },
    PausedRemoteDiverged {
        local_sha: String,
        remote_sha: String,
        remote: String,
        branch: String,
    },
    Failed {
        reason: String,
        auth_failure: bool,
        local_work_preserved: bool,
    },
}

impl GitOperationOutcome {
    pub fn summary(&self) -> String {
        match self {
            Self::Disabled => "Git automation is in Manual mode".to_owned(),
            Self::SkippedNotGitRepo => "Workspace is not a Git repository".to_owned(),
            Self::SkippedTriggerDisabled(t) => {
                format!("Git checkpoint trigger {:?} is disabled", t.as_str())
            }
            Self::SkippedNoChanges => "No verified agent changes to checkpoint".to_owned(),
            Self::SkippedDuplicateCheckpoint { existing_sha } => {
                format!("Checkpoint already recorded at {existing_sha}")
            }
            Self::AlreadyPublished {
                commit_sha,
                remote,
                branch,
            } => format!("Already published {commit_sha} to {remote}/{branch}"),
            Self::Committed {
                record,
                preserved_user_paths,
            } => {
                let kind = if record.verified {
                    "verified checkpoint"
                } else {
                    "intermediate local checkpoint"
                };
                if preserved_user_paths.is_empty() {
                    format!(
                        "Committed {kind} {} on {} ({} files)",
                        record.short_sha, record.branch, record.files_committed
                    )
                } else {
                    format!(
                        "Committed {kind} {} on {} ({} files; preserved {} unrelated user files)",
                        record.short_sha,
                        record.branch,
                        record.files_committed,
                        preserved_user_paths.len()
                    )
                }
            }
            Self::Published { record } => format!(
                "Published {} to {}/{}",
                record.short_sha, record.remote_name, record.destination_branch
            ),
            Self::ReconciledAlreadyPublished { record } => format!(
                "Reconciled interrupted push: {} is already live on {}/{}",
                record.short_sha, record.remote_name, record.destination_branch
            ),
            Self::PausedReadOnlyAudit => {
                "Paused Git write: read-only Independent Audit restrictions are active".to_owned()
            }
            Self::PausedVerificationRequired { reason } => {
                format!("Paused Git checkpoint: {reason}")
            }
            Self::PausedAmbiguousOwnership { reason, .. } => {
                format!("Paused Git checkpoint (ownership safety): {reason}")
            }
            Self::PausedSecretsDetected { findings } => format!(
                "Blocked Git operation: {} potential secret(s) detected ({})",
                findings.len(),
                findings
                    .iter()
                    .take(3)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::BlockedPublicationGates { reasons } => {
                format!("Blocked remote publication: {}", reasons.join("; "))
            }
            Self::PausedUnauthorizedDestination { reason } => {
                format!("Blocked remote publication (unauthorized): {reason}")
            }
            Self::PausedRemoteDiverged {
                local_sha,
                remote_sha,
                remote,
                branch,
            } => format!(
                "Paused remote publication: {remote}/{branch} ({remote_sha}) has diverged from local HEAD ({local_sha}); local work preserved (never force-pushing)"
            ),
            Self::Failed { reason, .. } => {
                format!("Git operation failed (local work preserved): {reason}")
            }
        }
    }
}

/// Evaluates whether all mandatory remote-publication gates are satisfied.
///
/// Pure deterministic Rust — zero Jev calls and zero extra advisor calls.
pub fn evaluate_publication_gates(
    settings: &GitAutomationSettings,
    repo: &GitRepoSnapshot,
    state: &GitAutomationState,
    gate: &GitGateContext,
    explicit_manual_publish: bool,
) -> Result<AuthorizedGitRepository, Box<GitOperationOutcome>> {
    if !repo.is_git_repo {
        return Err(Box::new(GitOperationOutcome::SkippedNotGitRepo));
    }
    if let Some(err) = repo.inspection_error.as_ref() {
        return Err(Box::new(GitOperationOutcome::Failed {
            reason: format!("mandatory Git inspection failed: {err}"),
            auth_failure: false,
            local_work_preserved: true,
        }));
    }
    if gate.in_read_only_audit {
        return Err(Box::new(GitOperationOutcome::PausedReadOnlyAudit));
    }
    if !explicit_manual_publish && settings.mode != GitAutomationMode::VerifiedPublish {
        return Err(Box::new(GitOperationOutcome::Disabled));
    }
    let Some(auth) = settings
        .find_authorization_for_gate(repo, gate.is_hardening_release)
        .cloned()
    else {
        return Err(Box::new(GitOperationOutcome::PausedUnauthorizedDestination {
            reason: "no explicit repository/remote/push-URL/branch publication authorization configured for this repository".to_owned(),
        }));
    };
    if !auth.is_valid_for_publish() {
        return Err(Box::new(
            GitOperationOutcome::PausedUnauthorizedDestination {
                reason: format!(
                    "remote publication is not enabled for {}/{}",
                    auth.remote_name, auth.destination_branch
                ),
            },
        ));
    }

    let mut blocked = Vec::new();
    if auth.require_verification
        && (!gate.verification_passed || gate.failed_verification_checks > 0)
    {
        blocked.push("required verification checks have not passed".to_owned());
    }
    if auth.require_advisor_approval && gate.advisor_required && !gate.advisor_approval_valid {
        blocked.push("required advisor approval is missing or stale for this revision".to_owned());
    }
    if gate.open_blocking_findings > 0 {
        blocked.push(format!(
            "{} unresolved blocking audit finding(s) remain open",
            gate.open_blocking_findings
        ));
    }
    if gate.pending_background_jobs > 0 {
        blocked.push(format!(
            "{} mandatory background verification job(s) are still active or unconfirmed",
            gate.pending_background_jobs
        ));
    }
    // B03: Bind publication STRICTLY to a verified GoshCoder checkpoint matching HEAD,
    // non-zero task identity, phase, implementation tree, and non-empty verification &
    // advisor approval evidence (missing/legacy empty fields CANNOT authorize automated publish!).
    match state.last_checkpoint.as_ref() {
        Some(cp) if repo.head_sha.as_deref() == Some(cp.commit_sha.as_str()) => {
            if !cp.verified {
                blocked.push(
                    "HEAD is an unverified intermediate local checkpoint and cannot be published until verified"
                        .to_owned(),
                );
            }
            if !explicit_manual_publish {
                if cp.tree_hash.trim().is_empty() {
                    blocked.push(format!(
                        "HEAD checkpoint {} is missing a verified tree hash identity",
                        cp.short_sha
                    ));
                }
                if gate.task_id == 0 || cp.task_id == 0 {
                    blocked.push(format!(
                        "HEAD checkpoint {} lacks a valid active task identity (cp={}, active={})",
                        cp.short_sha, cp.task_id, gate.task_id
                    ));
                } else if cp.task_id != gate.task_id {
                    blocked.push(format!(
                        "HEAD checkpoint {} belongs to an earlier task ({}) rather than active task {}",
                        cp.short_sha, cp.task_id, gate.task_id
                    ));
                }
                if gate.is_hardening_release && !cp.phase.eq_ignore_ascii_case("hardening") {
                    blocked.push(format!(
                        "HEAD checkpoint {} was recorded in phase {:?} rather than hardening",
                        cp.short_sha, cp.phase
                    ));
                }
                if auth.require_verification {
                    match (
                        gate.verification_fingerprint.as_deref().map(str::trim),
                        cp.verification_fingerprint.as_deref().map(str::trim),
                    ) {
                        (Some(req_fp), Some(cp_fp)) if !req_fp.is_empty() && !cp_fp.is_empty() => {
                            if req_fp != cp_fp {
                                blocked.push(
                                    "HEAD checkpoint verification evidence does not match the current verification fingerprint"
                                        .to_owned(),
                                );
                            }
                        }
                        _ => {
                            blocked.push(
                                "HEAD checkpoint is missing a bound verification fingerprint for the current verified tree"
                                    .to_owned(),
                            );
                        }
                    }
                }
                if auth.require_advisor_approval && gate.advisor_required {
                    match (
                        gate.advisor_approval_id.as_deref().map(str::trim),
                        cp.advisor_approval_id.as_deref().map(str::trim),
                    ) {
                        (Some(req_adv), Some(cp_adv))
                            if !req_adv.is_empty() && !cp_adv.is_empty() =>
                        {
                            if req_adv != cp_adv {
                                blocked.push(
                                    "HEAD checkpoint advisor approval does not match the current approval record"
                                        .to_owned(),
                                );
                            }
                        }
                        _ => {
                            blocked.push(
                                "HEAD checkpoint is missing a bound independent advisor approval identifier"
                                    .to_owned(),
                            );
                        }
                    }
                }
            } else {
                if gate.task_id > 0 && cp.task_id > 0 && cp.task_id != gate.task_id {
                    blocked.push(format!(
                        "HEAD checkpoint {} belongs to an earlier task ({}) rather than active task {}",
                        cp.short_sha, cp.task_id, gate.task_id
                    ));
                }
                if gate.is_hardening_release
                    && !cp.phase.is_empty()
                    && !cp.phase.eq_ignore_ascii_case("hardening")
                {
                    blocked.push(format!(
                        "HEAD checkpoint {} was recorded in phase {:?} rather than hardening",
                        cp.short_sha, cp.phase
                    ));
                }
            }
        }
        _ => {
            blocked.push(
                "HEAD does not match a verified GoshCoder checkpoint commit; only verified checkpoints are published. Create one first, or push with git yourself"
                    .to_owned(),
            );
        }
    }
    if repo.head_sha.is_none() {
        blocked.push("repository has no commits to publish".to_owned());
    }

    // Refuse publishing if unrelated staged changes or unmerged conflicts exist.
    let unrelated_staged: Vec<String> = repo
        .worktree_entries
        .iter()
        .filter(|e| {
            e.unmerged
                || (e.has_staged_change() && !state.provenance.agent_owned_paths.contains(&e.path))
        })
        .map(|e| e.path.clone())
        .collect();
    if !unrelated_staged.is_empty() {
        blocked.push(format!(
            "unrelated staged or unmerged files present: {}",
            unrelated_staged.join(", ")
        ));
    }

    // B04: Reject detached HEAD and require exact branch match (or authorized hardening FF).
    match repo.current_branch.as_deref() {
        None => {
            blocked.push(
                "repository is in detached HEAD state; automated publication requires an authorized branch"
                    .to_owned(),
            );
        }
        Some(cur_branch)
            if cur_branch != auth.destination_branch
                && !(gate.is_hardening_release && auth.allow_hardening_fast_forward) =>
        {
            blocked.push(format!(
                "current branch {cur_branch:?} does not match authorized destination branch {:?} (and hardening fast-forward is not authorized)",
                auth.destination_branch
            ));
        }
        Some(_) => {}
    }

    if !blocked.is_empty() {
        return Err(Box::new(GitOperationOutcome::BlockedPublicationGates {
            reasons: blocked,
        }));
    }
    Ok(auth)
}

/// Deterministically creates a local Git checkpoint commit when policy & gates allow.
#[allow(clippy::too_many_arguments)]
pub fn create_checkpoint(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &mut GitAutomationState,
    trigger: GitCheckpointTrigger,
    trigger_key: &str,
    proposed_message: Option<&str>,
    gate: &GitGateContext,
    allow_manual_in_manual_mode: bool,
    force_intermediate_opt_in: bool,
) -> GitOperationOutcome {
    create_checkpoint_cancellable(
        workspace,
        settings,
        state,
        trigger,
        trigger_key,
        proposed_message,
        gate,
        allow_manual_in_manual_mode,
        force_intermediate_opt_in,
        None,
    )
}

/// Cancellable variant of [`create_checkpoint`] honoring cooperative cancellation (W07).
#[allow(clippy::too_many_arguments)]
pub fn create_checkpoint_cancellable(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &mut GitAutomationState,
    trigger: GitCheckpointTrigger,
    trigger_key: &str,
    proposed_message: Option<&str>,
    gate: &GitGateContext,
    allow_manual_in_manual_mode: bool,
    force_intermediate_opt_in: bool,
    cancel: Option<&CancellationToken>,
) -> GitOperationOutcome {
    if gate.in_read_only_audit {
        return GitOperationOutcome::PausedReadOnlyAudit;
    }
    if settings.mode == GitAutomationMode::Manual && !allow_manual_in_manual_mode {
        return GitOperationOutcome::Disabled;
    }
    if !settings.triggers.allows(trigger) {
        return GitOperationOutcome::SkippedTriggerDisabled(trigger);
    }

    let timeout = Duration::from_secs(
        settings
            .command_timeout_seconds
            .clamp(5, MAX_GIT_TIMEOUT_SECS),
    );
    let snapshot =
        inspect_repository_cancellable(workspace, settings.command_timeout_seconds, cancel);
    if !snapshot.is_git_repo {
        if let Some(err) = snapshot.inspection_error {
            return GitOperationOutcome::Failed {
                reason: err,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
        return GitOperationOutcome::SkippedNotGitRepo;
    }
    if let Some(err) = snapshot.inspection_error.as_ref() {
        let reason = format!("mandatory Git inspection failed before checkpoint: {err}");
        state.last_failure = Some(reason.clone());
        return GitOperationOutcome::Failed {
            reason,
            auth_failure: false,
            local_work_preserved: true,
        };
    }
    let Some(repo_root) = snapshot.repo_root.as_deref() else {
        return GitOperationOutcome::SkippedNotGitRepo;
    };
    let Some(branch_name) = snapshot.current_branch.clone() else {
        let reason = "cannot create automated checkpoint on detached HEAD; checkout a branch first"
            .to_owned();
        state.last_failure = Some(reason.clone());
        return GitOperationOutcome::Failed {
            reason,
            auth_failure: false,
            local_work_preserved: true,
        };
    };

    let verified = gate.verification_passed && gate.failed_verification_checks == 0;
    let intermediate_allowed =
        settings.allow_intermediate_local_checkpoints || force_intermediate_opt_in;
    if !verified && !intermediate_allowed {
        return GitOperationOutcome::PausedVerificationRequired {
            reason: "verification has not passed and intermediate local checkpoints are disabled"
                .to_owned(),
        };
    }

    let (agent_paths, preserved_user_paths) =
        match plan_checkpoint_staging(workspace, &snapshot, &state.provenance) {
            StagingPlan::Ready {
                agent_paths,
                preserved_user_paths,
            } => (agent_paths, preserved_user_paths),
            StagingPlan::NothingToCommit { .. } => {
                if let Some(prev) = state.last_checkpoint.as_ref()
                    && !trigger_key.is_empty()
                    && prev.trigger_key == trigger_key
                {
                    return GitOperationOutcome::SkippedDuplicateCheckpoint {
                        existing_sha: prev.short_sha.clone(),
                    };
                }
                return GitOperationOutcome::SkippedNoChanges;
            }
            StagingPlan::PausedAmbiguous {
                unrelated_staged,
                ambiguous_paths,
                reason,
                ..
            } => {
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::PausedAmbiguousOwnership {
                    reason,
                    unrelated_staged,
                    ambiguous_paths,
                };
            }
        };

    // B02/B05: Snapshot each agent path's pre-commit entry in the user's REAL `.git/index`
    // and in `HEAD`, FAILING CLOSED on any inspection error (never converting errors into
    // absent entries) so after committing we NEVER overwrite concurrent user staging!
    let mut pre_real_index_entries: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut pre_head_tree_entries: BTreeMap<String, Option<String>> = BTreeMap::new();
    for p in &agent_paths {
        let idx_entry = match read_index_entry(repo_root, p, &[], timeout, cancel) {
            Ok(e) => e,
            Err(err) => {
                let reason = format!("pre-commit real index inspection failed for {p}: {err}");
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
        };
        pre_real_index_entries.insert(p.clone(), idx_entry);
        let head_entry = if let Some(parent_sha) = snapshot.head_sha.as_deref() {
            match read_tree_entry(repo_root, parent_sha, p, timeout, cancel) {
                Ok(e) => e,
                Err(err) => {
                    let reason = format!("pre-commit HEAD tree inspection failed for {p}: {err}");
                    state.last_failure = Some(reason.clone());
                    return GitOperationOutcome::Failed {
                        reason,
                        auth_failure: false,
                        local_work_preserved: true,
                    };
                }
            }
        } else {
            None
        };
        pre_head_tree_entries.insert(p.clone(), head_entry);
    }

    // B02: Build the checkpoint commit in an ISOLATED temporary index (`GIT_INDEX_FILE`)
    // so concurrent human `git add` staging into the real `.git/index` can NEVER leak
    // into the automated commit, and the user's real index stays untouched on abort!
    let temp_idx = TempIndexGuard::new();
    let idx_str = temp_idx.path.to_string_lossy().into_owned();
    let idx_env = [("GIT_INDEX_FILE", idx_str.as_str())];

    if let Some(parent_sha) = snapshot.head_sha.as_deref() {
        match run_git_with_env_cancellable(
            repo_root,
            &["read-tree", parent_sha],
            &idx_env,
            timeout,
            cancel,
        ) {
            Ok(o) if o.success => {}
            Ok(o) => {
                let reason = format!("git read-tree failed: {}", o.combined_error());
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
            Err(err) => {
                state.last_failure = Some(err.clone());
                return GitOperationOutcome::Failed {
                    reason: err,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
        }
    }

    // Stage ONLY the verified agent-owned paths into the isolated index (`add -A -- <paths>`
    // handles additions, edits, and deletions strictly limited to `agent_paths`).
    // Over stdin: Windows allows a command line of 32 KiB, which a few hundred
    // paths exceed.
    let mut add_paths = Vec::new();
    for p in &agent_paths {
        add_paths.extend_from_slice(p.as_bytes());
        add_paths.push(0);
    }
    match run_git_with_env_and_stdin_cancellable_inner(
        repo_root,
        &["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"],
        &idx_env,
        Some(&add_paths),
        timeout,
        cancel,
    )
    .0
    {
        Ok(o) if o.success => {}
        Ok(o) => {
            let reason = format!("isolated git add failed: {}", o.combined_error());
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
        Err(err) => {
            state.last_failure = Some(err.clone());
            return GitOperationOutcome::Failed {
                reason: err,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
    }

    // B02: Freeze-verify the ACTUAL staged blob content and path set inside the isolated
    // index against the approved `agent_expected_fingerprints` BEFORE `write-tree`!
    // Eliminates TOCTOU races if a user edits a file between validation and `git add`.
    let approved_set: BTreeSet<&str> = agent_paths.iter().map(String::as_str).collect();
    let changed_cmd: Vec<&str> = if snapshot.head_sha.is_some() {
        vec![
            "-c",
            "core.quotepath=false",
            "diff",
            "--cached",
            "--name-only",
            "-z",
        ]
    } else {
        vec!["-c", "core.quotepath=false", "ls-files", "-z"]
    };
    match run_git_with_env_cancellable(repo_root, &changed_cmd, &idx_env, timeout, cancel) {
        Ok(o) if o.success => {
            let unexpected: Vec<String> = o
                .stdout_bytes
                .split(|&b| b == 0)
                .filter(|t| !t.is_empty())
                .map(|t| normalize_git_rel_path(&String::from_utf8_lossy(t)))
                .filter(|p| !approved_set.contains(p.as_str()))
                .collect();
            if !unexpected.is_empty() {
                let reason = format!(
                    "isolated index contained unapproved path(s) (aborting checkpoint): {}",
                    unexpected.join(", ")
                );
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::PausedAmbiguousOwnership {
                    reason,
                    unrelated_staged: Vec::new(),
                    ambiguous_paths: unexpected,
                };
            }
        }
        Ok(o) => {
            let reason = format!("isolated index path check failed: {}", o.combined_error());
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
        Err(err) => {
            state.last_failure = Some(err.clone());
            return GitOperationOutcome::Failed {
                reason: err,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
    }

    let mut committed_blobs: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
    let mut drifted_paths = Vec::new();
    let mut mode_drifted_paths = Vec::new();
    for p in &agent_paths {
        let Some(expected_fp) = state.provenance.agent_expected_fingerprints.get(p) else {
            drifted_paths.push(p.clone());
            continue;
        };
        let staged_entry = match read_index_entry(repo_root, p, &idx_env, timeout, cancel) {
            Ok(e) => e,
            Err(err) => {
                state.last_failure = Some(err.clone());
                return GitOperationOutcome::Failed {
                    reason: err,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
        };
        match staged_entry
            .as_deref()
            .and_then(parse_ls_files_mode_and_sha)
        {
            Some((mode, blob_sha)) => {
                // R3-01 + B02: Independently verify BOTH:
                //  (1) the raw worktree bytes STILL match `expected_fp` (catching any concurrent
                //      human edit regardless of line endings), AND
                //  (2) the frozen Git-normalized blob OID in the isolated index matches
                //      `agent_expected_blob_hashes` (so Windows CRLF/LF `text=auto` or clean
                //      filters work cleanly without false drift!), falling back to raw blob
                //      SHA-256 comparison only when a legacy state lacks `agent_expected_blob_hashes`.
                let current_raw_fp = file_fingerprint(repo_root, Some(repo_root), p);
                if &current_raw_fp != expected_fp {
                    drifted_paths.push(p.clone());
                    continue;
                }
                // R7-16: Independently compare staged index mode against expected post-edit mode
                // on Unix where Git tracks executable bits, and ALWAYS verify symlink vs regular-file
                // type bits so an external mode/type mutation cannot slip into the checkpoint!
                let expected_mode_ok = if expected_fp.starts_with("l:") {
                    mode == "120000"
                } else if cfg!(unix) {
                    if expected_fp.starts_with("x:") {
                        mode == "100755"
                    } else if expected_fp.starts_with("f:") {
                        mode == "100644"
                    } else {
                        true
                    }
                } else {
                    matches!(mode.as_str(), "100644" | "100755")
                };
                if !expected_mode_ok {
                    mode_drifted_paths.push(p.clone());
                    continue;
                }
                let blob_matches = if let Some(expected_oid) =
                    state.provenance.agent_expected_blob_hashes.get(p)
                {
                    expected_oid == &blob_sha
                } else {
                    let blob_out = match run_git_cancellable(
                        repo_root,
                        &["cat-file", "blob", &blob_sha],
                        timeout,
                        cancel,
                    ) {
                        Ok(o) if o.success => o,
                        Ok(o) => {
                            let reason = format!(
                                "failed verifying frozen blob for {p}: {}",
                                o.combined_error()
                            );
                            state.last_failure = Some(reason.clone());
                            return GitOperationOutcome::Failed {
                                reason,
                                auth_failure: false,
                                local_work_preserved: true,
                            };
                        }
                        Err(err) => {
                            state.last_failure = Some(err.clone());
                            return GitOperationOutcome::Failed {
                                reason: err,
                                auth_failure: false,
                                local_work_preserved: true,
                            };
                        }
                    };
                    &bytes_fingerprint(&blob_out.stdout_bytes) == expected_fp
                };
                if !blob_matches {
                    drifted_paths.push(p.clone());
                } else {
                    committed_blobs.insert(p.clone(), Some((mode, blob_sha)));
                }
            }
            None => {
                if expected_fp != "missing" {
                    drifted_paths.push(p.clone());
                } else {
                    committed_blobs.insert(p.clone(), None);
                }
            }
        }
    }
    if !mode_drifted_paths.is_empty() || !drifted_paths.is_empty() {
        let mut all_ambiguous = mode_drifted_paths.clone();
        all_ambiguous.extend(drifted_paths.clone());
        all_ambiguous.sort();
        all_ambiguous.dedup();
        let reason = if !mode_drifted_paths.is_empty() && drifted_paths.is_empty() {
            format!(
                "staged file mode mismatch before commit froze ({})",
                mode_drifted_paths.join(", ")
            )
        } else {
            format!(
                "approved agent content changed concurrently before commit froze ({})",
                all_ambiguous.join(", ")
            )
        };
        state.last_failure = Some(reason.clone());
        return GitOperationOutcome::PausedAmbiguousOwnership {
            reason,
            unrelated_staged: Vec::new(),
            ambiguous_paths: all_ambiguous,
        };
    }

    // Build tree strictly from the frozen, validated isolated index (fail closed on error — B05!).
    let tree_hash =
        match run_git_with_env_cancellable(repo_root, &["write-tree"], &idx_env, timeout, cancel) {
            Ok(o) if o.success && !o.stdout.trim().is_empty() => o.stdout.trim().to_owned(),
            Ok(o) => {
                let reason = format!("isolated git write-tree failed: {}", o.combined_error());
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
            Err(err) => {
                state.last_failure = Some(err.clone());
                return GitOperationOutcome::Failed {
                    reason: err,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
        };

    // Guard against empty commits by comparing tree hash against HEAD^{tree}.
    if let Some(parent_sha) = snapshot.head_sha.as_deref() {
        let head_tree_spec = format!("{parent_sha}^{{tree}}");
        match run_git_cancellable(
            repo_root,
            &["rev-parse", "--verify", &head_tree_spec],
            timeout,
            cancel,
        ) {
            Ok(o) if o.success && o.stdout.trim() == tree_hash => {
                return GitOperationOutcome::SkippedNoChanges;
            }
            Ok(o) if !o.success => {
                let reason = format!("git rev-parse HEAD tree failed: {}", o.combined_error());
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
            Err(err) => {
                state.last_failure = Some(err.clone());
                return GitOperationOutcome::Failed {
                    reason: err,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
            _ => {}
        }
    }

    // Deduplicate against an identical tree hash + HEAD commit.
    if let Some(prev) = state.last_checkpoint.as_ref()
        && prev.tree_hash == tree_hash
        && snapshot.head_sha.as_deref() == Some(prev.commit_sha.as_str())
    {
        return GitOperationOutcome::SkippedDuplicateCheckpoint {
            existing_sha: prev.short_sha.clone(),
        };
    }

    // B05: Mandatory secret scan on the isolated staged diff — FAIL CLOSED on command error!
    if settings.secret_scanning {
        let diff_res = if snapshot.head_sha.is_some() {
            run_git_with_env_cancellable(
                repo_root,
                &[
                    "-c",
                    "core.quotepath=false",
                    "diff",
                    "--cached",
                    "--unified=0",
                ],
                &idx_env,
                timeout,
                cancel,
            )
        } else {
            run_git_with_env_cancellable(
                repo_root,
                &[
                    "-c",
                    "core.quotepath=false",
                    "diff",
                    "--cached",
                    "--root",
                    "--unified=0",
                ],
                &idx_env,
                timeout,
                cancel,
            )
        };
        let diff_stdout = match diff_res {
            Ok(o) if o.success => o.stdout,
            Ok(o) => {
                let reason = format!(
                    "mandatory secret-scan diff failed (aborting checkpoint): {}",
                    o.combined_error()
                );
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
            Err(err) => {
                let reason =
                    format!("mandatory secret-scan diff error (aborting checkpoint): {err}");
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
        };
        let mut findings = scan_unified_diff_for_secrets(&diff_stdout);
        // B05: Also scan every frozen staged blob directly + sensitive filename check so
        // binary-attributed or non-textual files cannot evade unified-diff secret scanning.
        for (path, entry) in &committed_blobs {
            let Some((_, blob_sha)) = entry else {
                continue;
            };
            if is_sensitive_credential_filename(path) {
                findings.push(SecretFinding {
                    path: path.clone(),
                    rule: "sensitive-credential-filename".to_owned(),
                    line_number: 1,
                });
                continue;
            }
            match run_git_cancellable(repo_root, &["cat-file", "blob", blob_sha], timeout, cancel) {
                Ok(bo) if bo.success => {
                    let text = String::from_utf8_lossy(&bo.stdout_bytes);
                    findings.extend(scan_raw_blob_for_secrets(path, &text));
                }
                Ok(bo) => {
                    let reason = format!(
                        "mandatory raw-blob secret scan failed for {path}: {}",
                        bo.combined_error()
                    );
                    state.last_failure = Some(reason.clone());
                    return GitOperationOutcome::Failed {
                        reason,
                        auth_failure: false,
                        local_work_preserved: true,
                    };
                }
                Err(err) => {
                    let reason =
                        format!("mandatory raw-blob secret scan errored for {path}: {err}");
                    state.last_failure = Some(reason.clone());
                    return GitOperationOutcome::Failed {
                        reason,
                        auth_failure: false,
                        local_work_preserved: true,
                    };
                }
            }
        }
        if !findings.is_empty() {
            state.last_failure = Some(format!(
                "secret scan blocked checkpoint ({} finding(s))",
                findings.len()
            ));
            return GitOperationOutcome::PausedSecretsDetected { findings };
        }
    }

    let subject = proposed_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if verified {
                format!(
                    "checkpoint({}): verified engineering progress",
                    trigger.as_str()
                )
            } else {
                format!("checkpoint({}): intermediate local work", trigger.as_str())
            }
        });
    let full_msg = if verified {
        format!(
            "{subject}\n\nGoshCoder-Checkpoint: verified\nGoshCoder-Trigger: {}",
            trigger.as_str()
        )
    } else {
        format!(
            "{subject}\n\nGoshCoder-Checkpoint: intermediate-unverified\nGoshCoder-Trigger: {}",
            trigger.as_str()
        )
    };

    // Create commit object directly from the validated isolated tree (`git commit-tree`)!
    let mut commit_args: Vec<&str> = vec!["commit-tree", &tree_hash];
    if let Some(parent_sha) = snapshot.head_sha.as_deref() {
        commit_args.push("-p");
        commit_args.push(parent_sha);
    }
    commit_args.push("-m");
    commit_args.push(&full_msg);
    let commit_sha = match run_git_cancellable(repo_root, &commit_args, timeout, cancel) {
        Ok(o) if o.success && !o.stdout.trim().is_empty() => o.stdout.trim().to_owned(),
        Ok(o) => {
            let reason = format!("git commit-tree failed: {}", o.combined_error());
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
        Err(err) => {
            state.last_failure = Some(err.clone());
            return GitOperationOutcome::Failed {
                reason: err,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
    };

    // Atomically CAS-advance the branch ref ONLY if it still points to `parent_sha`!
    let full_ref = format!("refs/heads/{branch_name}");
    let mut update_ref_args: Vec<&str> = vec!["update-ref", &full_ref, &commit_sha];
    if let Some(parent_sha) = snapshot.head_sha.as_deref() {
        update_ref_args.push(parent_sha);
    } else {
        update_ref_args.push("0000000000000000000000000000000000000000");
    }
    match run_git_cancellable(repo_root, &update_ref_args, timeout, cancel) {
        Ok(o) if o.success => {}
        Ok(o) => {
            let reason = format!(
                "branch ref changed concurrently before checkpoint commit could attach: {}",
                o.combined_error()
            );
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
        Err(err) => {
            state.last_failure = Some(err.clone());
            return GitOperationOutcome::Failed {
                reason: err,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
    }

    // B02: Synchronize committed agent paths into the user's real `.git/index` under an
    // EXCLUSIVE `.git/index.lock` transaction! While `.git/index.lock` is held, no concurrent
    // `git add` / `git update-index` can race between reading real index entries and replacing
    // `.git/index`, and any inspection failure aborts cleanly without touching `.git/index`!
    #[cfg(test)]
    invoke_pre_index_sync_test_hook(repo_root);
    let index_sync_warnings = sync_real_index_atomically(
        repo_root,
        &full_ref,
        &commit_sha,
        &agent_paths,
        &pre_real_index_entries,
        &pre_head_tree_entries,
        &committed_blobs,
        timeout,
        cancel,
    );

    let short_sha = commit_sha.chars().take(12).collect::<String>();
    let impl_tree_digest = compute_commit_implementation_tree_digest(
        repo_root,
        &commit_sha,
        settings.command_timeout_seconds,
    );
    // B03/R6-08: A checkpoint can ONLY be recorded as `verified = true` when BOTH its
    // verification digest and committed implementation tree digest are present, non-empty,
    // and match identically (NEVER treating `None` as a match!).
    let verified_matches_committed_tree = match (
        gate.verified_implementation_digest
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        impl_tree_digest
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        (Some(ver_dig), Some(commit_dig)) => ver_dig == commit_dig,
        _ => false,
    };
    let effective_verified = verified && verified_matches_committed_tree;
    let record = GitCheckpointRecord {
        commit_sha,
        short_sha,
        tree_hash,
        branch: branch_name,
        trigger: trigger.as_str().to_owned(),
        trigger_key: trigger_key.to_owned(),
        verified: effective_verified,
        message: subject,
        files_committed: agent_paths.len(),
        timestamp_ms: now_epoch_ms(),
        task_id: gate.task_id,
        phase: gate.phase.clone(),
        verification_fingerprint: if effective_verified {
            gate.verification_fingerprint.clone()
        } else {
            None
        },
        advisor_approval_id: gate.advisor_approval_id.clone(),
        implementation_tree_digest: impl_tree_digest,
    };
    state.provenance.clear_committed_paths(&agent_paths);
    state.last_checkpoint = Some(record.clone());
    state.last_failure = if index_sync_warnings.is_empty() {
        None
    } else {
        Some(format!(
            "checkpoint committed, but real-index sync had warning(s): {}",
            index_sync_warnings.join("; ")
        ))
    };
    state.checkpoints_in_task = state.checkpoints_in_task.saturating_add(1);

    GitOperationOutcome::Committed {
        record,
        preserved_user_paths,
    }
}

/// Reconciles an interrupted [`PendingGitPublication`] against the exact recorded
/// remote push URL without duplicating commits or misreporting success (B04, S15).
pub fn reconcile_pending_publication(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &mut GitAutomationState,
) -> Option<GitOperationOutcome> {
    reconcile_pending_publication_cancellable(workspace, settings, state, None)
}

/// Cancellable variant of [`reconcile_pending_publication`].
///
/// Returns `Some(...)` whenever reconciliation either confirms the pending push
/// landed OR encounters a blocking error / destination mismatch (preserving
/// `state.pending_publication` so an unresolved journal is NEVER overwritten!).
/// Returns `None` only when there is no pending publication OR the remote was
/// conclusively inspected and confirmed NOT to contain `pending.target_sha`.
pub fn reconcile_pending_publication_cancellable(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &mut GitAutomationState,
    cancel: Option<&CancellationToken>,
) -> Option<GitOperationOutcome> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    let pending = state.pending_publication.clone()?;
    let timeout = Duration::from_secs(
        settings
            .command_timeout_seconds
            .clamp(5, MAX_GIT_TIMEOUT_SECS),
    );
    let repo = inspect_repository_cancellable(workspace, settings.command_timeout_seconds, cancel);
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    if let Some(err) = repo.inspection_error {
        let reason = format!(
            "cannot reconcile pending publication {}: {err}",
            pending.target_sha.chars().take(12).collect::<String>()
        );
        state.last_failure = Some(reason.clone());
        return Some(GitOperationOutcome::Failed {
            reason,
            auth_failure: false,
            local_work_preserved: true,
        });
    }
    let Some(repo_root) = repo.repo_root.as_deref() else {
        return Some(GitOperationOutcome::SkippedNotGitRepo);
    };

    // S15: Validate complete repository identity and recorded push URL!
    if !pending.repo_id.is_empty() && pending.repo_id != repo.repo_identity() {
        let reason = format!(
            "pending publication repository identity mismatch (expected {}, got {})",
            pending.repo_id,
            repo.repo_identity()
        );
        state.last_failure = Some(reason.clone());
        return Some(GitOperationOutcome::PausedUnauthorizedDestination { reason });
    }
    let Some(actual_push_url) = repo.effective_push_url(&pending.remote_name) else {
        let reason = format!(
            "pending publication remote {:?} no longer has an effective push URL",
            pending.remote_name
        );
        state.last_failure = Some(reason.clone());
        return Some(GitOperationOutcome::PausedUnauthorizedDestination { reason });
    };
    let sanitized_actual_url = normalize_remote_identity(actual_push_url);
    let sanitized_pending_url = normalize_remote_identity(&pending.remote_url);
    if sanitized_actual_url != sanitized_pending_url {
        let reason = format!(
            "pending publication destination changed for remote {:?} (expected {}, got {})",
            pending.remote_name, sanitized_pending_url, sanitized_actual_url
        );
        state.last_failure = Some(reason.clone());
        return Some(GitOperationOutcome::PausedUnauthorizedDestination { reason });
    }

    // B04 + S15 + R6-11: Use the freshly verified transient transport URL `actual_push_url`
    // ONLY at execution time; NEVER persist or display raw credential-bearing URLs!
    let remote_ref = format!("refs/heads/{}", pending.destination_branch);
    let ls = match run_git_cancellable(
        repo_root,
        &["ls-remote", actual_push_url, &remote_ref],
        timeout,
        cancel,
    ) {
        Ok(o) if o.success => o,
        Ok(o) => {
            let err_text = scrub_git_url_credentials(
                &o.combined_error(),
                actual_push_url,
                &sanitized_actual_url,
            );
            let auth_fail = is_git_auth_error(&err_text);
            let reason = format!(
                "failed reconciling pending publication against {sanitized_actual_url}: {err_text}"
            );
            state.last_failure = Some(reason.clone());
            return Some(GitOperationOutcome::Failed {
                reason,
                auth_failure: auth_fail,
                local_work_preserved: true,
            });
        }
        Err(err) => {
            let err_clean = scrub_git_url_credentials(&err, actual_push_url, &sanitized_actual_url);
            let reason = format!(
                "error reconciling pending publication against {sanitized_actual_url}: {err_clean}"
            );
            state.last_failure = Some(reason.clone());
            return Some(GitOperationOutcome::Failed {
                reason,
                auth_failure: false,
                local_work_preserved: true,
            });
        }
    };
    let remote_sha = parse_ls_remote_sha(&ls.stdout);
    if let Some(rsha) = remote_sha {
        let already_landed = if rsha == pending.target_sha {
            true
        } else {
            // S15 + R6-11: Fetch from the verified transient transport URL `actual_push_url`!
            match run_git_cancellable(
                repo_root,
                &["fetch", "--no-tags", actual_push_url, &remote_ref],
                timeout,
                cancel,
            ) {
                Ok(o) if o.success => {
                    is_ancestor_cancellable(repo_root, &pending.target_sha, &rsha, timeout, cancel)
                }
                Ok(o) => {
                    let err_text = scrub_git_url_credentials(
                        &o.combined_error(),
                        actual_push_url,
                        &sanitized_actual_url,
                    );
                    let auth_fail = is_git_auth_error(&err_text);
                    let reason = format!(
                        "failed fetching {sanitized_actual_url} during pending publication reconciliation: {err_text}"
                    );
                    state.last_failure = Some(reason.clone());
                    return Some(GitOperationOutcome::Failed {
                        reason,
                        auth_failure: auth_fail,
                        local_work_preserved: true,
                    });
                }
                Err(err) => {
                    let err_clean =
                        scrub_git_url_credentials(&err, actual_push_url, &sanitized_actual_url);
                    let reason = format!(
                        "error fetching {sanitized_actual_url} during pending publication reconciliation: {err_clean}"
                    );
                    state.last_failure = Some(reason.clone());
                    return Some(GitOperationOutcome::Failed {
                        reason,
                        auth_failure: false,
                        local_work_preserved: true,
                    });
                }
            }
        };
        if already_landed {
            let record = GitPublicationRecord {
                commit_sha: pending.target_sha.clone(),
                short_sha: pending.target_sha.chars().take(12).collect(),
                remote_name: pending.remote_name.clone(),
                remote_url: sanitized_actual_url,
                destination_branch: pending.destination_branch.clone(),
                fast_forwarded_from_branch: (pending.source_branch != pending.destination_branch)
                    .then_some(pending.source_branch.clone()),
                timestamp_ms: now_epoch_ms(),
            };
            state.last_published = Some(record.clone());
            state.pending_publication = None;
            state.last_failure = None;
            state.publications_in_task = state.publications_in_task.saturating_add(1);
            return Some(GitOperationOutcome::ReconciledAlreadyPublished { record });
        }
    }
    None
}

/// Publishes verified commits to an explicitly authorized remote destination.
///
/// The `persist_before_push` hook is invoked right after journaling
/// `PendingGitPublication { stage: Pushing }` so crashes mid-push can be
/// reconciled safely on restart. If persistence fails, publication aborts
/// cleanly BEFORE invoking `git push` (S15).
#[allow(clippy::too_many_arguments)]
pub fn publish_verified_changes(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &mut GitAutomationState,
    gate: &GitGateContext,
    explicit_manual_publish: bool,
    dry_run: bool,
    persist_before_push: impl FnMut(&GitAutomationState) -> Result<(), String>,
) -> GitOperationOutcome {
    publish_verified_changes_cancellable(
        workspace,
        settings,
        state,
        gate,
        explicit_manual_publish,
        dry_run,
        None,
        persist_before_push,
    )
}

/// Cancellable variant of [`publish_verified_changes`] honoring cooperative cancellation (W07).
#[allow(clippy::too_many_arguments)]
pub fn publish_verified_changes_cancellable(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &mut GitAutomationState,
    gate: &GitGateContext,
    explicit_manual_publish: bool,
    dry_run: bool,
    cancel: Option<&CancellationToken>,
    mut persist_before_push: impl FnMut(&GitAutomationState) -> Result<(), String>,
) -> GitOperationOutcome {
    // First reconcile any interrupted previous push!
    if let Some(reconciled) =
        reconcile_pending_publication_cancellable(workspace, settings, state, cancel)
    {
        return reconciled;
    }

    let timeout = Duration::from_secs(
        settings
            .command_timeout_seconds
            .clamp(5, MAX_GIT_TIMEOUT_SECS),
    );
    let repo = inspect_repository_cancellable(workspace, settings.command_timeout_seconds, cancel);
    let auth =
        match evaluate_publication_gates(settings, &repo, state, gate, explicit_manual_publish) {
            Ok(auth) => auth,
            Err(blocked) => {
                state.last_failure = Some(blocked.summary());
                return *blocked;
            }
        };

    let Some(repo_root) = repo.repo_root.as_deref() else {
        return GitOperationOutcome::SkippedNotGitRepo;
    };
    let Some(head_sha) = repo.head_sha.clone() else {
        return GitOperationOutcome::BlockedPublicationGates {
            reasons: vec!["no HEAD commit to publish".to_owned()],
        };
    };
    let Some(resolved_push_url) = repo
        .effective_push_url(&auth.remote_name)
        .map(str::to_owned)
    else {
        let reason = format!(
            "authorized remote {:?} no longer resolves to an unambiguous push URL",
            auth.remote_name
        );
        state.last_failure = Some(reason.clone());
        return GitOperationOutcome::PausedUnauthorizedDestination { reason };
    };
    // S15: NEVER silently overwrite an unresolved pending publication targeting a DIFFERENT
    // commit, destination branch, or remote URL! Preserve the existing journal until it is
    // reconciled or explicitly resolved!
    if let Some(existing_pending) = state.pending_publication.as_ref() {
        let same_target = existing_pending.target_sha == head_sha
            && existing_pending.destination_branch == auth.destination_branch
            && normalize_remote_identity(&existing_pending.remote_url)
                == normalize_remote_identity(&resolved_push_url);
        if !same_target {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                let reason = "publication cancelled".to_owned();
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
            // The reconciliation above asked the remote, and the commit is
            // not there: that push came to nothing, and HEAD has moved on.
            state.pending_publication = None;
        }
    }
    // B03: Confirm `HEAD^{tree}` still matches the verified checkpoint's recorded tree hash.
    if let Some(cp) = state.last_checkpoint.as_ref()
        && cp.commit_sha == head_sha
        && !cp.tree_hash.is_empty()
    {
        let head_tree_spec = format!("{head_sha}^{{tree}}");
        match run_git_cancellable(
            repo_root,
            &["rev-parse", "--verify", &head_tree_spec],
            timeout,
            cancel,
        ) {
            Ok(o) if o.success && o.stdout.trim() == cp.tree_hash => {}
            Ok(o) if o.success => {
                let reason =
                    "HEAD tree hash no longer matches verified checkpoint record".to_owned();
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::BlockedPublicationGates {
                    reasons: vec![reason],
                };
            }
            Ok(o) => {
                let reason = format!("HEAD tree verification failed: {}", o.combined_error());
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
            Err(err) => {
                state.last_failure = Some(err.clone());
                return GitOperationOutcome::Failed {
                    reason: err,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
        }
        // B03/B06/R6-08: Confirm the frozen HEAD commit's canonical `(mode, kind, oid, path)`
        // tree digest exists and matches the checkpoint record AND every required verification
        // and independent-approval digest (NEVER treating missing `None` digests as matches!).
        let head_impl_digest = compute_commit_implementation_tree_digest(
            repo_root,
            &head_sha,
            settings.command_timeout_seconds,
        );
        let Some(ref head_dig) = head_impl_digest else {
            let reason =
                "failed computing HEAD canonical implementation tree digest before publication"
                    .to_owned();
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::BlockedPublicationGates {
                reasons: vec![reason],
            };
        };
        if cp
            .implementation_tree_digest
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            != Some(head_dig.as_str())
        {
            let reason =
                "HEAD implementation tree digest is missing from or differs from verified checkpoint record"
                    .to_owned();
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::BlockedPublicationGates {
                reasons: vec![reason],
            };
        }
        if !explicit_manual_publish {
            if auth.require_verification
                && gate
                    .verified_implementation_digest
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    != Some(head_dig.as_str())
            {
                let reason = "HEAD implementation tree is missing or differs from the implementation digest covered by passing verification checks".to_owned();
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::BlockedPublicationGates {
                    reasons: vec![reason],
                };
            }
            if auth.require_advisor_approval
                && gate.advisor_required
                && gate
                    .approved_implementation_digest
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    != Some(head_dig.as_str())
            {
                let reason = "HEAD implementation tree is missing or differs from the implementation digest covered by independent advisor approval".to_owned();
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::BlockedPublicationGates {
                    reasons: vec![reason],
                };
            }
        }
    }

    let short_sha: String = head_sha.chars().take(12).collect();
    let repo_id = repo.repo_identity();

    // B04 + R6-11: Resolve the exact effective push URL transiently for transport execution
    // while storing/displaying ONLY the credential-free `sanitized_push_identity`!
    let resolved_push_url = match run_git_cancellable(
        repo_root,
        &["remote", "get-url", "--push", "--all", &auth.remote_name],
        timeout,
        cancel,
    ) {
        Ok(o) if o.success => {
            let urls: Vec<&str> = o
                .stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if urls.len() != 1
                || normalize_remote_identity(urls[0]) != normalize_remote_identity(&auth.remote_url)
            {
                let reason = format!(
                    "effective push URL for remote {:?} changed or has multiple destinations (blocking push)",
                    auth.remote_name
                );
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::PausedUnauthorizedDestination { reason };
            }
            urls[0].to_owned()
        }
        Ok(o) => {
            let reason = format!(
                "pre-push destination verification failed: {}",
                scrub_git_url_credentials(&o.combined_error(), "", "")
            );
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
        Err(err) => {
            let reason = format!(
                "pre-push destination verification error: {}",
                scrub_git_url_credentials(&err, "", "")
            );
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
    };
    let sanitized_push_identity = normalize_remote_identity(&resolved_push_url);

    // B04 + S15 + R6-11: Query the live push destination transiently; scrub credentials
    // from any stderr/error before storing or displaying!
    let remote_ref = format!("refs/heads/{}", auth.destination_branch);
    let remote_sha = match run_git_cancellable(
        repo_root,
        &["ls-remote", &resolved_push_url, &remote_ref],
        timeout,
        cancel,
    ) {
        Ok(o) if o.success => parse_ls_remote_sha(&o.stdout),
        Ok(o) => {
            let err_text = scrub_git_url_credentials(
                &o.combined_error(),
                &resolved_push_url,
                &sanitized_push_identity,
            );
            let auth_fail = is_git_auth_error(&err_text);
            let reason = format!(
                "cannot query authorized push destination {sanitized_push_identity}: {err_text}"
            );
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: auth_fail,
                local_work_preserved: true,
            };
        }
        Err(err) => {
            let clean =
                scrub_git_url_credentials(&err, &resolved_push_url, &sanitized_push_identity);
            state.last_failure = Some(clean.clone());
            return GitOperationOutcome::Failed {
                reason: clean,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
    };

    if let Some(rsha) = remote_sha.as_deref() {
        if rsha == head_sha {
            let record = GitPublicationRecord {
                commit_sha: head_sha,
                short_sha: short_sha.clone(),
                remote_name: auth.remote_name.clone(),
                remote_url: sanitized_push_identity,
                destination_branch: auth.destination_branch.clone(),
                fast_forwarded_from_branch: None,
                timestamp_ms: now_epoch_ms(),
            };
            state.last_published = Some(record);
            state.pending_publication = None;
            state.last_failure = None;
            return GitOperationOutcome::AlreadyPublished {
                commit_sha: short_sha,
                remote: auth.remote_name,
                branch: auth.destination_branch,
            };
        }
        // Fetch from the EXACT authorized push URL into FETCH_HEAD to check ancestry
        // without mutating local branches or querying a different fetch URL (B04)!
        let fetch_res = run_git_cancellable(
            repo_root,
            &["fetch", "--no-tags", &resolved_push_url, &remote_ref],
            timeout,
            cancel,
        );
        match fetch_res {
            Ok(o) if o.success => {}
            Ok(o) => {
                let err_text = scrub_git_url_credentials(
                    &o.combined_error(),
                    &resolved_push_url,
                    &sanitized_push_identity,
                );
                let auth_fail = is_git_auth_error(&err_text);
                let reason = format!("git fetch {sanitized_push_identity} failed: {err_text}");
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: auth_fail,
                    local_work_preserved: true,
                };
            }
            Err(err) => {
                let clean =
                    scrub_git_url_credentials(&err, &resolved_push_url, &sanitized_push_identity);
                state.last_failure = Some(clean.clone());
                return GitOperationOutcome::Failed {
                    reason: clean,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
        }
        if is_ancestor_cancellable(repo_root, &head_sha, rsha, timeout, cancel) {
            return GitOperationOutcome::AlreadyPublished {
                commit_sha: short_sha,
                remote: auth.remote_name,
                branch: auth.destination_branch,
            };
        }
        if !is_ancestor_cancellable(repo_root, rsha, &head_sha, timeout, cancel) {
            let rshort: String = rsha.chars().take(12).collect();
            let reason = format!(
                "remote {}/{} ({rshort}) diverged from local HEAD ({short_sha})",
                auth.remote_name, auth.destination_branch
            );
            state.last_failure = Some(reason);
            if dry_run {
                return GitOperationOutcome::PausedRemoteDiverged {
                    local_sha: short_sha,
                    remote_sha: rshort,
                    remote: auth.remote_name,
                    branch: auth.destination_branch,
                };
            }
            let now = now_epoch_ms();
            let (pub_id, created_at, attempts) = state.pending_publication.as_ref().map_or_else(
                || (uuid::Uuid::now_v7().to_string(), now, 0),
                |p| (p.publication_id.clone(), p.created_at_ms, p.attempts),
            );
            state.pending_publication = Some(PendingGitPublication {
                publication_id: pub_id,
                repo_id,
                target_sha: head_sha,
                remote_name: auth.remote_name.clone(),
                remote_url: sanitized_push_identity.clone(),
                destination_branch: auth.destination_branch.clone(),
                source_branch: repo
                    .current_branch
                    .clone()
                    .unwrap_or_else(|| "HEAD".to_owned()),
                stage: PendingPublicationStage::Paused,
                attempts,
                last_error: Some("remote branch diverged".to_owned()),
                created_at_ms: created_at,
                updated_at_ms: now,
            });
            return GitOperationOutcome::PausedRemoteDiverged {
                local_sha: short_sha,
                remote_sha: rshort,
                remote: auth.remote_name,
                branch: auth.destination_branch,
            };
        }
    }

    // B05: Mandatory per-commit secret scan across EVERY outgoing commit (including
    // full parent diffs on merge commits via `diff-tree -m --root`) — FAIL CLOSED!
    if settings.secret_scanning {
        let rev_range = match remote_sha.as_deref() {
            Some(rsha) => format!("{rsha}..{head_sha}"),
            None => head_sha.clone(),
        };
        let limit_arg = format!("--max-count={}", MAX_OUTGOING_SECRET_SCAN_COMMITS + 1);
        let outgoing_commits = match run_git_cancellable(
            repo_root,
            &["rev-list", &limit_arg, &rev_range],
            timeout,
            cancel,
        ) {
            Ok(o) if o.success => o
                .stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>(),
            Ok(o) => {
                let reason = format!(
                    "mandatory outgoing-commit inspection failed (blocking publish): {}",
                    o.combined_error()
                );
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
            Err(err) => {
                let reason =
                    format!("mandatory outgoing-commit inspection error (blocking publish): {err}");
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: false,
                    local_work_preserved: true,
                };
            }
        };
        if outgoing_commits.len() > MAX_OUTGOING_SECRET_SCAN_COMMITS {
            let reason = format!(
                "outgoing push exceeds bounded secret-scan limit ({MAX_OUTGOING_SECRET_SCAN_COMMITS} commits); publish manually after auditing history"
            );
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: false,
                local_work_preserved: true,
            };
        }
        let mut all_findings = Vec::new();
        let mut scanned_blobs: BTreeSet<String> = BTreeSet::new();
        for sha in &outgoing_commits {
            match run_git_cancellable(
                repo_root,
                &[
                    "-c",
                    "core.quotepath=false",
                    "diff-tree",
                    "-m",
                    "--root",
                    "--no-commit-id",
                    "-p",
                    "--unified=0",
                    sha,
                ],
                timeout,
                cancel,
            ) {
                Ok(o) if o.success => {
                    all_findings.extend(scan_unified_diff_for_secrets(&o.stdout));
                }
                Ok(o) => {
                    let reason = format!(
                        "mandatory secret scan of commit {} failed (blocking publish): {}",
                        &sha[..sha.len().min(12)],
                        o.combined_error()
                    );
                    state.last_failure = Some(reason.clone());
                    return GitOperationOutcome::Failed {
                        reason,
                        auth_failure: false,
                        local_work_preserved: true,
                    };
                }
                Err(err) => {
                    let reason = format!(
                        "mandatory secret scan of commit {} errored (blocking publish): {err}",
                        &sha[..sha.len().min(12)]
                    );
                    state.last_failure = Some(reason.clone());
                    return GitOperationOutcome::Failed {
                        reason,
                        auth_failure: false,
                        local_work_preserved: true,
                    };
                }
            }
            // B05: Also inspect raw introduced blob OIDs from `diff-tree -r -m --root --no-renames --raw`
            // so binary-attributed files, renamed secret files, or merge outcomes cannot evade
            // textual patch secret scanning!
            match run_git_cancellable(
                repo_root,
                &[
                    "-c",
                    "core.quotepath=false",
                    "diff-tree",
                    "-r",
                    "-m",
                    "--root",
                    "--no-renames",
                    "--no-commit-id",
                    "--raw",
                    "-z",
                    sha,
                ],
                timeout,
                cancel,
            ) {
                Ok(o) if o.success => {
                    let parsed_entries = match parse_diff_tree_raw_z_entries(&o.stdout_bytes) {
                        Ok(entries) => entries,
                        Err(err) => {
                            let reason = format!(
                                "mandatory raw-tree inspection of commit {} failed ({err}) (blocking publish)",
                                &sha[..sha.len().min(12)]
                            );
                            state.last_failure = Some(reason.clone());
                            return GitOperationOutcome::Failed {
                                reason,
                                auth_failure: false,
                                local_work_preserved: true,
                            };
                        }
                    };
                    for (dst_oid, path) in parsed_entries {
                        // B05: ALWAYS check sensitive filename BEFORE blob deduplication so
                        // a sensitive path sharing a blob OID with an ordinary file is NEVER skipped!
                        if is_sensitive_credential_filename(&path) {
                            all_findings.push(SecretFinding {
                                path: path.clone(),
                                rule: "sensitive-credential-filename".to_owned(),
                                line_number: 1,
                            });
                            continue;
                        }
                        if !scanned_blobs.insert(dst_oid.clone()) {
                            continue;
                        }
                        match run_git_cancellable(
                            repo_root,
                            &["cat-file", "blob", &dst_oid],
                            timeout,
                            cancel,
                        ) {
                            Ok(bo) if bo.success => {
                                let text = String::from_utf8_lossy(&bo.stdout_bytes);
                                all_findings.extend(scan_raw_blob_for_secrets(&path, &text));
                            }
                            Ok(bo) => {
                                let reason = format!(
                                    "mandatory raw-blob secret scan failed for {path} ({dst_oid}): {}",
                                    bo.combined_error()
                                );
                                state.last_failure = Some(reason.clone());
                                return GitOperationOutcome::Failed {
                                    reason,
                                    auth_failure: false,
                                    local_work_preserved: true,
                                };
                            }
                            Err(err) => {
                                let reason = format!(
                                    "mandatory raw-blob secret scan errored for {path} ({dst_oid}): {err}"
                                );
                                state.last_failure = Some(reason.clone());
                                return GitOperationOutcome::Failed {
                                    reason,
                                    auth_failure: false,
                                    local_work_preserved: true,
                                };
                            }
                        }
                    }
                }
                Ok(o) => {
                    let reason = format!(
                        "mandatory raw-tree inspection of commit {} failed (blocking publish): {}",
                        &sha[..sha.len().min(12)],
                        o.combined_error()
                    );
                    state.last_failure = Some(reason.clone());
                    return GitOperationOutcome::Failed {
                        reason,
                        auth_failure: false,
                        local_work_preserved: true,
                    };
                }
                Err(err) => {
                    let reason = format!(
                        "mandatory raw-tree inspection of commit {} errored (blocking publish): {err}",
                        &sha[..sha.len().min(12)]
                    );
                    state.last_failure = Some(reason.clone());
                    return GitOperationOutcome::Failed {
                        reason,
                        auth_failure: false,
                        local_work_preserved: true,
                    };
                }
            }
        }
        if !all_findings.is_empty() {
            state.last_failure = Some(format!(
                "secret scan blocked remote publication ({} finding(s))",
                all_findings.len()
            ));
            return GitOperationOutcome::PausedSecretsDetected {
                findings: all_findings,
            };
        }
    }

    let source_branch = repo
        .current_branch
        .clone()
        .unwrap_or_else(|| "HEAD".to_owned());
    let fast_forwarded_from =
        (source_branch != auth.destination_branch).then_some(source_branch.clone());

    if dry_run {
        return GitOperationOutcome::Published {
            record: GitPublicationRecord {
                commit_sha: head_sha,
                short_sha,
                remote_name: auth.remote_name,
                remote_url: sanitized_push_identity,
                destination_branch: auth.destination_branch,
                fast_forwarded_from_branch: fast_forwarded_from,
                timestamp_ms: now_epoch_ms(),
            },
        };
    }

    // S15 + R6-11: Journal pending publication with ONLY the credential-free destination
    // identity BEFORE invoking `git push` and ABORT if durable persistence fails!
    let now = now_epoch_ms();
    let previous_pending = state.pending_publication.clone();
    let (pub_id, created_at, prev_attempts) = previous_pending
        .as_ref()
        .filter(|p| p.target_sha == head_sha)
        .map_or_else(
            || (uuid::Uuid::now_v7().to_string(), now, 0),
            |p| (p.publication_id.clone(), p.created_at_ms, p.attempts),
        );
    state.pending_publication = Some(PendingGitPublication {
        publication_id: pub_id,
        repo_id,
        target_sha: head_sha.clone(),
        remote_name: auth.remote_name.clone(),
        remote_url: sanitized_push_identity.clone(),
        destination_branch: auth.destination_branch.clone(),
        source_branch: source_branch.clone(),
        stage: PendingPublicationStage::Pushing,
        attempts: prev_attempts.saturating_add(1),
        last_error: None,
        created_at_ms: created_at,
        updated_at_ms: now,
    });
    if let Err(persist_err) = persist_before_push(state) {
        state.pending_publication = previous_pending;
        let reason = format!(
            "aborted push before executing git push: failed to persist pending publication journal ({persist_err})"
        );
        state.last_failure = Some(reason.clone());
        return GitOperationOutcome::Failed {
            reason,
            auth_failure: false,
            local_work_preserved: true,
        };
    }

    // B04 + R6-11: Push directly to the verified transient `resolved_push_url`, persisting
    // ONLY `sanitized_push_identity` and scrubbing credentials from any Git stderr!
    let refspec = format!("{head_sha}:refs/heads/{}", auth.destination_branch);
    match run_git_cancellable(
        repo_root,
        &["push", &resolved_push_url, &refspec],
        timeout,
        cancel,
    ) {
        Ok(o) if o.success => {
            let record = GitPublicationRecord {
                commit_sha: head_sha,
                short_sha,
                remote_name: auth.remote_name,
                remote_url: sanitized_push_identity,
                destination_branch: auth.destination_branch,
                fast_forwarded_from_branch: fast_forwarded_from,
                timestamp_ms: now_epoch_ms(),
            };
            state.last_published = Some(record.clone());
            state.pending_publication = None;
            state.last_failure = None;
            state.publications_in_task = state.publications_in_task.saturating_add(1);
            GitOperationOutcome::Published { record }
        }
        Ok(o) => {
            let err_text = scrub_git_url_credentials(
                &o.combined_error(),
                &resolved_push_url,
                &sanitized_push_identity,
            );
            let auth_fail = is_git_auth_error(&err_text);
            let reason = format!("git push failed: {err_text}");
            if let Some(pending) = state.pending_publication.as_mut() {
                pending.stage = PendingPublicationStage::Failed;
                pending.last_error = Some(reason.clone());
                pending.updated_at_ms = now_epoch_ms();
            }
            state.last_failure = Some(reason.clone());
            GitOperationOutcome::Failed {
                reason,
                auth_failure: auth_fail,
                local_work_preserved: true,
            }
        }
        Err(err) => {
            let clean =
                scrub_git_url_credentials(&err, &resolved_push_url, &sanitized_push_identity);
            if let Some(pending) = state.pending_publication.as_mut() {
                pending.stage = PendingPublicationStage::Failed;
                pending.last_error = Some(clean.clone());
                pending.updated_at_ms = now_epoch_ms();
            }
            state.last_failure = Some(clean.clone());
            GitOperationOutcome::Failed {
                reason: clean,
                auth_failure: false,
                local_work_preserved: true,
            }
        }
    }
}

/// Renders a concise multi-line Git automation status summary for CLI and TUI.
pub fn format_git_status_report(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &GitAutomationState,
) -> String {
    format_git_status_report_cancellable(workspace, settings, state, None)
}

/// Cancellable variant of [`format_git_status_report`] for off-thread TUI jobs (W07).
pub fn format_git_status_report_cancellable(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &GitAutomationState,
    cancel: Option<&CancellationToken>,
) -> String {
    let repo = inspect_repository_cancellable(workspace, settings.command_timeout_seconds, cancel);
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return "Git status cancelled.".to_owned();
    }
    let mut lines = Vec::new();
    lines.push(format!(
        "Git automation mode: {} ({})",
        settings.mode.title(),
        settings.mode.as_str()
    ));
    if !repo.is_git_repo {
        lines.push("Repository: not a Git repository".to_owned());
        return lines.join("\n");
    }
    if let Some(root) = repo.repo_root.as_deref() {
        lines.push(format!("Repository root: {}", root.display()));
    }
    lines.push(format!(
        "Branch: {} · HEAD: {}",
        repo.current_branch.as_deref().unwrap_or("(detached)"),
        repo.head_short.as_deref().unwrap_or("(unborn)")
    ));
    match settings.find_authorization(&repo) {
        Some(auth) => lines.push(format!(
            "Authorization: {} -> {}/{} (publish={}, hardening-ff={}, verify={}, advisor={})",
            auth.remote_name,
            auth.remote_url,
            auth.destination_branch,
            auth.allow_publish,
            auth.allow_hardening_fast_forward,
            auth.require_verification,
            auth.require_advisor_approval
        )),
        None => lines.push("Authorization: none for this repository".to_owned()),
    }
    lines.push(format!(
        "Worktree: {} dirty entries · {} agent-owned · {} baseline user dirty",
        repo.worktree_entries.len(),
        state.provenance.agent_owned_paths.len(),
        state.provenance.baseline_dirty.len()
    ));
    if let Some(cp) = state.last_checkpoint.as_ref() {
        lines.push(format!(
            "Last checkpoint: {} on {} ({}, {}) — {}",
            cp.short_sha,
            cp.branch,
            if cp.verified {
                "verified"
            } else {
                "intermediate"
            },
            cp.trigger,
            cp.message
        ));
    } else {
        lines.push("Last checkpoint: none".to_owned());
    }
    if let Some(pub_rec) = state.last_published.as_ref() {
        lines.push(format!(
            "Last publication: {} -> {}/{}",
            pub_rec.short_sha, pub_rec.remote_name, pub_rec.destination_branch
        ));
    } else {
        lines.push("Last publication: none".to_owned());
    }
    if let Some(pending) = state.pending_publication.as_ref() {
        lines.push(format!(
            "Pending publication: {} -> {}/{} [stage={}, attempts={}{}]",
            pending.target_sha.chars().take(12).collect::<String>(),
            pending.remote_name,
            pending.destination_branch,
            pending.stage.as_str(),
            pending.attempts,
            pending
                .last_error
                .as_deref()
                .map(|e| format!(", error={e}"))
                .unwrap_or_default()
        ));
    }
    if let Some(err) = state.last_failure.as_deref() {
        lines.push(format!("Last Git issue: {err}"));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Internal Subprocess & Path Helpers

struct GitOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stdout_bytes: Vec<u8>,
    stderr: String,
}

/// R9-15: Affirmatively verifies an unborn HEAD using Git exit codes:
/// `git symbolic-ref --quiet HEAD` MUST succeed with a `refs/heads/*` ref AND
/// `git show-ref --verify --quiet <ref>` MUST exit with EXACT code `Some(1)` and empty stderr
/// (ordinary ref absence; fatal/corrupt exit 128 or diagnostics fail closed!).
fn confirm_unborn_head_via_git(
    repo_root: &Path,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> bool {
    let Ok(so) = run_git_cancellable(
        repo_root,
        &["symbolic-ref", "--quiet", "HEAD"],
        timeout,
        cancel,
    ) else {
        return false;
    };
    if !so.success {
        return false;
    }
    let symref = so.stdout.trim();
    if !symref.starts_with("refs/heads/") {
        return false;
    }
    match run_git_cancellable(
        repo_root,
        &["show-ref", "--verify", "--quiet", symref],
        timeout,
        cancel,
    ) {
        Ok(ref_out) => {
            !ref_out.success
                && ref_out.exit_code == Some(1)
                && ref_out.stderr.trim().is_empty()
                && ref_out.stdout.trim().is_empty()
        }
        Err(_) => false,
    }
}

impl GitOutput {
    fn combined_error(&self) -> String {
        let s = self.stderr.trim();
        if !s.is_empty() {
            s.to_owned()
        } else {
            self.stdout.trim().to_owned()
        }
    }
}

struct TempIndexGuard {
    path: PathBuf,
}

impl TempIndexGuard {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "goshcoder-git-idx-{}-{}.idx",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        Self { path }
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
fn run_git(workdir: &Path, args: &[&str], timeout: Duration) -> Result<GitOutput, String> {
    run_git_with_env_cancellable(workdir, args, &[], timeout, None)
}

fn run_git_cancellable(
    workdir: &Path,
    args: &[&str],
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<GitOutput, String> {
    run_git_with_env_cancellable(workdir, args, &[], timeout, cancel)
}

/// Executes a Git subprocess with bounded output capture, strict error propagation,
/// cooperative cancellation, and overall deadline enforcement covering BOTH the
/// child process AND output-reader completion (B05, N09, W01, W07).
fn run_git_with_env_cancellable(
    workdir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<GitOutput, String> {
    run_git_with_env_cancellable_inner(workdir, args, extra_env, timeout, cancel).0
}

fn run_git_with_env_cancellable_inner(
    workdir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> (Result<GitOutput, String>, bool) {
    run_git_with_env_and_stdin_cancellable_inner(workdir, args, extra_env, None, timeout, cancel)
}

#[cfg(test)]
thread_local! {
    static TEST_GIT_BINARY: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn run_git_with_env_and_stdin_cancellable_inner(
    workdir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> (Result<GitOutput, String>, bool) {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return (
            Err(format!(
                "git {} cancelled",
                args.first().copied().unwrap_or("")
            )),
            true,
        );
    }
    #[cfg(test)]
    let git_bin = TEST_GIT_BINARY
        .with(|slot| slot.borrow().clone())
        .unwrap_or_else(|| PathBuf::from("git"));
    #[cfg(not(test))]
    let git_bin = "git";
    let mut cmd = Command::new(git_bin);
    cmd.arg("-C")
        .arg(workdir)
        .arg("--no-optional-locks")
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    crate::process::detach_console(&mut cmd);

    // R6-19: Spawn with guaranteed pre-descendant process-tree containment
    // (Windows CREATE_SUSPENDED + KILL_ON_JOB_CLOSE Job Object before resume;
    // Unix isolated process group `-pgid`), surfacing containment errors directly.
    let (mut child, mut tree_guard) =
        match crate::process::ProcessTreeGuard::spawn_contained(&mut cmd) {
            Ok(pair) => pair,
            Err(e) => return (Err(format!("failed to spawn contained git: {e}")), true),
        };

    // R11-04: Feed optional binary stdin on a dedicated worker thread AND return its
    // completion/error result over a channel polled inside the shared `hard_deadline` loop
    // BEFORE `tree_guard.mark_clean_exit()`, so a descendant holding stdin open NEVER bypasses
    // the deadline or silently drops stdin write errors!
    let (stdin_tx, stdin_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let mut stdin_handle: Option<thread::JoinHandle<()>> = if let Some(bytes) = stdin_bytes {
        let payload = bytes.to_vec();
        let mut stdin_pipe = child.stdin.take();
        Some(thread::spawn(move || {
            let res = if let Some(mut pipe) = stdin_pipe.take() {
                use std::io::Write as _;
                let r = pipe
                    .write_all(&payload)
                    .map_err(|e| format!("stdin write failed: {e}"));
                drop(pipe);
                r
            } else {
                Err("stdin pipe unavailable".to_owned())
            };
            let _ = stdin_tx.send(res);
        }))
    } else {
        let _ = stdin_tx.send(Ok(()));
        None
    };

    // Drain stdout & stderr concurrently with interruptible OS readiness polling and
    // bounded byte caps so BOTH readers always exit promptly and join cleanly on every
    // exit path (B05, N09, R6-19, R7-22).
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (stdout_tx, stdout_rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(1);
    let (stderr_tx, stderr_rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(1);
    let reader_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let out_cancel = std::sync::Arc::clone(&reader_cancel);
    let err_cancel = std::sync::Arc::clone(&reader_cancel);

    let stdout_handle = thread::spawn(move || {
        let _guard = GitReaderGuard::enter();
        let res = match stdout_pipe {
            Some(r) => {
                crate::process::read_pipe_interruptible(r, MAX_GIT_OUTPUT_BYTES, true, &out_cancel)
            }
            None => Ok(Vec::new()),
        };
        let _ = stdout_tx.send(res);
    });
    let stderr_handle = thread::spawn(move || {
        let _guard = GitReaderGuard::enter();
        let res = match stderr_pipe {
            Some(r) => {
                crate::process::read_pipe_interruptible(r, MAX_GIT_OUTPUT_BYTES, true, &err_cancel)
            }
            None => Ok(Vec::new()),
        };
        let _ = stderr_tx.send(res);
    });

    // Helper ensuring stdout/stderr readers AND any active stdin writer are signaled and
    // joined cleanly after tree termination (R6-19, R7-22, R11-04).
    let join_all_after_kill = |stdout_rx: &mpsc::Receiver<Result<Vec<u8>, String>>,
                               stderr_rx: &mpsc::Receiver<Result<Vec<u8>, String>>,
                               stdout_h: thread::JoinHandle<()>,
                               stderr_h: thread::JoinHandle<()>,
                               stdin_rx: &mpsc::Receiver<Result<(), String>>,
                               stdin_h: &mut Option<thread::JoinHandle<()>>|
     -> bool {
        reader_cancel.store(true, Ordering::Release);
        let (d1, d2) = crate::process::join_readers_bounded(
            stdout_rx,
            stderr_rx,
            stdout_h,
            stderr_h,
            Duration::from_millis(500),
        );
        let d3 = if let Some(sh) = stdin_h.take() {
            if stdin_rx.recv_timeout(Duration::from_millis(500)).is_ok() {
                let _ = sh.join();
                true
            } else {
                false
            }
        } else {
            true
        };
        d1 && d2 && d3
    };

    let deadline = Instant::now() + timeout;
    let mut poll_step = Duration::from_millis(1);
    let status = loop {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            tree_guard.terminate_tree(&mut child);
            let joined = join_all_after_kill(
                &stdout_rx,
                &stderr_rx,
                stdout_handle,
                stderr_handle,
                &stdin_rx,
                &mut stdin_handle,
            );
            return (
                Err(format!(
                    "git {} cancelled",
                    args.first().copied().unwrap_or("")
                )),
                joined,
            );
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    tree_guard.terminate_tree(&mut child);
                    let joined = join_all_after_kill(
                        &stdout_rx,
                        &stderr_rx,
                        stdout_handle,
                        stderr_handle,
                        &stdin_rx,
                        &mut stdin_handle,
                    );
                    return (
                        Err(format!(
                            "git {} timed out after {}s",
                            args.first().copied().unwrap_or(""),
                            timeout.as_secs()
                        )),
                        joined,
                    );
                }
                thread::sleep(poll_step);
                poll_step = (poll_step * 2).min(GIT_WAIT_POLL);
            }
            Err(e) => {
                tree_guard.terminate_tree(&mut child);
                let joined = join_all_after_kill(
                    &stdout_rx,
                    &stderr_rx,
                    stdout_handle,
                    stderr_handle,
                    &stdin_rx,
                    &mut stdin_handle,
                );
                return (Err(format!("git wait failed: {e}")), joined);
            }
        }
    };

    // N09/W01/R6-19/R11-04: Poll stdout, stderr, AND stdin writer completion concurrently
    // under ONE shared deadline while monitoring cancellation; kill descendants + join ALL
    // threads on any abort/deadline/error BEFORE `mark_clean_exit()`!
    let hard_deadline = deadline.max(Instant::now() + Duration::from_millis(250));
    let mut stdout_res: Option<Result<Vec<u8>, String>> = None;
    let mut stderr_res: Option<Result<Vec<u8>, String>> = None;
    let mut stdin_res: Option<Result<(), String>> = None;
    let mut drain_step = Duration::from_millis(1);
    while stdout_res.is_none() || stderr_res.is_none() || stdin_res.is_none() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            tree_guard.terminate_descendants();
            let joined = join_all_after_kill(
                &stdout_rx,
                &stderr_rx,
                stdout_handle,
                stderr_handle,
                &stdin_rx,
                &mut stdin_handle,
            );
            return (
                Err(format!(
                    "git {} reader cancelled",
                    args.first().copied().unwrap_or("")
                )),
                joined,
            );
        }
        if Instant::now() >= hard_deadline {
            tree_guard.terminate_descendants();
            let joined = join_all_after_kill(
                &stdout_rx,
                &stderr_rx,
                stdout_handle,
                stderr_handle,
                &stdin_rx,
                &mut stdin_handle,
            );
            return (
                Err(format!(
                    "git {} I/O exceeded {}s deadline",
                    args.first().copied().unwrap_or(""),
                    timeout.as_secs()
                )),
                joined,
            );
        }
        if stdout_res.is_none() {
            match stdout_rx.try_recv() {
                Ok(r) => stdout_res = Some(r),
                Err(mpsc::TryRecvError::Disconnected) => {
                    stdout_res = Some(Err(format!(
                        "git {} stdout reader terminated unexpectedly",
                        args.first().copied().unwrap_or("")
                    )));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if stderr_res.is_none() {
            match stderr_rx.try_recv() {
                Ok(r) => stderr_res = Some(r),
                Err(mpsc::TryRecvError::Disconnected) => {
                    stderr_res = Some(Err(format!(
                        "git {} stderr reader terminated unexpectedly",
                        args.first().copied().unwrap_or("")
                    )));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if stdin_res.is_none() {
            match stdin_rx.try_recv() {
                Ok(r) => stdin_res = Some(r),
                Err(mpsc::TryRecvError::Disconnected) => {
                    stdin_res = Some(Err(format!(
                        "git {} stdin writer terminated unexpectedly",
                        args.first().copied().unwrap_or("")
                    )));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if stdout_res.is_none() || stderr_res.is_none() || stdin_res.is_none() {
            thread::sleep(drain_step);
            drain_step = (drain_step * 2).min(GIT_WAIT_POLL);
        }
    }
    tree_guard.mark_clean_exit();
    let _ = stdout_handle.join();
    let _ = stderr_handle.join();
    if let Some(sh) = stdin_handle.take() {
        let _ = sh.join();
    }
    if let Some(Err(stdin_err)) = stdin_res {
        return (
            Err(format!(
                "git {} {stdin_err}",
                args.first().copied().unwrap_or("")
            )),
            true,
        );
    }
    let stdout_bytes = match stdout_res.unwrap() {
        Ok(b) => b,
        Err(e) => return (Err(e), true),
    };
    let stderr_bytes = match stderr_res.unwrap() {
        Ok(b) => b,
        Err(e) => return (Err(e), true),
    };
    (
        Ok(GitOutput {
            success: status.success(),
            exit_code: status.code(),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stdout_bytes,
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        }),
        true,
    )
}

fn read_index_entry(
    repo_root: &Path,
    rel_path: &str,
    extra_env: &[(&str, &str)],
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<Option<String>, String> {
    let out = run_git_with_env_cancellable(
        repo_root,
        &["ls-files", "--stage", "--", rel_path],
        extra_env,
        timeout,
        cancel,
    )?;
    if !out.success {
        return Err(format!(
            "git ls-files --stage {rel_path} failed: {}",
            out.combined_error()
        ));
    }
    let line = out.stdout.lines().find(|l| !l.trim().is_empty());
    Ok(line.map(|l| l.trim().to_owned()))
}

fn read_tree_entry(
    repo_root: &Path,
    commit_sha: &str,
    rel_path: &str,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<Option<String>, String> {
    let out = run_git_cancellable(
        repo_root,
        &["ls-tree", commit_sha, "--", rel_path],
        timeout,
        cancel,
    )?;
    if !out.success {
        return Err(format!(
            "git ls-tree {commit_sha} {rel_path} failed: {}",
            out.combined_error()
        ));
    }
    let Some(line) = out.stdout.lines().find(|l| !l.trim().is_empty()) else {
        return Ok(None);
    };
    let Some((meta, path)) = line.split_once('\t') else {
        return Ok(None);
    };
    let mut parts = meta.split_whitespace();
    let mode = parts.next().unwrap_or("");
    let _kind = parts.next().unwrap_or("");
    let sha = parts.next().unwrap_or("");
    if mode.is_empty() || sha.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!("{mode} {sha} 0\t{path}")))
    }
}

fn parse_ls_files_mode_and_sha(line: &str) -> Option<(String, String)> {
    let (meta, _) = line.split_once('\t')?;
    let mut parts = meta.split_whitespace();
    let mode = parts.next()?.to_owned();
    let sha = parts.next()?.to_owned();
    if mode.is_empty() || sha.is_empty() {
        None
    } else {
        Some((mode, sha))
    }
}

fn is_ancestor_cancellable(
    repo_root: &Path,
    ancestor: &str,
    descendant: &str,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> bool {
    run_git_cancellable(
        repo_root,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        timeout,
        cancel,
    )
    .is_ok_and(|o| o.success)
}

fn parse_ls_remote_sha(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .and_then(|l| l.split_whitespace().next())
        .filter(|s| s.len() >= 7 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_owned)
}

fn is_git_auth_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "authentication failed",
        "permission denied",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "invalid username or token",
        "403",
        "401",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub fn normalize_git_rel_path(path: &str) -> String {
    let mut s = path.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    s.trim_start_matches('/').to_owned()
}

fn is_internal_ralph_rel_path(rel: &str) -> bool {
    let norm = normalize_git_rel_path(rel);
    norm == ".ralph" || norm.starts_with(".ralph/")
}

pub fn relative_git_path(repo_root: &Path, path: &Path) -> Option<String> {
    let resolved_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let raw_abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        resolved_root.join(path)
    };
    // R10-09: Canonicalize ONLY the parent directory, preserving the final path component
    // verbatim so a tracked symlink is NEVER dereferenced to its referent!
    let candidate = match (raw_abs.parent(), raw_abs.file_name()) {
        (Some(parent), Some(name)) => {
            let resolved_parent = parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_path_buf());
            resolved_parent.join(name)
        }
        _ => raw_abs.canonicalize().unwrap_or(raw_abs),
    };
    let rel = candidate.strip_prefix(&resolved_root).ok()?;
    let norm = normalize_git_rel_path(&rel.to_string_lossy());
    (!norm.is_empty()).then_some(norm)
}

pub fn normalize_remote_identity(url: &str) -> String {
    let trimmed = url.trim();
    // R8-08: Defense-in-depth for any legacy persisted `" + "` multi-destination remote
    // string: sanitize EACH destination individually so secondary credentials NEVER survive!
    if trimmed.contains(" + ") {
        return trimmed
            .split(" + ")
            .map(normalize_remote_identity)
            .collect::<Vec<_>>()
            .join(" + ");
    }
    // B04: Scheme-aware destination-significant remote identity!
    // - `http://` / `https://`: strip embedded URL userinfo (`user[:pass]@`) so tokens
    //   never enter persisted identity; lowercase scheme+host; preserve exact path, query,
    //   trailing slash, and `.git`.
    // - `ssh://` and SCP-like `[user[:pass]@]host:path`: PRESERVE non-secret SSH login
    //   principal (`user@`) because SSH principal can determine distinct repository
    //   namespaces, while stripping any `:password` secret! Lowercase only scheme+host.
    // - Local paths / `file://`: preserve exact canonical path without stripping `.git`.
    // R10-06: Recognize a URI scheme ONLY at the beginning of a valid RFC 3986 scheme
    // (`[A-Za-z][A-Za-z0-9+.-]*://`) BEFORE any `@`, `:`, `?`, `#`, `/`, or `\` so SCP-like
    // destinations carrying embedded URLs inside query strings (e.g.
    // `git@host:repo?token=example&next=https://example.invalid/`) are NEVER misclassified
    // as scheme URLs!
    // R10-06: Recognize Git remote-helper syntax (`<helper>::<address>`, e.g.,
    // `https::https://user:pass@host/repo`, `ext::transport https://user:pass@host/repo?token=x`,
    // `custom::repo?token=x&next=https://...`) BEFORE the SCP-like branch, normalizing EVERY
    // whitespace-delimited token structurally so credentials, query strings, and fragments can
    // NEVER survive into persisted authorization records or confirmation messages!
    let has_leading_valid_scheme = |s: &str| {
        s.find("://").is_some_and(|pos| {
            let cand = &s[..pos];
            !cand.is_empty()
                && cand.as_bytes()[0].is_ascii_alphabetic()
                && cand
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        })
    };
    let has_leading_valid_helper = |s: &str| {
        s.find("::").is_some_and(|pos| {
            let cand = &s[..pos];
            !cand.is_empty()
                && cand.as_bytes()[0].is_ascii_alphabetic()
                && cand
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_'))
        })
    };
    if has_leading_valid_helper(trimmed)
        && let Some(helper_pos) = trimmed.find("::")
    {
        let helper_low = trimmed[..helper_pos].to_ascii_lowercase();
        let inner = trimmed[helper_pos + 2..].trim();
        let inner_norm = if !inner.contains(char::is_whitespace)
            && (has_leading_valid_scheme(inner) || has_leading_valid_helper(inner))
        {
            normalize_remote_identity(inner)
        } else {
            inner
                .split_whitespace()
                .map(|tok| {
                    if has_leading_valid_scheme(tok) || has_leading_valid_helper(tok) {
                        normalize_remote_identity(tok)
                    } else {
                        let no_qf = tok.split(['?', '#']).next().unwrap_or("").trim();
                        if let Some(at_pos) = no_qf.rfind('@') {
                            let left = &no_qf[..at_pos];
                            let right = &no_qf[at_pos + 1..];
                            if left.contains(':') {
                                let principal = left.split(':').next().unwrap_or("");
                                if !principal.is_empty() && !principal.contains('/') {
                                    format!("{principal}@{right}")
                                } else {
                                    right.to_owned()
                                }
                            } else {
                                no_qf.to_owned()
                            }
                        } else {
                            no_qf.to_owned()
                        }
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        return format!("{helper_low}::{inner_norm}");
    }
    let valid_scheme_pos = trimmed.find("://").filter(|&pos| {
        let cand = &trimmed[..pos];
        !cand.is_empty()
            && cand.as_bytes()[0].is_ascii_alphabetic()
            && cand
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    });
    if let Some(scheme_pos) = valid_scheme_pos {
        let scheme = trimmed[..scheme_pos].to_ascii_lowercase();
        let after_scheme = &trimmed[scheme_pos + 3..];
        // R9-06: Strip query parameters (`?token=...`) and fragments (`#...`) UNIFORMLY
        // across ALL schemes (including `file://`!), and strip embedded authority userinfo
        // (`user[:pass]@`) BEFORE scheme-specific normalization so credentials NEVER leak!
        if scheme == "file" {
            let no_qf = after_scheme.split(['?', '#']).next().unwrap_or("");
            if no_qf.starts_with('/') {
                return format!("file://{no_qf}");
            }
            let auth_end = no_qf.find('/').unwrap_or(no_qf.len());
            let authority = &no_qf[..auth_end];
            let path_part = &no_qf[auth_end..];
            let host_port = if let Some(at_pos) = authority.rfind('@') {
                &authority[at_pos + 1..]
            } else {
                authority
            };
            return format!("file://{}{path_part}", host_port.to_ascii_lowercase());
        }
        let auth_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..auth_end];
        // R7-08 + R9-06: Strip query strings (`?token=...`, `?access_token=...`) and fragments (`#...`)
        // from canonical remote identity so URL-embedded secrets can NEVER persist or leak!
        let rest_raw = &after_scheme[auth_end..];
        let rest = rest_raw.split(['?', '#']).next().unwrap_or("");
        if scheme == "ssh" || scheme == "git+ssh" || scheme == "ssh+git" {
            if let Some(at_pos) = authority.rfind('@') {
                let userinfo = &authority[..at_pos];
                let host_port = &authority[at_pos + 1..];
                let principal = userinfo.split(':').next().unwrap_or("");
                if !principal.is_empty() {
                    return format!(
                        "{scheme}://{principal}@{}{rest}",
                        host_port.to_ascii_lowercase()
                    );
                }
                return format!("{scheme}://{}{rest}", host_port.to_ascii_lowercase());
            }
            return format!("{scheme}://{}{rest}", authority.to_ascii_lowercase());
        }
        let host_port = if let Some(at_pos) = authority.rfind('@') {
            &authority[at_pos + 1..]
        } else {
            authority
        };
        return format!("{scheme}://{}{rest}", host_port.to_ascii_lowercase());
    }
    // SCP-like SSH remote syntax: `[user[:pass]@]host:path` (not a Windows drive letter like `C:\...`)
    // R10-06: Strip `?query` and `#fragment` BEFORE parsing SCP-like destinations so query
    // parameters (including embedded URLs or colons) NEVER leak into the normalized identity!
    let trimmed_no_qf = trimmed.split(['?', '#']).next().unwrap_or("");
    let is_windows_drive = trimmed_no_qf.len() >= 2
        && trimmed_no_qf.as_bytes()[0].is_ascii_alphabetic()
        && trimmed_no_qf.as_bytes()[1] == b':';
    if !is_windows_drive
        && let Some(colon_pos) = trimmed_no_qf.find(':')
        && !trimmed_no_qf[..colon_pos].contains('/')
        && !trimmed_no_qf[..colon_pos].contains('\\')
    {
        let authority = &trimmed_no_qf[..colon_pos];
        let rest = &trimmed_no_qf[colon_pos..];
        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            let host = &authority[at_pos + 1..];
            let principal = userinfo.split(':').next().unwrap_or("");
            if !principal.is_empty() {
                return format!("{principal}@{}{rest}", host.to_ascii_lowercase());
            }
            return format!("{}{rest}", host.to_ascii_lowercase());
        }
        return format!("{}{rest}", authority.to_ascii_lowercase());
    }
    // For local path remotes, preserve exact canonical path (NEVER strip `.git` so
    // `repo` and `repo.git` remain distinct destinations!). For non-existent/unknown non-path
    // remotes, strip `?query`, `#fragment`, and `user:pass@` credentials defensively (R10-06).
    let path = Path::new(trimmed);
    if path.exists()
        && let Ok(canon) = path.canonicalize()
    {
        return normalize_path_identity(&canon);
    }
    if let Some(at_pos) = trimmed_no_qf.rfind('@') {
        let left = &trimmed_no_qf[..at_pos];
        let right = &trimmed_no_qf[at_pos + 1..];
        if left.contains(':') {
            let principal = left.split(':').next().unwrap_or("");
            if !principal.is_empty() && !principal.contains('/') {
                return format!("{principal}@{right}");
            }
            return right.to_owned();
        }
    }
    trimmed_no_qf.to_owned()
}

/// Determines the Git tree mode string (`"100644"`, `"100755"`, or `"120000"`) for a
/// worktree path so mode-only changes alter the canonical implementation digest (B03).
fn git_worktree_mode_str(repo_root: &Path, rel_path: &str, head_mode: Option<&str>) -> String {
    let full = repo_root.join(rel_path);
    if let Ok(meta) = std::fs::symlink_metadata(&full) {
        if meta.file_type().is_symlink() {
            return "120000".to_owned();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            return if meta.permissions().mode() & 0o111 != 0 {
                "100755".to_owned()
            } else {
                "100644".to_owned()
            };
        }
    }
    match head_mode {
        Some("100755") => "100755".to_owned(),
        Some("120000") => "120000".to_owned(),
        _ => "100644".to_owned(),
    }
}

fn parse_ls_tree_entries(
    stdout_bytes: &[u8],
) -> Option<BTreeMap<Vec<u8>, (String, String, String)>> {
    let mut tree_entries: BTreeMap<Vec<u8>, (String, String, String)> = BTreeMap::new();
    for rec in stdout_bytes.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let tab_pos = rec.iter().position(|&b| b == b'\t')?;
        let meta = std::str::from_utf8(&rec[..tab_pos]).ok()?;
        let path_bytes = &rec[tab_pos + 1..];
        if path_bytes.is_empty() {
            return None;
        }
        let mut parts = meta.split_whitespace();
        let mode = parts.next()?;
        let kind = parts.next()?;
        let oid = parts.next()?;
        if parts.next().is_some() || mode.is_empty() || kind.is_empty() || oid.is_empty() {
            return None;
        }
        #[cfg(windows)]
        let norm_bytes: Vec<u8> = path_bytes
            .iter()
            .map(|&b| if b == b'\\' { b'/' } else { b })
            .collect();
        #[cfg(not(windows))]
        let norm_bytes: Vec<u8> = path_bytes.to_vec();
        tree_entries.insert(
            norm_bytes,
            (mode.to_owned(), kind.to_owned(), oid.to_owned()),
        );
    }
    Some(tree_entries)
}

fn hash_canonical_tree_entries(entries: &BTreeMap<Vec<u8>, (String, String, String)>) -> String {
    let mut h = Sha256::new();
    h.update(b"goshcoder-impl-tree-v2\n");
    for (path_bytes, (mode, kind, oid)) in entries {
        h.update(mode.as_bytes());
        h.update(b"\0");
        h.update(kind.as_bytes());
        h.update(b"\0");
        h.update(oid.as_bytes());
        h.update(b"\0");
        h.update(path_bytes);
        h.update(b"\n");
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Computes the canonical `(mode, kind, oid, path_bytes)` SHA-256 implementation digest
/// of a committed Git revision (`commit_sha`) strictly read-only (B03).
pub fn compute_commit_implementation_tree_digest(
    repo_root: &Path,
    commit_sha: &str,
    timeout_secs: u64,
) -> Option<String> {
    let timeout = Duration::from_secs(timeout_secs.clamp(5, MAX_GIT_TIMEOUT_SECS));
    let out = run_git_cancellable(
        repo_root,
        &["ls-tree", "-r", "-z", commit_sha],
        timeout,
        None,
    )
    .ok()?;
    if !out.success {
        return None;
    }
    let entries = parse_ls_tree_entries(&out.stdout_bytes)?;
    Some(hash_canonical_tree_entries(&entries))
}

/// Explicit result distinguishing a verified Git implementation digest,
/// a genuinely non-Git workspace, and a failed/timed-out Git inspection (R7-07).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceDigestResult {
    GitDigest(String),
    NotGitRepo,
    InspectionFailed(String),
}

/// Inspects the workspace and distinguishes verified Git digests, confirmed non-Git
/// workspaces, and failed Git inspections so hardening/verification NEVER silently
/// downgrades a Git inspection failure to `None => true` (R7-07).
pub fn inspect_workspace_implementation_digest(
    workspace: &Path,
    timeout_secs: u64,
) -> WorkspaceDigestResult {
    inspect_workspace_implementation_digest_cancellable(workspace, timeout_secs, None)
}

pub fn inspect_workspace_implementation_digest_cancellable(
    workspace: &Path,
    timeout_secs: u64,
    cancel: Option<&CancellationToken>,
) -> WorkspaceDigestResult {
    let snap = inspect_repository_cancellable(workspace, timeout_secs, cancel);
    if !snap.is_git_repo {
        if let Some(err) = snap.inspection_error {
            return WorkspaceDigestResult::InspectionFailed(err);
        }
        // Fail closed if a `.git` marker exists in the workspace hierarchy even though
        // `git rev-parse` failed unexpectedly!
        let mut probe = Some(workspace);
        while let Some(dir) = probe {
            if dir.join(".git").exists() {
                return WorkspaceDigestResult::InspectionFailed(format!(
                    "Git marker detected at {} but repository inspection failed",
                    dir.display()
                ));
            }
            probe = dir.parent();
        }
        return WorkspaceDigestResult::NotGitRepo;
    }
    if let Some(err) = snap.inspection_error {
        return WorkspaceDigestResult::InspectionFailed(err);
    }
    match compute_workspace_implementation_digest_with_snap(&snap, timeout_secs, 0, cancel) {
        Some(digest) => WorkspaceDigestResult::GitDigest(digest),
        None => WorkspaceDigestResult::InspectionFailed(
            "failed computing canonical Git implementation tree digest".to_owned(),
        ),
    }
}

/// Computes the canonical `(mode, kind, oid, path_bytes)` SHA-256 digest of the ACTUAL
/// current working tree (`HEAD` overlaid with every dirty/untracked worktree file) strictly
/// read-only so verification checks and advisor reviews capture the exact implementation
/// identity at execution time (B03, B06).
pub fn compute_workspace_implementation_digest(
    workspace: &Path,
    timeout_secs: u64,
) -> Option<String> {
    compute_workspace_implementation_digest_cancellable(workspace, timeout_secs, None)
}

pub fn compute_workspace_implementation_digest_cancellable(
    workspace: &Path,
    timeout_secs: u64,
    cancel: Option<&CancellationToken>,
) -> Option<String> {
    compute_workspace_implementation_digest_depth(workspace, timeout_secs, 0, cancel)
}

fn compute_workspace_implementation_digest_depth(
    workspace: &Path,
    timeout_secs: u64,
    depth: usize,
    cancel: Option<&CancellationToken>,
) -> Option<String> {
    const MAX_SUBMODULE_DIGEST_DEPTH: usize = 4;
    if depth > MAX_SUBMODULE_DIGEST_DEPTH || cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    let snap = inspect_repository_cancellable(workspace, timeout_secs, cancel);
    compute_workspace_implementation_digest_with_snap(&snap, timeout_secs, depth, cancel)
}

fn compute_workspace_implementation_digest_with_snap(
    snap: &GitRepoSnapshot,
    timeout_secs: u64,
    depth: usize,
    cancel: Option<&CancellationToken>,
) -> Option<String> {
    const MAX_SUBMODULE_DIGEST_DEPTH: usize = 4;
    if depth > MAX_SUBMODULE_DIGEST_DEPTH || cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    let timeout = Duration::from_secs(timeout_secs.clamp(5, MAX_GIT_TIMEOUT_SECS));
    if !snap.is_git_repo || snap.inspection_error.is_some() {
        return None;
    }
    let repo_root = snap.repo_root.as_deref()?;
    let mut tree_entries = match &snap.head_state {
        HeadInspectState::Commit(head_sha) => {
            let out = run_git_cancellable(
                repo_root,
                &["ls-tree", "-r", "-z", head_sha.as_str()],
                timeout,
                cancel,
            )
            .ok()?;
            if !out.success {
                return None;
            }
            parse_ls_tree_entries(&out.stdout_bytes)?
        }
        HeadInspectState::Unborn => BTreeMap::new(),
        // R8-07: Failed HEAD inspection MUST NEVER produce an empty-tree digest!
        HeadInspectState::InspectionFailed(_) => return None,
    };
    // R8-15: Pass `--ignore-submodules=none` so `.gitmodules` / `.git/config` `ignore=all`
    // or `ignore=dirty` can NEVER hide dirty submodule worktrees!
    let status_out = run_git_cancellable(
        repo_root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--ignore-submodules=none",
        ],
        timeout,
        cancel,
    )
    .ok()?;
    if !status_out.success {
        return None;
    }
    let mut inspected_submodules: BTreeSet<Vec<u8>> = BTreeSet::new();
    let raw = &status_out.stdout_bytes;
    let mut idx = 0usize;
    while idx < raw.len() {
        let nul = raw[idx..].iter().position(|&b| b == 0).map(|p| idx + p)?;
        let rec = &raw[idx..nul];
        idx = nul + 1;
        if rec.len() < 4 || rec[2] != b' ' {
            continue;
        }
        let x = rec[0] as char;
        let y = rec[1] as char;
        // R6-08: Reject non-UTF-8 path bytes cleanly (fail closed) instead of lossily
        // converting to U+FFFD where distinct paths can collide; preserve exact `\` on Unix!
        let raw_path_str = std::str::from_utf8(&rec[3..]).ok()?;
        #[cfg(windows)]
        let path_str = raw_path_str.replace('\\', "/");
        #[cfg(not(windows))]
        let path_str = raw_path_str.to_owned();
        if (matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C'))
            && let Some(nul2) = raw[idx..].iter().position(|&b| b == 0).map(|p| idx + p)
        {
            let raw_orig = std::str::from_utf8(&raw[idx..nul2]).ok()?;
            #[cfg(windows)]
            let orig_path = raw_orig.replace('\\', "/");
            #[cfg(not(windows))]
            let orig_path = raw_orig.to_owned();
            idx = nul2 + 1;
            if !repo_root.join(&orig_path).exists() {
                tree_entries.remove(orig_path.as_bytes());
            }
        }
        let is_untracked = x == '?' && y == '?';
        let is_internal_runtime_dir = path_str == ".ralph"
            || path_str.starts_with(".ralph/")
            || path_str == ".goshcoder"
            || path_str.starts_with(".goshcoder/");
        if is_untracked && is_internal_runtime_dir {
            continue;
        }
        let full = repo_root.join(&path_str);
        let key = path_str.as_bytes().to_vec();
        let is_dir = full.is_dir()
            && !std::fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink());
        if is_dir {
            // R6-08: NEVER silently skip submodule/gitlink directory entries!
            // If it is a submodule/nested Git repo, hash its HEAD commit + dirty status
            // so submodule changes alter the canonical digest (and fail closed if unreadable).
            let is_gitlink = tree_entries
                .get(&key)
                .is_some_and(|(m, _, _)| m == "160000")
                || full.join(".git").exists();
            if is_gitlink {
                let sub_head = run_git_cancellable(&full, &["rev-parse", "HEAD"], timeout, cancel)
                    .ok()
                    .filter(|o| o.success && !o.stdout.trim().is_empty())
                    .map(|o| o.stdout.trim().to_owned())?;
                let sub_dirty = run_git_cancellable(
                    &full,
                    &[
                        "status",
                        "--porcelain=v1",
                        "-z",
                        "-uall",
                        "--ignore-submodules=none",
                    ],
                    timeout,
                    cancel,
                )
                .ok()
                .filter(|o| o.success)?;
                // R7-15 + R8-15: For dirty submodules, recursively hash the ACTUAL submodule
                // working-tree implementation contents with `--ignore-submodules=none` so
                // distinct dirty contents NEVER collide even under nested ignored submodules!
                let sub_oid = if sub_dirty.stdout_bytes.is_empty() {
                    sub_head
                } else {
                    let sub_content_digest = compute_workspace_implementation_digest_depth(
                        &full,
                        timeout_secs,
                        depth + 1,
                        cancel,
                    )?;
                    format!("{sub_head}-dirty-{sub_content_digest}")
                };
                inspected_submodules.insert(key.clone());
                tree_entries.insert(key, ("160000".to_owned(), "commit".to_owned(), sub_oid));
                continue;
            }
            return None;
        }
        let head_mode = tree_entries.get(&key).map(|(m, _, _)| m.clone());
        let blob_oid = git_normalized_blob_oid_bounded(repo_root, &path_str, timeout, cancel)?;
        if blob_oid == "missing" {
            tree_entries.remove(&key);
        } else {
            let mode = git_worktree_mode_str(repo_root, &path_str, head_mode.as_deref());
            tree_entries.insert(key, (mode, "blob".to_owned(), blob_oid));
        }
    }
    // R8-15: Proactively inspect ALL tracked gitlink (`160000`) entries in `tree_entries`
    // even if `.gitmodules` / `.git/config` suppressed submodule reporting in `git status`!
    let tracked_gitlinks: Vec<Vec<u8>> = tree_entries
        .iter()
        .filter(|(k, (mode, _, _))| mode == "160000" && !inspected_submodules.contains(*k))
        .map(|(k, _)| k.clone())
        .collect();
    for gkey in tracked_gitlinks {
        let gpath = std::str::from_utf8(&gkey).ok()?;
        let full = repo_root.join(gpath);
        if full.join(".git").exists() {
            let sub_head = run_git_cancellable(&full, &["rev-parse", "HEAD"], timeout, cancel)
                .ok()
                .filter(|o| o.success && !o.stdout.trim().is_empty())
                .map(|o| o.stdout.trim().to_owned())?;
            let sub_dirty = run_git_cancellable(
                &full,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "-uall",
                    "--ignore-submodules=none",
                ],
                timeout,
                cancel,
            )
            .ok()
            .filter(|o| o.success)?;
            let sub_oid = if sub_dirty.stdout_bytes.is_empty() {
                sub_head
            } else {
                let sub_content_digest = compute_workspace_implementation_digest_depth(
                    &full,
                    timeout_secs,
                    depth + 1,
                    cancel,
                )?;
                format!("{sub_head}-dirty-{sub_content_digest}")
            };
            tree_entries.insert(gkey, ("160000".to_owned(), "commit".to_owned(), sub_oid));
        }
    }
    Some(hash_canonical_tree_entries(&tree_entries))
}

/// Computes a strictly read-only deterministic SHA-256 fingerprint of the exact
/// implementation tree content including exact path bytes, modes, kinds, and blob OIDs (B03):
/// - Reads tracked tree entries of `HEAD` (`git ls-tree -r -z HEAD`, zero writes to `.git/objects`).
/// - Overlays uncommitted agent-owned paths in `provenance` using their frozen Git-normalized
///   blob OIDs and current tree modes (`"missing"` removes deleted paths).
/// - Produces the 100% IDENTICAL digest before `create_checkpoint`, after `create_checkpoint`,
///   and matches `compute_workspace_implementation_digest` whenever no unowned changes exist!
pub fn compute_expected_implementation_tree_oid(
    workspace: &Path,
    provenance: &GitProvenanceTracker,
    timeout_secs: u64,
) -> Option<String> {
    compute_expected_implementation_tree_oid_cancellable(workspace, provenance, timeout_secs, None)
}

pub fn compute_expected_implementation_tree_oid_cancellable(
    workspace: &Path,
    provenance: &GitProvenanceTracker,
    timeout_secs: u64,
    cancel: Option<&CancellationToken>,
) -> Option<String> {
    if provenance.provenance_overflow
        || !provenance.ambiguous_paths.is_empty()
        || cancel.is_some_and(CancellationToken::is_cancelled)
    {
        return None;
    }
    let timeout = Duration::from_secs(timeout_secs.clamp(5, MAX_GIT_TIMEOUT_SECS));
    let snap = inspect_repository_cancellable(workspace, timeout_secs, cancel);
    if !snap.is_git_repo || snap.inspection_error.is_some() {
        return None;
    }
    let repo_root = snap.repo_root.as_deref()?;
    let mut tree_entries = match &snap.head_state {
        HeadInspectState::Commit(head_sha) => {
            let out = run_git_cancellable(
                repo_root,
                &["ls-tree", "-r", "-z", head_sha.as_str()],
                timeout,
                cancel,
            )
            .ok()?;
            if !out.success {
                return None;
            }
            parse_ls_tree_entries(&out.stdout_bytes)?
        }
        HeadInspectState::Unborn => BTreeMap::new(),
        HeadInspectState::InspectionFailed(_) => return None,
    };
    for rel_path in &provenance.agent_owned_paths {
        let key = rel_path.as_bytes().to_vec();
        let head_mode = tree_entries.get(&key).map(|(m, _, _)| m.clone());
        let blob_oid = provenance
            .agent_expected_blob_hashes
            .get(rel_path)
            .cloned()
            .or_else(|| git_normalized_blob_oid_bounded(repo_root, rel_path, timeout, cancel))?;
        if blob_oid == "missing" {
            tree_entries.remove(&key);
        } else {
            let mode = git_worktree_mode_str(repo_root, rel_path, head_mode.as_deref());
            tree_entries.insert(key, (mode, "blob".to_owned(), blob_oid));
        }
    }
    Some(hash_canonical_tree_entries(&tree_entries))
}

/// R9-09 + R11-04: Computes the repository-native Git blob object ID from raw bytes using
/// bounded, cancellable `git hash-object -t blob --stdin` (honoring SHA-1 or SHA-256 object
/// format AND enforcing strict timeout/cancellation and process-tree termination!).
pub(crate) fn git_hash_object_blob_bytes_bounded(
    repo_root: &Path,
    data: &[u8],
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Option<String> {
    git_hash_object_blob_bytes_bounded_outcome(repo_root, data, timeout, cancel).ok()
}

pub(crate) fn git_hash_object_blob_bytes_bounded_outcome(
    repo_root: &Path,
    data: &[u8],
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<String, String> {
    let (res, _) = run_git_with_env_and_stdin_cancellable_inner(
        repo_root,
        &["hash-object", "-t", "blob", "--stdin"],
        &[],
        Some(data),
        timeout,
        cancel,
    );
    let out = res?;
    if !out.success {
        return Err(format!(
            "git hash-object exited non-zero: {}",
            out.stderr.trim()
        ));
    }
    let oid = out.stdout.trim().to_owned();
    if oid.is_empty() {
        Err("git hash-object produced empty output".to_owned())
    } else {
        Ok(oid)
    }
}

/// Computes the Git-normalized blob object ID for `rel_path` (`git hash-object -- <path>`)
/// so Windows CRLF/LF `text=auto` or clean filters match the frozen staged blob cleanly (R3-01).
///
/// R8-15 + R9-09: Uses `fs::symlink_metadata` (NEVER `Path::exists()`, which follows symlinks!)
/// and hashes symlink targets via `git hash-object -t blob --stdin` on the raw `read_link`
/// bytes so:
/// - Clean tracked symlinks produce the EXACT repository-native Git blob OID stored in `HEAD`
///   and the index (`120000`), matching both `validate_pre_edit` and committed tree digests!
/// - Dangling symlinks pointing to distinct targets produce distinct repository-native Git blob
///   OIDs instead of collapsing into `"missing"`.
fn git_normalized_blob_oid_bounded(
    repo_root: &Path,
    rel_path: &str,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Option<String> {
    let full = repo_root.join(rel_path);
    let meta = match std::fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Some("missing".to_owned());
        }
        Err(_) => return None,
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(&full).ok()?;
        #[cfg(unix)]
        let target_bytes = {
            use std::os::unix::ffi::OsStrExt as _;
            target.as_os_str().as_bytes().to_vec()
        };
        #[cfg(not(unix))]
        let target_bytes = target.to_string_lossy().as_bytes().to_vec();
        return git_hash_object_blob_bytes_bounded(repo_root, &target_bytes, timeout, cancel);
    }
    let out =
        run_git_cancellable(repo_root, &["hash-object", "--", rel_path], timeout, cancel).ok()?;
    if out.success {
        let oid = out.stdout.trim();
        if !oid.is_empty() {
            return Some(oid.to_owned());
        }
    }
    None
}

/// Directly scans raw blob content lines and pathname for secrets without synthesizing
/// unified-diff patch text, so lines beginning with `++`/`--`/`@@` are NEVER treated as
/// diff headers (B05).
fn scan_raw_blob_for_secrets(path: &str, text: &str) -> Vec<SecretFinding> {
    let mut findings = Vec::new();
    if is_sensitive_credential_filename(path) {
        findings.push(SecretFinding {
            path: path.to_owned(),
            rule: "sensitive-credential-filename".to_owned(),
            line_number: 1,
        });
    }
    for (idx, line) in text.lines().enumerate() {
        if let Some(rule) = detect_secret_in_line(line) {
            findings.push(SecretFinding {
                path: path.to_owned(),
                rule: rule.to_owned(),
                line_number: idx + 1,
            });
        }
    }
    findings
}

/// Strict fail-closed NUL-delimited `git diff-tree --raw -z` parser (B05, R6-20).
///
/// 1. Non-empty output MUST end with NUL (`\0`) so truncated final tokens fail closed.
/// 2. Metadata MUST have exact 5 space-separated fields: `:old_mode new_mode old_oid new_oid status`.
/// 3. Modes must be 6 octal digits, OIDs 40 or 64 hex chars AND equal length (`src_oid.len() == dst_oid.len()`).
/// 4. Status-specific invariants:
///    - `A`: zero src_mode/src_oid, non-zero dst_mode/dst_oid
///    - `D`: non-zero src_mode/src_oid, zero dst_mode/dst_oid
///    - `M`/`T`: non-zero src and dst mode/oid
///    - `R`/`C`: valid score `0..=100` (1..=3 digits), non-zero src and dst mode/oid, BOTH src & dst paths non-empty!
pub(crate) fn parse_diff_tree_raw_z_entries(raw: &[u8]) -> Result<Vec<(String, String)>, String> {
    if !raw.is_empty() && !raw.ends_with(&[0]) {
        return Err("unterminated NUL-delimited diff-tree output".to_owned());
    }
    let tokens: Vec<&[u8]> = if raw.is_empty() {
        Vec::new()
    } else {
        raw[..raw.len() - 1].split(|&b| b == 0).collect()
    };
    // R7-25: Validate strictly against Git's actual tree-entry mode set (not arbitrary octal).
    let is_valid_mode = |m: &str| {
        matches!(
            m,
            "000000" | "100644" | "100755" | "120000" | "160000" | "040000"
        )
    };
    let is_valid_oid =
        |id: &str| (id.len() == 40 || id.len() == 64) && id.bytes().all(|b| b.is_ascii_hexdigit());
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let meta = std::str::from_utf8(tokens[idx])
            .map_err(|_| "non-UTF-8 diff-tree metadata record".to_owned())?;
        idx += 1;
        let Some(rest) = meta.strip_prefix(':') else {
            return Err(format!("malformed diff-tree metadata {meta:?}"));
        };
        let parts: Vec<&str> = rest.split(' ').collect();
        if parts.len() != 5
            || !is_valid_mode(parts[0])
            || !is_valid_mode(parts[1])
            || !is_valid_oid(parts[2])
            || !is_valid_oid(parts[3])
            || parts[2].len() != parts[3].len()
        {
            return Err(format!("invalid diff-tree raw metadata record {meta:?}"));
        }
        let src_mode = parts[0];
        let dst_mode = parts[1];
        let src_oid = parts[2];
        let dst_oid = parts[3];
        let status = parts[4];
        let is_rename_or_copy = (status.starts_with('R') || status.starts_with('C'))
            && (2..=4).contains(&status.len())
            && status[1..].bytes().all(|b| b.is_ascii_digit())
            && status[1..].parse::<u16>().is_ok_and(|score| score <= 100);
        let is_single_path_status = matches!(status, "A" | "M" | "D" | "T");
        if !is_single_path_status && !is_rename_or_copy {
            return Err(format!("unsupported diff-tree status {status:?}"));
        }
        let src_zero_mode = src_mode == "000000";
        let dst_zero_mode = dst_mode == "000000";
        let src_zero_oid = src_oid.bytes().all(|b| b == b'0');
        let dst_zero_oid = dst_oid.bytes().all(|b| b == b'0');

        match status {
            "A" => {
                if !src_zero_mode || !src_zero_oid || dst_zero_mode || dst_zero_oid {
                    return Err(format!(
                        "invalid mode/OID combination for addition {meta:?}"
                    ));
                }
            }
            "D" => {
                if src_zero_mode || src_zero_oid || !dst_zero_mode || !dst_zero_oid {
                    return Err(format!(
                        "invalid mode/OID combination for deletion {meta:?}"
                    ));
                }
            }
            "M" => {
                if src_zero_mode
                    || src_zero_oid
                    || dst_zero_mode
                    || dst_zero_oid
                    || src_mode[..2] != dst_mode[..2]
                {
                    return Err(format!(
                        "invalid mode/OID combination for status {status:?} in {meta:?}"
                    ));
                }
            }
            "T" => {
                if src_zero_mode
                    || src_zero_oid
                    || dst_zero_mode
                    || dst_zero_oid
                    || src_mode[..2] == dst_mode[..2]
                {
                    return Err(format!(
                        "invalid type-change mode transition for status {status:?} in {meta:?}"
                    ));
                }
            }
            _ => {
                if src_zero_mode || src_zero_oid || dst_zero_mode || dst_zero_oid {
                    return Err(format!(
                        "invalid mode/OID combination for rename/copy {meta:?}"
                    ));
                }
            }
        }

        let needed_paths = if is_rename_or_copy { 2 } else { 1 };
        if idx + needed_paths > tokens.len() {
            return Err(format!("truncated path token for {meta:?}"));
        }
        let path_token = if is_rename_or_copy {
            let src_path = normalize_git_rel_path(&String::from_utf8_lossy(tokens[idx]));
            if src_path.is_empty() {
                return Err(format!("empty source path for rename/copy {meta:?}"));
            }
            idx += 2;
            tokens[idx - 1]
        } else {
            idx += 1;
            tokens[idx - 1]
        };
        let path = normalize_git_rel_path(&String::from_utf8_lossy(path_token));
        if path.is_empty() {
            return Err(format!("empty path for {meta:?}"));
        }
        if status == "D" {
            continue;
        }
        out.push((dst_oid.to_owned(), path));
    }
    Ok(out)
}

/// RAII lock guard for Git's exclusive `.git/index.lock` file (B02).
struct IndexLockGuard {
    lock_path: PathBuf,
    armed: bool,
}

impl IndexLockGuard {
    fn acquire(lock_path: PathBuf, timeout: Duration) -> Result<(Self, std::fs::File), String> {
        let deadline = Instant::now() + timeout.min(Duration::from_secs(3));
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(file) => {
                    return Ok((
                        Self {
                            lock_path,
                            armed: true,
                        },
                        file,
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "real Git index is locked ({}); preserving user index untouched",
                            lock_path.display()
                        ));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    return Err(format!(
                        "failed acquiring Git index lock {}: {e}",
                        lock_path.display()
                    ));
                }
            }
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for IndexLockGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

/// Atomically synchronizes committed agent paths into the repository's real `.git/index`
/// while holding Git's exclusive `.git/index.lock` so no concurrent `git add` can race
/// between reading current index entries and replacing `.git/index` (B02).
/// R25-P1-11: Revalidates symbolic `HEAD` (`expected_ref`) AND exact committed revision
/// (`expected_head_sha`) under `.git/index.lock` before modifying or replacing `.git/index`
/// so a concurrent branch switch can NEVER stage checkpoint entries onto another branch!
#[allow(clippy::too_many_arguments)]
fn sync_real_index_atomically(
    repo_root: &Path,
    expected_ref: &str,
    expected_head_sha: &str,
    agent_paths: &[String],
    pre_real_index_entries: &BTreeMap<String, Option<String>>,
    pre_head_tree_entries: &BTreeMap<String, Option<String>>,
    committed_blobs: &BTreeMap<String, Option<(String, String)>>,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    // B02: Resolve the effective Git index path via `git rev-parse --git-path index`
    // (honoring linked worktrees and `GIT_INDEX_FILE`!) instead of assuming `.git/index`.
    let real_index_path = match run_git_cancellable(
        repo_root,
        &["rev-parse", "--git-path", "index"],
        timeout,
        cancel,
    ) {
        Ok(o) if o.success && !o.stdout.trim().is_empty() => {
            let p = PathBuf::from(o.stdout.trim());
            if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            }
        }
        Ok(o) => {
            warnings.push(format!(
                "resolve git index path failed: {}",
                o.combined_error()
            ));
            return warnings;
        }
        Err(err) => {
            warnings.push(format!("resolve git index path errored: {err}"));
            return warnings;
        }
    };
    let mut lock_os = real_index_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);

    // 1. Acquire Git's exclusive `.git/index.lock` BEFORE reading or modifying real index!
    let (mut lock_guard, mut lock_file) = match IndexLockGuard::acquire(lock_path.clone(), timeout)
    {
        Ok(pair) => pair,
        Err(err) => {
            warnings.push(err);
            return warnings;
        }
    };

    #[cfg(test)]
    invoke_under_lock_index_sync_test_hook(repo_root);

    // R25-P1-11: Verify symbolic HEAD still points to `expected_ref` AND resolves to
    // `expected_head_sha` under `.git/index.lock` before touching the worktree index!
    let verify_head_ownership = |phase_label: &str| -> std::result::Result<(), String> {
        let sym = run_git_cancellable(repo_root, &["symbolic-ref", "-q", "HEAD"], timeout, cancel)
            .map_err(|e| format!("recheck symbolic HEAD ({phase_label}) errored: {e}"))?;
        let actual_ref = sym.stdout.trim();
        if !sym.success || actual_ref != expected_ref {
            return Err(format!(
                "worktree HEAD changed concurrently ({phase_label}: expected {expected_ref}, observed {:?}); skipped real-index sync and preserved worktree index untouched",
                if sym.success { actual_ref } else { "detached" }
            ));
        }
        let rev = run_git_cancellable(
            repo_root,
            &["rev-parse", "--verify", "HEAD"],
            timeout,
            cancel,
        )
        .map_err(|e| format!("recheck HEAD revision ({phase_label}) errored: {e}"))?;
        let actual_sha = rev.stdout.trim();
        if !rev.success || actual_sha != expected_head_sha {
            return Err(format!(
                "worktree HEAD revision changed concurrently ({phase_label}: expected {expected_head_sha}, observed {actual_sha}); skipped real-index sync and preserved worktree index untouched"
            ));
        }
        Ok(())
    };
    if let Err(reason) = verify_head_ownership("pre-sync") {
        warnings.push(reason);
        return warnings;
    }

    // 2. Copy current real `.git/index` into a private sibling temp file while holding the lock.
    let sync_tmp = TempIndexGuard::new();
    if real_index_path.exists()
        && let Err(e) = std::fs::copy(&real_index_path, &sync_tmp.path)
    {
        warnings.push(format!("copy real index under lock failed: {e}"));
        return warnings;
    }
    let sync_str = sync_tmp.path.to_string_lossy().into_owned();
    let sync_env = [("GIT_INDEX_FILE", sync_str.as_str())];

    // 3. Under the exclusive lock, compare EVERY agent path against its pre-commit snapshot
    //    (propagating ALL inspection errors!) and apply ONLY unchanged entries to `sync_tmp`.
    let mut updated_any = false;
    for p in agent_paths {
        let cur_idx_entry = match read_index_entry(repo_root, p, &sync_env, timeout, cancel) {
            Ok(e) => e,
            Err(err) => {
                warnings.push(format!(
                    "real-index inspection failed for {p} under lock (aborting index sync): {err}"
                ));
                return warnings;
            }
        };
        let pre_idx = pre_real_index_entries.get(p).and_then(Option::as_deref);
        let pre_head = pre_head_tree_entries.get(p).and_then(Option::as_deref);
        let safe_to_sync = cur_idx_entry.as_deref() == pre_idx && pre_idx == pre_head;
        if !safe_to_sync {
            continue;
        }
        let sync_res = match committed_blobs.get(p).and_then(Option::as_ref) {
            Some((mode, blob_sha)) => {
                let cacheinfo = format!("{mode},{blob_sha},{p}");
                run_git_with_env_cancellable(
                    repo_root,
                    &["update-index", "--add", "--cacheinfo", &cacheinfo],
                    &sync_env,
                    timeout,
                    cancel,
                )
            }
            None => run_git_with_env_cancellable(
                repo_root,
                &["update-index", "--force-remove", "--", p],
                &sync_env,
                timeout,
                cancel,
            ),
        };
        match sync_res {
            Ok(o) if o.success => updated_any = true,
            Ok(o) => {
                warnings.push(format!(
                    "update-index failed for {p}: {}",
                    o.combined_error()
                ));
                return warnings;
            }
            Err(err) => {
                warnings.push(format!("update-index errored for {p}: {err}"));
                return warnings;
            }
        }
    }

    if !updated_any {
        return warnings;
    }

    // 4. Write updated index bytes into `.git/index.lock`, fsync, and atomically replace `.git/index`!
    let updated_bytes = match std::fs::read(&sync_tmp.path) {
        Ok(b) => b,
        Err(e) => {
            warnings.push(format!("read synced temp index failed: {e}"));
            return warnings;
        }
    };
    if let Err(e) =
        std::io::Write::write_all(&mut lock_file, &updated_bytes).and_then(|_| lock_file.sync_all())
    {
        warnings.push(format!("write locked index failed: {e}"));
        return warnings;
    }
    drop(lock_file);

    // B02: NEVER unlink `real_index_path` before renaming! Both Unix `rename(2)` and
    // Windows `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` (used by `std::fs::rename`)
    // replace the destination atomically, preserving the original `.git/index` untouched
    // if replacement fails for any reason!
    #[cfg(test)]
    let injected_err = take_injected_index_replace_failure(repo_root);
    #[cfg(not(test))]
    let injected_err: Option<String> = None;

    // R26-P1-11: Acquire non-blocking `.git/HEAD.lock` (create_new) across `pre-replace`
    // verification and atomic replacement so a concurrent ref-only HEAD switch cannot race
    // with replacement OR Windows sharing-violation retries (if HEAD.lock is already held,
    // conservatively skip real-index sync without deadlocking!). Also revalidate HEAD on
    // EVERY Windows replacement retry before attempting `fs::rename`!
    let head_lock_path = match run_git_cancellable(
        repo_root,
        &["rev-parse", "--git-path", "HEAD"],
        timeout,
        cancel,
    ) {
        Ok(o) if o.success && !o.stdout.trim().is_empty() => {
            let raw = PathBuf::from(o.stdout.trim());
            let head_path = if raw.is_absolute() {
                raw
            } else {
                repo_root.join(raw)
            };
            let mut os = head_path.into_os_string();
            os.push(".lock");
            PathBuf::from(os)
        }
        _ => {
            warnings.push(
                "could not resolve Git HEAD path before real-index replace; skipped real-index sync"
                    .to_owned(),
            );
            return warnings;
        }
    };
    let head_lock_file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&head_lock_path)
    {
        Ok(f) => f,
        Err(e) => {
            warnings.push(format!(
                "concurrent HEAD update in progress ({e}); skipped real-index sync and preserved worktree index untouched"
            ));
            return warnings;
        }
    };
    drop(head_lock_file);
    let _head_lock_guard = IndexLockGuard {
        lock_path: head_lock_path,
        armed: true,
    };

    // R26-P1-11 + R27-P1-09: For any branch-backed HEAD (`refs/...`), strictly require
    // resolving AND acquiring non-blocking `<expected_ref>.lock` (failing CLOSED by skipping
    // real-index sync conservatively whenever path resolution, parent directory presence, or
    // lock creation fails) so concurrent branch-ref updates (`git update-ref`, `git reset --soft`,
    // concurrent `git commit`) can NEVER advance `expected_ref` during Windows replacement retries!
    let _ref_lock_guard = if expected_ref.starts_with("refs/") {
        let ref_path = match run_git_cancellable(
            repo_root,
            &["rev-parse", "--git-path", expected_ref],
            timeout,
            cancel,
        ) {
            Ok(o) if o.success && !o.stdout.trim().is_empty() => {
                let raw = PathBuf::from(o.stdout.trim());
                if raw.is_absolute() {
                    raw
                } else {
                    repo_root.join(raw)
                }
            }
            Ok(o) => {
                warnings.push(format!(
                    "could not resolve Git ref path for {expected_ref} ({}); conservatively skipped real-index sync and preserved worktree index untouched",
                    o.combined_error()
                ));
                return warnings;
            }
            Err(e) => {
                warnings.push(format!(
                    "resolving Git ref path for {expected_ref} errored ({e}); conservatively skipped real-index sync and preserved worktree index untouched"
                ));
                return warnings;
            }
        };
        if !ref_path.parent().is_some_and(Path::is_dir) {
            warnings.push(format!(
                "Git ref directory for {expected_ref} ({}) is absent (packed-only or unavailable); conservatively skipped real-index sync and preserved worktree index untouched",
                ref_path.display()
            ));
            return warnings;
        }
        let mut os = ref_path.into_os_string();
        os.push(".lock");
        let ref_lock_path = PathBuf::from(os);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&ref_lock_path)
        {
            Ok(f) => {
                drop(f);
                Some(IndexLockGuard {
                    lock_path: ref_lock_path,
                    armed: true,
                })
            }
            Err(e) => {
                warnings.push(format!(
                    "concurrent ref update in progress for {expected_ref} ({e}); skipped real-index sync and preserved worktree index untouched"
                ));
                return warnings;
            }
        }
    } else {
        None
    };

    if let Err(reason) = verify_head_ownership("pre-replace") {
        warnings.push(reason);
        return warnings;
    }

    let replace_res: Result<(), std::io::Error> = if let Some(err_msg) = injected_err {
        Err(std::io::Error::other(err_msg))
    } else {
        replace_index_file_atomically(&lock_path, &real_index_path, || {
            verify_head_ownership("replace-retry")
        })
    };
    match replace_res {
        Ok(()) => lock_guard.disarm(),
        Err(e) => warnings.push(format!(
            "atomic replace real index failed (original index preserved): {e}"
        )),
    }
    warnings
}

fn replace_index_file_atomically(
    lock_path: &Path,
    real_index_path: &Path,
    mut verify_before_retry: impl FnMut() -> Result<(), String>,
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut last_err = None;
        for attempt in 0..20u32 {
            if attempt > 0
                && let Err(reason) = verify_before_retry()
            {
                return Err(std::io::Error::other(reason));
            }
            match std::fs::rename(lock_path, real_index_path) {
                Ok(()) => return Ok(()),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock
                    ) || matches!(err.raw_os_error(), Some(5 | 32 | 33)) =>
                {
                    last_err = Some(err);
                    std::thread::sleep(Duration::from_millis(u64::from(attempt + 1).min(10) * 2));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::other("index replace retries exhausted")))
    }
    #[cfg(not(windows))]
    {
        let _ = &mut verify_before_retry;
        std::fs::rename(lock_path, real_index_path)
    }
}

fn normalize_path_identity(path: &Path) -> String {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = canon.to_string_lossy().replace('\\', "/");
    let stripped = raw.strip_prefix("//?/").unwrap_or(&raw);
    if cfg!(windows) {
        stripped.to_ascii_lowercase()
    } else {
        stripped.to_owned()
    }
}

fn scrub_git_url_credentials(text: &str, raw_url: &str, sanitized_url: &str) -> String {
    let mut out = if !raw_url.is_empty() && raw_url != sanitized_url {
        text.replace(raw_url, sanitized_url)
    } else {
        text.to_owned()
    };
    // Also scrub any embedded `scheme://user:pass@host` tokens echoed by Git stderr!
    for scheme in ["https://", "http://", "ssh://", "git+ssh://", "ssh+git://"] {
        let mut search_from = 0usize;
        while let Some(rel_pos) = out[search_from..].find(scheme) {
            let start = search_from + rel_pos;
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | ')' | ']'))
                .map_or(out.len(), |p| start + p);
            let candidate = &out[start..end];
            let norm = normalize_remote_identity(candidate);
            if norm != candidate {
                out.replace_range(start..end, &norm);
                search_from = start + norm.len();
            } else {
                search_from = end;
            }
        }
    }
    out
}

fn bytes_fingerprint(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

/// Computes the exact mode-aware fingerprint (`x:<sha256>` for executable regular files,
/// `f:<sha256>` for non-executable regular files) shared between `tools.rs` exact mutation
/// capture and `GitProvenanceTracker` (R6-10).
pub fn compute_bytes_fingerprint_with_mode(bytes: &[u8], executable: bool) -> String {
    let prefix = if executable { "x" } else { "f" };
    format!("{prefix}:{}", bytes_fingerprint(bytes))
}

/// Computes the exact mode-aware fingerprint of an on-disk path (`x:<sha256>`, `f:<sha256>`,
/// `l:<sha256>` for symlinks, or `"missing"` if absent; R6-10).
pub fn compute_file_fingerprint(path: &Path) -> String {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return "missing".to_owned();
    };
    if meta.file_type().is_symlink() {
        return match std::fs::read_link(path) {
            Ok(target) => format!(
                "l:{}",
                bytes_fingerprint(target.to_string_lossy().as_bytes())
            ),
            Err(_) => "missing".to_owned(),
        };
    }
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    match std::fs::read(path) {
        Ok(bytes) => compute_bytes_fingerprint_with_mode(&bytes, executable),
        Err(_) => "missing".to_owned(),
    }
}

fn file_fingerprint(workspace: &Path, repo_root: Option<&Path>, rel_path: &str) -> String {
    let base = repo_root.unwrap_or(workspace);
    compute_file_fingerprint(&base.join(rel_path))
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(i64::MAX as u128) as i64)
}

#[cfg(test)]
type PreIndexSyncHook = Box<dyn FnOnce(&Path) + Send>;

#[cfg(test)]
fn canonical_hook_key(repo_root: &Path) -> PathBuf {
    std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf())
}

#[cfg(test)]
static PRE_INDEX_SYNC_TEST_HOOK: std::sync::OnceLock<
    std::sync::Mutex<BTreeMap<PathBuf, PreIndexSyncHook>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn invoke_pre_index_sync_test_hook(repo_root: &Path) {
    let Some(slot) = PRE_INDEX_SYNC_TEST_HOOK.get() else {
        return;
    };
    let hook = slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&canonical_hook_key(repo_root));
    if let Some(hook) = hook {
        hook(repo_root);
    }
}

#[cfg(test)]
static UNDER_LOCK_INDEX_SYNC_TEST_HOOK: std::sync::OnceLock<
    std::sync::Mutex<BTreeMap<PathBuf, PreIndexSyncHook>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn invoke_under_lock_index_sync_test_hook(repo_root: &Path) {
    let Some(slot) = UNDER_LOCK_INDEX_SYNC_TEST_HOOK.get() else {
        return;
    };
    let hook = slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&canonical_hook_key(repo_root));
    if let Some(hook) = hook {
        hook(repo_root);
    }
}

#[cfg(test)]
static INJECT_INDEX_REPLACE_FAILURE: std::sync::OnceLock<
    std::sync::Mutex<BTreeMap<PathBuf, String>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn take_injected_index_replace_failure(repo_root: &Path) -> Option<String> {
    let slot = INJECT_INDEX_REPLACE_FAILURE.get()?;
    slot.lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&canonical_hook_key(repo_root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_git_workspace(label: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-git-auto-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let bare = root.join("remote.git");
        let work = root.join("work dir café");
        fs::create_dir_all(&bare).expect("bare dir");
        fs::create_dir_all(&work).expect("work dir");

        let timeout = Duration::from_secs(30);
        assert!(
            run_git(&bare, &["init", "--bare", "-b", "dev-main"], timeout)
                .unwrap()
                .success
        );
        assert!(
            run_git(&work, &["init", "-b", "dev-main"], timeout)
                .unwrap()
                .success
        );
        assert!(
            run_git(
                &work,
                &["config", "user.email", "test@goshcoder.dev"],
                timeout
            )
            .unwrap()
            .success
        );
        assert!(
            run_git(&work, &["config", "user.name", "GoshCoder Test"], timeout)
                .unwrap()
                .success
        );
        fs::write(work.join("README.md"), "# Demo\n").expect("readme");
        assert!(
            run_git(&work, &["add", "README.md"], timeout)
                .unwrap()
                .success
        );
        assert!(
            run_git(&work, &["commit", "-m", "initial"], timeout)
                .unwrap()
                .success
        );
        let bare_str = bare.to_string_lossy().into_owned();
        assert!(
            run_git(&work, &["remote", "add", "origin", &bare_str], timeout)
                .unwrap()
                .success
        );
        assert!(
            run_git(&work, &["push", "-u", "origin", "dev-main"], timeout)
                .unwrap()
                .success
        );
        (root, work, bare)
    }

    #[test]
    fn a_secret_is_a_token_and_not_a_placeholder() {
        assert!(detect_secret_in_line("Authorization: Bearer $TOKEN").is_none());
        assert!(detect_secret_in_line("the xai- prefix is used by xAI keys").is_none());
        let token = format!("Authorization: Bearer {}", "a1".repeat(16));
        assert!(detect_secret_in_line(&token).is_some());
    }

    #[test]
    fn checkpoint_commits_only_agent_files_and_preserves_dirty_user_worktree() {
        let (root, work, _bare) = temp_git_workspace("dirty-preserve");
        // Pre-existing dirty user edit + untracked user note
        fs::write(work.join("README.md"), "# User local edits\n").expect("user edit");
        fs::write(work.join("user-notes.txt"), "private wip\n").expect("user note");

        let mut state = GitAutomationState::default();
        let snap = inspect_repository(&work, 30);
        state.provenance.capture_baseline(&work, &snap);

        // Agent edits a new file with spaces and Unicode in name
        let agent_file = work.join("src").join("feature café.rs");
        fs::create_dir_all(agent_file.parent().unwrap()).unwrap();
        fs::write(&agent_file, "pub fn answer() -> u32 { 42 }\n").unwrap();
        state.provenance.record_agent_path(&work, &agent_file);

        let settings = GitAutomationSettings {
            mode: GitAutomationMode::LocalCheckpoints,
            ..Default::default()
        };
        let gate = GitGateContext {
            verification_passed: true,
            verified_implementation_digest: compute_workspace_implementation_digest(&work, 15),
            ..Default::default()
        };
        let outcome = create_checkpoint(
            &work,
            &settings,
            &mut state,
            GitCheckpointTrigger::RalphIteration,
            "iter-1",
            Some("feat: add answer helper"),
            &gate,
            false,
            false,
        );
        match outcome {
            GitOperationOutcome::Committed {
                record,
                preserved_user_paths,
            } => {
                // R6-08: Because dirty user files were preserved outside the commit, the
                // committed tree differs from the full workspace digest -> local unverified checkpoint!
                assert!(!record.verified);
                assert_eq!(record.files_committed, 1);
                assert_eq!(preserved_user_paths.len(), 2);
            }
            other => panic!("expected Committed, got {other:?}"),
        }

        // User's dirty worktree must still be untouched and unstaged!
        let after = inspect_repository(&work, 30);
        assert_eq!(after.worktree_entries.len(), 2);
        assert!(
            after
                .worktree_entries
                .iter()
                .all(|e| !e.has_staged_change())
        );

        // Once user's dirty files are cleaned and agent commits verified clean work, `record.verified` is true!
        fs::remove_file(work.join("user-notes.txt")).unwrap();
        assert!(
            run_git(
                &work,
                &["checkout", "--", "README.md"],
                Duration::from_secs(15)
            )
            .unwrap()
            .success
        );
        fs::write(&agent_file, "pub fn answer() -> u32 { 43 }\n").unwrap();
        state.provenance.record_agent_path(&work, &agent_file);
        let clean_gate = GitGateContext {
            verification_passed: true,
            verified_implementation_digest: compute_workspace_implementation_digest(&work, 15),
            ..Default::default()
        };
        match create_checkpoint(
            &work,
            &settings,
            &mut state,
            GitCheckpointTrigger::RalphIteration,
            "iter-2-clean",
            Some("feat: clean verified answer helper"),
            &clean_gate,
            false,
            false,
        ) {
            GitOperationOutcome::Committed { record, .. } => {
                assert!(record.verified);
                assert_eq!(record.files_committed, 1);
            }
            other => panic!("expected clean verified Committed, got {other:?}"),
        }

        // Running again with no new agent changes produces SkippedDuplicateCheckpoint / SkippedNoChanges.
        let again = create_checkpoint(
            &work,
            &settings,
            &mut state,
            GitCheckpointTrigger::RalphIteration,
            "iter-1",
            Some("duplicate"),
            &gate,
            false,
            false,
        );
        assert!(matches!(
            again,
            GitOperationOutcome::SkippedDuplicateCheckpoint { .. }
                | GitOperationOutcome::SkippedNoChanges
        ));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unrelated_staged_changes_and_secrets_block_checkpoint() {
        let (root, work, _bare) = temp_git_workspace("staged-and-secrets");
        let mut state = GitAutomationState::default();
        let snap = inspect_repository(&work, 30);
        state.provenance.capture_baseline(&work, &snap);

        // User stages an unrelated file
        fs::write(work.join("user-staged.txt"), "staged by human\n").unwrap();
        assert!(
            run_git(&work, &["add", "user-staged.txt"], Duration::from_secs(30))
                .unwrap()
                .success
        );

        let agent_file = work.join("app.rs");
        fs::write(&agent_file, "fn main() {}\n").unwrap();
        state.provenance.record_agent_path(&work, &agent_file);

        let settings = GitAutomationSettings {
            mode: GitAutomationMode::LocalCheckpoints,
            ..Default::default()
        };
        let gate = GitGateContext {
            verification_passed: true,
            ..Default::default()
        };
        let out = create_checkpoint(
            &work,
            &settings,
            &mut state,
            GitCheckpointTrigger::CorrectiveWork,
            "fix-1",
            None,
            &gate,
            false,
            false,
        );
        assert!(matches!(
            out,
            GitOperationOutcome::PausedAmbiguousOwnership { .. }
        ));

        // Unstage user file and put a fake secret inside the agent file.
        let _ = run_git(
            &work,
            &["reset", "--", "user-staged.txt"],
            Duration::from_secs(30),
        );
        let _ = fs::remove_file(work.join("user-staged.txt"));
        fs::write(
            &agent_file,
            "const KEY: &str = \"sk-or-v1-1234567890abcdef1234567890abcdef\";\n",
        )
        .unwrap();
        state.provenance.record_agent_path(&work, &agent_file);

        let out2 = create_checkpoint(
            &work,
            &settings,
            &mut state,
            GitCheckpointTrigger::CorrectiveWork,
            "fix-2",
            None,
            &gate,
            false,
            false,
        );
        assert!(matches!(
            out2,
            GitOperationOutcome::PausedSecretsDetected { .. }
        ));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn authorized_publish_divergence_and_interrupted_push_reconciliation() {
        let (root, work, bare) = temp_git_workspace("publish-flow");
        let snap = inspect_repository(&work, 30);
        let mut settings = GitAutomationSettings {
            mode: GitAutomationMode::VerifiedPublish,
            ..Default::default()
        };
        let mut state = GitAutomationState::default();
        state.provenance.capture_baseline(&work, &snap);

        // Agent creates a verified commit.
        let f = work.join("lib.rs");
        fs::write(&f, "pub fn ok() -> bool { true }\n").unwrap();
        state.provenance.record_agent_path(&work, &f);
        let impl_dig = compute_workspace_implementation_digest(&work, 15);
        let gate = GitGateContext {
            verification_passed: true,
            advisor_required: true,
            advisor_approval_valid: true,
            task_id: 1,
            phase: "hardening".to_owned(),
            verification_fingerprint: Some("vf-test-hardening-1".to_owned()),
            advisor_approval_id: Some("hardening-1:hash-1".to_owned()),
            verified_implementation_digest: impl_dig.clone(),
            approved_implementation_digest: impl_dig,
            ..Default::default()
        };
        assert!(matches!(
            create_checkpoint(
                &work,
                &settings,
                &mut state,
                GitCheckpointTrigger::HardeningComplete,
                "hard-1",
                Some("fix: hardening complete"),
                &gate,
                false,
                false,
            ),
            GitOperationOutcome::Committed { .. }
        ));

        // Without explicit repository authorization, publish MUST be rejected!
        assert!(matches!(
            publish_verified_changes(
                &work,
                &settings,
                &mut state,
                &gate,
                false,
                false,
                |_| Ok(())
            ),
            GitOperationOutcome::PausedUnauthorizedDestination { .. }
        ));

        // Authorize the non-main branch `dev-main`.
        settings.authorize_repository(AuthorizedGitRepository {
            repo_id: snap.repo_identity(),
            repo_root: snap.repo_root.as_ref().map(|p| p.display().to_string()),
            remote_name: "origin".to_owned(),
            remote_url: bare.display().to_string(),
            destination_branch: "dev-main".to_owned(),
            allow_publish: true,
            allow_hardening_fast_forward: false,
            require_verification: true,
            require_advisor_approval: true,
            authorized_at_ms: now_epoch_ms(),
        });

        // Stale advisor approval blocks publication!
        let stale_gate = GitGateContext {
            verification_passed: true,
            advisor_required: true,
            advisor_approval_valid: false,
            ..Default::default()
        };
        assert!(matches!(
            publish_verified_changes(
                &work,
                &settings,
                &mut state,
                &stale_gate,
                false,
                false,
                |_| Ok(())
            ),
            GitOperationOutcome::BlockedPublicationGates { .. }
        ));

        // Valid gates -> publishes cleanly!
        let mut persisted_pushing = false;
        let pub_out =
            publish_verified_changes(&work, &settings, &mut state, &gate, false, false, |s| {
                if s.pending_publication
                    .as_ref()
                    .is_some_and(|p| p.stage == PendingPublicationStage::Pushing)
                {
                    persisted_pushing = true;
                }
                Ok(())
            });
        assert!(persisted_pushing);
        let published_sha = match pub_out {
            GitOperationOutcome::Published { record } => record.commit_sha,
            other => panic!("expected Published, got {other:?}"),
        };

        // Duplicate publication is prevented!
        assert!(matches!(
            publish_verified_changes(
                &work,
                &settings,
                &mut state,
                &gate,
                false,
                false,
                |_| Ok(())
            ),
            GitOperationOutcome::AlreadyPublished { .. }
        ));

        // Simulate crash mid-push where commit actually landed on remote -> reconciles cleanly!
        state.last_published = None;
        state.pending_publication = Some(PendingGitPublication {
            publication_id: "crash-1".to_owned(),
            repo_id: snap.repo_identity(),
            target_sha: published_sha,
            remote_name: "origin".to_owned(),
            remote_url: bare.display().to_string(),
            destination_branch: "dev-main".to_owned(),
            source_branch: "dev-main".to_owned(),
            stage: PendingPublicationStage::Pushing,
            attempts: 1,
            last_error: None,
            created_at_ms: now_epoch_ms(),
            updated_at_ms: now_epoch_ms(),
        });
        assert!(matches!(
            publish_verified_changes(
                &work,
                &settings,
                &mut state,
                &gate,
                false,
                false,
                |_| Ok(())
            ),
            GitOperationOutcome::ReconciledAlreadyPublished { .. }
        ));

        // Simulate remote divergence via a second clone pushing a conflicting commit.
        let other = root.join("other-clone");
        let bare_str = bare.to_string_lossy().into_owned();
        assert!(
            run_git(
                &root,
                &["clone", &bare_str, other.to_str().unwrap()],
                Duration::from_secs(30)
            )
            .unwrap()
            .success
        );
        let _ = run_git(
            &other,
            &["config", "user.email", "other@goshcoder.dev"],
            Duration::from_secs(30),
        );
        let _ = run_git(
            &other,
            &["config", "user.name", "Other"],
            Duration::from_secs(30),
        );
        fs::write(other.join("remote-only.txt"), "from remote\n").unwrap();
        assert!(
            run_git(&other, &["add", "remote-only.txt"], Duration::from_secs(30))
                .unwrap()
                .success
        );
        assert!(
            run_git(
                &other,
                &["commit", "-m", "remote commit"],
                Duration::from_secs(30)
            )
            .unwrap()
            .success
        );
        assert!(
            run_git(
                &other,
                &["push", "origin", "dev-main"],
                Duration::from_secs(30)
            )
            .unwrap()
            .success
        );

        // Make a new local agent commit in `work`.
        fs::write(&f, "pub fn ok() -> bool { 1 == 1 }\n").unwrap();
        state.provenance.record_agent_path(&work, &f);
        let impl_dig_2 = compute_workspace_implementation_digest(&work, 15);
        let gate2 = GitGateContext {
            verified_implementation_digest: impl_dig_2.clone(),
            approved_implementation_digest: impl_dig_2,
            ..gate.clone()
        };
        assert!(matches!(
            create_checkpoint(
                &work,
                &settings,
                &mut state,
                GitCheckpointTrigger::VerifiedMilestone,
                "m-2",
                Some("feat: local diverge"),
                &gate2,
                false,
                false,
            ),
            GitOperationOutcome::Committed { .. }
        ));

        // Publish MUST pause on remote divergence and preserve all local work!
        assert!(matches!(
            publish_verified_changes(&work, &settings, &mut state, &gate2, false, false, |_| Ok(
                ()
            )),
            GitOperationOutcome::PausedRemoteDiverged { .. }
        ));
        assert!(fs::read_to_string(&f).unwrap().contains("1 == 1"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_git_settings_strip_repository_authorizations_and_publish_mode() {
        let mut settings = GitAutomationSettings {
            mode: GitAutomationMode::VerifiedPublish,
            secret_scanning: false,
            ..Default::default()
        };
        settings.authorize_repository(AuthorizedGitRepository {
            repo_id: "git:abc:/repo".to_owned(),
            remote_name: "origin".to_owned(),
            remote_url: "https://user:secret@github.com/org/repo.git".to_owned(),
            destination_branch: "release".to_owned(),
            allow_publish: true,
            ..Default::default()
        });
        assert_eq!(
            settings.authorized_repositories[0].remote_url,
            "https://github.com/org/repo.git"
        );
        let portable = settings.portable();
        assert_eq!(portable.mode, GitAutomationMode::LocalCheckpoints);
        assert!(portable.secret_scanning);
        assert!(portable.authorized_repositories.is_empty());
    }
}
