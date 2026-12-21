//! Authoritative background job registry and long-running test monitor.
//!
//! Tracks multi-minute and multi-hour engineering workloads (QEMU guest suites,
//! OS builds, compiler bootstraps, sanitizer runs) with persisted metadata,
//! safe process-ownership checks, completion wakeup notifications, and honest
//! disclosure when an external coding-agent bridge does not expose PID or
//! out-of-turn exit notifications.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default timeout for tracked background engineering jobs (4 hours).
/// Replaces the previous hardcoded 30-minute boundary so multi-hour QEMU,
/// kernel, compiler, and sanitizer suites are monitored without premature drop.
pub const DEFAULT_BACKGROUND_JOB_TIMEOUT_SECS: u64 = 4 * 60 * 60;

/// Maximum number of persisted background job records kept in workspace state.
pub const MAX_BACKGROUND_JOB_RECORDS: usize = 64;

/// Polling interval for lightweight OS liveness checks on background PIDs.
const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Default recency window for treating an external task output file without a
/// terminal marker as still actively writing output.
const EXTERNAL_OUTPUT_ACTIVE_WINDOW: Duration = Duration::from_secs(30);

/// Bounded tail bytes read from external task output files during reconciliation.
const MAX_EXTERNAL_OUTPUT_TAIL_BYTES: u64 = 64 * 1024;

/// Maximum time allowed for read-only OS / WSL process inspection probes.
const CONFLICT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Lifecycle status of a tracked background job.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackgroundJobStatus {
    #[default]
    Running,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    /// Started by an external coding agent that does not expose a child PID or
    /// structured out-of-turn exit notification.
    UnmonitoredExternal,
    /// Process inspection confirmed the external job is no longer running (or
    /// an operator explicitly recovered it), but completion could not be
    /// established from trustworthy evidence. Never treated as passed.
    Unverifiable,
}

impl BackgroundJobStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::TimedOut => "timed-out",
            Self::Cancelled => "cancelled",
            Self::UnmonitoredExternal => "unmonitored-external",
            Self::Unverifiable => "unverifiable",
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::UnmonitoredExternal)
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// Verification semantics of a background job's outcome.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackgroundVerificationStatus {
    #[default]
    Pending,
    Passed,
    Failed,
    Unconfirmed,
    Cancelled,
}

impl BackgroundVerificationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Unconfirmed => "unconfirmed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Authoritative record of a tracked background job or long-running test.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BackgroundJobRecord {
    pub id: String,
    /// Concise human-readable label (e.g. "QEMU — USB 4Kn integration").
    pub label: String,
    pub command: String,
    pub session_id: String,
    pub lifecycle_phase: String,
    pub executor: String,
    pub provider: String,
    pub started_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pgid: Option<u32>,
    pub status: BackgroundJobStatus,
    pub last_activity_at_ms: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_activity_note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    pub timeout_seconds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_result: Option<String>,
    pub verification_status: BackgroundVerificationStatus,
    /// Explicitly populated when an external provider does not expose PID or
    /// structured completion notifications.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitoring_limitation: Option<String>,
    /// True once a post-completion continuation notification has been delivered.
    #[serde(default)]
    pub continuation_notified: bool,
    /// Provider-assigned external task ID (e.g. Claude Code `bk6vajw7t`),
    /// populated strictly from provider tool results or structured events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_task_id: Option<String>,
    /// Mirrored GoshCoder tool call ID (`ag_...`) that started this job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Provenance of how completion, cancellation, failure, or unverifiability
    /// was established (never executor prose claims).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_source: Option<String>,
    /// Identifier of a fresh monitored verification job or verified foreground
    /// check that superseded an unverifiable/cancelled/unconfirmed/failed job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

impl BackgroundJobRecord {
    pub fn elapsed_ms(&self, now_ms: i64) -> u64 {
        let end = self.completed_at_ms.unwrap_or(now_ms);
        end.saturating_sub(self.started_at_ms).max(0) as u64
    }

    pub fn display_label(&self) -> String {
        if !self.label.trim().is_empty() {
            self.label.trim().to_owned()
        } else {
            summarize_command_label(&self.command)
        }
    }

    /// True when the job's command executes at least one substantive
    /// build/test/verification check rather than only a wait/poll loop or reader.
    pub fn is_verification_job(&self) -> bool {
        crate::advisor_policy::has_substantive_check_signature(&self.command)
    }

    /// True when this job has been explicitly superseded by fresh verification.
    pub fn is_superseded(&self) -> bool {
        self.superseded_by
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }
}

/// Event pushed when a monitored background job changes state or finishes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackgroundJobEvent {
    pub job_id: String,
    pub status: BackgroundJobStatus,
    pub exit_code: Option<i32>,
    pub summary: String,
}

/// Thread-safe runtime registry for background jobs in the current workspace.
#[derive(Clone, Debug)]
pub struct BackgroundJobManager {
    inner: Arc<Mutex<ManagerState>>,
    seq: Arc<AtomicU64>,
    revision: Arc<AtomicU64>,
    events_tx: Sender<BackgroundJobEvent>,
    events_rx: Arc<Mutex<Receiver<BackgroundJobEvent>>>,
}

#[derive(Debug, Default)]
struct ManagerState {
    jobs: BTreeMap<String, BackgroundJobRecord>,
    /// PIDs spawned directly by this manager (so cancellation NEVER kills
    /// unrelated user processes).
    owned_pids: BTreeMap<String, (u32, Option<u32>)>,
    /// External jobs confirmed live via active output updates or OS/WSL process
    /// inspection that currently have an active GoshCoder watcher polling them.
    watched_external: BTreeSet<String>,
    /// Terminal job IDs whose outcomes have already been synced into the
    /// advisor policy tracker in this process (prevents re-stamping stale runs
    /// at a newer post-edit epoch on subsequent turns).
    advisor_synced: BTreeSet<String>,
    /// Captured advisor workspace edit epoch at job launch or watcher attach,
    /// ensuring edits made after launch keep the completed check stale.
    launch_epochs: BTreeMap<String, u64>,
    /// External job IDs for which post-launch source mutations were detected
    /// (must never be finalized as `Passed`).
    mutated_after_start: BTreeSet<String>,
}

