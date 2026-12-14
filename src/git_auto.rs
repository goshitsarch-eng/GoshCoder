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
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum command timeout in seconds (10 minutes).
const MAX_GIT_TIMEOUT_SECS: u64 = 600;
/// Poll interval while waiting for a Git subprocess with a bounded timeout.
const GIT_WAIT_POLL: Duration = Duration::from_millis(20);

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
    pub fn find_authorization(&self, repo: &GitRepoSnapshot) -> Option<&AuthorizedGitRepository> {
        if !repo.is_git_repo {
            return None;
        }
        let repo_id = repo.repo_identity();
        let canonical_root = repo
            .repo_root
            .as_deref()
            .map(normalize_path_identity)
            .unwrap_or_default();

        self.authorized_repositories.iter().find(|auth| {
            let id_matches = !auth.repo_id.is_empty()
                && (auth.repo_id == repo_id
                    || (!canonical_root.is_empty()
                        && normalize_path_identity(Path::new(&auth.repo_id)) == canonical_root)
                    || auth
                        .repo_root
                        .as_deref()
                        .is_some_and(|r| normalize_path_identity(Path::new(r)) == canonical_root));
            if !id_matches {
                return false;
            }
            let Some(actual_url) = repo.remotes.get(&auth.remote_name) else {
                return false;
            };
            normalize_remote_identity(actual_url) == normalize_remote_identity(&auth.remote_url)
        })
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

/// Tracks ownership of modified paths so unrelated user changes are preserved.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GitProvenanceTracker {
    /// Paths that were already dirty/untracked before agent edits (`rel_path -> fingerprint`).
    pub baseline_dirty: BTreeMap<String, String>,
    /// Normalized relative paths confirmed created/edited by GoshCoder agent work.
    pub agent_owned_paths: BTreeSet<String>,
    /// True once baseline capture has been initialized for the active workspace.
    pub baseline_captured: bool,
}

impl GitProvenanceTracker {
    pub fn record_agent_path(&mut self, repo_root: &Path, path: &Path) {
        if let Some(rel) = relative_git_path(repo_root, path) {
            self.agent_owned_paths.insert(rel);
        }
    }

    pub fn record_agent_rel_path(&mut self, rel_path: &str) {
        let norm = normalize_git_rel_path(rel_path);
        if !norm.is_empty() {
            self.agent_owned_paths.insert(norm);
        }
    }

    /// Captures pre-existing dirty/untracked worktree entries and their content
    /// fingerprints without overwriting paths already owned by the agent.
    pub fn capture_baseline(&mut self, workspace: &Path, snapshot: &GitRepoSnapshot) {
        self.baseline_dirty.clear();
        for entry in &snapshot.worktree_entries {
            if !self.agent_owned_paths.contains(&entry.path) {
                let fp = file_fingerprint(workspace, snapshot.repo_root.as_deref(), &entry.path);
                self.baseline_dirty.insert(entry.path.clone(), fp);
            }
        }
        self.baseline_captured = true;
    }

    /// Attributes newly changed paths after an agent turn (comparing against a
    /// pre-turn worktree snapshot) strictly when the path was clean pre-turn
    /// or already agent-owned.
    pub fn attribute_turn_changes(
        &mut self,
        workspace: &Path,
        before: &BTreeMap<String, String>,
        after_snapshot: &GitRepoSnapshot,
    ) {
        for entry in &after_snapshot.worktree_entries {
            let after_fp =
                file_fingerprint(workspace, after_snapshot.repo_root.as_deref(), &entry.path);
            match before.get(&entry.path) {
                None => {
                    // File was clean before this turn and changed during the turn.
                    if !self.baseline_dirty.contains_key(&entry.path) {
                        self.agent_owned_paths.insert(entry.path.clone());
                    }
                }
                Some(prev_fp) if prev_fp != &after_fp => {
                    // Already agent-owned files remain agent-owned; pre-existing user
                    // dirty files that changed stay out of `agent_owned_paths` so
                    // ambiguous edits trigger a safe pause rather than stealing user work.
                    if !self.baseline_dirty.contains_key(&entry.path) {
                        self.agent_owned_paths.insert(entry.path.clone());
                    }
                }
                Some(_) => {}
            }
        }
    }