impl Default for BackgroundJobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundJobManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            inner: Arc::new(Mutex::new(ManagerState::default())),
            seq: Arc::new(AtomicU64::new(1)),
            revision: Arc::new(AtomicU64::new(0)),
            events_tx: tx,
            events_rx: Arc::new(Mutex::new(rx)),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Marks `job_id` as synced to the advisor tracker once in this process.
    /// Returns `true` only on the first call for `job_id`.
    pub fn mark_advisor_synced(&self, job_id: &str) -> bool {
        lock(&self.inner).advisor_synced.insert(job_id.to_owned())
    }

    /// Records the advisor workspace epoch at which `job_id` was launched or
    /// attached, keeping the earliest captured epoch if already set.
    pub fn set_launch_epoch(&self, job_id: &str, epoch: u64) {
        lock(&self.inner)
            .launch_epochs
            .entry(job_id.to_owned())
            .or_insert(epoch);
    }

    /// Returns the captured launch epoch for `job_id`, if any.
    pub fn launch_epoch(&self, job_id: &str) -> Option<u64> {
        lock(&self.inner).launch_epochs.get(job_id).copied()
    }

    /// Flags `job_id` as having had source files mutated after launch so any
    /// later exit-0 completion is recorded as `Unconfirmed` rather than `Passed`.
    pub fn mark_mutated_after_start(&self, job_id: &str) {
        lock(&self.inner)
            .mutated_after_start
            .insert(job_id.to_owned());
    }

    /// Whether source files are known to have been mutated after `job_id` launched.
    pub fn is_mutated_after_start(&self, job_id: &str) -> bool {
        lock(&self.inner).mutated_after_start.contains(job_id)
    }

    /// Seeds persisted records on session startup without duplicating active jobs
    /// and reconciles PIDs that exited while GoshCoder was stopped.
    pub fn restore_records(&self, records: &[BackgroundJobRecord]) {
        let now = now_ms();
        let mut guard = lock(&self.inner);
        let mut max_num = 0u64;
        for rec in records {
            if let Some(num) = rec
                .id
                .strip_prefix("bg-")
                .and_then(|s| s.parse::<u64>().ok())
            {
                max_num = max_num.max(num);
            }
            let mut reconciled = rec.clone();
            if reconciled.status == BackgroundJobStatus::Running
                && (reconciled.pid.is_some() || reconciled.pgid.is_some())
            {
                let alive = reconciled.pid.is_some_and(is_process_alive)
                    || reconciled.pgid.is_some_and(is_process_group_alive);
                if !alive {
                    // Process exited while GoshCoder was closed; never fabricate
                    // a successful exit code when the exit status was not observed.
                    reconciled.status = BackgroundJobStatus::Completed;
                    reconciled.completed_at_ms = Some(now);
                    reconciled.last_activity_at_ms = now;
                    reconciled.verification_status = BackgroundVerificationStatus::Unconfirmed;
                    reconciled.completion_result = Some(
                        "Process no longer running on restart; inspect its log or re-verify before assuming pass."
                            .to_owned(),
                    );
                }
            }
            guard.jobs.insert(reconciled.id.clone(), reconciled);
        }
        trim_jobs_locked(&mut guard.jobs);
        let to_watch: Vec<(String, u32, Option<u32>, u64)> = guard
            .jobs
            .values()
            .filter(|j| j.status == BackgroundJobStatus::Running)
            .filter_map(|j| {
                let p = j.pid.or(j.pgid)?;
                Some((j.id.clone(), p, j.pgid, j.timeout_seconds))
            })
            .collect();
        drop(guard);
        let next = max_num.saturating_add(1);
        let _ = self.seq.fetch_max(next, Ordering::AcqRel);
        self.revision.fetch_add(1, Ordering::Release);
        for (id, pid, pgid, timeout) in to_watch {
            self.watch_pid(id, pid, pgid, timeout);
        }
    }

    /// Registers a new background job (preventing duplicates for an already
    /// active job with identical command and active PID/session).
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        command: impl Into<String>,
        label: Option<String>,
        session_id: impl Into<String>,
        lifecycle_phase: impl Into<String>,
        executor: impl Into<String>,
        provider: impl Into<String>,
        pid: Option<u32>,
        pgid: Option<u32>,
        owned: bool,
        log_path: Option<String>,
        timeout_seconds: Option<u64>,
        monitoring_limitation: Option<String>,
    ) -> BackgroundJobRecord {
        let command = command.into();
        let session_id = session_id.into();
        let now = now_ms();
        let mut guard = lock(&self.inner);
        // Deduplicate against an already-active job with same command (or same live PID).
        if let Some(existing) = guard.jobs.values().find(|j| {
            j.status.is_active()
                && ((pid.is_some() && j.pid == pid)
                    // The same command under another live process is another job.
                    || (j.command.trim() == command.trim()
                        && j.session_id == session_id
                        && (pid.is_none() || j.pid.is_none())))
        }) {
            return existing.clone();
        }
        let id_num = self.seq.fetch_add(1, Ordering::AcqRel);
        let id = format!("bg-{id_num}");
        let status = if monitoring_limitation.is_some() && pid.is_none() {
            BackgroundJobStatus::UnmonitoredExternal
        } else {
            BackgroundJobStatus::Running
        };
        let computed_label = label
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| summarize_command_label(&command));
        let rec = BackgroundJobRecord {
            id: id.clone(),
            label: computed_label,
            command,
            session_id,
            lifecycle_phase: lifecycle_phase.into(),
            executor: executor.into(),
            provider: provider.into(),
            started_at_ms: now,
            completed_at_ms: None,
            pid,
            pgid,
            status,
            last_activity_at_ms: now,
            last_activity_note: if status == BackgroundJobStatus::UnmonitoredExternal {
                "External agent background task (provider does not expose PID/exit callback)"
                    .to_owned()
            } else {
                "Waiting for completion before continuing".to_owned()
            },
            log_path,
            timeout_seconds: timeout_seconds
                .unwrap_or(DEFAULT_BACKGROUND_JOB_TIMEOUT_SECS)
                .max(10),
            exit_code: None,
            completion_result: None,
            verification_status: BackgroundVerificationStatus::Pending,
            monitoring_limitation,
            continuation_notified: false,
            external_task_id: None,
            tool_call_id: None,
            evidence_source: None,
            superseded_by: None,
        };
        if owned && let Some(p) = pid {
            guard.owned_pids.insert(id.clone(), (p, pgid));
        }
        guard.jobs.insert(id, rec.clone());
        trim_jobs_locked(&mut guard.jobs);
        drop(guard);
        self.revision.fetch_add(1, Ordering::Release);
        rec
    }

    /// Spawns a lightweight, non-busy OS watcher thread for a registered job
    /// with a known PID/PGID (plus optional log file for activity updates).
    /// When the process exits (or times out), updates the record and pushes a
    /// [`BackgroundJobEvent`] so waiting loops wake immediately.
    pub fn watch_pid(&self, job_id: String, pid: u32, pgid: Option<u32>, timeout_seconds: u64) {
        let manager = self.clone();
        thread::spawn(move || {
            let started = std::time::Instant::now();
            let timeout = Duration::from_secs(timeout_seconds.max(10));
            let mut last_log_len: Option<u64> = None;
            loop {
                let Some(current) = manager.get(&job_id) else {
                    return;
                };
                if current.status.is_terminal() {
                    return;
                }
                if let Some(ref lp) = current.log_path
                    && let Ok(meta) = fs::metadata(lp)
                {
                    let len = meta.len();
                    if last_log_len.is_some_and(|prev| len > prev) {
                        manager.touch_activity(&job_id, "Log output updated");
                    }
                    last_log_len = Some(len);
                }
                let alive = is_process_alive(pid) || pgid.is_some_and(is_process_group_alive);
                if !alive {
                    let tail = current
                        .log_path
                        .as_deref()
                        .and_then(read_log_tail)
                        .unwrap_or_default();
                    let summary = if tail.is_empty() {
                        format!("Background job `{}` exited.", current.display_label())
                    } else {
                        format!(
                            "Background job `{}` exited. Output tail:\n{}",
                            current.display_label(),
                            tail
                        )
                    };
                    // Exit code cannot be retrieved via waitpid for a detached
                    // non-direct descendant; mark verification as Unconfirmed so
                    // GoshCoder never assumes pass without verifying log/result.
                    manager.complete(
                        &job_id,
                        BackgroundJobStatus::Completed,
                        None,
                        BackgroundVerificationStatus::Unconfirmed,
                        summary,
                    );
                    return;
                }
                if started.elapsed() >= timeout {
                    manager.complete(
                        &job_id,
                        BackgroundJobStatus::TimedOut,
                        None,
                        BackgroundVerificationStatus::Unconfirmed,
                        format!(
                            "Background job `{}` exceeded timeout ({timeout_seconds}s) and is still running.",
                            current.display_label()
                        ),
                    );
                    return;
                }
                thread::sleep(MONITOR_POLL_INTERVAL);
            }
        });
    }

    /// Updates last-observed activity timestamp & note for a running job.
    pub fn touch_activity(&self, job_id: &str, note: impl Into<String>) {
        let now = now_ms();
        let mut guard = lock(&self.inner);
        if let Some(rec) = guard.jobs.get_mut(job_id) {
            rec.last_activity_at_ms = now;
            let n = note.into();
            if !n.trim().is_empty() {
                rec.last_activity_note = n;
            }
            drop(guard);
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    /// Attaches provider-reported linkage metadata (tool call ID, external task
    /// ID, output log path) to a registered background job without overwriting
    /// existing non-empty fields.
    pub fn set_external_metadata(
        &self,
        job_id: &str,
        tool_call_id: Option<String>,
        external_task_id: Option<String>,
        log_path: Option<String>,
    ) {
        let mut guard = lock(&self.inner);
        let Some(rec) = guard.jobs.get_mut(job_id) else {
            return;
        };
        let mut changed = false;
        if rec.tool_call_id.is_none()
            && let Some(id) = tool_call_id.filter(|s| !s.trim().is_empty())
        {
            rec.tool_call_id = Some(id);
            changed = true;
        }
        if rec.external_task_id.is_none()
            && let Some(id) = external_task_id.filter(|s| !s.trim().is_empty())
        {
            rec.external_task_id = Some(id);
            changed = true;
        }
        if rec.log_path.is_none()
            && let Some(path) = log_path.filter(|s| !s.trim().is_empty())
        {
            rec.log_path = Some(path);
            changed = true;
        }
        drop(guard);
        if changed {
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    /// Records that a terminal job (`Unverifiable`, `Cancelled`, `TimedOut`,
    /// `Failed`, or `Completed` with `Unconfirmed` verification) has been
    /// superseded by fresh trustworthy verification, without falsifying the
    /// original job's recorded status or exit code.
    pub fn mark_superseded(&self, job_id: &str, superseded_by: impl Into<String>) -> bool {
        let by = superseded_by.into();
        if by.trim().is_empty() {
            return false;
        }
        let mut guard = lock(&self.inner);
        let Some(rec) = guard.jobs.get_mut(job_id) else {
            return false;
        };
        if rec.status.is_active() || rec.superseded_by.as_deref() == Some(by.as_str()) {
            return false;
        }
        rec.superseded_by = Some(by);
        drop(guard);
        self.revision.fetch_add(1, Ordering::Release);
        true
    }

    /// Marks a job complete / failed / timed-out / cancelled / unverifiable and emits an event.
    pub fn complete(
        &self,
        job_id: &str,
        status: BackgroundJobStatus,
        exit_code: Option<i32>,
        verification_status: BackgroundVerificationStatus,
        summary: impl Into<String>,
    ) -> Option<BackgroundJobRecord> {
        self.complete_with_evidence(
            job_id,
            status,
            exit_code,
            verification_status,
            summary,
            None,
            false,
        )
    }

    /// Marks a job terminal with explicit provenance metadata and optional
    /// immediate `continuation_notified` marking (used by synchronous
    /// reconciliation and operator recovery).
    #[allow(clippy::too_many_arguments)]
    pub fn complete_with_evidence(
        &self,
        job_id: &str,
        status: BackgroundJobStatus,
        exit_code: Option<i32>,
        verification_status: BackgroundVerificationStatus,
        summary: impl Into<String>,
        evidence_source: Option<String>,
        mark_notified: bool,
    ) -> Option<BackgroundJobRecord> {
        let summary = summary.into();
        let now = now_ms();
        let mut guard = lock(&self.inner);
        let rec = guard.jobs.get_mut(job_id)?;
        if rec.status.is_terminal() {
            return Some(rec.clone());
        }
        rec.status = status;
        rec.completed_at_ms = Some(now);
        rec.last_activity_at_ms = now;
        rec.exit_code = exit_code;
        rec.verification_status = verification_status;
        rec.completion_result = Some(summary.clone());
        if let Some(src) = evidence_source.filter(|s| !s.trim().is_empty()) {
            rec.evidence_source = Some(src);
        }
        if mark_notified {
            rec.continuation_notified = true;
        }
        rec.last_activity_note = match (status, exit_code) {
            (BackgroundJobStatus::Completed, Some(0))
                if verification_status == BackgroundVerificationStatus::Passed =>
            {
                "Completed (exit 0)".to_owned()
            }
            (BackgroundJobStatus::Completed, Some(0)) => {
                "Exited (0; verification unconfirmed)".to_owned()
            }
            (BackgroundJobStatus::Completed, Some(c)) => format!("Completed (exit {c})"),
            (BackgroundJobStatus::Completed, None) => "Exited (verify output)".to_owned(),
            (BackgroundJobStatus::Failed, Some(c)) => format!("Failed (exit {c})"),
            (BackgroundJobStatus::Failed, None) => "Failed".to_owned(),
            (BackgroundJobStatus::TimedOut, _) => "Timed out".to_owned(),
            (BackgroundJobStatus::Cancelled, _) => "Cancelled".to_owned(),
            (BackgroundJobStatus::Unverifiable, _) => {
                "Unverifiable (fresh verification required)".to_owned()
            }
            _ => status.as_str().to_owned(),
        };
        let out = rec.clone();
        guard.owned_pids.remove(job_id);
        guard.watched_external.remove(job_id);
        drop(guard);
        self.revision.fetch_add(1, Ordering::Release);
        let _ = self.events_tx.send(BackgroundJobEvent {
            job_id: job_id.to_owned(),
            status,
            exit_code,
            summary,
        });
        Some(out)
    }

    /// Cancels an active external job matching its provider-assigned
    /// `external_task_id` (for example when Claude Code's `TaskStop` succeeds).
    pub fn cancel_by_external_task_id(
        &self,
        external_task_id: &str,
        reason: impl Into<String>,
        evidence_source: impl Into<String>,
    ) -> Option<BackgroundJobRecord> {
        let needle = external_task_id.trim();
        if needle.is_empty() {
            return None;
        }
        let target_id = {
            let guard = lock(&self.inner);
            guard
                .jobs
                .values()
                .rev()
                .find(|j| {
                    j.status.is_active()
                        && j.external_task_id.as_deref().map(str::trim) == Some(needle)
                })
                .map(|j| j.id.clone())
        }?;
        self.complete_with_evidence(
            &target_id,
            BackgroundJobStatus::Cancelled,
            None,
            BackgroundVerificationStatus::Cancelled,
            reason,
            Some(evidence_source.into()),
            true,
        )
    }

    /// Completes an active job matching a tool call ID or command signature
    /// (used when external bridges report `BackgroundFinished`).
    pub fn complete_by_command(
        &self,
        command: &str,
        is_error: bool,
        exit_code: Option<i32>,
        confirmed: bool,
        output: &str,
    ) -> Option<BackgroundJobRecord> {
        self.complete_by_call_or_command(None, command, is_error, exit_code, confirmed, output)
    }

    /// Completes an active job matching `tool_call_id` (preferred) or `command`.
    pub fn complete_by_call_or_command(
        &self,
        tool_call_id: Option<&str>,
        command: &str,
        is_error: bool,
        exit_code: Option<i32>,
        confirmed: bool,
        output: &str,
    ) -> Option<BackgroundJobRecord> {
        let target = {
            let guard = lock(&self.inner);
            let by_call = tool_call_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|cid| {
                    guard
                        .jobs
                        .values()
                        .rev()
                        .find(|j| {
                            j.status.is_active()
                                && j.tool_call_id.as_deref().map(str::trim) == Some(cid)
                        })
                        .cloned()
                });
            by_call.or_else(|| {
                guard
                    .jobs
                    .values()
                    .rev()
                    .find(|j| j.status.is_active() && j.command.trim() == command.trim())
                    .cloned()
            })
        }?;
        let trimmed_out = output.trim();
        let cancelled_marker = is_cancelled_output_marker(trimmed_out);
        let shell = crate::advisor_policy::analyze_shell(&target.command);
        let has_failure_markers = crate::advisor_policy::output_reports_failure(trimmed_out);
        let (status, final_exit, verification, evidence) = if cancelled_marker {
            (
                BackgroundJobStatus::Cancelled,
                None,
                BackgroundVerificationStatus::Cancelled,
                "provider-background-cancelled".to_owned(),
            )
        } else if !confirmed {
            (
                BackgroundJobStatus::TimedOut,
                None,
                BackgroundVerificationStatus::Unconfirmed,
                "provider-background-unconfirmed".to_owned(),
            )
        } else if is_error || exit_code.is_some_and(|c| c != 0) || has_failure_markers {
            (
                BackgroundJobStatus::Failed,
                exit_code,
                BackgroundVerificationStatus::Failed,
                "provider-background-failed".to_owned(),
            )
        } else if shell.exit_reliable && target.is_verification_job() {
            (
                BackgroundJobStatus::Completed,
                exit_code.or(Some(0)),
                BackgroundVerificationStatus::Passed,
                "provider-background-completed".to_owned(),
            )
        } else {
            // Piped/unreliable exit status or non-verification command: record
            // completion honestly without fabricating a reliable verification pass.
            (
                BackgroundJobStatus::Completed,
                if shell.exit_reliable { exit_code } else { None },
                BackgroundVerificationStatus::Unconfirmed,
                "provider-background-completed-unconfirmed".to_owned(),
            )
        };
        let summary = if trimmed_out.is_empty() {
            format!("Background job `{command}` {}.", status.as_str())
        } else {
            format!(
                "Background job `{command}` {}:\n{}",
                status.as_str(),
                clip_tail(trimmed_out, 2_000)
            )
        };
        self.complete_with_evidence(
            &target.id,
            status,
            final_exit,
            verification,
            summary,
            Some(evidence),
            false,
        )
    }

    /// Explicit operator recovery for an unmonitored or orphaned background job
    /// that cannot be resolved automatically.
    ///
    /// Preserves verification integrity: ONLY `Unverifiable`, `Cancelled`, or
    /// `Failed` are permitted — NEVER `Completed`/`Passed`!
    pub fn recover_job(
        &self,
        job_id: &str,
        target_status: BackgroundJobStatus,
        reason: &str,
        force: bool,
    ) -> Result<BackgroundJobRecord, String> {
        self.recover_job_with_checker(
            job_id,
            target_status,
            reason,
            force,
            check_conflicting_processes,
        )
    }

    pub fn recover_job_with_checker<F>(
        &self,
        job_id: &str,
        target_status: BackgroundJobStatus,
        reason: &str,
        force: bool,
        conflict_checker: F,
    ) -> Result<BackgroundJobRecord, String>
    where
        F: Fn(&str) -> ProcessConflictCheck,
    {
        if !matches!(
            target_status,
            BackgroundJobStatus::Unverifiable
                | BackgroundJobStatus::Cancelled
                | BackgroundJobStatus::Failed
        ) {
            return Err(format!(
                "operator recovery cannot mark job `{job_id}` as `{}`; only `unverifiable`, `cancelled`, or `failed` are permitted (never fabricate a pass)",
                target_status.as_str()
            ));
        }
        let rec = self
            .get(job_id)
            .ok_or_else(|| format!("unknown background job {job_id:?}"))?;
        if rec.status.is_terminal() {
            return Err(format!(
                "background job `{job_id}` is already terminal (`{}`)",
                rec.status.as_str()
            ));
        }
        if rec.status == BackgroundJobStatus::Running
            && let Some(pid) = rec.pid.or(rec.pgid)
            && is_process_alive(pid)
            && !force
        {
            return Err(format!(
                "monitored job `{job_id}` (PID {pid}) is still running; wait for completion or pass `--force` to cancel/recover it"
            ));
        }
        if rec.status == BackgroundJobStatus::UnmonitoredExternal && !force {
            match conflict_checker(&rec.command) {
                ProcessConflictCheck::ConflictingProcessRunning { matched } => {
                    return Err(format!(
                        "conflicting process still running for `{job_id}` ({}); wait for it to exit or pass `--force`",
                        matched.join("; ")
                    ));
                }
                ProcessConflictCheck::CheckUnavailable { reason: err } => {
                    return Err(format!(
                        "could not verify whether `{job_id}` is still running ({err}); inspect processes manually or pass `--force`"
                    ));
                }
                ProcessConflictCheck::NoConflict => {}
            }
        }
        if rec.status == BackgroundJobStatus::Running && force {
            let owned = lock(&self.inner).owned_pids.get(job_id).copied();
            if let Some((pid, pgid)) = owned {
                terminate_owned_process(pid, pgid);
            }
        }
        let verification_status = match target_status {
            BackgroundJobStatus::Cancelled => BackgroundVerificationStatus::Cancelled,
            BackgroundJobStatus::Failed => BackgroundVerificationStatus::Failed,
            _ => BackgroundVerificationStatus::Unconfirmed,
        };
        let clean_reason = reason.trim();
        let summary = if clean_reason.is_empty() {
            format!(
                "Recovered by operator as `{}` (fresh verification required before assuming pass).",
                target_status.as_str()
            )
        } else {
            format!(
                "Recovered by operator as `{}`: {clean_reason}",
                target_status.as_str()
            )
        };
        self.complete_with_evidence(
            job_id,
            target_status,
            None,
            verification_status,
            summary,
            Some(format!("operator-recovery:{}", target_status.as_str())),
            true,
        )
        .ok_or_else(|| format!("background job `{job_id}` could not be recovered"))
    }

    /// Reconciles all (or one named) `UnmonitoredExternal` jobs using trustworthy,
    /// job-specific evidence: session transcript `TaskStop` / tool-result metadata,
    /// provider output files, and read-only OS/WSL conflicting-process checks.
    pub fn reconcile_external_jobs(
        &self,
        session_path: Option<&Path>,
        only_job_id: Option<&str>,
    ) -> Vec<ReconcileExternalJobResult> {
        self.reconcile_external_jobs_with_checker(
            session_path,
            only_job_id,
            check_conflicting_processes,
        )
    }

    pub fn reconcile_external_jobs_with_checker<F>(
        &self,
        session_path: Option<&Path>,
        only_job_id: Option<&str>,
        conflict_checker: F,
    ) -> Vec<ReconcileExternalJobResult>
    where
        F: Fn(&str) -> ProcessConflictCheck,
    {
        let candidates: Vec<BackgroundJobRecord> = self
            .unmonitored_external_jobs()
            .into_iter()
            .filter(|j| only_job_id.is_none_or(|id| j.id == id))
            .collect();
        if candidates.is_empty() {
            return Vec::new();
        }
        let transcript_map = session_path
            .map(|p| inspect_session_transcript_for_external_jobs(p, &candidates))
            .unwrap_or_default();

        let mut results = Vec::new();
        for mut job in candidates {
            let prev_status = job.status;
            let tr = transcript_map.get(&job.id);
            if let Some(ev) = tr {
                self.set_external_metadata(
                    &job.id,
                    ev.tool_call_id.clone(),
                    ev.external_task_id.clone(),
                    ev.log_path.clone(),
                );
                if let Some(updated) = self.get(&job.id) {
                    job = updated;
                }
            }
            let source_mutated_after = tr.is_some_and(|ev| ev.source_mutated_after_start)
                || self.is_mutated_after_start(&job.id);
            if source_mutated_after {
                self.mark_mutated_after_start(&job.id);
            }

            // 1. Authoritative provider TaskStop / KillShell cancellation in session transcript.
            if let Some(ev) = tr
                && ev.stopped_by_task_stop
            {
                let src = ev
                    .stop_evidence
                    .clone()
                    .unwrap_or_else(|| "provider-task-stop".to_owned());
                let summary =
                    format!("Confirmed stopped/cancelled via provider tool record ({src}).");
                if let Some(updated) = self.complete_with_evidence(
                    &job.id,
                    BackgroundJobStatus::Cancelled,
                    None,
                    BackgroundVerificationStatus::Cancelled,
                    summary.clone(),
                    Some(src),
                    true,
                ) {
                    results.push(ReconcileExternalJobResult {
                        job: updated,
                        changed: true,
                        confirmed_live_running: false,
                        previous_status: prev_status,
                        advisor_outcome: Some(
                            crate::advisor_policy::BackgroundReconcileOutcome::Cancelled,
                        ),
                        note: summary,
                    });
                    continue;
                }
            }

            // 2. Authoritative provider output file (strictly from provider ToolResult `log_path`).
            let output_evidence = job
                .log_path
                .as_deref()
                .map(|p| inspect_external_task_output(Path::new(p), EXTERNAL_OUTPUT_ACTIVE_WINDOW))
                .unwrap_or(ExternalOutputEvidence::Missing);

            match output_evidence {
                ExternalOutputEvidence::Cancelled { marker } => {
                    let src = format!(
                        "provider-output-cancelled:{}:{marker}",
                        job.log_path.as_deref().unwrap_or("unknown")
                    );
                    let summary =
                        format!("Confirmed cancelled from provider task output ({marker}).");
                    if let Some(updated) = self.complete_with_evidence(
                        &job.id,
                        BackgroundJobStatus::Cancelled,
                        None,
                        BackgroundVerificationStatus::Cancelled,
                        summary.clone(),
                        Some(src),
                        true,
                    ) {
                        results.push(ReconcileExternalJobResult {
                            job: updated,
                            changed: true,
                            confirmed_live_running: false,
                            previous_status: prev_status,
                            advisor_outcome: Some(
                                crate::advisor_policy::BackgroundReconcileOutcome::Cancelled,
                            ),
                            note: summary,
                        });
                    }
                }
                ExternalOutputEvidence::Exited {
                    exit_code,
                    output_tail,
                    has_failure_markers,
                } => {
                    let lp_str = job.log_path.as_deref().unwrap_or("provider-output");
                    if exit_code != 0 || has_failure_markers {
                        let shell = crate::advisor_policy::analyze_shell(&job.command);
                        let reported_code = if shell.exit_reliable || exit_code != 0 {
                            Some(exit_code)
                        } else {
                            None
                        };
                        let src = format!("provider-output-failed:{lp_str} (exit {exit_code})");
                        let summary = format!(
                            "Provider task output reported failure (exit {exit_code}). Tail:\n{}",
                            clip_tail(&output_tail, 1_000)
                        );
                        if let Some(updated) = self.complete_with_evidence(
                            &job.id,
                            BackgroundJobStatus::Failed,
                            reported_code,
                            BackgroundVerificationStatus::Failed,
                            summary.clone(),
                            Some(src),
                            true,
                        ) {
                            results.push(ReconcileExternalJobResult {
                                job: updated,
                                changed: true,
                                confirmed_live_running: false,
                                previous_status: prev_status,
                                advisor_outcome: Some(
                                    crate::advisor_policy::BackgroundReconcileOutcome::Failed,
                                ),
                                note: summary,
                            });
                        }
                    } else {
                        // Exit code 0 in provider task output: verify no orphaned child process
                        // matching this command is still alive before finalizing.
                        match conflict_checker(&job.command) {
                            ProcessConflictCheck::ConflictingProcessRunning { matched } => {
                                let note = format!(
                                    "Matching process still running ({}); deferring reconciliation",
                                    matched.join("; ")
                                );
                                self.touch_activity(&job.id, note.clone());
                                let current = self.get(&job.id).unwrap_or(job);
                                results.push(ReconcileExternalJobResult {
                                    job: current,
                                    changed: false,
                                    confirmed_live_running: true,
                                    previous_status: prev_status,
                                    advisor_outcome: None,
                                    note,
                                });
                            }
                            ProcessConflictCheck::CheckUnavailable { reason } => {
                                let note = format!(
                                    "Conflicting-process check unavailable ({reason}); keeping unmonitored until verified"
                                );
                                self.touch_activity(&job.id, note.clone());
                                let current = self.get(&job.id).unwrap_or(job);
                                results.push(ReconcileExternalJobResult {
                                    job: current,
                                    changed: false,
                                    confirmed_live_running: false,
                                    previous_status: prev_status,
                                    advisor_outcome: None,
                                    note,
                                });
                            }
                            ProcessConflictCheck::NoConflict => {
                                let shell = crate::advisor_policy::analyze_shell(&job.command);
                                let is_verif = job.is_verification_job();
                                if is_verif && shell.exit_reliable && !source_mutated_after {
                                    let src = format!("provider-output-passed:{lp_str} (exit 0)");
                                    let summary = format!(
                                        "Confirmed exit 0 from trustworthy provider task output ({lp_str})."
                                    );
                                    if let Some(updated) = self.complete_with_evidence(
                                        &job.id,
                                        BackgroundJobStatus::Completed,
                                        Some(0),
                                        BackgroundVerificationStatus::Passed,
                                        summary.clone(),
                                        Some(src),
                                        true,
                                    ) {
                                        results.push(ReconcileExternalJobResult {
                                            job: updated,
                                            changed: true,
                                            confirmed_live_running: false,
                                            previous_status: prev_status,
                                            advisor_outcome: Some(
                                                crate::advisor_policy::BackgroundReconcileOutcome::Passed {
                                                    reliable: true,
                                                },
                                            ),
                                            note: summary,
                                        });
                                    }
                                } else {
                                    let why = if !is_verif {
                                        "non-verification helper command exited 0"
                                    } else if !shell.exit_reliable {
                                        "command exit code was masked by a shell pipeline/trailing command; fresh unpiped/monitored verification is required"
                                    } else {
                                        "source files were edited after job launch; fresh verification is required"
                                    };
                                    let src = format!(
                                        "provider-output-exited-unconfirmed:{lp_str} (exit 0)"
                                    );
                                    let summary = format!(
                                        "External job exited ({why}). Output file: {lp_str}"
                                    );
                                    let adv_out = if is_verif {
                                        crate::advisor_policy::BackgroundReconcileOutcome::Passed {
                                            reliable: false,
                                        }
                                    } else {
                                        crate::advisor_policy::BackgroundReconcileOutcome::Cancelled
                                    };
                                    if let Some(updated) = self.complete_with_evidence(
                                        &job.id,
                                        BackgroundJobStatus::Completed,
                                        if shell.exit_reliable { Some(0) } else { None },
                                        BackgroundVerificationStatus::Unconfirmed,
                                        summary.clone(),
                                        Some(src),
                                        true,
                                    ) {
                                        results.push(ReconcileExternalJobResult {
                                            job: updated,
                                            changed: true,
                                            confirmed_live_running: false,
                                            previous_status: prev_status,
                                            advisor_outcome: Some(adv_out),
                                            note: summary,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                ExternalOutputEvidence::ActiveWithoutTerminal {
                    recently_modified: true,
                } => {
                    let note =
                        "External task output file is actively updating; still running".to_owned();
                    self.touch_activity(&job.id, note.clone());
                    let current = self.get(&job.id).unwrap_or(job);
                    results.push(ReconcileExternalJobResult {
                        job: current,
                        changed: false,
                        confirmed_live_running: true,
                        previous_status: prev_status,
                        advisor_outcome: None,
                        note,
                    });
                }
                ExternalOutputEvidence::ActiveWithoutTerminal {
                    recently_modified: false,
                }
                | ExternalOutputEvidence::Missing => {
                    // Completion cannot be established from provider output. Verify
                    // whether any conflicting process is still running before
                    // marking the job Unverifiable!
                    match conflict_checker(&job.command) {
                        ProcessConflictCheck::ConflictingProcessRunning { matched } => {
                            let note = format!(
                                "Conflicting/matching process still active ({}); waiting before reconciliation",
                                matched.join("; ")
                            );
                            self.touch_activity(&job.id, note.clone());
                            let current = self.get(&job.id).unwrap_or(job);
                            results.push(ReconcileExternalJobResult {
                                job: current,
                                changed: false,
                                confirmed_live_running: true,
                                previous_status: prev_status,
                                advisor_outcome: None,
                                note,
                            });
                        }
                        ProcessConflictCheck::CheckUnavailable { reason } => {
                            let note = format!(
                                "Could not inspect running processes ({reason}); keeping job {} unmonitored until its process exits or the mission runtime reconciles it",
                                job.id
                            );
                            self.touch_activity(&job.id, note.clone());
                            let current = self.get(&job.id).unwrap_or(job);
                            results.push(ReconcileExternalJobResult {
                                job: current,
                                changed: false,
                                confirmed_live_running: false,
                                previous_status: prev_status,
                                advisor_outcome: None,
                                note,
                            });
                        }
                        ProcessConflictCheck::NoConflict => {
                            let src = "process-check-no-conflict:unverifiable".to_owned();
                            let summary = "Confirmed no conflicting process is running, but trustworthy job-specific completion evidence is unavailable; fresh verification is required."
                                .to_owned();
                            if let Some(updated) = self.complete_with_evidence(
                                &job.id,
                                BackgroundJobStatus::Unverifiable,
                                None,
                                BackgroundVerificationStatus::Unconfirmed,
                                summary.clone(),
                                Some(src),
                                true,
                            ) {
                                results.push(ReconcileExternalJobResult {
                                    job: updated,
                                    changed: true,
                                    confirmed_live_running: false,
                                    previous_status: prev_status,
                                    advisor_outcome: Some(
                                        crate::advisor_policy::BackgroundReconcileOutcome::Unverifiable,
                                    ),
                                    note: summary,
                                });
                            }
                        }
                    }
                }
            }
        }
        results
    }

    /// Spawns a safe, idempotent, direct verification command as a GoshCoder-owned
    /// monitored child process with real PID tracking, private log capture, and
    /// direct `Child::try_wait()` OS exit-code observation.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_monitored_verification(
        &self,
        workspace_root: &Path,
        agent_dir: &Path,
        command: &str,
        label: Option<String>,
        session_id: impl Into<String>,
        lifecycle_phase: impl Into<String>,
        executor: impl Into<String>,
        timeout_seconds: u64,
    ) -> Result<BackgroundJobRecord, String> {
        self.spawn_monitored_command(
            workspace_root,
            agent_dir,
            command,
            label,
            session_id,
            lifecycle_phase,
            executor,
            timeout_seconds,
            true,
        )
    }

    /// Runs one plain command (no shell: argv is split here, operators are
    /// refused) to its exit under monitoring. With `require_allowlist` the
    /// command must also be a recognized verification tool; a command the
    /// operator configured explicitly in `team.json` needs no allowlist.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_monitored_command(
        &self,
        workspace_root: &Path,
        agent_dir: &Path,
        command: &str,
        label: Option<String>,
        session_id: impl Into<String>,
        lifecycle_phase: impl Into<String>,
        executor: impl Into<String>,
        timeout_seconds: u64,
        require_allowlist: bool,
    ) -> Result<BackgroundJobRecord, String> {
        if require_allowlist && !is_safe_for_automatic_monitored_rerun(command) {
            return Err(format!(
                "command is not eligible for direct automatic monitored rerun: {command:?}"
            ));
        }
        if command
            .trim()
            .contains(['\n', '\r', ';', '|', '&', '>', '<', '`', '$'])
        {
            return Err(format!(
                "command contains shell operators and cannot be monitored as one process: {command:?}; configure one plain command per entry"
            ));
        }
        let argv = split_simple_argv(command)
            .ok_or_else(|| format!("could not parse verification command argv: {command:?}"))?;
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| "empty verification command".to_owned())?;
        let log_path = allocate_job_log_path(agent_dir, prog)
            .ok_or_else(|| "failed allocating monitored verification log file".to_owned())?;
        let stdout_file = fs::File::create(&log_path).map_err(|e| {
            format!(
                "failed creating verification log `{}`: {e}",
                log_path.display()
            )
        })?;
        let stderr_file = stdout_file
            .try_clone()
            .map_err(|e| format!("failed cloning verification log handle: {e}"))?;

        // On Windows `npm` is `npm.cmd`, which `Command` alone does not find.
        let program = crate::mcp_client::resolve_program(prog, &BTreeMap::new(), workspace_root)
            .map_err(|e| format!("failed spawning monitored verification `{prog}`: {e}"))?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(workspace_root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        // A test runner starts processes of its own; stopping it has to stop
        // them too, or they keep running and holding locks.
        let (mut child, mut tree) = crate::process::ProcessTreeGuard::spawn_contained(&mut cmd)
            .map_err(|e| format!("failed spawning monitored verification `{prog}`: {e}"))?;
        let pid = child.id();
        let lp_str = log_path.to_string_lossy().into_owned();
        let rec = self.register(
            command.to_owned(),
            label,
            session_id,
            lifecycle_phase,
            executor,
            "goshcoder-monitored",
            Some(pid),
            cfg!(unix).then_some(pid),
            true,
            Some(lp_str.clone()),
            Some(timeout_seconds),
            None,
        );
        let manager = self.clone();
        let job_id = rec.id.clone();
        let timeout = Duration::from_secs(timeout_seconds.max(10));
        thread::spawn(move || {
            let started = Instant::now();
            let mut last_log_len: Option<u64> = None;
            loop {
                let Some(current) = manager.get(&job_id) else {
                    tree.terminate_tree(&mut child);
                    return;
                };
                if current.status.is_terminal() {
                    tree.terminate_tree(&mut child);
                    return;
                }
                if let Ok(meta) = fs::metadata(&lp_str) {
                    let len = meta.len();
                    if last_log_len.is_some_and(|prev| len > prev) {
                        manager.touch_activity(&job_id, "Monitored verification output updated");
                    }
                    last_log_len = Some(len);
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        tree.mark_clean_exit();
                        let code = status.code();
                        let tail = read_log_tail(&lp_str).unwrap_or_default();
                        let passed = status.success()
                            && !crate::advisor_policy::output_reports_failure(&tail);
                        let (job_status, verif_status) = if passed {
                            (
                                BackgroundJobStatus::Completed,
                                BackgroundVerificationStatus::Passed,
                            )
                        } else {
                            (
                                BackgroundJobStatus::Failed,
                                BackgroundVerificationStatus::Failed,
                            )
                        };
                        let summary = if tail.is_empty() {
                            format!(
                                "Monitored verification `{}` exited with status {:?}.",
                                current.display_label(),
                                code
                            )
                        } else {
                            format!(
                                "Monitored verification `{}` exited with status {:?}. Output tail:\n{}",
                                current.display_label(),
                                code,
                                tail
                            )
                        };
                        let evidence = format!(
                            "monitored-child-process:exit={}",
                            code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
                        );
                        manager.complete_with_evidence(
                            &job_id,
                            job_status,
                            code,
                            verif_status,
                            summary,
                            Some(evidence),
                            false,
                        );
                        return;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        manager.complete_with_evidence(
                            &job_id,
                            BackgroundJobStatus::Failed,
                            None,
                            BackgroundVerificationStatus::Failed,
                            format!("Monitored verification wait error: {err}"),
                            Some("monitored-child-process:wait-error".to_owned()),
                            false,
                        );
                        return;
                    }
                }
                if started.elapsed() >= timeout {
                    tree.terminate_tree(&mut child);
                    manager.complete_with_evidence(
                        &job_id,
                        BackgroundJobStatus::TimedOut,
                        None,
                        BackgroundVerificationStatus::Unconfirmed,
                        format!(
                            "Monitored verification `{}` exceeded timeout ({timeout_seconds}s) and was stopped.",
                            current.display_label()
                        ),
                        Some("monitored-child-process:timeout".to_owned()),
                        false,
                    );
                    return;
                }
                thread::sleep(MONITOR_POLL_INTERVAL);
            }
        });
        Ok(rec)
    }

    /// Safely cancels a job owned by this manager (NEVER kills unrelated user processes).
    pub fn cancel_job(&self, job_id: &str) -> Result<BackgroundJobRecord, String> {
        let owned = {
            let guard = lock(&self.inner);
            if !guard.jobs.contains_key(job_id) {
                return Err(format!("unknown background job {job_id:?}"));
            }
            guard.owned_pids.get(job_id).copied()
        };
        if let Some((pid, pgid)) = owned {
            terminate_owned_process(pid, pgid);
        }
        self.complete(
            job_id,
            BackgroundJobStatus::Cancelled,
            None,
            BackgroundVerificationStatus::Cancelled,
            "Cancelled by user.".to_owned(),
        )
        .ok_or_else(|| format!("background job {job_id:?} could not be cancelled"))
    }

    /// Marks all completed jobs as continuation-notified after dispatching their summary.
    pub fn mark_notified(&self, job_ids: &[String]) {
        let mut guard = lock(&self.inner);
        let mut changed = false;
        for id in job_ids {
            if let Some(rec) = guard.jobs.get_mut(id)
                && !rec.continuation_notified
            {
                rec.continuation_notified = true;
                changed = true;
            }
        }
        drop(guard);
        if changed {
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    pub fn get(&self, job_id: &str) -> Option<BackgroundJobRecord> {
        lock(&self.inner).jobs.get(job_id).cloned()
    }

    pub fn list(&self) -> Vec<BackgroundJobRecord> {
        let mut items: Vec<BackgroundJobRecord> =
            lock(&self.inner).jobs.values().cloned().collect();
        items.sort_by_key(|j| (j.started_at_ms, j.id.clone()));
        items
    }

    pub fn snapshot_records(&self) -> Vec<BackgroundJobRecord> {
        self.list()
    }

    pub fn has_running(&self) -> bool {
        lock(&self.inner)
            .jobs
            .values()
            .any(|j| j.status.is_active())
    }

    pub fn active_jobs(&self) -> Vec<BackgroundJobRecord> {
        self.list()
            .into_iter()
            .filter(|j| j.status.is_active())
            .collect()
    }

    /// Monitored jobs with a live OS watcher or bridge completion callback.
    pub fn monitored_running_jobs(&self) -> Vec<BackgroundJobRecord> {
        self.list()
            .into_iter()
            .filter(|j| j.status == BackgroundJobStatus::Running)
            .collect()
    }

    /// Running jobs that GoshCoder can actively wait on without polling the LLM:
    /// directly monitored `Running` jobs plus confirmed-live external jobs that
    /// currently have an active output/process watcher thread.
    pub fn waitable_running_jobs(&self) -> Vec<BackgroundJobRecord> {
        let guard = lock(&self.inner);
        let mut items: Vec<BackgroundJobRecord> = guard
            .jobs
            .values()
            .filter(|j| {
                j.status == BackgroundJobStatus::Running
                    || (j.status == BackgroundJobStatus::UnmonitoredExternal
                        && guard.watched_external.contains(&j.id))
            })
            .cloned()
            .collect();
        items.sort_by_key(|j| (j.started_at_ms, j.id.clone()));
        items
    }

    /// Watches a confirmed-live `UnmonitoredExternal` job by polling its provider
    /// output file and OS/WSL conflicting processes until it exits, cancels, fails,
    /// becomes unverifiable, or times out — avoiding premature anti-spin pauses
    /// while a real long-running verification command is actively executing.
    pub fn watch_live_external_job(&self, job_id: String) {
        self.watch_live_external_job_with_checker(
            job_id,
            Duration::from_secs(5),
            check_conflicting_processes,
        );
    }

    pub fn watch_live_external_job_with_checker<F>(
        &self,
        job_id: String,
        poll_interval: Duration,
        conflict_checker: F,
    ) where
        F: Fn(&str) -> ProcessConflictCheck + Send + 'static,
    {
        let timeout_secs = {
            let mut guard = lock(&self.inner);
            let Some(rec) = guard.jobs.get(&job_id) else {
                return;
            };
            if rec.status != BackgroundJobStatus::UnmonitoredExternal {
                return;
            }
            let timeout = rec.timeout_seconds.max(60);
            if !guard.watched_external.insert(job_id.clone()) {
                return;
            }
            timeout
        };
        struct WatchedExternalGuard {
            inner: Arc<Mutex<ManagerState>>,
            job_id: String,
        }
        impl Drop for WatchedExternalGuard {
            fn drop(&mut self) {
                lock(&self.inner).watched_external.remove(&self.job_id);
            }
        }
        let manager = self.clone();
        thread::spawn(move || {
            let _guard = WatchedExternalGuard {
                inner: Arc::clone(&manager.inner),
                job_id: job_id.clone(),
            };
            let started = Instant::now();
            let timeout = Duration::from_secs(timeout_secs);
            let mut last_log_len: Option<u64> = None;
            let mut poll_count: u64 = 0;
            loop {
                let Some(current) = manager.get(&job_id) else {
                    return;
                };
                if current.status != BackgroundJobStatus::UnmonitoredExternal {
                    return;
                }
                if let Some(ref lp) = current.log_path
                    && let Ok(meta) = fs::metadata(lp)
                {
                    let len = meta.len();
                    if last_log_len.is_some_and(|prev| len > prev) {
                        manager.touch_activity(
                            &job_id,
                            "External verification output is actively updating",
                        );
                    }
                    last_log_len = Some(len);
                }
                let output_ev = current
                    .log_path
                    .as_deref()
                    .map(|p| {
                        inspect_external_task_output(Path::new(p), EXTERNAL_OUTPUT_ACTIVE_WINDOW)
                    })
                    .unwrap_or(ExternalOutputEvidence::Missing);
                match output_ev {
                    ExternalOutputEvidence::Cancelled { marker } => {
                        let lp = current.log_path.as_deref().unwrap_or("provider-output");
                        manager.complete_with_evidence(
                            &job_id,
                            BackgroundJobStatus::Cancelled,
                            None,
                            BackgroundVerificationStatus::Cancelled,
                            format!("Confirmed cancelled from provider task output ({marker})."),
                            Some(format!("external-watcher:cancelled:{lp}:{marker}")),
                            false,
                        );
                        return;
                    }
                    ExternalOutputEvidence::Exited {
                        exit_code,
                        output_tail,
                        has_failure_markers,
                    } => {
                        let lp = current.log_path.as_deref().unwrap_or("provider-output");
                        if exit_code != 0 || has_failure_markers {
                            let shell = crate::advisor_policy::analyze_shell(&current.command);
                            let reported_code = if shell.exit_reliable || exit_code != 0 {
                                Some(exit_code)
                            } else {
                                None
                            };
                            manager.complete_with_evidence(
                                &job_id,
                                BackgroundJobStatus::Failed,
                                reported_code,
                                BackgroundVerificationStatus::Failed,
                                format!(
                                    "Provider task output reported failure (exit {exit_code}). Tail:\n{}",
                                    clip_tail(&output_tail, 1_000)
                                ),
                                Some(format!("external-watcher:failed:{lp} (exit {exit_code})")),
                                false,
                            );
                            return;
                        }
                        match conflict_checker(&current.command) {
                            ProcessConflictCheck::NoConflict => {
                                let shell = crate::advisor_policy::analyze_shell(&current.command);
                                let mutated = manager.is_mutated_after_start(&job_id);
                                if current.is_verification_job() && shell.exit_reliable && !mutated
                                {
                                    manager.complete_with_evidence(
                                        &job_id,
                                        BackgroundJobStatus::Completed,
                                        Some(0),
                                        BackgroundVerificationStatus::Passed,
                                        format!(
                                            "Confirmed exit 0 from provider task output ({lp}). Tail:\n{}",
                                            clip_tail(&output_tail, 1_000)
                                        ),
                                        Some(format!("external-watcher:provider-output-passed:{lp} (exit 0)")),
                                        false,
                                    );
                                } else {
                                    let why = if mutated {
                                        "source files were edited after job launch; fresh verification is required"
                                    } else {
                                        "unconfirmed/piped exit status"
                                    };
                                    manager.complete_with_evidence(
                                        &job_id,
                                        BackgroundJobStatus::Completed,
                                        if shell.exit_reliable { Some(0) } else { None },
                                        BackgroundVerificationStatus::Unconfirmed,
                                        format!(
                                            "External job exited ({why}). Output file: {lp}"
                                        ),
                                        Some(format!("external-watcher:provider-output-exited-unconfirmed:{lp}")),
                                        false,
                                    );
                                }
                                return;
                            }
                            ProcessConflictCheck::ConflictingProcessRunning { matched } => {
                                manager.touch_activity(
                                    &job_id,
                                    format!(
                                        "Waiting for remaining process(es) ({})",
                                        matched.join("; ")
                                    ),
                                );
                            }
                            ProcessConflictCheck::CheckUnavailable { .. } => {
                                return;
                            }
                        }
                    }
                    ExternalOutputEvidence::ActiveWithoutTerminal {
                        recently_modified: true,
                    } => {}
                    ExternalOutputEvidence::ActiveWithoutTerminal {
                        recently_modified: false,
                    }
                    | ExternalOutputEvidence::Missing => {
                        if poll_count.is_multiple_of(3) {
                            match conflict_checker(&current.command) {
                                ProcessConflictCheck::ConflictingProcessRunning { matched } => {
                                    manager.touch_activity(
                                        &job_id,
                                        format!(
                                            "Live external process still running ({})",
                                            matched.join("; ")
                                        ),
                                    );
                                }
                                ProcessConflictCheck::NoConflict => {
                                    manager.complete_with_evidence(
                                        &job_id,
                                        BackgroundJobStatus::Unverifiable,
                                        None,
                                        BackgroundVerificationStatus::Unconfirmed,
                                        "External process exited without trustworthy completion evidence; fresh verification is required."
                                            .to_owned(),
                                        Some("external-watcher:process-exited-unverifiable".to_owned()),
                                        false,
                                    );
                                    return;
                                }
                                ProcessConflictCheck::CheckUnavailable { .. } => {
                                    return;
                                }
                            }
                        }
                    }
                }
                if started.elapsed() >= timeout {
                    manager.complete_with_evidence(
                        &job_id,
                        BackgroundJobStatus::TimedOut,
                        None,
                        BackgroundVerificationStatus::Unconfirmed,
                        format!(
                            "External background job `{}` exceeded wait timeout ({timeout_secs}s).",
                            current.display_label()
                        ),
                        Some("external-watcher:timeout".to_owned()),
                        false,
                    );
                    return;
                }
                poll_count = poll_count.saturating_add(1);
                thread::sleep(poll_interval);
            }
        });
    }

    /// External jobs whose provider cannot report exit notifications automatically.
    pub fn unmonitored_external_jobs(&self) -> Vec<BackgroundJobRecord> {
        self.list()
            .into_iter()
            .filter(|j| j.status == BackgroundJobStatus::UnmonitoredExternal)
            .collect()
    }

    /// Terminal jobs whose completion has not yet been delivered for continuation.
    pub fn unnotified_finished_jobs(&self) -> Vec<BackgroundJobRecord> {
        self.list()
            .into_iter()
            .filter(|j| j.status.is_terminal() && !j.continuation_notified)
            .collect()
    }

    /// Non-blockingly drains pending completion events.
    pub fn drain_events(&self) -> Vec<BackgroundJobEvent> {
        let rx = lock(&self.events_rx);
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Blocks up to `timeout` waiting for the next completion event (used by
    /// non-interactive `goshcoder run` to await active background jobs without
    /// busy polling).
    pub fn wait_next_event(&self, timeout: Duration) -> Option<BackgroundJobEvent> {
        lock(&self.events_rx).recv_timeout(timeout).ok()
    }
}

/// Builds a concise, readable job label (e.g. "QEMU — USB 4Kn integration").
pub fn summarize_command_label(command: &str) -> String {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return "Background process".to_owned();
    }
    let lower = trimmed.to_ascii_lowercase();
    let short_cmd: String = trimmed
        .lines()
        .next()
        .unwrap_or(trimmed)
        .trim()
        .chars()
        .take(48)
        .collect();
    if lower.contains("qemu") {
        if lower.contains("usb") {
            return "QEMU — USB integration".to_owned();
        }
        if lower.contains("nvme") {
            return "QEMU — NVMe integration".to_owned();
        }
        if lower.contains("virtio") {
            return "QEMU — VirtIO integration".to_owned();
        }
        if lower.contains("acpi") {
            return "QEMU — ACPI integration".to_owned();
        }
        return format!("QEMU — {short_cmd}");
    }
    short_cmd
}

/// Allocates a private per-job log file path under `<agent_dir>/logs/`.
pub fn allocate_job_log_path(agent_dir: &Path, job_hint: &str) -> Option<PathBuf> {
    let dir = agent_dir.join("logs");
    fs::create_dir_all(&dir).ok()?;
    let safe: String = job_hint
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(24)
        .collect();
    Some(dir.join(format!("bg-{}-{}.log", now_ms(), safe)))
}

/// Outcome of reconciling one `UnmonitoredExternal` background job.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconcileExternalJobResult {
    pub job: BackgroundJobRecord,
    pub changed: bool,
    /// True when the job was positively observed as still alive (actively
    /// updating output file or confirmed matching OS/WSL process running).
    pub confirmed_live_running: bool,
    pub previous_status: BackgroundJobStatus,
    pub advisor_outcome: Option<crate::advisor_policy::BackgroundReconcileOutcome>,
    pub note: String,
}

/// Evidence extracted from a provider-written external task output file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExternalOutputEvidence {
    Exited {
        exit_code: i32,
        output_tail: String,
        has_failure_markers: bool,
    },
    Cancelled {
        marker: String,
    },
    ActiveWithoutTerminal {
        recently_modified: bool,
    },
    Missing,
}

/// Authoritative job-specific linkage & stop records recovered read-only from
/// the session JSONL transcript.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TranscriptExternalJobEvidence {
    pub tool_call_id: Option<String>,
    pub external_task_id: Option<String>,
    pub log_path: Option<String>,
    pub stopped_by_task_stop: bool,
    pub stop_evidence: Option<String>,
    pub source_mutated_after_start: bool,
}

/// Result of checking live OS (and WSL when applicable) processes for any
/// still-running conflicting workload matching an unmonitored external job.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessConflictCheck {
    NoConflict,
    ConflictingProcessRunning { matched: Vec<String> },
    CheckUnavailable { reason: String },
}

/// Extracts `(external_task_id, output_log_path)` from Claude Code's standard
/// background tool result message:
/// `"Command running in background with ID: <id>. Output is being written to: <path>."`
pub fn parse_claude_background_launch(output: &str) -> (Option<String>, Option<String>) {
    let mut task_id = None;
    let mut log_path = None;
    if let Some(pos) = output.find("with ID:") {
        let rest = output[pos + "with ID:".len()..].trim_start();
        let token: String = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, ',' | ';' | ')' | ']'))
            .collect();
        let clean = token.trim_end_matches('.');
        if !clean.is_empty()
            && clean
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            task_id = Some(clean.to_owned());
        }
    }
    for marker in ["Output is being written to:", "output_file:"] {
        if let Some(pos) = output.find(marker) {
            let rest = output[pos + marker.len()..].trim_start();
            let line = rest.lines().next().unwrap_or(rest);
            let cut = [
                ". You will",
                ". To check",
                ". Session cwd",
                " You will be notified",
            ]
            .iter()
            .filter_map(|needle| line.find(needle))
            .min()
            .unwrap_or(line.len());
            let candidate = line[..cut]
                .trim()
                .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
                .trim_end_matches('.');
            if !candidate.is_empty() {
                log_path = Some(candidate.to_owned());
                break;
            }
        }
    }
    (task_id, log_path)
}

/// Returns true if the trailing line of a provider task output indicates the
/// task was explicitly killed/stopped/cancelled rather than exiting normally.
pub fn is_cancelled_output_marker(output: &str) -> bool {
    let Some(last) = output.lines().rev().find(|l| !l.trim().is_empty()) else {
        return false;
    };
    let lower = last.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "[killed]" | "[cancelled]" | "[canceled]" | "[stopped]" | "[terminated]"
    ) || lower.contains("status=stopped")
        || lower.contains("status=killed")
        || lower.contains("status=cancelled")
}

/// Parses Claude Code's trailing `[exited with code N]` marker if present.
pub fn parse_exited_with_code_marker(line: &str) -> Option<i32> {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    let inner = lower
        .strip_prefix("[exited with code ")?
        .strip_suffix(']')?;
    inner.trim().parse::<i32>().ok()
}

/// Inspects a provider-written task output file (bounded tail read) for
/// trustworthy terminal markers written by the provider's task runner.
pub fn inspect_external_task_output(
    path: &Path,
    active_recency: Duration,
) -> ExternalOutputEvidence {
    let Ok(meta) = fs::metadata(path) else {
        return ExternalOutputEvidence::Missing;
    };
    if !meta.is_file() {
        return ExternalOutputEvidence::Missing;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return ExternalOutputEvidence::Missing;
    };
    let len = meta.len();
    if len > MAX_EXTERNAL_OUTPUT_TAIL_BYTES {
        let _ = file.seek(SeekFrom::End(-(MAX_EXTERNAL_OUTPUT_TAIL_BYTES as i64)));
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return ExternalOutputEvidence::Missing;
    }
    let content = String::from_utf8_lossy(&buf);
    let non_empty_lines: Vec<&str> = content
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if let Some(&last) = non_empty_lines.last() {
        let lower_last = last.trim().to_ascii_lowercase();
        if matches!(
            lower_last.as_str(),
            "[killed]" | "[cancelled]" | "[canceled]" | "[stopped]" | "[terminated]"
        ) {
            return ExternalOutputEvidence::Cancelled {
                marker: last.trim().to_owned(),
            };
        }
        if let Some(code) = parse_exited_with_code_marker(last) {
            let body = if non_empty_lines.len() > 1 {
                non_empty_lines[..non_empty_lines.len() - 1].join("\n")
            } else {
                String::new()
            };
            let has_failure_markers = crate::advisor_policy::output_reports_failure(&body);
            return ExternalOutputEvidence::Exited {
                exit_code: code,
                output_tail: clip_tail(&body, 2_000),
                has_failure_markers,
            };
        }
    }
    let recently_modified = meta
        .modified()
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .is_some_and(|age| age <= active_recency);
    ExternalOutputEvidence::ActiveWithoutTerminal { recently_modified }
}

/// Reads at most the trailing `max_bytes` of `path` as lossy UTF-8 for bounded
/// read-only inspection of provider output files.
pub fn read_file_tail_bounded(path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let max_u64 = max_bytes as u64;
    if len > max_u64 {
        let _ = file.seek(SeekFrom::End(-(max_u64 as i64)));
    }
    let mut buf = Vec::with_capacity(len.min(max_u64) as usize);
    let _ = file.read_to_end(&mut buf);
    (!buf.is_empty()).then(|| String::from_utf8_lossy(&buf).into_owned())
}

/// Strictly read-only scan of a session JSONL file to recover job-specific
/// linkage (`tool_call_id`, `external_task_id`, `log_path`), authoritative
/// `TaskStop`/`KillShell` cancellation records, and post-launch code edits.
pub fn inspect_session_transcript_for_external_jobs(
    session_path: &Path,
    jobs: &[BackgroundJobRecord],
) -> BTreeMap<String, TranscriptExternalJobEvidence> {
    let mut out: BTreeMap<String, TranscriptExternalJobEvidence> = BTreeMap::new();
    if jobs.is_empty() {
        return out;
    }
    let Ok(file) = fs::File::open(session_path) else {
        return out;
    };
    let mut call_to_job: BTreeMap<String, String> = BTreeMap::new();
    let mut known_cids: BTreeSet<String> = BTreeSet::new();
    let mut ext_id_to_job: BTreeMap<String, String> = BTreeMap::new();
    let mut stop_calls: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut started_job_ids: BTreeSet<String> = BTreeSet::new();
    let mut legacy_by_cmd: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();

    for job in jobs {
        let mut ev = TranscriptExternalJobEvidence {
            tool_call_id: job.tool_call_id.clone(),
            external_task_id: job.external_task_id.clone(),
            log_path: job.log_path.clone(),
            ..Default::default()
        };
        if let Some(ref cid) = ev.tool_call_id
            && !cid.trim().is_empty()
        {
            call_to_job.insert(cid.clone(), job.id.clone());
            known_cids.insert(cid.clone());
        } else {
            legacy_by_cmd
                .entry(job.command.trim().to_owned())
                .or_default()
                .push((job.started_at_ms, job.id.clone()));
        }
        if let Some(ref tid) = ev.external_task_id
            && !tid.trim().is_empty()
        {
            ext_id_to_job.insert(tid.clone(), job.id.clone());
        }
        ev.stopped_by_task_stop = false;
        out.insert(job.id.clone(), ev);
    }

    // Pass 1 (only when legacy records lack `tool_call_id`): bind each legacy
    // record to the chronologically LATEST unclaimed launch of its command so
    // an older historical launch/TaskStop of the same command can never hijack
    // a newer active job.
    let mut legacy_line_to_job: BTreeMap<(usize, String), String> = BTreeMap::new();
    if !legacy_by_cmd.is_empty() {
        for list in legacy_by_cmd.values_mut() {
            list.sort();
        }
        let mut cmd_launches: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
        let reader_pre = BufReader::new(file);
        for (line_idx, line) in reader_pre.lines().map_while(Result::ok).enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(msg) = val.get("message").and_then(Value::as_object) else {
                continue;
            };
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
                continue;
            };
            for blk in blocks {
                let Some(obj) = blk.as_object() else {
                    continue;
                };
                let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if !matches!(btype, "toolCall" | "tool_use") {
                    continue;
                }
                let Some(args) = obj
                    .get("arguments")
                    .or_else(|| obj.get("input"))
                    .and_then(Value::as_object)
                else {
                    continue;
                };
                let is_bg = ["run_in_background", "runInBackground", "is_background"]
                    .iter()
                    .any(|k| args.get(*k).and_then(Value::as_bool) == Some(true));
                if !is_bg {
                    continue;
                }
                let Some(cmd) = args.get("command").and_then(Value::as_str) else {
                    continue;
                };
                let cmd_trim = cmd.trim();
                if !legacy_by_cmd.contains_key(cmd_trim) {
                    continue;
                }
                let cid = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !cid.is_empty() && known_cids.contains(&cid) {
                    continue;
                }
                cmd_launches
                    .entry(cmd_trim.to_owned())
                    .or_default()
                    .push((line_idx, cid));
            }
        }
        for (cmd_trim, legacy_jobs) in &legacy_by_cmd {
            let Some(launches) = cmd_launches.get(cmd_trim) else {
                continue;
            };
            let take_n = legacy_jobs.len().min(launches.len());
            let launch_slice = &launches[launches.len() - take_n..];
            let job_slice = &legacy_jobs[legacy_jobs.len() - take_n..];
            for ((line_idx, cid), (_, jid)) in launch_slice.iter().zip(job_slice.iter()) {
                legacy_line_to_job.insert((*line_idx, cmd_trim.clone()), jid.clone());
                if !cid.is_empty() {
                    call_to_job.insert(cid.clone(), jid.clone());
                    if let Some(ev) = out.get_mut(jid)
                        && ev.tool_call_id.is_none()
                    {
                        ev.tool_call_id = Some(cid.clone());
                    }
                }
            }
        }
    }

    let Ok(file2) = fs::File::open(session_path) else {
        return out;
    };
    let reader = BufReader::new(file2);

    for (line_idx, line) in reader.lines().map_while(Result::ok).enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let msg = val.get("message").and_then(Value::as_object);
        let Some(msg) = msg else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "assistant" => {
                let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
                    continue;
                };
                for blk in blocks {
                    let Some(obj) = blk.as_object() else {
                        continue;
                    };
                    let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                    if !matches!(btype, "toolCall" | "tool_use") {
                        continue;
                    }
                    let cid = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = obj
                        .get("arguments")
                        .or_else(|| obj.get("input"))
                        .and_then(Value::as_object);
                    let Some(args) = args else {
                        continue;
                    };
                    let is_bg = ["run_in_background", "runInBackground", "is_background"]
                        .iter()
                        .any(|k| args.get(*k).and_then(Value::as_bool) == Some(true));
                    if is_bg && let Some(cmd) = args.get("command").and_then(Value::as_str) {
                        let cmd_trim = cmd.trim();
                        let matched_jid = if !cid.is_empty() {
                            call_to_job.get(&cid).cloned()
                        } else {
                            legacy_line_to_job
                                .get(&(line_idx, cmd_trim.to_owned()))
                                .cloned()
                        };
                        if let Some(jid) = matched_jid {
                            started_job_ids.insert(jid);
                        }
                        continue;
                    }
                    let lower_name = name.to_ascii_lowercase();
                    if lower_name.ends_with("taskstop") || lower_name.ends_with("killshell") {
                        if let Some(tid) = args
                            .get("task_id")
                            .or_else(|| args.get("shell_id"))
                            .or_else(|| args.get("id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            && !cid.is_empty()
                        {
                            stop_calls.insert(cid, (tid.to_owned(), name.to_owned()));
                        }
                        continue;
                    }
                    // Detect source-code edits made AFTER a tracked job launched so
                    // stale pre-edit background outputs are never mistaken for fresh passes.
                    if !started_job_ids.is_empty() && is_transcript_code_mutation(name, args) {
                        for jid in &started_job_ids {
                            if let Some(ev) = out.get_mut(jid) {
                                ev.source_mutated_after_start = true;
                            }
                        }
                    }
                }
            }
            "toolResult" => {
                let cid = msg.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                if cid.is_empty() {
                    continue;
                }
                let is_err = msg.get("isError").and_then(Value::as_bool) == Some(true);
                let text = extract_tool_result_text(msg.get("content"));
                if let Some(jid) = call_to_job.get(cid).cloned() {
                    let (ext_id, lp) = parse_claude_background_launch(&text);
                    if let Some(ev) = out.get_mut(&jid) {
                        if let Some(tid) = ext_id {
                            ext_id_to_job.insert(tid.clone(), jid.clone());
                            if ev.external_task_id.is_none() {
                                ev.external_task_id = Some(tid);
                            }
                        }
                        if ev.log_path.is_none() && lp.is_some() {
                            ev.log_path = lp;
                        }
                    }
                } else if let Some((tid, stop_tool)) = stop_calls.get(cid)
                    && !is_err
                    && let Some(jid) = ext_id_to_job.get(tid)
                    && let Some(ev) = out.get_mut(jid)
                {
                    ev.stopped_by_task_stop = true;
                    ev.stop_evidence = Some(format!("{stop_tool}:{tid}"));
                }
            }
            _ => {}
        }
    }
    out
}

fn extract_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_transcript_code_mutation(tool_name: &str, args: &serde_json::Map<String, Value>) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    let is_file_edit = lower.ends_with("write")
        || lower.ends_with("edit")
        || lower.ends_with("multiedit")
        || lower.ends_with("patch")
        || lower.ends_with("delete");
    if is_file_edit {
        let path = args
            .get("file_path")
            .or_else(|| args.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('\\', "/")
            .to_ascii_lowercase();
        if path.is_empty() {
            return true;
        }
        // Writing evidence docs, build logs, or Ralph bookkeeping does not
        // invalidate code verification.
        let non_code = path.contains("/docs/")
            || path.starts_with("docs/")
            || path.contains("/build/")
            || path.starts_with("build/")
            || path.contains("/.ralph/")
            || path.starts_with(".ralph/")
            || path.contains("/temp/")
            || path.starts_with("/tmp/");
        return !non_code;
    }
    if (lower.ends_with("bash") || lower.ends_with("shell") || lower.ends_with("run_command"))
        && let Some(cmd) = args.get("command").and_then(Value::as_str)
    {
        let shell = crate::advisor_policy::analyze_shell(cmd);
        if shell.mutating {
            if !shell.opaque
                && !shell.writes.is_empty()
                && shell.writes.iter().all(|w| {
                    let wl = w.replace('\\', "/").to_ascii_lowercase();
                    wl.starts_with("docs/")
                        || wl.contains("/docs/")
                        || wl.starts_with("build/")
                        || wl.contains("/build/")
                        || wl.starts_with(".ralph/")
                })
            {
                return false;
            }
            return true;
        }
    }
    false
}