    pub fn clear_committed_paths(&mut self, committed: &[String]) {
        for p in committed {
            self.agent_owned_paths.remove(p);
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

/// Complete non-mutating inspection snapshot of a Git repository.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GitRepoSnapshot {
    pub is_git_repo: bool,
    pub repo_root: Option<PathBuf>,
    pub root_commit: Option<String>,
    pub current_branch: Option<String>,
    pub detached_head: bool,
    pub head_sha: Option<String>,
    pub head_short: Option<String>,
    pub remotes: BTreeMap<String, String>,
    pub worktree_entries: Vec<WorktreeEntry>,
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

    pub fn is_dirty(&self) -> bool {
        !self.worktree_entries.is_empty()
    }
}

/// Inspects `workspace` without mutating any repository state.
pub fn inspect_repository(workspace: &Path, timeout_secs: u64) -> GitRepoSnapshot {
    let timeout = Duration::from_secs(timeout_secs.clamp(5, MAX_GIT_TIMEOUT_SECS));
    let Ok(top) = run_git(workspace, &["rev-parse", "--show-toplevel"], timeout) else {
        return GitRepoSnapshot::default();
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

    let head_sha = run_git(&repo_root, &["rev-parse", "--verify", "HEAD"], timeout)
        .ok()
        .filter(|o| o.success)
        .map(|o| o.stdout.trim().to_owned())
        .filter(|s| !s.is_empty());
    let head_short = head_sha
        .as_deref()
        .map(|s| s.chars().take(12).collect::<String>());

    let root_commit = run_git(
        &repo_root,
        &["rev-list", "--max-parents=0", "HEAD"],
        timeout,
    )
    .ok()
    .filter(|o| o.success)
    .and_then(|o| {
        o.stdout
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_owned)
    });

    let branch_out = run_git(&repo_root, &["symbolic-ref", "--short", "HEAD"], timeout).ok();
    let (current_branch, detached_head) = match branch_out {
        Some(o) if o.success && !o.stdout.trim().is_empty() => {
            (Some(o.stdout.trim().to_owned()), false)
        }
        _ => (None, head_sha.is_some()),
    };

    let mut remotes = BTreeMap::new();
    if let Ok(rem_out) = run_git(&repo_root, &["remote"], timeout)
        && rem_out.success
    {
        for name in rem_out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        {
            if let Ok(url_out) = run_git(&repo_root, &["remote", "get-url", name], timeout)
                && url_out.success
            {
                let url = url_out.stdout.trim();
                if !url.is_empty() {
                    remotes.insert(name.to_owned(), url.to_owned());
                }
            }
        }
    }

    let worktree_entries = run_git(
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
    )
    .ok()
    .filter(|o| o.success)
    .map(|o| parse_porcelain_v2_z(&o.stdout_bytes))
    .unwrap_or_default();

    GitRepoSnapshot {
        is_git_repo: true,
        repo_root: Some(repo_root),
        root_commit,
        current_branch,
        detached_head,
        head_sha,
        head_short,
        remotes,
        worktree_entries,
    }
}

/// Captures a worktree content-fingerprint map for pre/post turn change attribution.
pub fn snapshot_worktree_fingerprints(
    workspace: &Path,
    snapshot: &GitRepoSnapshot,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in &snapshot.worktree_entries {
        let fp = file_fingerprint(workspace, snapshot.repo_root.as_deref(), &entry.path);
        map.insert(entry.path.clone(), fp);
    }
    map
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
        if is_agent_owned {
            // If this file was ALSO dirty before the agent touched it, ownership is
            // mixed unless the user explicitly resolved it.
            if tracker.baseline_dirty.contains_key(&entry.path) {
                ambiguous_paths.push(entry.path.clone());
            } else {
                agent_paths.push(entry.path.clone());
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
            // Avoid flagging tiny docs/test prefixes without payload characters after the prefix
            // (except PEM headers which are always secrets).
            if needle.starts_with("BEGIN ") || trimmed.len() >= pos + needle.len() + 8 {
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
    if gate.in_read_only_audit {
        return Err(Box::new(GitOperationOutcome::PausedReadOnlyAudit));
    }
    if !explicit_manual_publish && settings.mode != GitAutomationMode::VerifiedPublish {
        return Err(Box::new(GitOperationOutcome::Disabled));
    }
    let Some(auth) = settings.find_authorization(repo).cloned() else {
        return Err(Box::new(GitOperationOutcome::PausedUnauthorizedDestination {
            reason: "no explicit repository/remote/branch publication authorization configured for this repository".to_owned(),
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
    if let Some(cp) = state.last_checkpoint.as_ref()
        && repo.head_sha.as_deref() == Some(cp.commit_sha.as_str())
        && !cp.verified
    {
        blocked.push(
            "HEAD is an unverified intermediate local checkpoint and cannot be published until verified"
                .to_owned(),
        );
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

    // Branch match vs authorized hardening fast-forward check.
    if let Some(cur_branch) = repo.current_branch.as_deref()
        && cur_branch != auth.destination_branch
        && !(gate.is_hardening_release && auth.allow_hardening_fast_forward)
    {
        blocked.push(format!(
            "current branch {cur_branch:?} does not match authorized destination branch {:?} (and hardening fast-forward is not authorized)",
            auth.destination_branch
        ));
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
    let snapshot = inspect_repository(workspace, settings.command_timeout_seconds);
    if !snapshot.is_git_repo {
        return GitOperationOutcome::SkippedNotGitRepo;
    }
    let Some(repo_root) = snapshot.repo_root.as_deref() else {
        return GitOperationOutcome::SkippedNotGitRepo;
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

    // Stage ONLY the verified agent-owned paths explicitly (never `git add -A`).
    let mut add_args: Vec<&str> = vec!["add", "--"];
    for p in &agent_paths {
        add_args.push(p.as_str());
    }
    match run_git(repo_root, &add_args, timeout) {
        Ok(o) if o.success => {}
        Ok(o) => {
            let reason = format!("git add failed: {}", o.combined_error());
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

    // Guard against empty commits.
    if let Ok(diff_quiet) = run_git(repo_root, &["diff", "--cached", "--quiet"], timeout)
        && diff_quiet.success
    {
        return GitOperationOutcome::SkippedNoChanges;
    }

    // Secret scan staged diff before committing.
    if settings.secret_scanning
        && let Ok(diff_out) = run_git(
            repo_root,
            &[
                "-c",
                "core.quotepath=false",
                "diff",
                "--cached",
                "--unified=0",
            ],
            timeout,
        )
        && diff_out.success
    {
        let findings = scan_unified_diff_for_secrets(&diff_out.stdout);
        if !findings.is_empty() {
            // Unstage strictly our paths to leave the index clean.
            let mut reset_args = vec!["reset", "--"];
            for p in &agent_paths {
                reset_args.push(p.as_str());
            }
            let _ = run_git(repo_root, &reset_args, timeout);
            state.last_failure = Some(format!(
                "secret scan blocked checkpoint ({} finding(s))",
                findings.len()
            ));
            return GitOperationOutcome::PausedSecretsDetected { findings };
        }
    }

    // Deduplicate against an identical tree hash + trigger key.
    let tree_hash = run_git(repo_root, &["write-tree"], timeout)
        .ok()
        .filter(|o| o.success)
        .map(|o| o.stdout.trim().to_owned())
        .unwrap_or_default();
    if let Some(prev) = state.last_checkpoint.as_ref()
        && !tree_hash.is_empty()
        && prev.tree_hash == tree_hash
        && snapshot.head_sha.as_deref() == Some(prev.commit_sha.as_str())
    {
        let mut reset_args = vec!["reset", "--"];
        for p in &agent_paths {
            reset_args.push(p.as_str());
        }
        let _ = run_git(repo_root, &reset_args, timeout);
        return GitOperationOutcome::SkippedDuplicateCheckpoint {
            existing_sha: prev.short_sha.clone(),
        };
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

    match run_git(repo_root, &["commit", "-m", &full_msg], timeout) {
        Ok(o) if o.success => {}
        Ok(o) => {
            let reason = format!("git commit failed: {}", o.combined_error());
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

    let after = inspect_repository(workspace, settings.command_timeout_seconds);
    let commit_sha = after.head_sha.unwrap_or_default();
    let short_sha = commit_sha.chars().take(12).collect::<String>();
    let branch = after.current_branch.unwrap_or_else(|| "HEAD".to_owned());
    let record = GitCheckpointRecord {
        commit_sha,
        short_sha,
        tree_hash,
        branch,
        trigger: trigger.as_str().to_owned(),
        trigger_key: trigger_key.to_owned(),
        verified,
        message: subject,
        files_committed: agent_paths.len(),
        timestamp_ms: now_epoch_ms(),
    };
    state.provenance.clear_committed_paths(&agent_paths);
    state.last_checkpoint = Some(record.clone());
    state.last_failure = None;
    state.checkpoints_in_task = state.checkpoints_in_task.saturating_add(1);

    GitOperationOutcome::Committed {
        record,
        preserved_user_paths,
    }
}

/// Reconciles an interrupted [`PendingGitPublication`] against the remote without
/// duplicating commits or misreporting success.
pub fn reconcile_pending_publication(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &mut GitAutomationState,
) -> Option<GitOperationOutcome> {
    let pending = state.pending_publication.clone()?;
    let timeout = Duration::from_secs(
        settings
            .command_timeout_seconds
            .clamp(5, MAX_GIT_TIMEOUT_SECS),
    );
    let repo = inspect_repository(workspace, settings.command_timeout_seconds);
    let repo_root = repo.repo_root.as_deref()?;

    let remote_ref = format!("refs/heads/{}", pending.destination_branch);
    let Ok(ls) = run_git(
        repo_root,
        &["ls-remote", &pending.remote_name, &remote_ref],
        timeout,
    ) else {
        return None;
    };
    if !ls.success {
        return None;
    }
    let remote_sha = parse_ls_remote_sha(&ls.stdout);
    if let Some(rsha) = remote_sha {
        let already_landed = rsha == pending.target_sha
            || is_ancestor(repo_root, &pending.target_sha, &rsha, timeout);
        if already_landed {
            let record = GitPublicationRecord {
                commit_sha: pending.target_sha.clone(),
                short_sha: pending.target_sha.chars().take(12).collect(),
                remote_name: pending.remote_name.clone(),
                remote_url: pending.remote_url.clone(),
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
/// reconciled safely on restart.
#[allow(clippy::too_many_arguments)]
pub fn publish_verified_changes(
    workspace: &Path,
    settings: &GitAutomationSettings,
    state: &mut GitAutomationState,
    gate: &GitGateContext,
    explicit_manual_publish: bool,
    dry_run: bool,
    mut persist_before_push: impl FnMut(&GitAutomationState),
) -> GitOperationOutcome {
    // First reconcile any interrupted previous push!
    if let Some(reconciled) = reconcile_pending_publication(workspace, settings, state) {
        return reconciled;
    }

    let timeout = Duration::from_secs(
        settings
            .command_timeout_seconds
            .clamp(5, MAX_GIT_TIMEOUT_SECS),
    );
    let repo = inspect_repository(workspace, settings.command_timeout_seconds);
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
    let short_sha: String = head_sha.chars().take(12).collect();

    // Prevent duplicate publication of an already-published commit.
    if let Some(prev) = state.last_published.as_ref()
        && prev.commit_sha == head_sha
        && prev.remote_name == auth.remote_name
        && prev.destination_branch == auth.destination_branch
    {
        return GitOperationOutcome::AlreadyPublished {
            commit_sha: short_sha,
            remote: auth.remote_name,
            branch: auth.destination_branch,
        };
    }

    // Query remote ref safely (`git ls-remote`) to verify fast-forward relationship and auth.
    let remote_ref = format!("refs/heads/{}", auth.destination_branch);
    let remote_sha = match run_git(
        repo_root,
        &["ls-remote", &auth.remote_name, &remote_ref],
        timeout,
    ) {
        Ok(o) if o.success => parse_ls_remote_sha(&o.stdout),
        Ok(o) => {
            let err_text = o.combined_error();
            let auth_fail = is_git_auth_error(&err_text);
            let reason = format!("cannot query remote {}: {err_text}", auth.remote_name);
            state.last_failure = Some(reason.clone());
            return GitOperationOutcome::Failed {
                reason,
                auth_failure: auth_fail,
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

    if let Some(rsha) = remote_sha.as_deref() {
        if rsha == head_sha {
            let record = GitPublicationRecord {
                commit_sha: head_sha,
                short_sha: short_sha.clone(),
                remote_name: auth.remote_name.clone(),
                remote_url: auth.remote_url.clone(),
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
        // Fetch the remote ref into FETCH_HEAD to check exact ancestry without mutating local branches.
        let fetch_res = run_git(
            repo_root,
            &[
                "fetch",
                "--no-tags",
                &auth.remote_name,
                &auth.destination_branch,
            ],
            timeout,
        );
        match fetch_res {
            Ok(o) if o.success => {}
            Ok(o) => {
                let err_text = o.combined_error();
                let auth_fail = is_git_auth_error(&err_text);
                let reason = format!("git fetch failed: {err_text}");
                state.last_failure = Some(reason.clone());
                return GitOperationOutcome::Failed {
                    reason,
                    auth_failure: auth_fail,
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
        if !is_ancestor(repo_root, rsha, &head_sha, timeout) {
            let rshort: String = rsha.chars().take(12).collect();
            let reason = format!(
                "remote {}/{} ({rshort}) diverged from local HEAD ({short_sha})",
                auth.remote_name, auth.destination_branch
            );
            state.last_failure = Some(reason);
            state.pending_publication = Some(PendingGitPublication {
                publication_id: uuid::Uuid::now_v7().to_string(),
                target_sha: head_sha,
                remote_name: auth.remote_name.clone(),
                remote_url: auth.remote_url.clone(),
                destination_branch: auth.destination_branch.clone(),
                source_branch: repo
                    .current_branch
                    .clone()
                    .unwrap_or_else(|| "HEAD".to_owned()),
                stage: PendingPublicationStage::Paused,
                attempts: 0,
                last_error: Some("remote branch diverged".to_owned()),
                created_at_ms: now_epoch_ms(),
                updated_at_ms: now_epoch_ms(),
            });
            return GitOperationOutcome::PausedRemoteDiverged {
                local_sha: short_sha,
                remote_sha: rshort,
                remote: auth.remote_name,
                branch: auth.destination_branch,
            };
        }
    }

    // Mandatory secret scan across every commit being published!
    let diff_range_findings = match remote_sha.as_deref() {
        Some(rsha) => {
            let range = format!("{rsha}..{head_sha}");
            run_git(
                repo_root,
                &["-c", "core.quotepath=false", "diff", "--unified=0", &range],
                timeout,
            )
            .ok()
            .filter(|o| o.success)
            .map(|o| scan_unified_diff_for_secrets(&o.stdout))
            .unwrap_or_default()
        }
        None => {
            // Initial push of a new branch: scan full patch of commits in HEAD.
            run_git(
                repo_root,
                &[
                    "-c",
                    "core.quotepath=false",
                    "log",
                    "-p",
                    "--unified=0",
                    &head_sha,
                ],
                timeout,
            )
            .ok()
            .filter(|o| o.success)
            .map(|o| scan_unified_diff_for_secrets(&o.stdout))
            .unwrap_or_default()
        }
    };
    if !diff_range_findings.is_empty() {
        state.last_failure = Some(format!(
            "secret scan blocked remote publication ({} finding(s))",
            diff_range_findings.len()
        ));
        return GitOperationOutcome::PausedSecretsDetected {
            findings: diff_range_findings,
        };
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
                remote_url: auth.remote_url,
                destination_branch: auth.destination_branch,
                fast_forwarded_from_branch: fast_forwarded_from,
                timestamp_ms: now_epoch_ms(),
            },
        };
    }

    // Journal pending publication BEFORE invoking `git push` so interruption can reconcile.
    let now = now_epoch_ms();
    let prev_attempts = state
        .pending_publication
        .as_ref()
        .filter(|p| p.target_sha == head_sha)
        .map_or(0, |p| p.attempts);
    state.pending_publication = Some(PendingGitPublication {
        publication_id: uuid::Uuid::now_v7().to_string(),
        target_sha: head_sha.clone(),
        remote_name: auth.remote_name.clone(),
        remote_url: auth.remote_url.clone(),
        destination_branch: auth.destination_branch.clone(),
        source_branch: source_branch.clone(),
        stage: PendingPublicationStage::Pushing,
        attempts: prev_attempts.saturating_add(1),
        last_error: None,
        created_at_ms: now,
        updated_at_ms: now,
    });
    persist_before_push(state);

    // Push strictly fast-forward (NEVER `--force`, NEVER `+` refspec!).
    let refspec = format!("{head_sha}:refs/heads/{}", auth.destination_branch);
    match run_git(repo_root, &["push", &auth.remote_name, &refspec], timeout) {
        Ok(o) if o.success => {
            let record = GitPublicationRecord {
                commit_sha: head_sha,
                short_sha,
                remote_name: auth.remote_name,
                remote_url: auth.remote_url,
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
            let err_text = o.combined_error();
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
            if let Some(pending) = state.pending_publication.as_mut() {
                pending.stage = PendingPublicationStage::Failed;
                pending.last_error = Some(err.clone());
                pending.updated_at_ms = now_epoch_ms();
            }
            state.last_failure = Some(err.clone());
            GitOperationOutcome::Failed {
                reason: err,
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
    let repo = inspect_repository(workspace, settings.command_timeout_seconds);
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
    stdout: String,
    stdout_bytes: Vec<u8>,
    stderr: String,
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

fn run_git(workdir: &Path, args: &[&str], timeout: Duration) -> Result<GitOutput, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(workdir)
        .arg("--no-optional-locks")
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::process::detach_console(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn git: {e}"))?;

    // Drain stdout & stderr concurrently so large diffs never deadlock pipe buffers.
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe.take() {
            let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        }
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe.take() {
            let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "git {} timed out after {}s",
                        args.first().copied().unwrap_or(""),
                        timeout.as_secs()
                    ));
                }
                thread::sleep(GIT_WAIT_POLL);
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("git wait failed: {e}"));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    Ok(GitOutput {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stdout_bytes,
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

fn is_ancestor(repo_root: &Path, ancestor: &str, descendant: &str, timeout: Duration) -> bool {
    run_git(
        repo_root,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        timeout,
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

pub fn relative_git_path(repo_root: &Path, path: &Path) -> Option<String> {
    let resolved_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let candidate = if path.is_absolute() {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    } else {
        let joined = resolved_root.join(path);
        joined.canonicalize().unwrap_or(joined)
    };
    let rel = candidate.strip_prefix(&resolved_root).ok()?;
    let norm = normalize_git_rel_path(&rel.to_string_lossy());
    (!norm.is_empty()).then_some(norm)
}

pub fn normalize_remote_identity(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    // Strip embedded credentials if someone had user:pass@ in a URL, without logging them.
    if let Some(scheme_pos) = trimmed.find("://") {
        let after_scheme = &trimmed[scheme_pos + 3..];
        if let Some(at_pos) = after_scheme.find('@')
            && !after_scheme[..at_pos].contains('/')
        {
            let cleaned = format!(
                "{}{}",
                &trimmed[..scheme_pos + 3],
                &after_scheme[at_pos + 1..]
            );
            return cleaned.trim_end_matches(".git").to_owned();
        }
    }
    // For local path remotes, normalize slashes.
    let path = Path::new(trimmed);
    if path.exists()
        && let Ok(canon) = path.canonicalize()
    {
        return normalize_path_identity(&canon);
    }
    trimmed.trim_end_matches(".git").to_owned()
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

fn file_fingerprint(workspace: &Path, repo_root: Option<&Path>, rel_path: &str) -> String {
    let base = repo_root.unwrap_or(workspace);
    let full = base.join(rel_path);
    match std::fs::read(&full) {
        Ok(bytes) => {
            let digest = Sha256::digest(&bytes);
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        }
        Err(_) => "missing".to_owned(),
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
                assert!(record.verified);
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
        let gate = GitGateContext {
            verification_passed: true,
            advisor_required: true,
            advisor_approval_valid: true,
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
            publish_verified_changes(&work, &settings, &mut state, &gate, false, false, |_| {}),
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
                |_| {}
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
            });
        assert!(persisted_pushing);
        let published_sha = match pub_out {
            GitOperationOutcome::Published { record } => record.commit_sha,
            other => panic!("expected Published, got {other:?}"),
        };

        // Duplicate publication is prevented!
        assert!(matches!(
            publish_verified_changes(&work, &settings, &mut state, &gate, false, false, |_| {}),
            GitOperationOutcome::AlreadyPublished { .. }
        ));

        // Simulate crash mid-push where commit actually landed on remote -> reconciles cleanly!
        state.last_published = None;
        state.pending_publication = Some(PendingGitPublication {
            publication_id: "crash-1".to_owned(),
            target_sha: published_sha,
            remote_name: "origin".to_owned(),
            remote_url: normalize_remote_identity(&bare.display().to_string()),
            destination_branch: "dev-main".to_owned(),
            source_branch: "dev-main".to_owned(),
            stage: PendingPublicationStage::Pushing,
            attempts: 1,
            last_error: None,
            created_at_ms: now_epoch_ms(),
            updated_at_ms: now_epoch_ms(),
        });
        assert!(matches!(
            publish_verified_changes(&work, &settings, &mut state, &gate, false, false, |_| {}),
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
        assert!(matches!(
            create_checkpoint(
                &work,
                &settings,
                &mut state,
                GitCheckpointTrigger::VerifiedMilestone,
                "m-2",
                Some("feat: local diverge"),
                &gate,
                false,
                false,
            ),
            GitOperationOutcome::Committed { .. }
        ));

        // Publish MUST pause on remote divergence and preserve all local work!
        assert!(matches!(
            publish_verified_changes(&work, &settings, &mut state, &gate, false, false, |_| {}),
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
            "https://github.com/org/repo"
        );
        let portable = settings.portable();
        assert_eq!(portable.mode, GitAutomationMode::LocalCheckpoints);
        assert!(portable.secret_scanning);
        assert!(portable.authorized_repositories.is_empty());
    }
}