/// Extracts distinctive process/script markers from a background job command
/// for read-only conflicting-process detection (excluding generic shells and
/// routine utilities so unrelated processes never false-match).
pub fn extract_conflict_markers(command: &str) -> Vec<String> {
    let mut markers = Vec::new();
    let push_unique = |markers: &mut Vec<String>, m: String| {
        let clean = m
            .trim()
            .trim_matches(|c| matches!(c, '\'' | '"' | ';' | ')' | '(' | ',' | '`'))
            .to_owned();
        if clean.len() >= 5 && !markers.iter().any(|e| e.eq_ignore_ascii_case(&clean)) {
            markers.push(clean);
        }
    };
    const SCRIPT_EXTS: &[&str] = &[
        ".sh", ".py", ".ps1", ".bat", ".cmd", ".exe", ".js", ".ts", ".rb", ".pl",
    ];
    for raw in
        command.split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')'))
    {
        let tok = raw.trim_matches(|c| matches!(c, '\'' | '"' | '`'));
        if tok.len() < 5 || tok.starts_with('-') || tok.starts_with('$') {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if SCRIPT_EXTS.iter().any(|ext| lower.ends_with(ext)) {
            push_unique(&mut markers, tok.to_owned());
            if let Some(base) = tok.rsplit(['/', '\\']).next()
                && base.len() >= 5
                && !matches!(
                    base.to_ascii_lowercase().as_str(),
                    "bash.exe"
                        | "wsl.exe"
                        | "cmd.exe"
                        | "powershell.exe"
                        | "pwsh.exe"
                        | "python.exe"
                        | "python3.exe"
                )
            {
                push_unique(&mut markers, base.to_owned());
            }
            continue;
        }
        if (lower.starts_with("build/") || lower.contains("/build/"))
            && tok.len() >= 8
            && !lower.ends_with(".log")
        {
            push_unique(&mut markers, tok.to_owned());
            continue;
        }
        if lower.starts_with("qemu-system-") {
            push_unique(&mut markers, tok.to_owned());
        }
    }
    if markers.is_empty()
        && let Some(sig) = crate::advisor_policy::analyze_shell(command).signature
    {
        let clean = sig.trim().to_owned();
        if clean.len() >= 5
            && !matches!(
                clean.to_ascii_lowercase().as_str(),
                "bash" | "sh" | "python" | "python3" | "powershell" | "cmd" | "wsl"
            )
        {
            push_unique(&mut markers, clean);
        }
    }
    markers.truncate(8);
    markers
}

/// Checks live OS processes (and WSL Linux processes when the command uses WSL)
/// using bounded read-only inspection to determine whether a conflicting
/// process matching `command` is still running.
pub fn check_conflicting_processes(command: &str) -> ProcessConflictCheck {
    let markers = extract_conflict_markers(command);
    if markers.is_empty() {
        return ProcessConflictCheck::NoConflict;
    }
    let self_pid = std::process::id();
    let lower_markers: Vec<String> = markers.iter().map(|m| m.to_ascii_lowercase()).collect();

    #[cfg(windows)]
    {
        let mut ps_cmd = Command::new("powershell");
        ps_cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId)`t$($_.Name)`t$($_.CommandLine)\" }",
        ]);
        let win_out = match run_command_with_timeout(&mut ps_cmd, CONFLICT_PROBE_TIMEOUT) {
            Ok(s) => s,
            Err(err) => {
                return ProcessConflictCheck::CheckUnavailable {
                    reason: format!("Windows process probe failed: {err}"),
                };
            }
        };
        let mut matched = Vec::new();
        let mut wsl_active = false;
        for line in win_out.lines() {
            let mut parts = line.splitn(3, '\t');
            let pid_str = parts.next().unwrap_or("").trim();
            let name = parts.next().unwrap_or("").trim();
            let cmdline = parts.next().unwrap_or("").trim();
            if pid_str.parse::<u32>().ok() == Some(self_pid) {
                continue;
            }
            let name_low = name.to_ascii_lowercase();
            let cmd_low = cmdline.to_ascii_lowercase();
            if name_low == "wsl.exe" || name_low == "wslhost.exe" || name_low.starts_with("vmmem") {
                wsl_active = true;
            }
            if cmd_low.is_empty()
                || cmd_low.contains("win32_process")
                || name_low == "goshcoder.exe"
                || (cmd_low.contains("goshcoder") && cmd_low.contains("auto jobs"))
            {
                continue;
            }
            if lower_markers.iter().any(|m| cmd_low.contains(m)) {
                matched.push(format!("win-pid={pid_str} ({name})"));
                if matched.len() >= 4 {
                    break;
                }
            }
        }
        if !matched.is_empty() {
            return ProcessConflictCheck::ConflictingProcessRunning { matched };
        }
        let uses_wsl = {
            let low = command.to_ascii_lowercase();
            low.contains("wsl ") || low.contains("wsl.exe") || low.contains("/mnt/")
        };
        if uses_wsl && wsl_active {
            let mut wsl_cmd = Command::new("wsl");
            wsl_cmd.args(["-e", "ps", "-eo", "pid=,args="]);
            match run_command_with_timeout(&mut wsl_cmd, CONFLICT_PROBE_TIMEOUT) {
                Ok(wsl_out) => {
                    for line in wsl_out.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let cmd_low = trimmed.to_ascii_lowercase();
                        if cmd_low.contains("ps -eo pid=,args=") {
                            continue;
                        }
                        if lower_markers.iter().any(|m| cmd_low.contains(m)) {
                            let pid_tok = trimmed.split_whitespace().next().unwrap_or("?");
                            matched.push(format!("wsl-pid={pid_tok}"));
                            if matched.len() >= 4 {
                                break;
                            }
                        }
                    }
                    if !matched.is_empty() {
                        return ProcessConflictCheck::ConflictingProcessRunning { matched };
                    }
                }
                Err(err) => {
                    return ProcessConflictCheck::CheckUnavailable {
                        reason: format!("WSL process probe failed: {err}"),
                    };
                }
            }
        }
        ProcessConflictCheck::NoConflict
    }

    #[cfg(unix)]
    {
        let mut ps_cmd = Command::new("ps");
        ps_cmd.args(["-eo", "pid=,args="]);
        let out = match run_command_with_timeout(&mut ps_cmd, CONFLICT_PROBE_TIMEOUT) {
            Ok(s) => s,
            Err(err) => {
                return ProcessConflictCheck::CheckUnavailable {
                    reason: format!("Unix process probe failed: {err}"),
                };
            }
        };
        let mut matched = Vec::new();
        for line in out.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let pid_tok = trimmed.split_whitespace().next().unwrap_or("");
            if pid_tok.parse::<u32>().ok() == Some(self_pid) {
                continue;
            }
            let cmd_low = trimmed.to_ascii_lowercase();
            if cmd_low.contains("ps -eo pid=,args=")
                || (cmd_low.contains("goshcoder") && cmd_low.contains("auto jobs"))
            {
                continue;
            }
            if lower_markers.iter().any(|m| cmd_low.contains(m)) {
                matched.push(format!("pid={pid_tok}"));
                if matched.len() >= 4 {
                    break;
                }
            }
        }
        if !matched.is_empty() {
            ProcessConflictCheck::ConflictingProcessRunning { matched }
        } else {
            ProcessConflictCheck::NoConflict
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (self_pid, lower_markers);
        ProcessConflictCheck::CheckUnavailable {
            reason: "unsupported platform for process inspection".to_owned(),
        }
    }
}

fn run_command_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<String, String> {
    crate::process::detach_console(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("spawn error: {e}"))?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stdout {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stderr {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out_bytes = out_handle.join().unwrap_or_default();
                let err_bytes = err_handle.join().unwrap_or_default();
                if status.success() {
                    return Ok(String::from_utf8_lossy(&out_bytes).into_owned());
                }
                let err_s = String::from_utf8_lossy(&err_bytes).trim().to_owned();
                return Err(format!(
                    "exit {:?}{}",
                    status.code(),
                    if err_s.is_empty() {
                        String::new()
                    } else {
                        format!(": {err_s}")
                    }
                ));
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(format!("wait error: {e}"));
            }
        }
    }
}

/// Returns true only when `command` is a single, direct, non-mutating,
/// idempotent verification invocation that GoshCoder can safely spawn as a
/// monitored child process without shell interpolation or output-dir conflicts.
pub fn is_safe_for_automatic_monitored_rerun(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains(['\n', '\r', ';', '|', '&', '>', '<', '`', '$']) {
        return false;
    }
    let shell = crate::advisor_policy::analyze_shell(trimmed);
    if shell.mutating
        || shell.opaque
        || shell.detached
        || shell.risk.is_some()
        || !shell.exit_reliable
        || shell.signature.is_none()
    {
        return false;
    }
    let Some(argv) = split_simple_argv(trimmed) else {
        return false;
    };
    let Some((prog, args)) = argv.split_first() else {
        return false;
    };
    let prog_low = Path::new(prog)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(prog)
        .to_ascii_lowercase();
    let (eff_prog, eff_args): (String, &[String]) = if prog_low == "wsl" {
        let mut idx = 0usize;
        while idx < args.len() {
            let opt = args[idx].to_ascii_lowercase();
            if matches!(
                opt.as_str(),
                "-d" | "--distribution" | "-u" | "--user" | "--cd" | "--shell-type"
            ) {
                idx += 2;
            } else if opt.starts_with('-') {
                idx += 1;
            } else {
                break;
            }
        }
        let Some((inner_prog, inner_args)) = args.get(idx..).and_then(|s| s.split_first()) else {
            return false;
        };
        let inner_low = Path::new(inner_prog)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(inner_prog)
            .to_ascii_lowercase();
        (inner_low, inner_args)
    } else {
        (prog_low, args)
    };
    match eff_prog.as_str() {
        "cargo" => eff_args
            .first()
            .is_some_and(|s| matches!(s.as_str(), "test" | "check" | "clippy" | "bench" | "doc")),
        "pytest" | "ctest" => true,
        "python" | "python3" => {
            eff_args.len() >= 2
                && eff_args[0] == "-m"
                && matches!(eff_args[1].as_str(), "unittest" | "pytest")
        }
        "npm" | "pnpm" | "yarn" | "bun" => eff_args
            .first()
            .is_some_and(|s| matches!(s.as_str(), "test" | "check")),
        "go" => eff_args
            .first()
            .is_some_and(|s| matches!(s.as_str(), "test" | "vet")),
        "dotnet" => eff_args.first().is_some_and(|s| s.as_str() == "test"),
        _ => false,
    }
}

fn split_simple_argv(command: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if in_double => {
                // Only escape `\"` and `\\` so Windows double-quoted paths such
                // as `"C:\venv\Scripts\pytest.exe"` preserve backslashes.
                if matches!(chars.peek().copied(), Some('"' | '\\'))
                    && let Some(next) = chars.next()
                {
                    cur.push(next);
                } else {
                    cur.push('\\');
                }
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            other => cur.push(other),
        }
    }
    if in_single || in_double {
        return None;
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    (!args.is_empty()).then_some(args)
}

fn read_log_tail(path: &str) -> Option<String> {
    // One stray byte must not hide what the log says.
    let content = read_file_tail_bounded(Path::new(path), 6_000)?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(clip_tail(trimmed, 1_500))
}

fn clip_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

fn trim_jobs_locked(jobs: &mut BTreeMap<String, BackgroundJobRecord>) {
    while jobs.len() > MAX_BACKGROUND_JOB_RECORDS {
        let victim = jobs
            .values()
            .filter(|j| j.status.is_terminal())
            .min_by_key(|j| j.started_at_ms)
            .map(|j| j.id.clone())
            .or_else(|| {
                jobs.values()
                    .min_by_key(|j| j.started_at_ms)
                    .map(|j| j.id.clone())
            });
        match victim {
            Some(id) => {
                jobs.remove(&id);
            }
            None => break,
        }
    }
}

/// Safe non-destructive liveness check for a PID (never sends a terminating signal).
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(p) = i32::try_from(pid) else {
            return false;
        };
        if p <= 0 {
            return false;
        }
        // SAFETY: kill(pid, 0) performs only existence/permission check.
        let rc = unsafe { kill(p, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM means the process exists even if owned differently.
        std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        // SAFETY: Standard Win32 read-only process query on `pid`.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE;
            CloseHandle(handle);
            ok
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn is_process_group_alive(pgid: u32) -> bool {
    if pgid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(g) = i32::try_from(pgid) else {
            return false;
        };
        if g <= 0 {
            return false;
        }
        // SAFETY: kill(-pgid, 0) checks process group existence without signalling.
        let rc = unsafe { kill(-g, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(not(unix))]
    {
        is_process_alive(pgid)
    }
}

fn terminate_owned_process(pid: u32, pgid: Option<u32>) {
    #[cfg(unix)]
    {
        const SIGTERM: i32 = 15;
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        if let Some(g) = pgid
            && let Ok(gi) = i32::try_from(g)
            && gi > 1
        {
            // SAFETY: Only invoked for process groups explicitly recorded in `owned_pids`.
            unsafe {
                let _ = kill(-gi, SIGTERM);
            }
            return;
        }
        if let Ok(pi) = i32::try_from(pid)
            && pi > 1
        {
            // SAFETY: Only invoked for PIDs explicitly recorded in `owned_pids`.
            unsafe {
                let _ = kill(pi, SIGTERM);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = pgid;
        use std::ffi::c_void;
        const PROCESS_TERMINATE: u32 = 0x0001;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn TerminateProcess(handle: *mut c_void, exit_code: u32) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        // SAFETY: Only invoked for PIDs explicitly recorded in `owned_pids`.
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !handle.is_null() {
                let _ = TerminateProcess(handle, 1);
                CloseHandle(handle);
            }
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_deduplicates_active_jobs_and_emits_completion_event() {
        let mgr = BackgroundJobManager::new();
        let j1 = mgr.register(
            "qemu-system-x86_64 -usb 4kn",
            None,
            "sess-1",
            "hardening",
            "claude-code/opus-5.5",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            None,
        );
        let j2 = mgr.register(
            "qemu-system-x86_64 -usb 4kn",
            None,
            "sess-1",
            "hardening",
            "claude-code/opus-5.5",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            None,
        );
        assert_eq!(j1.id, j2.id);
        assert_eq!(j1.label, "QEMU — USB integration");
        assert_eq!(j1.timeout_seconds, DEFAULT_BACKGROUND_JOB_TIMEOUT_SECS);
        assert_eq!(mgr.active_jobs().len(), 1);

        let done = mgr
            .complete(
                &j1.id,
                BackgroundJobStatus::Completed,
                Some(0),
                BackgroundVerificationStatus::Passed,
                "All 12 USB 4Kn tests passed",
            )
            .expect("completed");
        assert_eq!(done.status, BackgroundJobStatus::Completed);
        assert_eq!(done.exit_code, Some(0));
        let events = mgr.drain_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].job_id, j1.id);
        assert_eq!(mgr.active_jobs().len(), 0);
        assert_eq!(mgr.unnotified_finished_jobs().len(), 1);
        mgr.mark_notified(std::slice::from_ref(&j1.id));
        assert_eq!(mgr.unnotified_finished_jobs().len(), 0);
    }

    #[test]
    fn unmonitored_external_job_is_explicitly_labeled_and_preserved_across_restore() {
        let mgr = BackgroundJobManager::new();
        let rec = mgr.register(
            "Start-Process qemu",
            Some("QEMU — USB 4Kn integration".to_owned()),
            "sess-2",
            "hardening",
            "claude-code/opus-5.5",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            Some(
                "Claude Code stream-json does not expose child PID or out-of-turn exit events"
                    .to_owned(),
            ),
        );
        assert_eq!(rec.status, BackgroundJobStatus::UnmonitoredExternal);
        assert!(rec.monitoring_limitation.is_some());

        let restored = BackgroundJobManager::new();
        restored.restore_records(&mgr.list());
        assert_eq!(restored.unmonitored_external_jobs().len(), 1);
        assert_eq!(
            restored.unmonitored_external_jobs()[0].label,
            "QEMU — USB 4Kn integration"
        );
    }

    #[test]
    fn watch_pid_detects_real_process_exit_without_assuming_pass() {
        #[cfg(unix)]
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 0.15"])
            .spawn()
            .expect("spawn short sleeper");
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 2 127.0.0.1 >nul"])
            .spawn()
            .expect("spawn short sleeper");
        let pid = child.id();
        let mgr = BackgroundJobManager::new();
        let rec = mgr.register(
            "short sleeper",
            Some("Short sleeper".to_owned()),
            "sess-3",
            "hardening",
            "omni/opus-high",
            "omni",
            Some(pid),
            None,
            true,
            None,
            Some(30),
            None,
        );
        mgr.watch_pid(rec.id.clone(), pid, None, 30);
        let _ = child.wait();
        let ev = mgr
            .wait_next_event(Duration::from_secs(5))
            .expect("completion event");
        assert_eq!(ev.job_id, rec.id);
        let final_rec = mgr.get(&rec.id).expect("record");
        assert_eq!(final_rec.status, BackgroundJobStatus::Completed);
        assert_eq!(
            final_rec.verification_status,
            BackgroundVerificationStatus::Unconfirmed
        );
    }

    #[test]
    fn v242_parse_claude_background_launch_and_output_markers() {
        let msg = r#"Command running in background with ID: bk6vajw7t. Output is being written to: C:\Users\Gosh\AppData\Local\Temp\claude\C--Users-Gosh-goshdos\01a29218\tasks\bk6vajw7t.output. You will be notified when it completes."#;
        let (tid, path) = parse_claude_background_launch(msg);
        assert_eq!(tid.as_deref(), Some("bk6vajw7t"));
        assert_eq!(
            path.as_deref(),
            Some(
                r#"C:\Users\Gosh\AppData\Local\Temp\claude\C--Users-Gosh-goshdos\01a29218\tasks\bk6vajw7t.output"#
            )
        );

        let dir = std::env::temp_dir().join(format!("goshcoder-bg-v242-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();

        let p_ok = dir.join("ok.output");
        fs::write(&p_ok, "F02_VERIFY_DONE fail=0\n[exited with code 0]\n").unwrap();
        assert!(matches!(
            inspect_external_task_output(&p_ok, Duration::from_secs(60)),
            ExternalOutputEvidence::Exited {
                exit_code: 0,
                has_failure_markers: false,
                ..
            }
        ));

        let p_fail = dir.join("fail.output");
        fs::write(
            &p_fail,
            "test result: FAILED. 2 failed\n[exited with code 1]\n",
        )
        .unwrap();
        assert!(matches!(
            inspect_external_task_output(&p_fail, Duration::from_secs(60)),
            ExternalOutputEvidence::Exited {
                exit_code: 1,
                has_failure_markers: true,
                ..
            }
        ));

        let p_kill = dir.join("kill.output");
        fs::write(&p_kill, "polling...\n[killed]\n").unwrap();
        assert!(matches!(
            inspect_external_task_output(&p_kill, Duration::from_secs(60)),
            ExternalOutputEvidence::Cancelled { .. }
        ));

        let p_active = dir.join("active.output");
        fs::write(&p_active, "still running...\n").unwrap();
        assert!(matches!(
            inspect_external_task_output(&p_active, Duration::from_secs(300)),
            ExternalOutputEvidence::ActiveWithoutTerminal {
                recently_modified: true
            }
        ));
        assert!(matches!(
            inspect_external_task_output(&dir.join("missing.output"), Duration::from_secs(60)),
            ExternalOutputEvidence::Missing
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v242_reconcile_external_jobs_distinguishes_all_outcomes_honestly() {
        let dir = std::env::temp_dir().join(format!("goshcoder-bg-rec-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();

        let out_18 = dir.join("bk6vajw7t.output");
        fs::write(&out_18, "F02_VERIFY_DONE fail=0\n[exited with code 0]\n").unwrap();
        let out_21 = dir.join("bdirect01.output");
        fs::write(
            &out_21,
            "test result: ok. 12 passed; 0 failed\n[exited with code 0]\n",
        )
        .unwrap();
        let out_22 = dir.join("bfail0001.output");
        fs::write(&out_22, "error: test failed\n[exited with code 1]\n").unwrap();

        let cmd_18 = "wsl -e bash -c 'cd /mnt/c/goshdos && bash scripts/f02-verify.sh build/f02-run1' 2>&1 | tr -d '\\0' | tail -60";
        let cmd_19 = "wsl -e bash -c 'cd /mnt/c/goshdos && bash scripts/f02-regress.sh build/f02-regress1' 2>&1 | tr -d '\\0'";
        let cmd_20 = r#"until [ -f xms.log ] && [ $(find xms.log -mmin -1 | wc -l) = 0 ]; do sleep 20; done"#;
        let cmd_21 = "cargo test --locked";
        let cmd_22 = "pytest tests/test_e1000.py";
        let cmd_23 = "pytest tests/test_live_conflict.py";

        let tx_path = dir.join("session.jsonl");
        let tx_lines = [
            serde_json::json!({"message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "c18", "name": "claude_bash", "arguments": {"command": cmd_18, "run_in_background": true}}
            ]}}),
            serde_json::json!({"message": {"role": "toolResult", "toolCallId": "c18", "isError": false, "content": [
                {"type": "text", "text": format!("Command running in background with ID: bk6vajw7t. Output is being written to: {}. You will be notified.", out_18.display())}
            ]}}),
            serde_json::json!({"message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "c19", "name": "claude_bash", "arguments": {"command": cmd_19, "run_in_background": true}}
            ]}}),
            serde_json::json!({"message": {"role": "toolResult", "toolCallId": "c19", "isError": false, "content": [
                {"type": "text", "text": format!("Command running in background with ID: bsmf1u253. Output is being written to: {}. You will be notified.", dir.join("missing19.output").display())}
            ]}}),
            serde_json::json!({"message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "c20", "name": "claude_bash", "arguments": {"command": cmd_20, "run_in_background": true}}
            ]}}),
            serde_json::json!({"message": {"role": "toolResult", "toolCallId": "c20", "isError": false, "content": [
                {"type": "text", "text": "Command running in background with ID: banlggms7. Output is being written to: /tmp/nonexistent.output. You will be notified."}
            ]}}),
            serde_json::json!({"message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "cstop", "name": "claude_TaskStop", "arguments": {"task_id": "banlggms7"}}
            ]}}),
            serde_json::json!({"message": {"role": "toolResult", "toolCallId": "cstop", "isError": false, "content": [
                {"type": "text", "text": "{\"message\":\"Successfully stopped task: banlggms7\"}"}
            ]}}),
            serde_json::json!({"message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "cedit", "name": "claude_edit", "arguments": {"file_path": "scripts/f02-verify.sh"}}
            ]}}),
            // Launched AFTER edit: clean unpiped pass, explicit fail, and active conflict.
            serde_json::json!({"message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "c21", "name": "claude_bash", "arguments": {"command": cmd_21, "run_in_background": true}}
            ]}}),
            serde_json::json!({"message": {"role": "toolResult", "toolCallId": "c21", "isError": false, "content": [
                {"type": "text", "text": format!("Command running in background with ID: bdirect01. Output is being written to: {}. You will be notified.", out_21.display())}
            ]}}),
            serde_json::json!({"message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "c22", "name": "claude_bash", "arguments": {"command": cmd_22, "run_in_background": true}}
            ]}}),
            serde_json::json!({"message": {"role": "toolResult", "toolCallId": "c22", "isError": false, "content": [
                {"type": "text", "text": format!("Command running in background with ID: bfail0001. Output is being written to: {}. You will be notified.", out_22.display())}
            ]}}),
            serde_json::json!({"message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "c23", "name": "claude_bash", "arguments": {"command": cmd_23, "run_in_background": true}}
            ]}}),
        ];
        fs::write(
            &tx_path,
            tx_lines
                .iter()
                .map(|v| serde_json::to_string(v).unwrap())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let lim = Some("provider does not expose PID".to_owned());
        let mgr = BackgroundJobManager::new();
        let j18 = mgr.register(
            cmd_18,
            None,
            "s1",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            lim.clone(),
        );
        let j19 = mgr.register(
            cmd_19,
            None,
            "s1",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            lim.clone(),
        );
        let j20 = mgr.register(
            cmd_20,
            None,
            "s1",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            lim.clone(),
        );
        let j21 = mgr.register(
            cmd_21,
            None,
            "s1",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            lim.clone(),
        );
        let j22 = mgr.register(
            cmd_22,
            None,
            "s1",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            lim.clone(),
        );
        let j23 = mgr.register(
            cmd_23,
            None,
            "s1",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            lim,
        );

        let results = mgr.reconcile_external_jobs_with_checker(Some(&tx_path), None, |cmd| {
            if cmd.contains("test_live_conflict") {
                ProcessConflictCheck::ConflictingProcessRunning {
                    matched: vec!["pid=4242".to_owned()],
                }
            } else {
                ProcessConflictCheck::NoConflict
            }
        });
        assert_eq!(results.len(), 6);

        // j18: piped + code mutated after launch -> Completed + Unconfirmed (NEVER Passed!).
        let r18 = mgr.get(&j18.id).unwrap();
        assert_eq!(r18.status, BackgroundJobStatus::Completed);
        assert_eq!(
            r18.verification_status,
            BackgroundVerificationStatus::Unconfirmed
        );
        assert_eq!(r18.external_task_id.as_deref(), Some("bk6vajw7t"));

        // j19: missing output + no conflicting process -> Unverifiable + Unconfirmed.
        let r19 = mgr.get(&j19.id).unwrap();
        assert_eq!(r19.status, BackgroundJobStatus::Unverifiable);
        assert_eq!(
            r19.verification_status,
            BackgroundVerificationStatus::Unconfirmed
        );

        // j20: stopped via TaskStop -> Cancelled + Cancelled.
        let r20 = mgr.get(&j20.id).unwrap();
        assert_eq!(r20.status, BackgroundJobStatus::Cancelled);
        assert_eq!(
            r20.verification_status,
            BackgroundVerificationStatus::Cancelled
        );
        assert!(!r20.is_verification_job());

        // j21: unpiped direct verification, no post-start mutation, exit 0 -> Completed + Passed.
        let r21 = mgr.get(&j21.id).unwrap();
        assert_eq!(r21.status, BackgroundJobStatus::Completed);
        assert_eq!(
            r21.verification_status,
            BackgroundVerificationStatus::Passed
        );
        assert_eq!(r21.exit_code, Some(0));

        // j22: exit 1 -> Failed + Failed.
        let r22 = mgr.get(&j22.id).unwrap();
        assert_eq!(r22.status, BackgroundJobStatus::Failed);
        assert_eq!(
            r22.verification_status,
            BackgroundVerificationStatus::Failed
        );
        assert_eq!(r22.exit_code, Some(1));

        // j23: conflicting process running -> stays UnmonitoredExternal!
        let r23 = mgr.get(&j23.id).unwrap();
        assert_eq!(r23.status, BackgroundJobStatus::UnmonitoredExternal);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v242_operator_recovery_forbids_pass_and_enforces_conflict_checks() {
        let mgr = BackgroundJobManager::new();
        let j = mgr.register(
            "pytest tests/test_net.py",
            None,
            "s1",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            None,
            Some("provider does not expose PID".to_owned()),
        );
        // Never allow fabricating Completed/Passed via operator recovery!
        assert!(
            mgr.recover_job_with_checker(
                &j.id,
                BackgroundJobStatus::Completed,
                "looks done",
                true,
                |_| ProcessConflictCheck::NoConflict
            )
            .is_err()
        );
        // Without --force, refuse when a conflicting process is still alive.
        assert!(
            mgr.recover_job_with_checker(
                &j.id,
                BackgroundJobStatus::Unverifiable,
                "manual check",
                false,
                |_| ProcessConflictCheck::ConflictingProcessRunning {
                    matched: vec!["pid=99".to_owned()]
                }
            )
            .is_err()
        );
        // With NoConflict, recover honestly as Unverifiable (verification_status = Unconfirmed).
        let recovered = mgr
            .recover_job_with_checker(
                &j.id,
                BackgroundJobStatus::Unverifiable,
                "confirmed no processes running",
                false,
                |_| ProcessConflictCheck::NoConflict,
            )
            .expect("recover as unverifiable");
        assert_eq!(recovered.status, BackgroundJobStatus::Unverifiable);
        assert_eq!(
            recovered.verification_status,
            BackgroundVerificationStatus::Unconfirmed
        );
        assert!(
            recovered
                .evidence_source
                .as_deref()
                .is_some_and(|s| s.contains("operator-recovery:unverifiable"))
        );
    }

    #[test]
    fn v242_safe_monitored_rerun_filter_and_real_child_exit_capture() {
        assert!(is_safe_for_automatic_monitored_rerun("cargo test --locked"));
        assert!(is_safe_for_automatic_monitored_rerun("pytest tests/unit"));
        assert!(is_safe_for_automatic_monitored_rerun(
            "python3 -m unittest tests/test_x.py"
        ));
        assert!(is_safe_for_automatic_monitored_rerun(
            "wsl -e python3 -m unittest tests/test_x.py"
        ));
        // Unsafe shell scripts, pipes, mutations, and bash -c must NEVER auto-rerun blindly!
        assert!(!is_safe_for_automatic_monitored_rerun(
            "wsl -e bash -c 'bash scripts/f02-verify.sh build/f02-run1'"
        ));
        assert!(!is_safe_for_automatic_monitored_rerun(
            "cargo test | tail -20"
        ));
        assert!(!is_safe_for_automatic_monitored_rerun("rm -rf build/"));

        let dir = std::env::temp_dir().join(format!("goshcoder-mon-v242-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        let py_ok = dir.join("test_ok.py");
        fs::write(
            &py_ok,
            "import unittest\nclass T(unittest.TestCase):\n    def test_pass(self): self.assertEqual(1, 1)\n",
        )
        .unwrap();
        let py_fail = dir.join("test_fail.py");
        fs::write(
            &py_fail,
            "import unittest\nclass T(unittest.TestCase):\n    def test_fail(self): self.assertEqual(1, 2)\n",
        )
        .unwrap();
        let py = if std::process::Command::new("python3")
            .arg("--version")
            .status()
            .is_ok_and(|s| s.success())
        {
            "python3"
        } else {
            "python"
        };

        let mgr = BackgroundJobManager::new();
        let ok_job = mgr
            .spawn_monitored_verification(
                &dir,
                &dir,
                &format!("{py} -m unittest test_ok.py"),
                Some("Unit pass".to_owned()),
                "s1",
                "hardening",
                "claude-code/opus",
                30,
            )
            .expect("spawn ok verification");
        let ev1 = mgr
            .wait_next_event(Duration::from_secs(15))
            .expect("ok completion event");
        assert_eq!(ev1.job_id, ok_job.id);
        let done_ok = mgr.get(&ok_job.id).unwrap();
        assert_eq!(done_ok.status, BackgroundJobStatus::Completed);
        assert_eq!(
            done_ok.verification_status,
            BackgroundVerificationStatus::Passed
        );
        assert_eq!(done_ok.exit_code, Some(0));

        let fail_job = mgr
            .spawn_monitored_verification(
                &dir,
                &dir,
                &format!("{py} -m unittest test_fail.py"),
                Some("Unit fail".to_owned()),
                "s1",
                "hardening",
                "claude-code/opus",
                30,
            )
            .expect("spawn fail verification");
        let ev2 = mgr
            .wait_next_event(Duration::from_secs(15))
            .expect("fail completion event");
        assert_eq!(ev2.job_id, fail_job.id);
        let done_fail = mgr.get(&fail_job.id).unwrap();
        assert_eq!(done_fail.status, BackgroundJobStatus::Failed);
        assert_eq!(
            done_fail.verification_status,
            BackgroundVerificationStatus::Failed
        );
        assert_ne!(done_fail.exit_code, Some(0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v242_watch_live_external_job_waits_and_reconciles_upon_exit_marker() {
        let dir = std::env::temp_dir().join(format!("goshcoder-ext-watch-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        let out_file = dir.join("live_task.output");
        fs::write(&out_file, "running verification...\n").unwrap();

        let mgr = BackgroundJobManager::new();
        let job = mgr.register(
            "wsl -e bash -c 'cd /mnt/c/goshdos && bash scripts/v242-watch-verify.sh build/run2'",
            Some("Live external WSL verify".to_owned()),
            "sess-watch",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            Some(out_file.to_string_lossy().into_owned()),
            Some(60),
            Some("provider does not expose PID".to_owned()),
        );
        assert!(mgr.waitable_running_jobs().is_empty());

        let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let running_chk = std::sync::Arc::clone(&running);
        mgr.watch_live_external_job_with_checker(
            job.id.clone(),
            Duration::from_millis(25),
            move |_| {
                if running_chk.load(std::sync::atomic::Ordering::Acquire) {
                    ProcessConflictCheck::ConflictingProcessRunning {
                        matched: vec!["wsl-pid=777".to_owned()],
                    }
                } else {
                    ProcessConflictCheck::NoConflict
                }
            },
        );
        assert_eq!(mgr.waitable_running_jobs().len(), 1);

        // Simulate the background WSL command finishing cleanly and writing exit 0 marker.
        thread::sleep(Duration::from_millis(60));
        fs::write(&out_file, "F02_VERIFY_DONE fail=0\n[exited with code 0]\n").unwrap();
        running.store(false, std::sync::atomic::Ordering::Release);

        let ev = mgr
            .wait_next_event(Duration::from_secs(5))
            .expect("external watcher must emit completion event");
        assert_eq!(ev.job_id, job.id);
        let done = mgr.get(&job.id).unwrap();
        assert_eq!(done.status, BackgroundJobStatus::Completed);
        assert_eq!(
            done.verification_status,
            BackgroundVerificationStatus::Passed
        );
        assert_eq!(done.exit_code, Some(0));
        assert!(mgr.waitable_running_jobs().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v242_transcript_binding_prefers_exact_call_id_and_latest_legacy_launch_and_watcher_respects_mutation()
     {
        let dir = std::env::temp_dir().join(format!("goshcoder-bg-bind-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        let old_out = dir.join("old.output");
        let new_out = dir.join("new.output");
        fs::write(&old_out, "OLD PASS\n[exited with code 0]\n").unwrap();
        fs::write(&new_out, "running fresh...\n").unwrap();

        let cmd = "cargo test";
        let tx = dir.join("session.jsonl");
        let lines = [
            // Historical earlier launch of the SAME command, stopped via TaskStop!
            serde_json::json!({
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "toolCall",
                        "id": "call_old",
                        "name": "bash",
                        "arguments": {"command": cmd, "run_in_background": true}
                    }]
                }
            }),
            serde_json::json!({
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call_old",
                    "isError": false,
                    "content": [{"type": "text", "text": format!("Command running in background with ID: task_old. Output is being written to: {}", old_out.display())}]
                }
            }),
            serde_json::json!({
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "toolCall",
                        "id": "call_stop_old",
                        "name": "claude_TaskStop",
                        "arguments": {"task_id": "task_old"}
                    }]
                }
            }),
            serde_json::json!({
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call_stop_old",
                    "isError": false,
                    "content": [{"type": "text", "text": "Stopped task_old"}]
                }
            }),
            // Newer launch of the EXACT same command still running!
            serde_json::json!({
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "toolCall",
                        "id": "call_new",
                        "name": "bash",
                        "arguments": {"command": cmd, "run_in_background": true}
                    }]
                }
            }),
            serde_json::json!({
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call_new",
                    "isError": false,
                    "content": [{"type": "text", "text": format!("Command running in background with ID: task_new. Output is being written to: {}", new_out.display())}]
                }
            }),
        ];
        fs::write(
            &tx,
            lines
                .iter()
                .map(|v| serde_json::to_string(v).unwrap())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        // 1. Job WITH `tool_call_id = Some("call_new")` must bind strictly to `task_new`, NOT `task_old`.
        let mgr = BackgroundJobManager::new();
        let known_job = mgr.register(
            cmd,
            Some("New cargo test".to_owned()),
            "sess-bind",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            Some(60),
            Some("provider does not expose PID".to_owned()),
        );
        mgr.set_external_metadata(&known_job.id, Some("call_new".to_owned()), None, None);
        let ev_map =
            inspect_session_transcript_for_external_jobs(&tx, &[mgr.get(&known_job.id).unwrap()]);
        let ev = ev_map.get(&known_job.id).unwrap();
        assert_eq!(ev.external_task_id.as_deref(), Some("task_new"));
        assert!(
            !ev.stopped_by_task_stop,
            "historical TaskStop on call_old must NOT cancel call_new"
        );

        // 2. Legacy job WITH `tool_call_id = None` must bind to the LATEST unclaimed launch (`call_new`).
        let mgr_legacy = BackgroundJobManager::new();
        let legacy_job = mgr_legacy.register(
            cmd,
            Some("Legacy cargo test".to_owned()),
            "sess-bind",
            "hardening",
            "claude-code/opus",
            "claude-code",
            None,
            None,
            false,
            None,
            Some(60),
            None,
        );
        let ev_legacy_map =
            inspect_session_transcript_for_external_jobs(&tx, std::slice::from_ref(&legacy_job));
        let ev_legacy = ev_legacy_map.get(&legacy_job.id).unwrap();
        assert_eq!(ev_legacy.tool_call_id.as_deref(), Some("call_new"));
        assert_eq!(ev_legacy.external_task_id.as_deref(), Some("task_new"));
        assert!(!ev_legacy.stopped_by_task_stop);

        // 3. `watch_live_external_job_with_checker` must record `Unconfirmed` (never `Passed`)
        //    when source was mutated after job start.
        mgr.set_external_metadata(
            &known_job.id,
            Some("call_new".to_owned()),
            Some("task_new".to_owned()),
            Some(new_out.to_string_lossy().into_owned()),
        );
        mgr.mark_mutated_after_start(&known_job.id);
        fs::write(&new_out, "ok\n[exited with code 0]\n").unwrap();
        mgr.watch_live_external_job_with_checker(
            known_job.id.clone(),
            Duration::from_millis(20),
            |_| ProcessConflictCheck::NoConflict,
        );
        let done_ev = mgr.wait_next_event(Duration::from_secs(5)).expect("event");
        assert_eq!(done_ev.job_id, known_job.id);
        let done = mgr.get(&known_job.id).unwrap();
        assert_eq!(done.status, BackgroundJobStatus::Completed);
        assert_eq!(
            done.verification_status,
            BackgroundVerificationStatus::Unconfirmed,
            "mutated-after-start watched job must NEVER be marked Passed"
        );

        // 4. `split_simple_argv` preserves Windows backslashes in double-quoted paths.
        let argv = split_simple_argv(r#""C:\venv\Scripts\pytest.exe" -q"#).unwrap();
        assert_eq!(argv, vec![r"C:\venv\Scripts\pytest.exe", "-q"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
