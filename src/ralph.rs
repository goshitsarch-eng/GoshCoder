//! Durable Ralph loop state and prompt helpers.
//!
//! This module deliberately has no terminal or agent-runtime lifecycle
//! integration. A caller can parse a CLI or slash command with
//! [`parse_command`], execute it against [`Store`], register [`Store::tools`]
//! with an agent, and use [`prepare_next_turn`] plus the prompt helpers to wire
//! the resulting state into its own runtime.
//!
//! Loop files are workspace-local so they stay compatible with the existing
//! Go client and the upstream pi-ralph-wiggum extension:
//!
//! ```text
//! <workspace>/.ralph/<loop>.md
//! <workspace>/.ralph/<loop>.state.json
//! <workspace>/.ralph/archive/
//! ```
//!
//! All filesystem access still verifies that the `.ralph` directory and files
//! are regular entries beneath the canonical workspace root.
//!
//! Ownership follows pi-ralph-wiggum 0.2.5 (`index.ts`, `sessionId`,
//! `isOwnedByCurrentSession`, `activateLoop`): an active loop belongs to the
//! persisted session that started or last resumed it, so continuing that
//! session in a new process picks the loop up again, and a session switch
//! moves the store with it. Deliberate differences: a session without a file
//! uses a per-process id; the `goshcoder ralph` CLI has no session, so the
//! loops it starts or resumes are left unowned; and an unowned active loop
//! (from the CLI, or from a build that predates ownership) is claimed by the
//! first session that looks for one, which writes itself in as the owner.
//! Upstream leaves unowned loops alone until `/ralph resume`, which would
//! strand every loop the CLI starts.

use std::{
    collections::{BTreeMap, HashMap},
    error::Error as StdError,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    agent,
    llm::{self, AssistantMessage, ContentBlock},
};

/// Directory below each workspace that owns Ralph data.
pub const STORE_DIR: &str = ".ralph";
pub const ARCHIVE_DIR: &str = "archive";
pub const COMPLETE_MARKER: &str = "<promise>COMPLETE</promise>";
/// What a coding agent GoshCoder drives ends its reply with when it cannot
/// go on without the user. Such an agent has no `ralph_done` to withhold:
/// its turn ending is what starts the next iteration, so it needs a way to
/// say that the next one should not start.
pub const BLOCKED_MARKER: &str = "<promise>BLOCKED</promise>";
pub const DEFAULT_MAX_ITERATIONS: i64 = 50;
pub const MAX_RALPH_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const START_TOOL_NAME: &str = "ralph_start";
pub const DONE_TOOL_NAME: &str = "ralph_done";

/// The task document used when code starts a loop without task content.
pub const DEFAULT_TEMPLATE: &str = r#"# Task

Describe your task here.

## Goals
- Goal 1
- Goal 2

## Checklist
- [ ] Item 1
- [ ] Item 2

## Verification
- Commands run, working directories, relevant environment variables, outputs, and preserved artifacts

## Final Verification
- Exact monitor-rerunnable command: <command>
- Working directory: <path>
- Required preserved artifacts: <paths>
- Result: <output summary>

## Notes
(Update this as you work)
"#;

/// The completion bar carried in every iteration prompt.
pub const DEFAULT_COMPLETION_GATE: &str = r#"COMPLETION GATE

Do not output <promise>COMPLETE</promise> based only on checked checklist items.
Before completion:
1. Run a final verification command that an external monitor can rerun from the same worktree in a fresh shell.
2. Record the exact command, working directory, relevant environment variables, and output summary in the task file.
3. Preserve every artifact required by that command, including build directories, generated libraries, virtualenvs, caches, or copied dylibs.
4. If cleanup removes required artifacts, recreate them or update the final command before completing.
5. If the final command cannot be made externally rerunnable, mark the item blocked/deferred instead of complete."#;

/// The guard that prevents a queued prompt from reviving a completed loop.
pub const DEFAULT_STALE_PROMPT_GUARD: &str = r#"STALE PROMPT GUARD

Before doing any work from a Ralph prompt, reload the loop state file named in the prompt from the workspace directory.
If the state says "status": "completed", do not edit files, do not run task commands, and do not call ralph_done. Reply briefly that the stale prompt was ignored because the loop is already completed."#;

/// The reflection checkpoint inserted at configured iteration boundaries.
pub const DEFAULT_REFLECT_INSTRUCTIONS: &str = r#"REFLECTION CHECKPOINT

Pause and reflect on your progress:
1. What has been accomplished so far?
2. What's working well?
3. What's not working or blocking progress?
4. Should the approach be adjusted?
5. What are the next priorities?

Update the task file with your reflection, then continue working."#;

static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub type Result<T> = std::result::Result<T, RalphError>;

/// Errors surfaced by persistence, lifecycle operations, and command parsing.
#[derive(Debug)]
pub enum RalphError {
    Io(io::Error),
    Json(serde_json::Error),
    InvalidName(String),
    InvalidOptions(String),
    InvalidState(String),
    NotFound(String),
    AlreadyActive(String),
    PausedLoop { name: String, iteration: u64 },
    CompletedLoop(String),
    NoActiveLoop,
    ActiveLoop(String),
    InvalidCommand(String),
    FileTooLarge { path: PathBuf, max_bytes: usize },
    UnsafePath(PathBuf),
    IterationOverflow,
}

impl fmt::Display for RalphError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::Json(error) => error.fmt(formatter),
            Self::InvalidName(name) => {
                write!(formatter, "a loop name is required (got {name:?})")
            }
            Self::InvalidOptions(reason) => write!(formatter, "invalid loop options: {reason}"),
            Self::InvalidState(reason) => write!(formatter, "invalid Ralph loop state: {reason}"),
            Self::NotFound(name) => write!(formatter, "no loop named {name:?}"),
            Self::AlreadyActive(name) => write!(formatter, "loop {name:?} is already active"),
            Self::PausedLoop { name, iteration } => write!(
                formatter,
                "loop {name:?} is paused at iteration {iteration}; resume it, or delete or archive it first"
            ),
            Self::CompletedLoop(name) => write!(formatter, "loop {name:?} is already completed"),
            Self::NoActiveLoop => formatter.write_str("no active Ralph loop owned by this session"),
            Self::ActiveLoop(name) => write!(
                formatter,
                "loop {name:?} is active; stop or complete it first"
            ),
            Self::InvalidCommand(reason) => formatter.write_str(reason),
            Self::FileTooLarge { path, max_bytes } => write!(
                formatter,
                "Ralph file {} exceeds the {max_bytes}-byte limit",
                path.display()
            ),
            Self::UnsafePath(path) => write!(
                formatter,
                "refusing Ralph path {} because it is a symlink or escapes the workspace directory",
                path.display()
            ),
            Self::IterationOverflow => formatter.write_str("Ralph iteration counter overflowed"),
        }
    }
}

impl StdError for RalphError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for RalphError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for RalphError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// Persisted lifecycle status for a loop.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopStatus {
    Active,
    #[default]
    Paused,
    Completed,
}

impl LoopStatus {
    pub fn icon(self) -> &'static str {
        match self {
            Self::Active => "▶",
            Self::Paused => "⏸",
            Self::Completed => "✓",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
        }
    }
}

/// A persisted loop record. `task_file` is relative to the workspace root.
///
/// Field names intentionally retain the existing camel-case JSON layout so
/// state files remain easy to inspect and migration tools can recognize them.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct LoopState {
    pub name: String,
    #[serde(rename = "taskFile")]
    pub task_file: String,
    pub iteration: u64,
    #[serde(rename = "maxIterations")]
    pub max_iterations: i64,
    #[serde(rename = "itemsPerIteration")]
    pub items_per_iteration: i64,
    #[serde(rename = "reflectEvery")]
    pub reflect_every: i64,
    #[serde(rename = "reflectInstructions")]
    pub reflect_instructions: String,
    pub active: bool,
    pub status: LoopStatus,
    #[serde(rename = "startedAt")]
    pub started_at: String,
    #[serde(rename = "completedAt", skip_serializing_if = "String::is_empty")]
    pub completed_at: String,
    #[serde(rename = "lastReflectionAt")]
    pub last_reflection_at: u64,
    #[serde(rename = "ownerSessionId", skip_serializing_if = "String::is_empty")]
    pub owner_session_id: String,
    /// Iteration on which completion was claimed while an advisory/verification
    /// gate still held the loop open; persisted so a restart does not lose it.
    #[serde(rename = "claimedIteration", skip_serializing_if = "Option::is_none")]
    pub claimed_iteration: Option<u64>,
    /// R36-P0-10: Auto Mode transaction ID that created this loop, allowing rollback and crash
    /// recovery to delete ONLY a loop proven to belong to that specific interrupted creation.
    #[serde(rename = "createdByTxId", skip_serializing_if = "Option::is_none")]
    pub created_by_tx_id: Option<String>,
    /// R37-P0-08 + R37-P0-09 + R37-P1-10: Unique per-creation instance identity allowing rollback
    /// and recovery compensation to reject loops replaced concurrently under the same name.
    #[serde(rename = "loopInstanceId", skip_serializing_if = "Option::is_none")]
    pub loop_instance_id: Option<String>,
    /// R49A2-F06: True when this Ralph loop was created by Auto Mode so its automated iterations
    /// carry `internal_auto_continuation` provenance and suspend cleanly upon switching to Manual
    /// mode (leaving independently started manual `/ralph` loops unaffected).
    #[serde(
        rename = "autoOwned",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub auto_owned: bool,
}

#[derive(Deserialize)]
struct StoredLoopState {
    #[serde(default)]
    name: String,
    #[serde(rename = "taskFile", default)]
    task_file: String,
    #[serde(default)]
    iteration: u64,
    #[serde(rename = "maxIterations", default)]
    max_iterations: i64,
    #[serde(rename = "itemsPerIteration", default)]
    items_per_iteration: i64,
    #[serde(rename = "reflectEvery", default)]
    reflect_every: i64,
    #[serde(rename = "reflectInstructions", default)]
    reflect_instructions: String,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    status: Option<LoopStatus>,
    #[serde(rename = "startedAt", default)]
    started_at: String,
    #[serde(rename = "completedAt", default)]
    completed_at: String,
    #[serde(rename = "lastReflectionAt", default)]
    last_reflection_at: u64,
    #[serde(rename = "ownerSessionId", default)]
    owner_session_id: String,
    #[serde(rename = "claimedIteration", default)]
    claimed_iteration: Option<u64>,
    #[serde(rename = "createdByTxId", default)]
    created_by_tx_id: Option<String>,
    #[serde(rename = "loopInstanceId", default)]
    loop_instance_id: Option<String>,
    #[serde(rename = "autoOwned", default)]
    auto_owned: bool,
}

impl<'de> Deserialize<'de> for LoopState {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let stored = StoredLoopState::deserialize(deserializer)?;
        let status = stored.status.unwrap_or(if stored.active {
            LoopStatus::Active
        } else {
            LoopStatus::Paused
        });
        let auto_owned = stored.auto_owned || stored.created_by_tx_id.is_some();
        let mut state = Self {
            name: stored.name,
            task_file: stored.task_file,
            iteration: stored.iteration,
            max_iterations: stored.max_iterations,
            items_per_iteration: stored.items_per_iteration,
            reflect_every: stored.reflect_every,
            reflect_instructions: stored.reflect_instructions,
            active: stored.active,
            status,
            started_at: stored.started_at,
            completed_at: stored.completed_at,
            last_reflection_at: stored.last_reflection_at,
            owner_session_id: stored.owner_session_id,
            claimed_iteration: stored.claimed_iteration,
            created_by_tx_id: stored.created_by_tx_id,
            loop_instance_id: stored.loop_instance_id,
            auto_owned,
        };
        state.normalize();
        Ok(state)
    }
}

impl LoopState {
    /// R49A2-F06: Returns true when this loop was created and owned by Auto Mode.
    pub fn is_auto_owned(&self) -> bool {
        self.auto_owned || self.created_by_tx_id.is_some()
    }
    /// Mirrors the old `active` field from the authoritative lifecycle status.
    pub fn normalize(&mut self) {
        self.active = self.status == LoopStatus::Active;
        if self.reflect_instructions.is_empty() {
            self.reflect_instructions = DEFAULT_REFLECT_INSTRUCTIONS.to_owned();
        }
    }

    /// Renders a concise line suitable for a command result or status rail.
    pub fn summary(&self) -> String {
        let iteration = if self.max_iterations > 0 {
            format!("{}/{}", self.iteration, self.max_iterations)
        } else {
            self.iteration.to_string()
        };
        format!(
            "{}: {} {} (iteration {iteration})",
            self.name,
            self.status.icon(),
            self.status
        )
    }

    fn validate(&self) -> Result<()> {
        if self.name.is_empty() || self.name != sanitize_name(&self.name) {
            return Err(RalphError::InvalidState(format!(
                "name {:?} is not a normalized loop name",
                self.name
            )));
        }
        if self.iteration == 0 {
            return Err(RalphError::InvalidState(
                "iteration must be at least one".to_owned(),
            ));
        }
        if self.items_per_iteration < 0 {
            return Err(RalphError::InvalidState(
                "itemsPerIteration cannot be negative".to_owned(),
            ));
        }
        if self.reflect_every < 0 {
            return Err(RalphError::InvalidState(
                "reflectEvery cannot be negative".to_owned(),
            ));
        }
        Ok(())
    }
}

impl fmt::Display for LoopStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Active => formatter.write_str("active"),
            Self::Paused => formatter.write_str("paused"),
            Self::Completed => formatter.write_str("completed"),
        }
    }
}

/// Settings that control a new loop.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LoopOptions {
    /// Zero uses [`DEFAULT_MAX_ITERATIONS`]; a negative value is unbounded.
    pub max_iterations: i64,
    /// A prompt-only pacing hint. Zero means no item-count hint.
    pub items_per_iteration: i64,
    /// Insert a reflection checkpoint every N completed transitions. Zero disables it.
    pub reflect_every: i64,
}

impl LoopOptions {
    fn validate(self) -> Result<Self> {
        if self.items_per_iteration < 0 {
            return Err(RalphError::InvalidOptions(
                "items_per_iteration cannot be negative".to_owned(),
            ));
        }
        if self.reflect_every < 0 {
            return Err(RalphError::InvalidOptions(
                "reflect_every cannot be negative".to_owned(),
            ));
        }
        Ok(self)
    }
}

/// Compatibility aliases for callers porting directly from the Go package.
pub type Options = LoopOptions;
pub type State = LoopState;
pub type Status = LoopStatus;

/// Outcome of moving an active loop forward by one iteration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Advance {
    pub done: bool,
    pub reflection: bool,
}

/// A prompt result suitable for an agent follow-up queue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NextIteration {
    Prompt { prompt: String, reflection: bool },
    Completed,
}

/// Who a store acts for when it starts, resumes or claims a loop.
#[derive(Clone)]
enum Owner {
    /// A session id read on every use, so a session switch inside one
    /// process moves the store with it.
    Session(Arc<dyn Fn() -> String + Send + Sync>),
    /// No session at all: loops started or resumed here are left unowned,
    /// for the next chat session in the workspace to claim.
    Detached,
}

impl fmt::Debug for Owner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(id) => formatter.debug_tuple("Session").field(&id()).finish(),
            Self::Detached => formatter.write_str("Detached"),
        }
    }
}

/// One workspace-scoped loop store beneath `.ralph`.
#[derive(Clone, Debug)]
pub struct Store {
    workspace: PathBuf,
    owner: Owner,
    // Tool closures own a cloned Store. Sharing this cache keeps those
    // closures and direct lifecycle calls scoped to the same current loop.
    current: Arc<Mutex<Option<String>>>,
}

impl Store {
    /// Creates a store rooted at an explicit workspace, acting for a fixed
    /// session id. An empty id stands for a session without a file.
    pub fn new(workspace: impl AsRef<Path>, session_id: impl Into<String>) -> Self {
        let session_id = session_id.into();
        Self::with_owner(
            workspace,
            Owner::Session(Arc::new(move || session_id.clone())),
        )
    }

    /// Creates a store that follows a live session: the id is read on every
    /// call, so `/resume`, `/new` and `/fork` change which loop it owns.
    pub fn for_session(workspace: impl AsRef<Path>, session: agent::SessionId) -> Self {
        Self::with_owner(workspace, Owner::Session(Arc::new(move || session.get())))
    }

    /// Creates a store with no session, for the `goshcoder ralph` CLI. It owns
    /// nothing; loops it starts or resumes are claimed by a chat session.
    pub fn detached(workspace: impl AsRef<Path>) -> Self {
        Self::with_owner(workspace, Owner::Detached)
    }

    fn with_owner(workspace: impl AsRef<Path>, owner: Owner) -> Self {
        Self {
            workspace: canonical_or_absolute(workspace.as_ref()),
            owner,
            current: Arc::new(Mutex::new(None)),
        }
    }

    /// The owner id this store writes, or `None` for a detached store. A
    /// session without a file (`-no-session`) still needs an id that differs
    /// from every other process's, so it gets one for this process.
    pub fn session_id(&self) -> Option<String> {
        match &self.owner {
            Owner::Session(id) => {
                let id = id();
                Some(if id.trim().is_empty() {
                    format!("ephemeral-{}", process::id())
                } else {
                    id
                })
            }
            Owner::Detached => None,
        }
    }

    /// Creates a workspace-local `.ralph` store.
    pub fn for_workspace(workspace: impl AsRef<Path>, session_id: impl Into<String>) -> Self {
        Self::new(workspace, session_id)
    }

    /// Creates a default-config store for the process's current working directory.
    pub fn for_current_workspace(session_id: impl Into<String>) -> Result<Self> {
        let workspace = std::env::current_dir()?;
        Ok(Self::for_workspace(workspace, session_id))
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Returns the lexical (not necessarily created) workspace-local storage root.
    pub fn storage_dir(&self) -> PathBuf {
        self.workspace.join(STORE_DIR)
    }

    pub fn archive_dir(&self) -> PathBuf {
        self.storage_dir().join(ARCHIVE_DIR)
    }

    /// Returns the workspace-relative task path that will be stored for a loop.
    pub fn task_file(&self, name: &str, archived: bool) -> Result<String> {
        let name = checked_name(name)?;
        Ok(self.relative_task_file(&name, archived))
    }

    pub fn task_path(&self, name: &str, archived: bool) -> Result<PathBuf> {
        let name = checked_name(name)?;
        Ok(self.lookup_store_dir(archived)?.join(format!("{name}.md")))
    }

    pub fn state_path(&self, name: &str, archived: bool) -> Result<PathBuf> {
        let name = checked_name(name)?;
        Ok(self
            .lookup_store_dir(archived)?
            .join(format!("{name}.state.json")))
    }

    /// Reads a loop state. `Ok(None)` means the named loop does not exist.
    pub fn load(&self, name: &str, archived: bool) -> Result<Option<LoopState>> {
        let name = checked_name(name)?;
        let Some(directory) = self.existing_store_dir(archived)? else {
            return Ok(None);
        };
        let path = directory.join(format!("{name}.state.json"));
        let bytes = match read_bounded(&path) {
            Ok(bytes) => bytes,
            Err(RalphError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let state: LoopState = serde_json::from_slice(&bytes)?;
        // A record whose embedded name disagrees with its file stem would be
        // listed under one name and saved back under another, forking the
        // loop the next time it is touched.
        if state.name != name {
            return Err(RalphError::InvalidState(format!(
                "state file {name:?} records the loop name {:?}",
                state.name
            )));
        }
        self.validate_state_location(&state, archived)?;
        Ok(Some(state))
    }

    /// Saves a state atomically. `archived` selects the active or archive area.
    pub fn save(&self, state: &mut LoopState, archived: bool) -> Result<()> {
        state.normalize();
        self.validate_state_location(state, archived)?;
        let path = self
            .ensure_store_dir(archived)?
            .join(format!("{}.state.json", state.name));
        let mut encoded = serde_json::to_vec_pretty(state)?;
        encoded.push(b'\n');
        atomic_write(&path, &encoded)
    }

    /// Lists valid loop records in lexical name order. Corrupt records are
    /// ignored so one damaged state file does not hide all other loops.
    pub fn list(&self, archived: bool) -> Result<Vec<LoopState>> {
        let Some(directory) = self.existing_store_dir(archived)? else {
            return Ok(Vec::new());
        };
        let mut states = Vec::new();
        for entry in fs::read_dir(directory)? {
            let Ok(entry) = entry else {
                continue;
            };
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            let Some(name) = file_name.strip_suffix(".state.json") else {
                continue;
            };
            if let Ok(Some(state)) = self.load(name, archived) {
                states.push(state);
            }
        }
        states.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(states)
    }

    /// Reads the task associated with either an active or archived state.
    pub fn read_task(&self, state: &LoopState) -> Result<String> {
        let archived = self.state_is_archived(state)?;
        let path = self
            .lookup_store_dir(archived)?
            .join(format!("{}.md", state.name));
        let bytes = read_bounded(&path)?;
        String::from_utf8(bytes)
            .map_err(|error| RalphError::InvalidState(format!("task is not UTF-8: {error}")))
    }

    /// Replaces a task atomically. The supplied state must belong to this store.
    pub fn write_task(&self, state: &LoopState, content: &str) -> Result<()> {
        let archived = self.state_is_archived(state)?;
        let path = self
            .ensure_store_dir(archived)?
            .join(format!("{}.md", state.name));
        atomic_write(&path, content.as_bytes())
    }

    /// Returns the active loop owned by this session.
    ///
    /// The state file is read on every call, so a loop another session
    /// resumed stops being this one's at once (upstream
    /// `getCurrentOwnedState`). Without a remembered loop, the most recently
    /// updated active loop this session owns is chosen and any older active
    /// ones it owns are paused, as upstream's `session_start` does; failing
    /// that, an unowned active loop is claimed by writing this session in as
    /// its owner. A loop owned by another session is never taken.
    ///
    /// A detached store owns nothing; it reports the workspace's most
    /// recently updated active loop and changes nothing.
    pub fn current(&self) -> Result<Option<LoopState>> {
        if self.session_id().is_none() {
            let active = self
                .list(false)?
                .into_iter()
                .filter(|state| state.status == LoopStatus::Active)
                .collect();
            return Ok(self.most_recent(active)?.map(|(state, _)| state));
        }
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            self.set_current(None);
            return Ok(None);
        };
        self.current_unlocked()
    }

    fn current_unlocked(&self) -> Result<Option<LoopState>> {
        let Some(session) = self.session_id() else {
            let active = self
                .list(false)?
                .into_iter()
                .filter(|state| state.status == LoopStatus::Active)
                .collect();
            return Ok(self.most_recent(active)?.map(|(state, _)| state));
        };
        let cached = lock(self.current.as_ref()).clone();
        if let Some(name) = cached {
            match self.load(&name, false)? {
                Some(state)
                    if state.status == LoopStatus::Active && state.owner_session_id == session =>
                {
                    return Ok(Some(state));
                }
                _ => self.set_current(None),
            }
        }

        let (owned, unowned): (Vec<_>, Vec<_>) = self
            .list(false)?
            .into_iter()
            .filter(|state| {
                state.status == LoopStatus::Active
                    && (state.owner_session_id == session || state.owner_session_id.is_empty())
            })
            .partition(|state| state.owner_session_id == session);
        if let Some((chosen, mut older)) = self.most_recent(owned)? {
            for state in &mut older {
                self.pause_unlocked(state)?;
            }
            self.set_current(Some(chosen.name.clone()));
            return Ok(Some(chosen));
        }
        if let Some((mut claimed, _)) = self.most_recent(unowned)? {
            claimed.owner_session_id = session.clone();
            self.save(&mut claimed, false)?;
            // Two sessions may claim in the same instant; the file decides.
            let kept = self
                .load(&claimed.name, false)?
                .is_some_and(|state| state.owner_session_id == session);
            if kept {
                self.set_current(Some(claimed.name.clone()));
                return Ok(Some(claimed));
            }
        }
        Ok(None)
    }

    /// R37-P0-08: Read-only lookup of the active loop ALREADY owned by this live session without
    /// mutating `.ralph/` or claiming explicitly unowned (`""`) loops on disk.
    pub fn current_owned_readonly(&self) -> Result<Option<LoopState>> {
        let Some(session) = self.session_id() else {
            return Ok(None);
        };
        let cached = lock(self.current.as_ref()).clone();
        if let Some(name) = cached
            && let Some(state) = self.load(&name, false)?
            && state.status == LoopStatus::Active
            && state.owner_session_id == session
        {
            return Ok(Some(state));
        }
        let owned: Vec<_> = self
            .list(false)?
            .into_iter()
            .filter(|state| state.status == LoopStatus::Active && state.owner_session_id == session)
            .collect();
        Ok(self.most_recent(owned)?.map(|(state, _)| state))
    }

    /// R39-P0-08: Universally non-mutating current-loop observation for status/reporting callers
    /// (returns this session's owned active loop for live sessions, or most recent active loop for
    /// detached CLI inspection, NEVER claiming unowned `""` loops or writing `.ralph/`).
    pub fn current_readonly(&self) -> Result<Option<LoopState>> {
        if self.session_id().is_none() {
            let active = self
                .list(false)?
                .into_iter()
                .filter(|state| state.status == LoopStatus::Active)
                .collect();
            return Ok(self.most_recent(active)?.map(|(state, _)| state));
        }
        self.current_owned_readonly()
    }

    /// Alias for command handlers that call the lifecycle action `status`.
    pub fn status(&self) -> Result<Option<LoopState>> {
        self.current_readonly()
    }

    /// The named loop, or this session's current loop without a name.
    pub fn status_of(&self, name: Option<&str>) -> Result<Option<LoopState>> {
        match name {
            Some(name) => self.named(name).map(Some),
            None => self.current_readonly(),
        }
    }

    /// Active loops this session does not own: another session's, or one the
    /// CLI started for nobody. They are left alone until the user resumes one
    /// here.
    pub fn active_elsewhere(&self) -> Result<Vec<LoopState>> {
        let session = self.session_id();
        Ok(self
            .list(false)?
            .into_iter()
            .filter(|state| {
                state.status == LoopStatus::Active
                    && Some(&state.owner_session_id) != session.as_ref()
            })
            .collect())
    }

    /// Transfers an active Ralph loop's session ownership to `new_session_id`
    /// without resetting iteration count, claimed completion, or budgets.
    pub fn transfer_ownership(&self, name: &str, new_session_id: &str) -> Result<LoopState> {
        self.transfer_ownership_checked(name, new_session_id, None, None)
    }

    /// R38-P0-05 + R39-P0-10: Transfers Ralph loop ownership under the shared workspace lock only
    /// after verifying optional expected owner, instance identity, status, and iteration against
    /// the live persisted state.
    pub fn transfer_ownership_checked(
        &self,
        name: &str,
        new_session_id: &str,
        expected_owner: Option<&str>,
        expected_loop_instance_id: Option<&str>,
    ) -> Result<LoopState> {
        self.transfer_ownership_checked_full(
            name,
            new_session_id,
            expected_owner,
            expected_loop_instance_id,
            None,
            None,
        )
    }

    pub fn transfer_ownership_checked_full(
        &self,
        name: &str,
        new_session_id: &str,
        expected_owner: Option<&str>,
        expected_loop_instance_id: Option<&str>,
        expected_status: Option<LoopStatus>,
        expected_iteration: Option<u64>,
    ) -> Result<LoopState> {
        let name = checked_name(name)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(name));
        };
        let mut state = self.named(&name)?;
        verify_expected_owner_and_instance(&state, expected_owner, expected_loop_instance_id)?;
        verify_expected_status_and_iteration(&state, expected_status, expected_iteration)?;
        state.owner_session_id = new_session_id.to_owned();
        self.save(&mut state, false)?;
        if state.status == LoopStatus::Active
            && self.session_id().as_deref() == Some(new_session_id)
        {
            self.set_current(Some(state.name.clone()));
        } else if self.session_id().as_deref() != Some(new_session_id) {
            self.clear_current_if(&state.name);
        }
        Ok(state)
    }

    /// Suspends an active Ralph loop while entering a non-Ralph engineering
    /// phase (such as an independent audit or feature-freeze hardening) without
    /// altering its iteration count, max iterations, reflection cadence, or task.
    pub fn suspend_for_phase(&self, name: &str) -> Result<LoopState> {
        self.suspend_for_phase_checked(name, None, None)
    }

    /// R38-P0-05 + R39-P0-10: Instance-, owner-, status-, and iteration-checked suspension under
    /// the shared workspace lock.
    pub fn suspend_for_phase_checked(
        &self,
        name: &str,
        expected_owner: Option<&str>,
        expected_loop_instance_id: Option<&str>,
    ) -> Result<LoopState> {
        self.suspend_for_phase_checked_full(
            name,
            expected_owner,
            expected_loop_instance_id,
            None,
            None,
        )
    }

    pub fn suspend_for_phase_checked_full(
        &self,
        name: &str,
        expected_owner: Option<&str>,
        expected_loop_instance_id: Option<&str>,
        expected_status: Option<LoopStatus>,
        expected_iteration: Option<u64>,
    ) -> Result<LoopState> {
        let name = checked_name(name)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(name));
        };
        let mut state = self.named(&name)?;
        verify_expected_owner_and_instance(&state, expected_owner, expected_loop_instance_id)?;
        verify_expected_status_and_iteration(&state, expected_status, expected_iteration)?;
        if state.status == LoopStatus::Active {
            self.pause_unlocked(&mut state)?;
        }
        Ok(state)
    }

    /// Resumes a suspended Ralph loop on `new_session_id` while preserving its
    /// exact iteration count, max iterations, reflection cadence, and task file
    /// (unlike manual [`Self::resume`], which advances the interrupted iteration
    /// by +1).
    pub fn resume_preserving_iteration(
        &self,
        name: &str,
        new_session_id: &str,
    ) -> Result<LoopState> {
        self.resume_preserving_iteration_checked(name, new_session_id, None, None)
    }

    /// R38-P0-05 + R39-P0-10: Instance-, owner-, status-, and iteration-checked resumption under
    /// the shared workspace lock.
    pub fn resume_preserving_iteration_checked(
        &self,
        name: &str,
        new_session_id: &str,
        expected_owner: Option<&str>,
        expected_loop_instance_id: Option<&str>,
    ) -> Result<LoopState> {
        self.resume_preserving_iteration_checked_full(
            name,
            new_session_id,
            expected_owner,
            expected_loop_instance_id,
            None,
            None,
        )
    }

    pub fn resume_preserving_iteration_checked_full(
        &self,
        name: &str,
        new_session_id: &str,
        expected_owner: Option<&str>,
        expected_loop_instance_id: Option<&str>,
        expected_status: Option<LoopStatus>,
        expected_iteration: Option<u64>,
    ) -> Result<LoopState> {
        let name = checked_name(name)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(name));
        };
        let current = self.named(&name)?;
        verify_expected_owner_and_instance(&current, expected_owner, expected_loop_instance_id)?;
        verify_expected_status_and_iteration(&current, expected_status, expected_iteration)?;
        self.resume_preserving_iteration_unlocked(&name, new_session_id)
    }

    fn resume_preserving_iteration_unlocked(
        &self,
        name: &str,
        new_session_id: &str,
    ) -> Result<LoopState> {
        let mut state = self.named(name)?;
        if state.status == LoopStatus::Completed {
            return Err(RalphError::CompletedLoop(state.name));
        }
        if self.read_task(&state)?.trim().is_empty() {
            return Err(RalphError::InvalidState(format!(
                "task file {} is empty",
                state.task_file
            )));
        }
        state.status = LoopStatus::Active;
        state.owner_session_id = new_session_id.to_owned();
        self.save(&mut state, false)?;
        if self.session_id().as_deref() == Some(new_session_id) {
            self.pause_others_owned_here_unlocked(&state.name)?;
            self.set_current(Some(state.name.clone()));
        } else {
            self.clear_current_if(&state.name);
        }
        Ok(state)
    }

    /// R37-P0-08 + R37-P0-09 + R37-P1-10 + R38-P0-06 + R39-P0-10: Atomically verifies loop
    /// existence, instance identity, optional creation transaction identity, non-completed status,
    /// AND optional expected current `(owner, status, iteration)` BEFORE restoring exact target
    /// owner + lifecycle status under ONE cross-process Ralph store lock so a failed or superseded
    /// transaction can NEVER overwrite another session's newer ownership or iteration progress!
    pub fn compensate_loop_under_lock(
        &self,
        name: &str,
        expected_owner: &str,
        expected_status: Option<LoopStatus>,
        expected_loop_instance_id: Option<&str>,
        expected_created_by_tx_id: Option<&str>,
    ) -> Result<LoopState> {
        self.compensate_loop_under_lock_checked(
            name,
            expected_owner,
            expected_status,
            expected_loop_instance_id,
            expected_created_by_tx_id,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compensate_loop_under_lock_checked(
        &self,
        name: &str,
        target_owner: &str,
        target_status: Option<LoopStatus>,
        expected_loop_instance_id: Option<&str>,
        expected_created_by_tx_id: Option<&str>,
        expected_current_owner: Option<&str>,
        expected_current_status: Option<LoopStatus>,
        expected_current_iteration: Option<u64>,
    ) -> Result<LoopState> {
        let name = checked_name(name)?;
        let want_inst = expected_loop_instance_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let want_tx = expected_created_by_tx_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if want_tx.is_some() && want_inst.is_none() {
            return Err(RalphError::InvalidState(format!(
                "Ralph loop `{name}` creation-bound reconciliation is missing expected loop_instance_id; refusing to mutate without instance binding"
            )));
        }
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(name));
        };
        let mut state = self.named(&name)?;
        if let Some(want_inst) = want_inst
            && state.loop_instance_id.as_deref().map(str::trim) != Some(want_inst)
        {
            return Err(RalphError::InvalidState(format!(
                "Ralph loop `{}` instance changed concurrently (expected `{want_inst}`; found `{:?}`); refusing to mutate replacement loop",
                state.name, state.loop_instance_id
            )));
        }
        if let Some(want_tx) = want_tx
            && state.created_by_tx_id.as_deref().map(str::trim) != Some(want_tx)
        {
            return Err(RalphError::InvalidState(format!(
                "Ralph loop `{}` creation transaction mismatch (expected `{want_tx}`; found `{:?}`); refusing to mutate replacement loop",
                state.name, state.created_by_tx_id
            )));
        }
        if state.status == LoopStatus::Completed
            && matches!(target_status, Some(LoopStatus::Active | LoopStatus::Paused))
        {
            return Err(RalphError::CompletedLoop(state.name));
        }
        // R39-P0-10: Distinguish three exact states under the store lock:
        // 1. Already matches exact desired post-compensation `(target_owner, target_status, iter)`
        //    (e.g. crash before forward op ran) -> idempotent no-op without mutating disk!
        // 2. Matches exact expected post-forward `(expected_current_owner, expected_current_status,
        //    expected_current_iteration)` -> safe to revert!
        // 3. Otherwise (another session superseded ownership or advanced iteration!) -> FAIL CLOSED
        //    without overwriting the newer owner!
        let iter_matches =
            expected_current_iteration.is_none_or(|exp_iter| state.iteration == exp_iter);
        let already_in_target_state = state.owner_session_id == target_owner
            && target_status.is_none_or(|want| state.status == want)
            && iter_matches;
        if already_in_target_state {
            if state.status == LoopStatus::Active
                && self.session_id().as_deref() == Some(target_owner)
            {
                self.set_current(Some(state.name.clone()));
            } else if self.session_id().as_deref() != Some(target_owner) {
                self.clear_current_if(&state.name);
            }
            return Ok(state);
        }
        if let Some(exp_cur_owner) = expected_current_owner
            && state.owner_session_id != exp_cur_owner
            && state.owner_session_id != target_owner
        {
            return Err(RalphError::InvalidState(format!(
                "Ralph loop `{}` owner was superseded before compensation (expected current owner `{exp_cur_owner}` or `{target_owner}`; found `{}`); refusing to overwrite newer owner",
                state.name, state.owner_session_id
            )));
        }
        if let Some(exp_cur_status) = expected_current_status
            && state.status != exp_cur_status
        {
            return Err(RalphError::InvalidState(format!(
                "Ralph loop `{}` status changed concurrently before compensation (expected current status `{exp_cur_status:?}`; found `{:?}`); refusing to overwrite",
                state.name, state.status
            )));
        }
        if let Some(exp_iter) = expected_current_iteration
            && state.iteration != exp_iter
        {
            return Err(RalphError::InvalidState(format!(
                "Ralph loop `{}` iteration advanced concurrently before compensation (expected iteration {exp_iter}; found {}); refusing to overwrite newer progress",
                state.name, state.iteration
            )));
        }
        match target_status {
            Some(LoopStatus::Active) => {
                let _ = self.resume_preserving_iteration_unlocked(&state.name, target_owner)?;
            }
            Some(LoopStatus::Paused) => {
                if state.status == LoopStatus::Active {
                    self.pause_unlocked(&mut state)?;
                }
                if state.owner_session_id != target_owner {
                    state.owner_session_id = target_owner.to_owned();
                    self.save(&mut state, false)?;
                }
                self.clear_current_if(&state.name);
            }
            _ => {
                if state.owner_session_id != target_owner {
                    state.owner_session_id = target_owner.to_owned();
                    self.save(&mut state, false)?;
                }
                if state.status == LoopStatus::Active
                    && self.session_id().as_deref() == Some(target_owner)
                {
                    self.set_current(Some(state.name.clone()));
                } else if self.session_id().as_deref() != Some(target_owner) {
                    self.clear_current_if(&state.name);
                }
            }
        }
        let verified = self.named(&name)?;
        let owner_ok = verified.owner_session_id == target_owner;
        let status_ok = target_status.is_none_or(|want| verified.status == want);
        let inst_ok = want_inst
            .is_none_or(|want| verified.loop_instance_id.as_deref().map(str::trim) == Some(want));
        let tx_ok = want_tx
            .is_none_or(|want| verified.created_by_tx_id.as_deref().map(str::trim) == Some(want));
        if !owner_ok || !status_ok || !inst_ok || !tx_ok {
            return Err(RalphError::InvalidState(format!(
                "Ralph loop `{}` failed post-compensation verification (owner={:?} expected={:?}, status={:?} expected={:?})",
                verified.name,
                verified.owner_session_id,
                target_owner,
                verified.status,
                target_status
            )));
        }
        Ok(verified)
    }

    /// R41B-F5-1: Read-only inspection under the store lock that verifies whether a pending Ralph
    /// reconciliation obligation has genuinely been superseded, replaced, completed, or deleted
    /// outside the interrupted mission (returning `Ok(reason)`), or still matches the expected
    /// uncompensated state (returning `Err` so operators use automatic `/auto resume` recovery
    /// instead of bypassing legitimate compensation). Never modifies `.ralph/`.
    #[allow(clippy::too_many_arguments)]
    pub fn inspect_superseded_reconciliation_under_lock(
        &self,
        name: &str,
        delete_created_loop: bool,
        target_owner: &str,
        target_status: Option<LoopStatus>,
        expected_loop_instance_id: Option<&str>,
        expected_created_by_tx_id: Option<&str>,
        expected_current_owner: Option<&str>,
        expected_current_status: Option<LoopStatus>,
        expected_current_iteration: Option<u64>,
    ) -> Result<String> {
        let name = checked_name(name)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Ok(format!("Ralph loop `{name}` no longer exists on disk"));
        };
        let state = match self.named(&name) {
            Ok(s) => s,
            Err(RalphError::NotFound(_)) => {
                // R42B-5B: When a delete-created obligation has no `.state.json` yet, check for a
                // matching `.tx-create.json` partial-creation manifest so automatic `/auto resume`
                // cleans up `<name>.md` + manifest instead of stranding orphan files!
                if delete_created_loop
                    && let Some(exp_tx) = expected_created_by_tx_id
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    && let Ok(Some(dir)) = self.existing_store_dir(false)
                {
                    let want_inst = expected_loop_instance_id
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let mp = dir.join(format!("{name}.tx-create.json"));
                    if let Some(manifest) = read_creation_manifest(&mp)?
                        && manifest.tx_id.trim() == exp_tx
                        && want_inst.is_none_or(|w| {
                            manifest.loop_instance_id.is_empty() || manifest.loop_instance_id == w
                        })
                    {
                        return Err(RalphError::InvalidState(format!(
                            "Ralph loop `{name}` still has a matching partial-creation manifest for tx `{exp_tx}`; run `/ralph status` and delete or resume the loop deliberately"
                        )));
                    }
                }
                return Ok(format!("Ralph loop `{name}` no longer exists on disk"));
            }
            Err(err) => return Err(err),
        };
        let want_inst = expected_loop_instance_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let want_tx = expected_created_by_tx_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if delete_created_loop && want_tx.is_none() {
            return Ok(format!(
                "Ralph loop `{}` cannot be safely auto-deleted because expected creation transaction provenance is absent",
                state.name
            ));
        }
        if let Some(exp_inst) = want_inst
            && state.loop_instance_id.as_deref().map(str::trim) != Some(exp_inst)
        {
            return Ok(format!(
                "Ralph loop `{}` was replaced by a different loop instance (`{:?}` != `{exp_inst}`)",
                state.name, state.loop_instance_id
            ));
        }
        if let Some(exp_tx) = want_tx
            && state.created_by_tx_id.as_deref().map(str::trim) != Some(exp_tx)
        {
            return Ok(format!(
                "Ralph loop `{}` belongs to a different creation transaction (`{:?}` != `{exp_tx}`)",
                state.name, state.created_by_tx_id
            ));
        }
        if state.status == LoopStatus::Completed {
            return Ok(format!(
                "Ralph loop `{}` is already completed (iteration {})",
                state.name, state.iteration
            ));
        }
        let iter_matches =
            expected_current_iteration.is_none_or(|exp_iter| state.iteration == exp_iter);
        let already_in_target_state = !delete_created_loop
            && state.owner_session_id == target_owner
            && target_status.is_none_or(|want| state.status == want)
            && iter_matches;
        if let Some(exp_cur_owner) = expected_current_owner {
            let owner_superseded = if delete_created_loop {
                state.owner_session_id != exp_cur_owner
            } else {
                state.owner_session_id != exp_cur_owner && state.owner_session_id != target_owner
            };
            if owner_superseded {
                return Ok(format!(
                    "Ralph loop `{}` owner was superseded (`{}` took ownership; expected `{exp_cur_owner}`)",
                    state.name, state.owner_session_id
                ));
            }
        }
        if let Some(exp_cur_status) = expected_current_status
            && !already_in_target_state
            && state.status != exp_cur_status
        {
            return Ok(format!(
                "Ralph loop `{}` status changed independently (`{:?}` != expected `{exp_cur_status:?}`)",
                state.name, state.status
            ));
        }
        if let Some(exp_iter) = expected_current_iteration
            && state.iteration != exp_iter
        {
            return Ok(format!(
                "Ralph loop `{}` progressed independently to iteration {} (expected {exp_iter})",
                state.name, state.iteration
            ));
        }
        Err(RalphError::InvalidState(format!(
            "Ralph loop `{}` still matches the expected uncompensated state (owner `{}`, status `{:?}`, iteration {}); resume or delete the loop with /ralph instead of accepting supersession",
            state.name, state.owner_session_id, state.status, state.iteration
        )))
    }

    /// Splits `states` into the one whose state file changed last and the
    /// rest. Equal times fall back to name order, so the choice is stable.
    fn most_recent(&self, states: Vec<LoopState>) -> Result<Option<(LoopState, Vec<LoopState>)>> {
        if states.is_empty() {
            return Ok(None);
        }
        let directory = self.lookup_store_dir(false)?;
        let mut dated = states
            .into_iter()
            .map(|state| {
                let modified = fs::metadata(directory.join(format!("{}.state.json", state.name)))
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(UNIX_EPOCH);
                (modified, state)
            })
            .collect::<Vec<_>>();
        dated.sort_by(|(left_time, left), (right_time, right)| {
            right_time
                .cmp(left_time)
                .then_with(|| left.name.cmp(&right.name))
        });
        let mut states = dated.into_iter().map(|(_, state)| state);
        let chosen = states.next().expect("checked non-empty");
        Ok(Some((chosen, states.collect())))
    }

    pub(crate) fn named(&self, name: &str) -> Result<LoopState> {
        let name = checked_name(name)?;
        self.load(&name, false)?.ok_or(RalphError::NotFound(name))
    }

    /// Pauses the other active loops this session owns, so one session runs
    /// one loop (upstream `pauseOtherOwnedLoops`). A detached store owns
    /// none. Caller must hold `_store_lock`.
    fn pause_others_owned_here_unlocked(&self, keep: &str) -> Result<()> {
        let Some(session) = self.session_id() else {
            return Ok(());
        };
        for mut state in self.list(false)? {
            if state.name != keep
                && state.status == LoopStatus::Active
                && state.owner_session_id == session
            {
                self.pause_unlocked(&mut state)?;
            }
        }
        Ok(())
    }

    /// Starts a new active loop and writes its task and state files.
    pub fn start(&self, name: &str, task_content: &str, options: LoopOptions) -> Result<LoopState> {
        self.start_with_tx_and_instance_id(name, task_content, options, None, None)
    }

    /// R36-P0-10 + R37-P0-09 + R37-P1-09: Starts a new active loop under the shared cross-process
    /// Ralph store lock, stamping both `created_by_tx_id` and a unique `loop_instance_id`, writing
    /// a durable `<name>.tx-create.json` manifest BEFORE `<name>.md` (so crashes before
    /// `<name>.state.json` remain cleanly recoverable!), and rejecting unexpected preexisting task
    /// files without a completed loop state.
    pub fn start_with_tx_id(
        &self,
        name: &str,
        task_content: &str,
        options: LoopOptions,
        created_by_tx_id: Option<String>,
    ) -> Result<LoopState> {
        self.start_with_tx_and_instance_id(name, task_content, options, created_by_tx_id, None)
    }

    /// R38-P0-06: Starts a new active loop with an optional caller-preallocated `loop_instance_id`
    /// persisted identically in both `<name>.tx-create.json` and `<name>.state.json` so crash
    /// recovery and rollback bind deterministically to the exact created instance.
    pub fn start_with_tx_and_instance_id(
        &self,
        name: &str,
        task_content: &str,
        options: LoopOptions,
        created_by_tx_id: Option<String>,
        loop_instance_id: Option<String>,
    ) -> Result<LoopState> {
        let auto_owned = created_by_tx_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        self.start_with_tx_instance_and_auto_owned(
            name,
            task_content,
            options,
            created_by_tx_id,
            loop_instance_id,
            auto_owned,
        )
    }

    /// R49A2-F06: Starts a new active loop explicitly tagged with Auto Mode ownership provenance
    /// (even when created outside a multi-stage transition transaction).
    pub fn start_auto_owned_with_tx_and_instance_id(
        &self,
        name: &str,
        task_content: &str,
        options: LoopOptions,
        created_by_tx_id: Option<String>,
        loop_instance_id: Option<String>,
    ) -> Result<LoopState> {
        self.start_with_tx_instance_and_auto_owned(
            name,
            task_content,
            options,
            created_by_tx_id,
            loop_instance_id,
            true,
        )
    }

    fn start_with_tx_instance_and_auto_owned(
        &self,
        name: &str,
        task_content: &str,
        options: LoopOptions,
        created_by_tx_id: Option<String>,
        loop_instance_id: Option<String>,
        auto_owned: bool,
    ) -> Result<LoopState> {
        let name = checked_name(name)?;
        let options = options.validate()?;
        let _store_lock = self.lock_store_io()?;
        let tx_id_clean = created_by_tx_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let existing_state = self.load(&name, false)?;
        if let Some(ref existing) = existing_state {
            match existing.status {
                LoopStatus::Active => return Err(RalphError::AlreadyActive(name)),
                LoopStatus::Paused => {
                    return Err(RalphError::PausedLoop {
                        name,
                        iteration: existing.iteration,
                    });
                }
                LoopStatus::Completed => {}
            }
        }
        let dir = self.ensure_store_dir(false)?;
        let task_path = dir.join(format!("{name}.md"));
        let manifest_path = dir.join(format!("{name}.tx-create.json"));
        // R37-P1-09: Reject unexpected preexisting task files when there is no Completed state
        // record (nor a matching in-flight creation manifest for this same transaction).
        if existing_state.is_none() && task_path.exists() {
            let owned_by_same_tx = tx_id_clean.as_deref().is_some_and(|tx| {
                read_creation_manifest(&manifest_path)
                    .ok()
                    .flatten()
                    .is_some_and(|m| m.tx_id.trim() == tx)
            });
            if !owned_by_same_tx {
                return Err(RalphError::InvalidState(format!(
                    "unexpected preexisting Ralph task file {} without a completed loop state; refusing to overwrite",
                    task_path.display()
                )));
            }
        }

        let loop_instance_id = loop_instance_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let mut state = LoopState {
            name: name.clone(),
            task_file: self.relative_task_file(&name, false),
            iteration: 1,
            max_iterations: if options.max_iterations == 0 {
                DEFAULT_MAX_ITERATIONS
            } else {
                options.max_iterations
            },
            items_per_iteration: options.items_per_iteration,
            reflect_every: options.reflect_every,
            reflect_instructions: DEFAULT_REFLECT_INSTRUCTIONS.to_owned(),
            active: true,
            status: LoopStatus::Active,
            started_at: now_timestamp(),
            completed_at: String::new(),
            last_reflection_at: 0,
            owner_session_id: self.session_id().unwrap_or_default(),
            claimed_iteration: None,
            created_by_tx_id: tx_id_clean.clone(),
            loop_instance_id: Some(loop_instance_id.clone()),
            auto_owned: auto_owned || tx_id_clean.is_some(),
        };
        let task_content = if task_content.is_empty() {
            DEFAULT_TEMPLATE
        } else {
            task_content
        };
        if let Some(ref tx_id) = tx_id_clean {
            let manifest = RalphCreationManifest {
                tx_id: tx_id.clone(),
                loop_name: name.clone(),
                loop_instance_id,
            };
            let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| {
                RalphError::InvalidState(format!("serialize creation manifest: {e}"))
            })?;
            atomic_write(&manifest_path, &bytes)?;
        }
        self.write_task(&state, task_content)?;
        #[cfg(test)]
        if FAIL_AFTER_RALPH_TASK_WRITE.with(|c| c.replace(false)) {
            return Err(RalphError::Io(io::Error::other(
                "injected crash after Ralph task file write before state file write",
            )));
        }
        self.save(&mut state, false)?;
        if tx_id_clean.is_some() {
            let _ = remove_file_if_exists(&manifest_path);
        }
        self.pause_others_owned_here_unlocked(&name)?;
        self.set_current(Some(name));
        Ok(state)
    }

    /// Advances an active loop. A loop with a positive maximum finishes only
    /// after its last allowed iteration has completed.
    ///
    /// R38-P0-05: Serialized under the workspace Ralph lock with instance,
    /// owner, status, and iteration verification against persisted state so a
    /// stale writer can never overwrite a concurrently replaced or mutated loop.
    pub fn advance(&self, state: &mut LoopState) -> Result<Advance> {
        self.validate_state_location(state, false)?;
        if state.status != LoopStatus::Active {
            return Err(RalphError::InvalidState(format!(
                "cannot advance a {} loop",
                state.status
            )));
        }
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(state.name.clone()));
        };
        let persisted = self.named(&state.name)?;
        verify_persisted_matches_expected(&persisted, state, true)?;

        state.claimed_iteration = None;
        let next = state
            .iteration
            .checked_add(1)
            .ok_or(RalphError::IterationOverflow)?;
        if state.max_iterations > 0 && next > state.max_iterations as u64 {
            self.complete_unlocked(state)?;
            return Ok(Advance {
                done: true,
                reflection: false,
            });
        }
        state.iteration = next;

        let reflection = is_reflection_iteration(state);
        if reflection {
            state.last_reflection_at = state.iteration;
        }
        self.save(state, false)?;
        Ok(Advance {
            done: false,
            reflection,
        })
    }

    /// Advances and renders the following iteration prompt. If the task cannot
    /// be read, the loop is paused so callers do not spin without context.
    pub fn advance_to_next_prompt(&self, state: &mut LoopState) -> Result<NextIteration> {
        let advance = self.advance(state)?;
        if advance.done {
            return Ok(NextIteration::Completed);
        }
        let task = match self.read_task(state) {
            Ok(task) => task,
            Err(error) => {
                self.pause_checked(state)?;
                return Err(error);
            }
        };
        Ok(NextIteration::Prompt {
            prompt: build_prompt(state, &task, advance.reflection),
            reflection: advance.reflection,
        })
    }

    /// Marks a loop complete without deleting its task record.
    ///
    /// R38-P0-05: Serialized under the workspace Ralph lock with instance,
    /// owner, status, and iteration verification against persisted state.
    pub fn complete(&self, state: &mut LoopState) -> Result<()> {
        self.validate_state_location(state, false)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(state.name.clone()));
        };
        let persisted = self.named(&state.name)?;
        verify_persisted_matches_expected(&persisted, state, true)?;
        self.complete_unlocked(state)
    }

    fn complete_unlocked(&self, state: &mut LoopState) -> Result<()> {
        self.validate_state_location(state, false)?;
        state.status = LoopStatus::Completed;
        state.claimed_iteration = None;
        state.completed_at = now_timestamp();
        self.save(state, false)?;
        self.clear_current_if(&state.name);
        Ok(())
    }

    /// Persists whether completion has been claimed on the current iteration
    /// while an advisory/verification gate holds closure open. No-op when
    /// unchanged.
    ///
    /// R38-P0-05: Serialized under the workspace Ralph lock with instance,
    /// owner, status, and iteration verification against persisted state.
    pub fn set_claimed_iteration(
        &self,
        state: &mut LoopState,
        claimed_iteration: Option<u64>,
    ) -> Result<()> {
        if state.claimed_iteration == claimed_iteration {
            return Ok(());
        }
        self.validate_state_location(state, false)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(state.name.clone()));
        };
        let persisted = self.named(&state.name)?;
        verify_persisted_matches_expected(&persisted, state, true)?;
        state.claimed_iteration = claimed_iteration;
        self.save(state, false)
    }

    /// Pauses a loop while preserving its task and iteration count.
    ///
    /// R38-P0-05: Serialized under the workspace Ralph lock with instance,
    /// owner, and status verification against persisted state.
    pub fn pause(&self, state: &mut LoopState) -> Result<()> {
        self.validate_state_location(state, false)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(state.name.clone()));
        };
        let persisted = self.named(&state.name)?;
        verify_persisted_matches_expected(&persisted, state, false)?;
        self.pause_unlocked(state)
    }

    /// R38-P0-05: Strict iteration-, owner-, status-, and instance-checked pause
    /// under the shared workspace Ralph lock for runtime turn-end writers.
    pub fn pause_checked(&self, state: &mut LoopState) -> Result<()> {
        self.validate_state_location(state, false)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(state.name.clone()));
        };
        let persisted = self.named(&state.name)?;
        verify_persisted_matches_expected(&persisted, state, true)?;
        self.pause_unlocked(state)
    }

    fn pause_unlocked(&self, state: &mut LoopState) -> Result<()> {
        self.validate_state_location(state, false)?;
        state.status = LoopStatus::Paused;
        self.save(state, false)?;
        self.clear_current_if(&state.name);
        Ok(())
    }

    /// Reactivates a non-completed loop at its next iteration and gives
    /// ownership to this session (upstream `resume` and `activateLoop`).
    ///
    /// The task is read first, so a missing or empty task leaves every loop
    /// as it was. The interrupted iteration counts as done, as upstream
    /// counts it, unless that would pass the limit: the last iteration is
    /// then run again rather than skipped. A detached store leaves the
    /// resumed loop unowned, for a chat session to claim.
    pub fn resume(&self, name: &str) -> Result<LoopState> {
        let name = checked_name(name)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(name));
        };
        let mut state = self.named(&name)?;
        if state.status == LoopStatus::Completed {
            return Err(RalphError::CompletedLoop(state.name));
        }
        if self.read_task(&state)?.trim().is_empty() {
            return Err(RalphError::InvalidState(format!(
                "task file {} is empty",
                state.task_file
            )));
        }
        state.claimed_iteration = None;
        let next = state
            .iteration
            .checked_add(1)
            .ok_or(RalphError::IterationOverflow)?;
        if state.max_iterations <= 0 || next <= state.max_iterations as u64 {
            state.iteration = next;
        }
        if is_reflection_iteration(&state) {
            state.last_reflection_at = state.iteration;
        }
        state.status = LoopStatus::Active;
        state.owner_session_id = self.session_id().unwrap_or_default();
        self.save(&mut state, false)?;
        self.pause_others_owned_here_unlocked(&state.name)?;
        self.set_current(Some(state.name.clone()));
        Ok(state)
    }

    /// Implements the user-facing `stop` action, which pauses a loop so
    /// `resume` can continue it (upstream `/ralph stop`).
    ///
    /// With no name, it pauses this session's active loop. A supplied name
    /// can pause any loop in this workspace. Pausing a paused loop changes
    /// nothing; a completed loop cannot be paused.
    pub fn stop(&self, name: Option<&str>) -> Result<LoopState> {
        let checked = name.map(checked_name).transpose()?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(match checked {
                Some(name) => RalphError::NotFound(name),
                None => RalphError::NoActiveLoop,
            });
        };
        let mut state = self.named_or_current_unlocked(checked.as_deref())?;
        match state.status {
            LoopStatus::Completed => Err(RalphError::CompletedLoop(state.name)),
            LoopStatus::Paused => Ok(state),
            LoopStatus::Active => {
                self.pause_unlocked(&mut state)?;
                Ok(state)
            }
        }
    }

    /// Implements the user-facing `complete` action, which ends a loop for
    /// good (upstream `/ralph-stop`). Names are resolved as for [`Self::stop`].
    pub fn finish(&self, name: Option<&str>) -> Result<LoopState> {
        let checked = name.map(checked_name).transpose()?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(match checked {
                Some(name) => RalphError::NotFound(name),
                None => RalphError::NoActiveLoop,
            });
        };
        let mut state = self.named_or_current_unlocked(checked.as_deref())?;
        if state.status == LoopStatus::Completed {
            return Err(RalphError::CompletedLoop(state.name));
        }
        self.complete_unlocked(&mut state)?;
        Ok(state)
    }

    fn named_or_current_unlocked(&self, name: Option<&str>) -> Result<LoopState> {
        match name {
            Some(name) => self.named(name),
            None => self.current_unlocked()?.ok_or(RalphError::NoActiveLoop),
        }
    }

    /// Moves a loop's task and state into the archive directory. Destination
    /// files are committed before sources are removed, favoring duplicates over
    /// data loss if an interruption occurs mid-operation. An active loop is
    /// refused, as upstream refuses it: a session may still be working on it.
    pub fn archive(&self, name: &str) -> Result<()> {
        let name = checked_name(name)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(name));
        };
        let state = self.named(&name)?;
        if state.status == LoopStatus::Active {
            return Err(RalphError::ActiveLoop(state.name));
        }
        if self.load(&state.name, true)?.is_some() {
            return Err(RalphError::InvalidOptions(format!(
                "an archived loop named {:?} already exists; rename or remove it under .ralph/archive first",
                state.name
            )));
        }
        let task = self.read_task(&state)?;
        let mut archived = state.clone();
        archived.task_file = self.relative_task_file(&archived.name, true);

        self.write_task(&archived, &task)?;
        self.save(&mut archived, true)?;

        let directory = self.lookup_store_dir(false)?;
        let state_path = directory.join(format!("{}.state.json", state.name));
        let task_path = directory.join(format!("{}.md", state.name));
        remove_file_if_exists(&state_path)?;
        remove_file_if_exists(&task_path)?;
        self.clear_current_if(&state.name);
        Ok(())
    }

    /// Deletes an active loop's state and task. Archived loops are retained.
    pub fn delete(&self, name: &str) -> Result<()> {
        let name = checked_name(name)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Err(RalphError::NotFound(name));
        };
        self.delete_unlocked(&name)
    }

    fn delete_unlocked(&self, name: &str) -> Result<()> {
        let name = checked_name(name)?;
        if self.load(&name, false)?.is_none() {
            return Err(RalphError::NotFound(name));
        }
        let directory = self.lookup_store_dir(false)?;
        let state_path = directory.join(format!("{name}.state.json"));
        let task_path = directory.join(format!("{name}.md"));
        let manifest_path = directory.join(format!("{name}.tx-create.json"));
        remove_file_if_exists(&state_path)?;
        remove_file_if_exists(&task_path)?;
        remove_file_if_exists(&manifest_path)?;
        self.clear_current_if(&name);
        Ok(())
    }

    /// R36-P0-10 + R37-P0-09 + R37-P1-09: Atomically verifies creation ownership AND removes the
    /// complete artifact set (`<name>.state.json`, `<name>.md`, `<name>.tx-create.json`) inside
    /// ONE cross-process Ralph store lock!
    pub fn delete_if_created_by_tx(&self, name: &str, expected_tx_id: &str) -> Result<bool> {
        self.delete_if_created_by_tx_and_instance(name, expected_tx_id, None)
    }

    /// R38-P0-06: Creation- and instance-checked deletion under the shared workspace Ralph lock.
    pub fn delete_if_created_by_tx_and_instance(
        &self,
        name: &str,
        expected_tx_id: &str,
        expected_loop_instance_id: Option<&str>,
    ) -> Result<bool> {
        self.delete_if_created_by_tx_and_instance_checked(
            name,
            expected_tx_id,
            expected_loop_instance_id,
            None,
            None,
            None,
        )
    }

    /// R36-P0-10 + R37-P0-09 + R37-P1-09 + R38-P0-06 + R40-P0-12: Atomically deletes a loop
    /// created by `expected_tx_id` ONLY when its complete identity tuple
    /// `(created_by_tx_id, loop_instance_id, owner_session_id, status, iteration)` still matches
    /// the transaction's creation state — refusing to delete a loop that another session has
    /// concurrently resumed, transferred, or advanced!
    pub fn delete_if_created_by_tx_and_instance_checked(
        &self,
        name: &str,
        expected_tx_id: &str,
        expected_loop_instance_id: Option<&str>,
        expected_owner: Option<&str>,
        expected_status: Option<LoopStatus>,
        expected_iteration: Option<u64>,
    ) -> Result<bool> {
        let expected = expected_tx_id.trim();
        if expected.is_empty() {
            return Err(RalphError::InvalidState(
                "missing expected creation transaction ID for safe Ralph loop deletion".to_owned(),
            ));
        }
        let want_inst = expected_loop_instance_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let name = checked_name(name)?;
        let Some(_store_lock) = self.lock_existing_store_io()? else {
            return Ok(false);
        };
        let existing_dir = self.existing_store_dir(false)?;
        let manifest_path = existing_dir
            .as_ref()
            .map(|d| d.join(format!("{name}.tx-create.json")));
        if let Some(existing) = self.load(&name, false)? {
            let tx_matches = existing.created_by_tx_id.as_deref().map(str::trim) == Some(expected);
            let inst_matches = want_inst.is_none_or(|want| {
                existing.loop_instance_id.as_deref().map(str::trim) == Some(want)
            });
            if !tx_matches || !inst_matches {
                // Clean up ONLY an obsolete manifest belonging to `expected` without touching the
                // replacement loop's state or task file.
                if let Some(ref mp) = manifest_path
                    && let Ok(Some(m)) = read_creation_manifest(mp)
                    && m.tx_id.trim() == expected
                    && want_inst
                        .is_none_or(|w| m.loop_instance_id.is_empty() || m.loop_instance_id == w)
                {
                    let _ = remove_file_if_exists(mp);
                }
                return Ok(false);
            }
            // R40-P0-12: Verify current `(owner_session_id, status, iteration)` BEFORE deleting!
            if let Some(exp_owner) = expected_owner
                && existing.owner_session_id != exp_owner
            {
                return Err(RalphError::InvalidState(format!(
                    "Ralph loop `{}` owner changed concurrently before creation rollback (expected `{exp_owner}`, found `{}`); refusing to delete superseded loop",
                    existing.name, existing.owner_session_id
                )));
            }
            if let Some(exp_status) = expected_status
                && existing.status != exp_status
            {
                return Err(RalphError::InvalidState(format!(
                    "Ralph loop `{}` status changed concurrently before creation rollback (expected `{exp_status:?}`, found `{:?}`); refusing to delete superseded loop",
                    existing.name, existing.status
                )));
            }
            if let Some(exp_iter) = expected_iteration
                && existing.iteration != exp_iter
            {
                return Err(RalphError::InvalidState(format!(
                    "Ralph loop `{}` iteration advanced concurrently before creation rollback (expected {exp_iter}, found {}); refusing to delete superseded loop",
                    existing.name, existing.iteration
                )));
            }
            #[cfg(test)]
            {
                let hook = BEFORE_TX_DELETE_REMOVE_HOOK
                    .get_or_init(|| Mutex::new(None))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            self.delete_unlocked(&name)?;
            return Ok(true);
        }
        // State file absent: check durable creation manifest for partial creation (`<name>.md`
        // written before crash prior to `<name>.state.json`).
        if let (Some(dir), Some(mp)) = (existing_dir.as_ref(), manifest_path.as_ref())
            && let Some(manifest) = read_creation_manifest(mp)?
            && manifest.tx_id.trim() == expected
            && want_inst.is_none_or(|w| {
                manifest.loop_instance_id.is_empty() || manifest.loop_instance_id == w
            })
        {
            let task_path = dir.join(format!("{name}.md"));
            remove_file_if_exists(&task_path)?;
            remove_file_if_exists(mp)?;
            self.clear_current_if(&name);
            return Ok(true);
        }
        Ok(false)
    }

    /// R39-P1-07: Single invariant workspace-canonical Ralph store lock path
    /// (`<canonical_workspace>/.ralph/.store.lock`) independent of `TMPDIR`, `HOME`, AND `.git`
    /// presence so initializing a Git repository mid-transaction can NEVER split the lock namespace!
    fn lock_store_io(&self) -> Result<RalphStoreLockGuard> {
        let dir = self.ensure_store_dir(false)?;
        lock_ralph_store_at(&dir.join(".store.lock"))
    }

    fn lock_existing_store_io(&self) -> Result<Option<RalphStoreLockGuard>> {
        let Some(dir) = self.existing_store_dir(false)? else {
            return Ok(None);
        };
        lock_ralph_store_at(&dir.join(".store.lock")).map(Some)
    }

    /// Renders the current loop indicator, or an empty string when inactive.
    pub fn status_line(&self) -> Result<String> {
        let Some(state) = self.current_readonly()? else {
            return Ok(String::new());
        };
        let max = if state.max_iterations > 0 {
            format!("/{}", state.max_iterations)
        } else {
            String::new()
        };
        let reflection = if state.reflect_every > 0 {
            let every = state.reflect_every as u64;
            let remaining = every - ((state.iteration - 1) % every);
            format!(" · reflect in {remaining}")
        } else {
            String::new()
        };
        Ok(format!(
            "ralph · {} · {} {} · {}{} · {}{}",
            state.name,
            state.status.icon(),
            state.status,
            state.iteration,
            max,
            state.task_file,
            reflection
        ))
    }

    /// Executes a parsed lifecycle command without coupling it to stdout,
    /// stderr, a terminal UI, or an agent queue.
    pub fn execute(&self, command: RalphCommand) -> Result<CommandResult> {
        match command {
            RalphCommand::Start {
                name,
                task_content,
                options,
            } => self
                .start(&name, &task_content, options)
                .map(CommandResult::Started),
            RalphCommand::List { archived } => self.list(archived).map(CommandResult::Listed),
            RalphCommand::Status { name } => {
                self.status_of(name.as_deref()).map(CommandResult::Status)
            }
            RalphCommand::Resume { name } => self.resume(&name).map(CommandResult::Resumed),
            RalphCommand::Stop { name } => self.stop(name.as_deref()).map(CommandResult::Paused),
            RalphCommand::Complete { name } => {
                self.finish(name.as_deref()).map(CommandResult::Completed)
            }
            RalphCommand::Archive { name } => {
                self.archive(&name)?;
                Ok(CommandResult::Archived(checked_name(&name)?))
            }
            RalphCommand::Delete { name } => {
                self.delete(&name)?;
                Ok(CommandResult::Deleted(checked_name(&name)?))
            }
        }
    }

    /// Builds a system-prompt update after an assistant turn. A completion
    /// marker persists the completed state before loop instructions are removed.
    pub fn prepare_next_turn(
        &self,
        base_system_prompt: &str,
        assistant: &AssistantMessage,
    ) -> Result<TurnPreparation> {
        let Some(mut state) = self.current()? else {
            return Ok(TurnPreparation {
                system_prompt: base_system_prompt.to_owned(),
                active_loop: None,
                completed: false,
            });
        };
        if has_complete_marker(assistant) {
            self.complete(&mut state)?;
            return Ok(TurnPreparation {
                system_prompt: base_system_prompt.to_owned(),
                active_loop: Some(state),
                completed: true,
            });
        }
        Ok(TurnPreparation {
            system_prompt: inject_system_prompt(base_system_prompt, &state),
            active_loop: Some(state),
            completed: false,
        })
    }

    /// R38-P0-04: Like [`Self::prepare_next_turn`], but strictly observes ONLY a loop ALREADY
    /// owned by this live session without silently claiming unowned (`""`) loops on disk.
    pub fn prepare_next_turn_owned(
        &self,
        base_system_prompt: &str,
        assistant: &AssistantMessage,
    ) -> Result<TurnPreparation> {
        let Some(mut state) = self.current_owned_readonly()? else {
            return Ok(TurnPreparation {
                system_prompt: base_system_prompt.to_owned(),
                active_loop: None,
                completed: false,
            });
        };
        if has_complete_marker(assistant) {
            self.complete(&mut state)?;
            return Ok(TurnPreparation {
                system_prompt: base_system_prompt.to_owned(),
                active_loop: Some(state),
                completed: true,
            });
        }
        Ok(TurnPreparation {
            system_prompt: inject_system_prompt(base_system_prompt, &state),
            active_loop: Some(state),
            completed: false,
        })
    }

    /// Returns the model-facing Ralph tools bound to this store and queue.
    ///
    /// The queue is optional to support callers that only need the lifecycle
    /// result. A live agent should pass an [`agent::Agent`] behind
    /// [`SharedQueue`] so each iteration is delivered as a follow-up.
    #[must_use]
    pub fn tools(&self, queue: Option<SharedQueue>) -> Vec<agent::Tool> {
        vec![self.start_tool(queue.clone()), self.done_tool(queue)]
    }

    /// Returns the model-facing tool that starts a Ralph loop.
    #[must_use]
    pub fn start_tool(&self, queue: Option<SharedQueue>) -> agent::Tool {
        ralph_start(self.clone(), queue)
    }

    /// Returns the model-facing tool that advances a Ralph loop.
    #[must_use]
    pub fn done_tool(&self, queue: Option<SharedQueue>) -> agent::Tool {
        ralph_done(self.clone(), queue)
    }

    fn relative_task_file(&self, name: &str, archived: bool) -> String {
        let mut path = PathBuf::from(STORE_DIR);
        if archived {
            path.push(ARCHIVE_DIR);
        }
        path.push(format!("{name}.md"));
        path.to_string_lossy().replace('\\', "/")
    }

    fn validate_state_location(&self, state: &LoopState, archived: bool) -> Result<()> {
        state.validate()?;
        let expected = self.relative_task_file(&state.name, archived);
        if state.task_file != expected {
            return Err(RalphError::InvalidState(format!(
                "taskFile {:?} does not match this store's expected path {:?}",
                state.task_file, expected
            )));
        }
        Ok(())
    }

    fn state_is_archived(&self, state: &LoopState) -> Result<bool> {
        if self.validate_state_location(state, false).is_ok() {
            return Ok(false);
        }
        self.validate_state_location(state, true)?;
        Ok(true)
    }

    fn set_current(&self, name: Option<String>) {
        *lock(self.current.as_ref()) = name;
    }

    fn clear_current_if(&self, name: &str) {
        let mut current = lock(self.current.as_ref());
        if current.as_deref() == Some(name) {
            *current = None;
        }
    }

    /// Returns the verified storage directory, or `Ok(None)` when it has not
    /// been created yet. Readers go through here so listing or loading loops
    /// never leaves an empty `.ralph` behind and never fails in a workspace
    /// the process cannot write to.
    fn existing_store_dir(&self, archived: bool) -> Result<Option<PathBuf>> {
        self.locate_store_dir(archived, false)
    }

    /// Creates the storage directory for a write.
    fn ensure_store_dir(&self, archived: bool) -> Result<PathBuf> {
        self.locate_store_dir(archived, true)?.ok_or_else(|| {
            RalphError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "the Ralph store directory could not be created",
            ))
        })
    }

    /// Resolves where a loop file lives without creating anything: the
    /// verified directory when it exists, otherwise its lexical location so a
    /// read or removal fails with a plain not-found error.
    fn lookup_store_dir(&self, archived: bool) -> Result<PathBuf> {
        Ok(self.existing_store_dir(archived)?.unwrap_or_else(|| {
            if archived {
                self.archive_dir()
            } else {
                self.storage_dir()
            }
        }))
    }

    /// Verifies the storage directory a component at a time, refusing
    /// symlinks before any loop file is opened. A missing component is
    /// created only when `create` is set; otherwise it is reported as `None`.
    fn locate_store_dir(&self, archived: bool, create: bool) -> Result<Option<PathBuf>> {
        // Verbatim-free on Windows, so store paths compare with the plain
        // workspace path callers hold.
        let root = crate::tools::canonicalize(&self.workspace)?;
        let root_metadata = fs::symlink_metadata(&root)?;
        if !root_metadata.is_dir() {
            return Err(RalphError::UnsafePath(root));
        }

        let mut current = root.clone();
        for component in [Some(STORE_DIR), archived.then_some(ARCHIVE_DIR)]
            .into_iter()
            .flatten()
        {
            let candidate = current.join(component);
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return Err(RalphError::UnsafePath(candidate));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    match create_private_dir(&candidate) {
                        Ok(()) => {}
                        Err(create_error)
                            if create_error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(create_error) => return Err(create_error.into()),
                    }
                }
                Err(error) => return Err(error.into()),
            }
            let metadata = fs::symlink_metadata(&candidate)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(RalphError::UnsafePath(candidate));
            }
            let canonical = crate::tools::canonicalize(&candidate)?;
            if !canonical.starts_with(&root) {
                return Err(RalphError::UnsafePath(canonical));
            }
            current = canonical;
        }
        Ok(Some(current))
    }
}

/// Creates one store directory. The private mode is applied only here: a
/// directory that already exists keeps whatever mode its owner chose, which
/// may deliberately be shared with other users or tools.
fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

/// Compatibility alias for callers that prefer a descriptive store name.
pub type RalphStore = Store;

/// Parsed lifecycle operation. Both `ralph …` and `/ralph …` forms are accepted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RalphCommand {
    Start {
        name: String,
        task_content: String,
        options: LoopOptions,
    },
    List {
        archived: bool,
    },
    /// A named loop, or this session's loop without a name.
    Status {
        name: Option<String>,
    },
    Resume {
        name: String,
    },
    /// Pauses a loop; `resume` continues it.
    Stop {
        name: Option<String>,
    },
    /// Ends a loop for good.
    Complete {
        name: Option<String>,
    },
    Archive {
        name: String,
    },
    Delete {
        name: String,
    },
}

/// Typed result of [`Store::execute`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandResult {
    Started(LoopState),
    Listed(Vec<LoopState>),
    Status(Option<LoopState>),
    Resumed(LoopState),
    Paused(LoopState),
    Completed(LoopState),
    Archived(String),
    Deleted(String),
}

/// A turn preparation result that a runtime can apply to its context.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnPreparation {
    pub system_prompt: String,
    pub active_loop: Option<LoopState>,
    pub completed: bool,
}

/// Splits and parses a CLI or slash command.
///
/// It accepts `ralph list`, `/ralph list`, or just `list` so a CLI can pass
/// argv tail directly while a chat frontend can pass its full input line.
pub fn parse_command(input: &str) -> Result<RalphCommand> {
    parse_command_args(&split_command_line(input)?)
}

/// Parses already-tokenized command arguments.
pub fn parse_command_args(arguments: &[String]) -> Result<RalphCommand> {
    let arguments = match arguments.first().map(String::as_str) {
        Some("ralph" | "/ralph") => &arguments[1..],
        _ => arguments,
    };
    let Some((subcommand, rest)) = arguments.split_first() else {
        return Err(command_usage());
    };

    match subcommand.as_str() {
        "start" => parse_start(rest),
        "list" => {
            let archived = match rest {
                [] => false,
                [flag] if matches!(flag.as_str(), "--archived" | "-a") => true,
                _ => return Err(command_usage()),
            };
            Ok(RalphCommand::List { archived })
        }
        "status" => parse_optional_name(rest).map(|name| RalphCommand::Status { name }),
        "resume" => parse_required_name(rest).map(|name| RalphCommand::Resume { name }),
        "stop" | "pause" => parse_optional_name(rest).map(|name| RalphCommand::Stop { name }),
        "complete" | "finish" => {
            parse_optional_name(rest).map(|name| RalphCommand::Complete { name })
        }
        "archive" => parse_required_name(rest).map(|name| RalphCommand::Archive { name }),
        "delete" => parse_required_name(rest).map(|name| RalphCommand::Delete { name }),
        other => Err(RalphError::InvalidCommand(format!(
            "unknown Ralph subcommand {other:?}; use start, list, status, resume, stop, complete, archive, or delete"
        ))),
    }
}

/// Whether `state.iteration` is a reflection checkpoint: every
/// `reflect_every` iterations after the first.
pub fn is_reflection_iteration(state: &LoopState) -> bool {
    state.reflect_every > 0
        && state.iteration > 1
        && (state.iteration - 1).is_multiple_of(state.reflect_every as u64)
}

/// Reduces a loop name to a safe filename stem. Non-ASCII letters and
/// punctuation become underscores, and adjacent underscores collapse.
pub fn sanitize_name(name: &str) -> String {
    let mut output = String::with_capacity(name.len());
    let mut previous_underscore = false;
    for character in name.chars() {
        let character = if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
            character
        } else {
            '_'
        };
        if character == '_' && previous_underscore {
            continue;
        }
        previous_underscore = character == '_';
        output.push(character);
    }
    output
}

/// Renders a per-iteration user prompt.
pub fn build_prompt(state: &LoopState, task_content: &str, is_reflection: bool) -> String {
    build_prompt_for(state, task_content, is_reflection, false)
}

/// [`build_prompt`], for a model that calls `ralph_done` itself or, with
/// `by_agent`, for a coding agent GoshCoder drives. Such an agent runs its
/// own tools and has no `ralph_done`: the next iteration is started for it
/// when its turn ends, and it is told so instead of being told to call a
/// tool it does not have.
pub fn build_prompt_for(
    state: &LoopState,
    task_content: &str,
    is_reflection: bool,
    by_agent: bool,
) -> String {
    let max = max_suffix(state);
    let reflection_tag = if is_reflection { " | REFLECTION" } else { "" };
    let rule = "─".repeat(71);
    let mut prompt = format!(
        "{rule}\nRALPH LOOP: {} | Iteration {}{max}{reflection_tag}\n{rule}\n\n",
        state.name, state.iteration
    );
    if is_reflection {
        let instructions = if state.reflect_instructions.is_empty() {
            DEFAULT_REFLECT_INSTRUCTIONS
        } else {
            &state.reflect_instructions
        };
        prompt.push_str(instructions);
        prompt.push_str("\n\n---\n\n");
    }
    prompt.push_str(&format!(
        "## Current Task (from {})\n\n{task_content}\n\n---\n",
        state.task_file
    ));
    prompt.push_str("\n## Stale Prompt Guard\n\n");
    prompt.push_str(DEFAULT_STALE_PROMPT_GUARD);
    prompt.push_str(&format!(
        "\n\nReload state file `{}` before acting on this prompt.\n",
        state_file_from_task_file(&state.task_file)
    ));
    prompt.push_str("\n## Completion Gate\n\n");
    prompt.push_str(DEFAULT_COMPLETION_GATE);
    prompt.push_str("\n\n## Instructions\n\n");
    prompt.push_str(&format!(
        "You are in a Ralph loop (iteration {}{max}).\n\n",
        state.iteration
    ));
    let mut step = 1;
    if state.items_per_iteration > 0 {
        prompt.push_str(&format!(
            "**THIS ITERATION: process approximately {} items, then {}.**\n\n",
            state.items_per_iteration,
            if by_agent {
                "end your turn"
            } else {
                "call ralph_done"
            }
        ));
        prompt.push_str(&format!(
            "{step}. Work on the next ~{} items from your checklist\n",
            state.items_per_iteration
        ));
    } else {
        prompt.push_str(&format!("{step}. Continue working on the task\n"));
    }
    step += 1;
    prompt.push_str(&format!(
        "{step}. Update the task file ({}) with your progress\n",
        state.task_file
    ));
    step += 1;
    prompt.push_str(&format!(
        "{step}. When FULLY COMPLETE and the completion gate is satisfied, respond with: {COMPLETE_MARKER}\n"
    ));
    step += 1;
    if by_agent {
        prompt.push_str(&format!(
            "{step}. Otherwise, end your turn when this iteration's work is done: the next iteration is started for you (you have no ralph_done tool to call). If you cannot go on without the user, say why and end with: {BLOCKED_MARKER}\n"
        ));
    } else {
        prompt.push_str(&format!(
            "{step}. Otherwise, call the ralph_done tool to proceed to the next iteration\n"
        ));
    }
    prompt
}

/// Appends the active loop's immutable instructions to a base system prompt.
pub fn system_prompt_suffix(state: &LoopState) -> String {
    let iteration = if state.max_iterations > 0 {
        format!("{}/{}", state.iteration, state.max_iterations)
    } else {
        state.iteration.to_string()
    };
    let mut suffix = format!(
        "\n[RALPH LOOP - {} - Iteration {iteration}]\n\nYou are in a Ralph loop working on: {}\n",
        state.name, state.task_file
    );
    suffix.push_str(&format!(
        "- Before doing work, reload {} from the workspace directory; if status is completed, ignore the stale prompt and do not call ralph_done\n",
        state_file_from_task_file(&state.task_file)
    ));
    if state.items_per_iteration > 0 {
        suffix.push_str(&format!(
            "- Work on ~{} items this iteration\n",
            state.items_per_iteration
        ));
    }
    suffix.push_str("- Update the task file as you progress\n");
    suffix.push_str("- Preserve artifacts needed by final verification\n");
    suffix.push_str("- Record an exact, externally rerunnable final command before completion\n");
    suffix.push_str(&format!(
        "- When FULLY COMPLETE and externally rerunnable: {COMPLETE_MARKER}\n"
    ));
    suffix.push_str("- Otherwise, call the ralph_done tool to proceed to the next iteration");
    suffix
}

/// Produces the system prompt that should be supplied for the next model turn.
pub fn inject_system_prompt(base_system_prompt: &str, state: &LoopState) -> String {
    format!("{base_system_prompt}{}", system_prompt_suffix(state))
}

/// Tests an assistant message's text blocks for the exact completion marker.
pub fn has_complete_marker(message: &AssistantMessage) -> bool {
    message.content.iter().any(|block| {
        matches!(
            block,
            ContentBlock::Text(text) if text.text.contains(COMPLETE_MARKER)
        )
    })
}

/// Tests an assistant message's text blocks for the marker a driven agent
/// ends with when it cannot go on without the user.
pub fn has_blocked_marker(message: &AssistantMessage) -> bool {
    message.content.iter().any(|block| {
        matches!(
            block,
            ContentBlock::Text(text) if text.text.contains(BLOCKED_MARKER)
        )
    })
}

/// Tests arbitrary plain text for the exact completion marker.
pub fn contains_complete_marker(text: &str) -> bool {
    text.contains(COMPLETE_MARKER)
}

// ---------------------------------------------------------------------------
// Agent tools
// ---------------------------------------------------------------------------

/// A thread-safe destination for Ralph's follow-up prompts.
///
/// Tools hold this behind an [`Arc`], rather than borrowing a runtime-owned
/// queue, because [`agent::Tool`] executors must be `'static`, `Send`, and
/// `Sync`. [`agent::Agent`] implements this trait directly.
pub trait Queue: Send + Sync {
    /// Enqueues a message for the next agent turn.
    fn follow_up(&self, message: llm::Message);

    /// Reports whether steering or follow-up work is already queued.
    fn has_queued_messages(&self) -> bool;
}

/// An owned, shareable Ralph prompt queue.
pub type SharedQueue = Arc<dyn Queue>;

impl Queue for agent::Agent {
    fn follow_up(&self, message: llm::Message) {
        agent::Agent::follow_up(self, message);
    }

    fn has_queued_messages(&self) -> bool {
        agent::Agent::has_queued_messages(self)
    }
}

impl Queue for agent::WeakFollowUpQueue {
    fn follow_up(&self, message: llm::Message) {
        agent::WeakFollowUpQueue::follow_up(self, message);
    }

    fn has_queued_messages(&self) -> bool {
        agent::WeakFollowUpQueue::has_queued_messages(self)
    }
}

/// Returns the `ralph_start` model-facing agent tool.
///
/// The supplied store is cloned into the executor. Store clones share their
/// current-loop cache, so a `ralph_done` tool built from the same store sees a
/// loop started by this one.
#[must_use]
pub fn ralph_start(store: Store, queue: Option<SharedQueue>) -> agent::Tool {
    let mut tool = agent::Tool::new(
        START_TOOL_NAME,
        "Start Ralph Loop",
        "Start a long-running development loop with pacing and reflection controls. \
         Use when the task needs multiple iterations or paced multi-step execution; \
         avoid it for one-shot fixes. After starting, continue each finished iteration \
         with ralph_done unless the completion marker has been emitted.",
        start_tool_schema(),
        move |_cancellation, _call_id, parameters, _on_update| {
            execute_start_tool(&store, queue.as_ref(), &parameters)
        },
    );
    // Both tools mutate the same persisted loop state and inspect the queue.
    // Force a batch containing either tool to run in call order.
    tool.execution_mode = Some(agent::ToolExecutionMode::Sequential);
    tool
}

/// Returns the `ralph_done` model-facing agent tool.
#[must_use]
pub fn ralph_done(store: Store, queue: Option<SharedQueue>) -> agent::Tool {
    let mut tool = agent::Tool::new(
        DONE_TOOL_NAME,
        "Ralph Iteration Done",
        "Signal that the current Ralph loop iteration is complete and request the next one. \
         Call this after making real progress. Do not call it when there is no active loop, \
         when messages are already queued, or after emitting the completion marker.",
        done_tool_schema(),
        move |_cancellation, _call_id, _parameters, _on_update| {
            execute_done_tool(&store, queue.as_ref())
        },
    );
    tool.execution_mode = Some(agent::ToolExecutionMode::Sequential);
    tool
}

fn start_tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": "Loop name, e.g. refactor-auth"
            },
            "taskContent": {
                "type": "string",
                "description": "Task in markdown with goals and a checklist"
            },
            "maxIterations": {
                "type": "integer",
                "description": "Maximum iterations (default 50)"
            },
            "itemsPerIteration": {
                "type": "integer",
                "description": "Suggest N checklist items per turn (0 = no limit)"
            },
            "reflectEvery": {
                "type": "integer",
                "description": "Reflect every N iterations (0 = never)"
            }
        },
        "required": ["name", "taskContent"]
    })
}

fn done_tool_schema() -> Value {
    json!({"type": "object", "properties": {}})
}

fn execute_start_tool(
    store: &Store,
    queue: Option<&SharedQueue>,
    parameters: &BTreeMap<String, Value>,
) -> std::result::Result<agent::ToolResult, String> {
    let name = required_tool_string(parameters, "name")?;
    let task_content = required_tool_string(parameters, "taskContent")?;
    // Upstream `ralph_start` refuses an empty task rather than looping on a
    // placeholder, and a refusal the model can read beats a failed batch.
    if task_content.trim().is_empty() {
        return Ok(agent::ToolResult::text(
            "Cannot start a loop with an empty task.",
        ));
    }
    let options = LoopOptions {
        max_iterations: optional_tool_integer(parameters, "maxIterations")?,
        items_per_iteration: optional_tool_integer(parameters, "itemsPerIteration")?,
        reflect_every: optional_tool_integer(parameters, "reflectEvery")?,
    };

    match store.start(name, task_content, options) {
        Ok(state) => {
            if let Some(queue) = queue {
                queue.follow_up(user_message(build_prompt(&state, task_content, false)));
            }
            Ok(agent::ToolResult::text(format!(
                "Started loop {:?} (max {} iterations). Task file: {}",
                state.name, state.max_iterations, state.task_file
            )))
        }
        // A duplicate start is a no-op the model can recover from, rather
        // than an execution failure that ends its tool batch.
        Err(error @ RalphError::AlreadyActive(_)) => Ok(agent::ToolResult::text(error.to_string())),
        Err(error) => Err(error.to_string()),
    }
}

fn execute_done_tool(
    store: &Store,
    queue: Option<&SharedQueue>,
) -> std::result::Result<agent::ToolResult, String> {
    let Some(mut state) = store.current().map_err(|error| error.to_string())? else {
        return Ok(agent::ToolResult::text(
            "No active Ralph loop owned by this session.",
        ));
    };
    if state.status != LoopStatus::Active {
        return Ok(agent::ToolResult::text(
            "No active Ralph loop owned by this session.",
        ));
    }

    // A queued prompt already drives the next turn. Advancing in this batch
    // would produce two prompts and skip an iteration's work.
    if queue.is_some_and(|queue| queue.has_queued_messages()) {
        return Ok(agent::ToolResult::text(
            "Messages are already queued; skipping ralph_done.",
        ));
    }

    let previous = state.iteration;
    let advance = store
        .advance(&mut state)
        .map_err(|error| error.to_string())?;
    if advance.done {
        return Ok(agent::ToolResult {
            content: vec![ContentBlock::text(format!(
                "Max iterations ({}) reached; the loop has stopped.",
                state.max_iterations
            ))],
            terminate: true,
            ..agent::ToolResult::default()
        });
    }

    let task_content = match store.read_task(&state) {
        Ok(task_content) => task_content,
        Err(error) => {
            store
                .pause(&mut state)
                .map_err(|pause_error| pause_error.to_string())?;
            return Err(format!(
                "cannot read task file {}: {error}",
                state.task_file
            ));
        }
    };
    if let Some(queue) = queue {
        queue.follow_up(user_message_for_loop(
            build_prompt(&state, &task_content, advance.reflection),
            state.is_auto_owned(),
        ));
    }
    let reflection = if advance.reflection {
        " (reflection checkpoint)"
    } else {
        ""
    };
    Ok(agent::ToolResult::text(format!(
        "Iteration {previous} complete; iteration {} queued{reflection}.",
        state.iteration
    )))
}

fn required_tool_string<'a>(
    parameters: &'a BTreeMap<String, Value>,
    name: &str,
) -> std::result::Result<&'a str, String> {
    match parameters.get(name) {
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(format!("{name:?} must be a string")),
        None => Err(format!("{name:?} is required")),
    }
}

/// Parses the integer representation accepted by the agent's JSON-schema
/// preparation so direct tool callers get the same validation behavior.
fn optional_tool_integer(
    parameters: &BTreeMap<String, Value>,
    name: &str,
) -> std::result::Result<i64, String> {
    let Some(value) = parameters.get(name) else {
        return Ok(0);
    };
    if let Some(value) = value.as_i64() {
        return Ok(value);
    }
    if let Some(value) = value.as_u64() {
        return i64::try_from(value).map_err(|_| format!("{name:?} must be an integer"));
    }
    if let Some(value) = value.as_f64()
        && value.is_finite()
        && value.fract() == 0.0
        && (i64::MIN as f64..=i64::MAX as f64).contains(&value)
    {
        return Ok(value as i64);
    }
    if let Some(value) = value.as_str() {
        return value
            .parse::<i64>()
            .map_err(|_| format!("{name:?} must be an integer"));
    }
    Err(format!("{name:?} must be an integer"))
}

fn user_message(text: impl Into<String>) -> llm::Message {
    user_message_for_loop(text, false)
}

fn user_message_for_loop(text: impl Into<String>, auto_owned: bool) -> llm::Message {
    let mut msg = llm::UserMessage::text(text, now_millis()).with_internal_ralph_dispatch();
    if auto_owned {
        msg = msg.with_internal_auto_continuation();
    }
    llm::Message::User(msg)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

fn parse_start(arguments: &[String]) -> Result<RalphCommand> {
    let Some((name, rest)) = arguments.split_first() else {
        return Err(command_usage());
    };
    let name = checked_name(name)?;
    let mut options = LoopOptions::default();
    let mut task_words = Vec::new();
    let mut index = 0;
    let mut positional_only = false;

    while index < rest.len() {
        let argument = &rest[index];
        if positional_only {
            task_words.push(argument.clone());
            index += 1;
            continue;
        }
        if argument == "--" {
            positional_only = true;
            index += 1;
            continue;
        }
        let value = |flag: &str, index: &mut usize| -> Result<i64> {
            *index += 1;
            let value = rest.get(*index).ok_or_else(|| {
                RalphError::InvalidCommand(format!("{flag} needs an integer value"))
            })?;
            value.parse::<i64>().map_err(|_| {
                RalphError::InvalidCommand(format!("{flag} needs an integer value, got {value:?}"))
            })
        };
        match argument.as_str() {
            "--max-iterations" | "-n" => {
                options.max_iterations = value(argument, &mut index)?;
            }
            "--items-per-iteration" => {
                options.items_per_iteration = value(argument, &mut index)?;
            }
            "--reflect-every" => {
                options.reflect_every = value(argument, &mut index)?;
            }
            flag if flag.starts_with('-') => {
                return Err(RalphError::InvalidCommand(format!(
                    "unknown Ralph start option {flag:?}"
                )));
            }
            _ => task_words.push(argument.clone()),
        }
        index += 1;
    }

    let task_content = task_words.join(" ");
    if task_content.trim().is_empty() {
        return Err(RalphError::InvalidCommand(
            "usage: ralph start <name> <task> [--max-iterations N] [--items-per-iteration N] [--reflect-every N]"
                .to_owned(),
        ));
    }
    options.validate()?;
    Ok(RalphCommand::Start {
        name,
        task_content,
        options,
    })
}

fn parse_required_name(arguments: &[String]) -> Result<String> {
    let [name] = arguments else {
        return Err(command_usage());
    };
    checked_name(name)
}

fn parse_optional_name(arguments: &[String]) -> Result<Option<String>> {
    match arguments {
        [] => Ok(None),
        [name] => checked_name(name).map(Some),
        _ => Err(command_usage()),
    }
}

fn command_usage() -> RalphError {
    RalphError::InvalidCommand(
        "usage: ralph start|list|status|resume|stop|complete|archive|delete".to_owned(),
    )
}

fn split_command_line(input: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut token_started = false;

    let mut characters = input.trim().chars().peekable();
    while let Some(character) = characters.next() {
        if escaped {
            token.push(character);
            token_started = true;
            escaped = false;
            continue;
        }
        // Only before something it can escape: `C:\src\main.rs` is a path.
        if character == '\\'
            && characters
                .peek()
                .is_some_and(|next| matches!(next, '\'' | '"' | '\\') || next.is_whitespace())
        {
            escaped = true;
            token_started = true;
            continue;
        }
        if let Some(quote_character) = quote {
            if character == quote_character {
                quote = None;
            } else {
                token.push(character);
            }
            token_started = true;
            continue;
        }
        match character {
            '\'' | '"' => {
                quote = Some(character);
                token_started = true;
            }
            character if character.is_whitespace() => {
                if token_started {
                    tokens.push(std::mem::take(&mut token));
                    token_started = false;
                }
            }
            _ => {
                token.push(character);
                token_started = true;
            }
        }
    }
    if escaped {
        return Err(RalphError::InvalidCommand(
            "Ralph command ends with an escape".to_owned(),
        ));
    }
    if quote.is_some() {
        return Err(RalphError::InvalidCommand(
            "Ralph command has an unterminated quote".to_owned(),
        ));
    }
    if token_started {
        tokens.push(token);
    }
    Ok(tokens)
}

fn checked_name(name: &str) -> Result<String> {
    let sanitized = sanitize_name(name);
    if sanitized.is_empty() {
        return Err(RalphError::InvalidName(name.to_owned()));
    }
    Ok(sanitized)
}

fn max_suffix(state: &LoopState) -> String {
    if state.max_iterations > 0 {
        format!("/{}", state.max_iterations)
    } else {
        String::new()
    }
}

fn state_file_from_task_file(task_file: &str) -> String {
    task_file
        .strip_suffix(".md")
        .map(|stem| format!("{stem}.state.json"))
        .unwrap_or_else(|| format!("{task_file}.state.json"))
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn canonical_or_absolute(path: &Path) -> PathBuf {
    let absolute = absolute_path(path);
    absolute.canonicalize().unwrap_or(absolute)
}

fn now_timestamp() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(RalphError::UnsafePath(path.to_path_buf()));
    }
    if metadata.len() > MAX_RALPH_FILE_BYTES as u64 {
        return Err(RalphError::FileTooLarge {
            path: path.to_path_buf(),
            max_bytes: MAX_RALPH_FILE_BYTES,
        });
    }
    let mut file = File::open(path)?;
    let mut content = Vec::with_capacity(metadata.len() as usize);
    Read::by_ref(&mut file)
        .take(MAX_RALPH_FILE_BYTES as u64 + 1)
        .read_to_end(&mut content)?;
    if content.len() > MAX_RALPH_FILE_BYTES {
        return Err(RalphError::FileTooLarge {
            path: path.to_path_buf(),
            max_bytes: MAX_RALPH_FILE_BYTES,
        });
    }
    Ok(content)
}

fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    if content.len() > MAX_RALPH_FILE_BYTES {
        return Err(RalphError::FileTooLarge {
            path: path.to_path_buf(),
            max_bytes: MAX_RALPH_FILE_BYTES,
        });
    }
    let parent = path.parent().ok_or_else(|| {
        RalphError::InvalidState(format!("{} has no parent directory", path.display()))
    })?;
    let parent_metadata = fs::symlink_metadata(parent)?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        return Err(RalphError::UnsafePath(parent.to_path_buf()));
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || metadata.is_dir() => {
            return Err(RalphError::UnsafePath(path.to_path_buf()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| RalphError::InvalidState(format!("{} has no file name", path.display())))?;
    for _ in 0..32 {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let temporary = parent.join(format!(
            ".{}.{}.{}.{}.tmp",
            file_name.to_string_lossy(),
            process::id(),
            nanos,
            sequence
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let write_result = (|| -> Result<()> {
            file.write_all(content)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path)?;
            sync_directory(parent)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        return write_result;
    }
    Err(RalphError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a temporary Ralph file",
    )))
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> Result<()> {
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_: &Path) -> Result<()> {
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// R37-P1-09: Durable creation manifest persisted BEFORE `<loop>.md` and removed AFTER
/// `<loop>.state.json` so crashes between writing the task file and writing the state file
/// leave explicit transaction ownership evidence for deterministic cleanup.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RalphCreationManifest {
    tx_id: String,
    loop_name: String,
    #[serde(default)]
    loop_instance_id: String,
}

fn read_creation_manifest(path: &Path) -> Result<Option<RalphCreationManifest>> {
    match fs::read(path) {
        Ok(bytes) => {
            let manifest =
                serde_json::from_slice::<RalphCreationManifest>(&bytes).map_err(|e| {
                    RalphError::InvalidState(format!(
                        "corrupt Ralph creation manifest {}: {e}",
                        path.display()
                    ))
                })?;
            Ok(Some(manifest))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// R37-P0-09: Cross-process AND in-process mutex guard serializing all mutating Ralph store
/// operations for one workspace (stored in the system temp lock dir so `.ralph/` and Git working
/// trees remain completely clean!).
struct RalphStoreLockGuard {
    _file: File,
    _proc_guard: std::sync::MutexGuard<'static, ()>,
}

impl Drop for RalphStoreLockGuard {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

fn ralph_process_lock_for_key(key: &Path) -> &'static Mutex<()> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, &'static Mutex<()>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = lock(map);
    if let Some(&m) = guard.get(key) {
        return m;
    }
    let leaked: &'static Mutex<()> = Box::leak(Box::new(Mutex::new(())));
    guard.insert(key.to_path_buf(), leaked);
    leaked
}

fn verify_expected_owner_and_instance(
    state: &LoopState,
    expected_owner: Option<&str>,
    expected_loop_instance_id: Option<&str>,
) -> Result<()> {
    if let Some(want_owner) = expected_owner
        && state.owner_session_id != want_owner
    {
        return Err(RalphError::InvalidState(format!(
            "Ralph loop `{}` owner changed concurrently (expected `{want_owner:?}`; found `{:?}`); refusing stale mutation",
            state.name, state.owner_session_id
        )));
    }
    if let Some(want_inst) = expected_loop_instance_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && state.loop_instance_id.as_deref().map(str::trim) != Some(want_inst)
    {
        return Err(RalphError::InvalidState(format!(
            "Ralph loop `{}` instance changed concurrently (expected `{want_inst}`; found `{:?}`); refusing stale mutation",
            state.name, state.loop_instance_id
        )));
    }
    Ok(())
}

fn verify_persisted_matches_expected(
    persisted: &LoopState,
    expected: &LoopState,
    check_iteration: bool,
) -> Result<()> {
    if persisted.loop_instance_id != expected.loop_instance_id {
        return Err(RalphError::InvalidState(format!(
            "Ralph loop `{}` instance changed concurrently (expected `{:?}`; found `{:?}`); refusing stale write",
            expected.name, expected.loop_instance_id, persisted.loop_instance_id
        )));
    }
    if persisted.owner_session_id != expected.owner_session_id {
        return Err(RalphError::InvalidState(format!(
            "Ralph loop `{}` owner changed concurrently (expected `{:?}`; found `{:?}`); refusing stale write",
            expected.name, expected.owner_session_id, persisted.owner_session_id
        )));
    }
    if persisted.status != expected.status
        || (check_iteration && persisted.iteration != expected.iteration)
    {
        return Err(RalphError::InvalidState(format!(
            "Ralph loop `{}` state changed concurrently (expected {:?} iter {}; found {:?} iter {}); refusing stale write",
            expected.name,
            expected.status,
            expected.iteration,
            persisted.status,
            persisted.iteration
        )));
    }
    Ok(())
}

/// R39-P0-10: Verifies optional expected status and iteration under the Ralph store lock so
/// checked forward transitions reject loops whose status or iteration moved concurrently.
fn verify_expected_status_and_iteration(
    persisted: &LoopState,
    expected_status: Option<LoopStatus>,
    expected_iteration: Option<u64>,
) -> Result<()> {
    if let Some(want_status) = expected_status
        && persisted.status != want_status
    {
        return Err(RalphError::InvalidState(format!(
            "Ralph loop `{}` status changed concurrently (expected `{want_status:?}`; found `{:?}`); refusing stale mutation",
            persisted.name, persisted.status
        )));
    }
    if let Some(want_iter) = expected_iteration
        && persisted.iteration != want_iter
    {
        return Err(RalphError::InvalidState(format!(
            "Ralph loop `{}` iteration changed concurrently (expected {want_iter}; found {}); refusing stale mutation",
            persisted.name, persisted.iteration
        )));
    }
    Ok(())
}

fn lock_ralph_store_at(lock_path: &Path) -> Result<RalphStoreLockGuard> {
    let key = lock_path
        .parent()
        .and_then(|p| crate::tools::canonicalize(p).ok())
        .and_then(|p| lock_path.file_name().map(|n| p.join(n)))
        .unwrap_or_else(|| lock_path.to_path_buf());
    let proc_guard = lock(ralph_process_lock_for_key(&key));
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(lock_path)?;
    file.lock()?;
    Ok(RalphStoreLockGuard {
        _file: file,
        _proc_guard: proc_guard,
    })
}

#[cfg(test)]
thread_local! {
    static FAIL_AFTER_RALPH_TASK_WRITE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// R37-P1-09 test helper (thread-local): fails the next `Store::start_with_tx_id` right after
/// writing `<name>.md` and before writing `<name>.state.json`.
#[cfg(test)]
pub fn arm_fail_after_task_write_once_for_test() {
    FAIL_AFTER_RALPH_TASK_WRITE.with(|c| c.set(true));
}

#[cfg(test)]
type BeforeTxDeleteRemoveHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
static BEFORE_TX_DELETE_REMOVE_HOOK: OnceLock<Mutex<Option<BeforeTxDeleteRemoveHook>>> =
    OnceLock::new();

/// R37-P0-09 test helper: installs a one-shot hook executed inside `delete_if_created_by_tx`
/// right after verifying `created_by_tx_id` and BEFORE removing files (while still holding the
/// shared Ralph store lock!).
#[cfg(test)]
pub fn set_before_tx_delete_remove_hook(hook: Option<Box<dyn FnOnce() + Send>>) {
    let prev = std::mem::replace(
        &mut *lock(BEFORE_TX_DELETE_REMOVE_HOOK.get_or_init(|| Mutex::new(None))),
        hook,
    );
    drop(prev);
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        fs,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TestRoot(PathBuf);

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_store(label: &str) -> (Store, TestRoot, PathBuf, PathBuf) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("goshcoder-ralph-{label}-{}-{nonce}", process::id()));
        let config = root.join("agent");
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).expect("create test workspace");
        (
            Store::new(&workspace, "session-1"),
            TestRoot(root),
            config,
            workspace,
        )
    }

    fn text_assistant(text: &str) -> AssistantMessage {
        AssistantMessage {
            content: vec![ContentBlock::text(text)],
            ..AssistantMessage::default()
        }
    }

    #[derive(Default)]
    struct TestQueue {
        messages: Mutex<Vec<llm::Message>>,
        pending: AtomicBool,
    }

    impl Queue for TestQueue {
        fn follow_up(&self, message: llm::Message) {
            lock(&self.messages).push(message);
        }

        fn has_queued_messages(&self) -> bool {
            self.pending.load(Ordering::Acquire)
        }
    }

    impl TestQueue {
        fn prompts(&self) -> Vec<String> {
            lock(&self.messages)
                .iter()
                .filter_map(|message| match message {
                    llm::Message::User(message) => message.content.text().map(ToOwned::to_owned),
                    _ => None,
                })
                .collect()
        }

        fn set_pending(&self, pending: bool) {
            self.pending.store(pending, Ordering::Release);
        }
    }

    fn execute_agent_tool(
        tool: agent::Tool,
        parameters: BTreeMap<String, Value>,
    ) -> std::result::Result<agent::ToolResult, String> {
        (tool.execute)(
            agent::CancellationToken::default(),
            "test-call".to_owned(),
            parameters,
            Arc::new(|_| {}),
        )
    }

    fn agent_tool_text(result: &agent::ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(ContentBlock::plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn sanitizes_names_and_validates_options() {
        assert_eq!(sanitize_name("refactor-auth"), "refactor-auth");
        assert_eq!(sanitize_name("my loop"), "my_loop");
        assert_eq!(sanitize_name("a//b\\c"), "a_b_c");
        assert_eq!(sanitize_name("lots   of   spaces"), "lots_of_spaces");
        assert_eq!(sanitize_name("///"), "_");

        let (store, _root, _config, _workspace) = test_store("validation");
        assert!(matches!(
            store.start("", "task", LoopOptions::default()),
            Err(RalphError::InvalidName(_))
        ));
        assert!(matches!(
            store.start(
                "loop",
                "task",
                LoopOptions {
                    items_per_iteration: -1,
                    ..LoopOptions::default()
                }
            ),
            Err(RalphError::InvalidOptions(_))
        ));
    }

    #[test]
    fn start_persists_below_workspace_with_pi_style_fields() {
        let (store, _root, config, workspace) = test_store("start");
        let state = store
            .start(
                "my loop",
                "# Task\n\n- [ ] one",
                LoopOptions {
                    max_iterations: 5,
                    ..LoopOptions::default()
                },
            )
            .expect("start");

        assert_eq!(state.name, "my_loop");
        assert_eq!(state.status, LoopStatus::Active);
        assert_eq!(state.iteration, 1);
        assert_eq!(state.summary(), "my_loop: ▶ active (iteration 1/5)");
        // The store keeps canonical paths; the temp directory is a symlink on
        // macOS and an 8.3 short name on Windows, so compare like with like.
        let workspace = crate::tools::canonicalize(&workspace).expect("canonical workspace");
        assert!(
            store
                .state_path("my_loop", false)
                .unwrap()
                .starts_with(&workspace)
        );
        assert!(
            !store
                .state_path("my_loop", false)
                .unwrap()
                .starts_with(&config)
        );
        assert_eq!(
            fs::read_to_string(store.task_path("my_loop", false).unwrap()).expect("task"),
            "# Task\n\n- [ ] one"
        );

        let raw = fs::read(store.state_path("my_loop", false).unwrap()).expect("state");
        let json: serde_json::Value = serde_json::from_slice(&raw).expect("JSON state");
        for field in [
            "name",
            "taskFile",
            "iteration",
            "maxIterations",
            "itemsPerIteration",
            "reflectEvery",
            "status",
            "startedAt",
            "active",
        ] {
            assert!(json.get(field).is_some(), "missing {field}: {json}");
        }
        assert_eq!(json["status"], "active");
        assert_eq!(json["active"], true);
        assert!(state.task_file.starts_with(".ralph/"));
    }

    #[test]
    fn loads_a_go_workspace_local_ralph_state() {
        let (store, _root, _config, _workspace) = test_store("go-interop");
        let task_path = store.task_path("legacy", false).expect("task path");
        // The Go build created `.ralph` when it wrote these files; path
        // lookups deliberately no longer do that on this side.
        fs::create_dir_all(task_path.parent().expect("store dir")).expect("create .ralph");
        fs::write(&task_path, "# Task\n\nContinue the migration").expect("write task");
        let state_path = store.state_path("legacy", false).expect("state path");
        fs::write(
            state_path,
            r#"{
  "name": "legacy",
  "taskFile": ".ralph/legacy.md",
  "iteration": 3,
  "maxIterations": 10,
  "itemsPerIteration": 1,
  "reflectEvery": 0,
  "active": true,
  "status": "active",
  "startedAt": "2026-01-02T03:04:05Z",
  "lastReflectionAt": 0
}"#,
        )
        .expect("write Go-compatible state");

        let state = store
            .load("legacy", false)
            .expect("load state")
            .expect("state exists");

        assert_eq!(state.status, LoopStatus::Active);
        assert_eq!(state.task_file, ".ralph/legacy.md");
        assert_eq!(
            store.read_task(&state).expect("read Go-compatible task"),
            "# Task\n\nContinue the migration"
        );
    }

    #[test]
    fn default_template_and_legacy_active_state_work() {
        let (store, _root, _config, _workspace) = test_store("legacy");
        let state = store
            .start("template", "", LoopOptions::default())
            .expect("start template");
        assert!(
            store
                .read_task(&state)
                .expect("read template")
                .contains("## Checklist")
        );

        let path = store.state_path("legacy", false).expect("legacy path");
        fs::write(
            &path,
            format!(
                r#"{{"name":"legacy","taskFile":"{}","iteration":3,"maxIterations":10,"active":true}}"#,
                store.task_file("legacy", false).expect("task file")
            ),
        )
        .expect("write legacy state");
        let legacy = store
            .load("legacy", false)
            .expect("load legacy")
            .expect("legacy exists");
        assert_eq!(legacy.status, LoopStatus::Active);
        assert!(legacy.active);
        assert_eq!(legacy.reflect_instructions, DEFAULT_REFLECT_INSTRUCTIONS);
    }

    #[test]
    fn start_protects_paused_work_and_reuses_completed_name() {
        let (store, _root, _config, _workspace) = test_store("duplicate");
        let mut state = store
            .start("refactor", "the original task", LoopOptions::default())
            .expect("start");
        state.iteration = 7;
        store.pause(&mut state).expect("pause");

        let error = store
            .start("refactor", "a different task", LoopOptions::default())
            .expect_err("paused loop must be retained");
        assert!(matches!(error, RalphError::PausedLoop { iteration: 7, .. }));
        assert!(
            store
                .read_task(&state)
                .expect("original task")
                .contains("original")
        );

        store.complete(&mut state).expect("complete");
        let restarted = store
            .start("refactor", "second run", LoopOptions::default())
            .expect("completed name is reusable");
        assert_eq!(restarted.iteration, 1);
        assert_eq!(store.read_task(&restarted).expect("task"), "second run");
    }

    #[test]
    fn advances_reflects_completes_and_allows_unbounded_loops() {
        let (store, _root, _config, _workspace) = test_store("advance");
        let mut state = store
            .start(
                "loop",
                "task",
                LoopOptions {
                    max_iterations: 3,
                    reflect_every: 2,
                    ..LoopOptions::default()
                },
            )
            .expect("start");

        assert_eq!(
            store.advance(&mut state).expect("iteration two"),
            Advance {
                done: false,
                reflection: false
            }
        );
        assert_eq!(
            store.advance(&mut state).expect("iteration three"),
            Advance {
                done: false,
                reflection: true
            }
        );
        assert_eq!(state.last_reflection_at, 3);
        assert!(store.advance(&mut state).expect("max exceeded").done);
        assert_eq!(state.status, LoopStatus::Completed);
        assert!(!state.completed_at.is_empty());

        let mut unbounded = store
            .start(
                "unbounded",
                "task",
                LoopOptions {
                    max_iterations: -1,
                    ..LoopOptions::default()
                },
            )
            .expect("unbounded start");
        for _ in 0..5 {
            assert!(!store.advance(&mut unbounded).expect("advance").done);
        }
    }

    #[test]
    fn session_ownership_pause_resume_and_status_are_scoped() {
        let (owner, _root, _config, workspace) = test_store("ownership");
        let mut state = owner
            .start("loop", "task", LoopOptions::default())
            .expect("start");
        let other = Store::new(workspace, "session-2");
        assert!(other.current().expect("other current").is_none());
        assert!(owner.current().expect("owner current").is_some());

        owner.pause(&mut state).expect("pause");
        assert!(owner.current().expect("paused current").is_none());
        let resumed = owner.resume("loop").expect("resume");
        assert_eq!(resumed.status, LoopStatus::Active);
        assert_eq!(resumed.owner_session_id, "session-1");
        assert!(owner.status_line().expect("status line").contains("active"));
    }

    #[test]
    fn list_archive_and_delete_preserve_expected_files() {
        let (store, _root, _config, _workspace) = test_store("archive");
        for name in ["b-loop", "a-loop"] {
            let mut state = store
                .start(name, "task", LoopOptions::default())
                .expect("start");
            store.pause(&mut state).expect("pause");
        }
        let names = store
            .list(false)
            .expect("list")
            .into_iter()
            .map(|state| state.name)
            .collect::<Vec<_>>();
        assert_eq!(names, ["a-loop", "b-loop"]);

        store.archive("a-loop").expect("archive");
        assert!(store.load("a-loop", false).expect("load").is_none());
        let archived = store
            .load("a-loop", true)
            .expect("archived load")
            .expect("archive exists");
        assert_eq!(store.read_task(&archived).expect("archived task"), "task");
        assert!(store.task_path("a-loop", true).unwrap().exists());

        store.delete("b-loop").expect("delete");
        assert!(store.load("b-loop", false).expect("load").is_none());
        assert!(!store.task_path("b-loop", false).unwrap().exists());
    }

    #[test]
    fn prompts_system_injection_and_completion_marker_drive_turn_state() {
        let (store, _root, _config, _workspace) = test_store("prompts");
        let mut state = store
            .start(
                "loop",
                "# Task\n- [ ] one",
                LoopOptions {
                    max_iterations: 4,
                    items_per_iteration: 2,
                    ..LoopOptions::default()
                },
            )
            .expect("start");
        let prompt = build_prompt(&state, "# Task\n- [ ] one", false);
        for expected in [
            "RALPH LOOP: loop | Iteration 1/4",
            "## Current Task (from ",
            "COMPLETION GATE",
            "STALE PROMPT GUARD",
            "process approximately 2 items",
            COMPLETE_MARKER,
            "ralph_done",
        ] {
            assert!(prompt.contains(expected), "prompt omitted {expected:?}");
        }
        assert!(!prompt.contains("REFLECTION CHECKPOINT"));
        assert!(build_prompt(&state, "task", true).contains("REFLECTION CHECKPOINT"));

        let prepared = store
            .prepare_next_turn("base instructions", &text_assistant("still working"))
            .expect("prepare turn");
        assert!(!prepared.completed);
        assert!(prepared.system_prompt.starts_with("base instructions"));
        assert!(
            prepared
                .system_prompt
                .contains("[RALPH LOOP - loop - Iteration 1/4]")
        );
        assert!(prepared.system_prompt.contains("ralph_done"));

        let completed = store
            .prepare_next_turn(
                "base instructions",
                &text_assistant(&format!("done {COMPLETE_MARKER}")),
            )
            .expect("complete turn");
        assert!(completed.completed);
        assert_eq!(completed.system_prompt, "base instructions");
        assert_eq!(state.status, LoopStatus::Active);
        state = store.load("loop", false).expect("load").expect("loop");
        assert_eq!(state.status, LoopStatus::Completed);
        assert!(has_complete_marker(&text_assistant(COMPLETE_MARKER)));
        assert!(!has_complete_marker(&text_assistant("not yet")));
    }

    #[test]
    fn agent_queue_forwards_follow_ups_to_agent() {
        let agent = agent::Agent::new(agent::AgentOptions::default());
        let queue: SharedQueue = Arc::new(agent.clone());

        queue.follow_up(user_message("queued Ralph work"));

        assert!(queue.has_queued_messages());
        assert_eq!(agent.queued_message_count(), 1);
    }

    #[test]
    fn ralph_start_tool_validates_parameters_queues_prompt_and_is_sequential() {
        let (store, _root, _config, _workspace) = test_store("start-tool");
        let queue = Arc::new(TestQueue::default());
        let queue_handle: SharedQueue = queue.clone();
        let tools = store.tools(Some(queue_handle));

        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            [START_TOOL_NAME, DONE_TOOL_NAME]
        );
        assert!(tools.iter().all(|tool| {
            tool.execution_mode == Some(agent::ToolExecutionMode::Sequential)
                && tool.parameters.get("type") == Some(&Value::String("object".to_owned()))
        }));

        let start = tools
            .iter()
            .find(|tool| tool.name == START_TOOL_NAME)
            .expect("start tool")
            .clone();
        assert!(
            execute_agent_tool(start.clone(), BTreeMap::new())
                .expect_err("name and task are required")
                .contains("name")
        );
        assert!(
            execute_agent_tool(
                start.clone(),
                BTreeMap::from([
                    ("name".to_owned(), Value::String("loop".to_owned())),
                    ("taskContent".to_owned(), Value::String("task".to_owned())),
                    ("maxIterations".to_owned(), json!(1.5)),
                ]),
            )
            .expect_err("fractional iteration limit must be rejected")
            .contains("maxIterations")
        );
        assert!(
            execute_agent_tool(
                start.clone(),
                BTreeMap::from([
                    ("name".to_owned(), Value::String("loop".to_owned())),
                    ("taskContent".to_owned(), Value::String("task".to_owned())),
                    ("reflectEvery".to_owned(), json!(-1)),
                ]),
            )
            .expect_err("negative reflection interval must be rejected")
            .contains("reflect_every")
        );

        let result = execute_agent_tool(
            start.clone(),
            BTreeMap::from([
                ("name".to_owned(), Value::String("refactor auth".to_owned())),
                (
                    "taskContent".to_owned(),
                    Value::String("# Task\n- [ ] split handler".to_owned()),
                ),
                // Direct execution accepts the same integer string that the
                // agent's schema preparation coerces before invoking a tool.
                ("maxIterations".to_owned(), Value::String("4".to_owned())),
            ]),
        )
        .expect("start tool");
        assert_eq!(
            agent_tool_text(&result),
            format!(
                "Started loop \"refactor_auth\" (max 4 iterations). Task file: {}",
                store.task_file("refactor_auth", false).expect("task file")
            )
        );
        assert_eq!(queue.prompts().len(), 1);
        assert!(queue.prompts()[0].contains("RALPH LOOP: refactor_auth | Iteration 1/4"));
        assert_eq!(
            store
                .load("refactor_auth", false)
                .expect("load")
                .expect("state")
                .status,
            LoopStatus::Active
        );

        let duplicate = execute_agent_tool(
            start,
            BTreeMap::from([
                ("name".to_owned(), Value::String("refactor auth".to_owned())),
                ("taskContent".to_owned(), Value::String("task".to_owned())),
            ]),
        )
        .expect("duplicate start is a user-visible no-op");
        assert!(agent_tool_text(&duplicate).contains("already active"));
        assert_eq!(queue.prompts().len(), 1);
    }

    #[test]
    fn ralph_done_tool_skips_queued_work_then_advances_and_queues() {
        let (store, _root, _config, _workspace) = test_store("done-tool");
        let queue = Arc::new(TestQueue::default());
        let queue_handle: SharedQueue = queue.clone();
        let start = ralph_start(store.clone(), Some(queue_handle.clone()));
        let done = ralph_done(store.clone(), Some(queue_handle));
        execute_agent_tool(
            start,
            BTreeMap::from([
                ("name".to_owned(), Value::String("loop".to_owned())),
                (
                    "taskContent".to_owned(),
                    Value::String("# Task\n- [ ] one".to_owned()),
                ),
                ("maxIterations".to_owned(), json!(5)),
                ("reflectEvery".to_owned(), json!(1)),
            ]),
        )
        .expect("start");

        queue.set_pending(true);
        let skipped = execute_agent_tool(done.clone(), BTreeMap::new()).expect("queued work");
        assert_eq!(
            agent_tool_text(&skipped),
            "Messages are already queued; skipping ralph_done."
        );
        assert_eq!(
            store
                .load("loop", false)
                .expect("load")
                .expect("state")
                .iteration,
            1
        );

        queue.set_pending(false);
        let advanced = execute_agent_tool(done, BTreeMap::new()).expect("advance");
        assert_eq!(
            agent_tool_text(&advanced),
            "Iteration 1 complete; iteration 2 queued (reflection checkpoint)."
        );
        let prompts = queue.prompts();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains("RALPH LOOP: loop | Iteration 2/5 | REFLECTION"));
        assert!(prompts[1].contains("REFLECTION CHECKPOINT"));
    }

    #[test]
    fn ralph_done_tool_handles_absent_maxed_and_unreadable_loops() {
        let (store, _root, _config, _workspace) = test_store("done-terminal");
        let no_active = execute_agent_tool(ralph_done(store.clone(), None), BTreeMap::new())
            .expect("no active loop is a normal result");
        assert_eq!(
            agent_tool_text(&no_active),
            "No active Ralph loop owned by this session."
        );

        execute_agent_tool(
            ralph_start(store.clone(), None),
            BTreeMap::from([
                ("name".to_owned(), Value::String("maxed".to_owned())),
                ("taskContent".to_owned(), Value::String("task".to_owned())),
                ("maxIterations".to_owned(), json!(1)),
            ]),
        )
        .expect("start maxed loop");
        let terminal = execute_agent_tool(ralph_done(store.clone(), None), BTreeMap::new())
            .expect("max iteration result");
        assert!(terminal.terminate);
        assert_eq!(
            agent_tool_text(&terminal),
            "Max iterations (1) reached; the loop has stopped."
        );
        assert_eq!(
            store
                .load("maxed", false)
                .expect("load")
                .expect("state")
                .status,
            LoopStatus::Completed
        );

        let missing = store
            .start("missing-task", "task", LoopOptions::default())
            .expect("start missing-task loop");
        fs::remove_file(store.task_path(&missing.name, false).expect("task path"))
            .expect("remove task");
        let error = execute_agent_tool(ralph_done(store.clone(), None), BTreeMap::new())
            .expect_err("missing task must pause rather than spin");
        assert!(error.contains("cannot read task file"));
        assert_eq!(
            store
                .load(&missing.name, false)
                .expect("load")
                .expect("state")
                .status,
            LoopStatus::Paused
        );
    }

    #[test]
    fn advancing_to_a_missing_task_pauses_instead_of_spinning() {
        let (store, _root, _config, _workspace) = test_store("missing-task");
        let mut state = store
            .start("loop", "task", LoopOptions::default())
            .expect("start");
        fs::remove_file(store.task_path("loop", false).expect("task path")).expect("remove task");
        assert!(store.advance_to_next_prompt(&mut state).is_err());
        assert_eq!(state.status, LoopStatus::Paused);
        assert_eq!(
            store
                .load("loop", false)
                .expect("load")
                .expect("loop")
                .status,
            LoopStatus::Paused
        );
    }

    #[test]
    fn parser_accepts_cli_and_slash_forms_and_rejects_bad_input() {
        let command = parse_command(
            r##"/ralph start "refactor auth" "# Task split handler" --max-iterations 3 --items-per-iteration 2 --reflect-every 1"##,
        )
        .expect("parse slash command");
        assert_eq!(
            command,
            RalphCommand::Start {
                name: "refactor_auth".to_owned(),
                task_content: "# Task split handler".to_owned(),
                options: LoopOptions {
                    max_iterations: 3,
                    items_per_iteration: 2,
                    reflect_every: 1,
                },
            }
        );
        assert_eq!(
            parse_command_args(&["list".to_owned(), "--archived".to_owned()]).expect("list"),
            RalphCommand::List { archived: true }
        );
        assert_eq!(
            parse_command("ralph stop loop").expect("stop"),
            RalphCommand::Stop {
                name: Some("loop".to_owned())
            }
        );
        assert!(parse_command("/ralph start loop").is_err());
        assert!(parse_command(r#"/ralph start loop """#).is_err());
        assert!(parse_command("/ralph list --nope").is_err());
        assert!(parse_command("/ralph start loop task --reflect-every -1").is_err());
        assert!(parse_command("/ralph \"unterminated").is_err());
    }

    #[test]
    fn parsed_commands_execute_lifecycle_without_a_tui() {
        let (store, _root, _config, _workspace) = test_store("command-execution");
        let started = store
            .execute(parse_command("ralph start loop task --max-iterations 2").expect("parse"))
            .expect("execute");
        assert!(matches!(started, CommandResult::Started(_)));
        assert!(matches!(
            store
                .execute(parse_command("ralph status").expect("parse"))
                .expect("status"),
            CommandResult::Status(Some(_))
        ));
        assert!(matches!(
            store
                .execute(parse_command("ralph archive loop").expect("parse"))
                .expect_err("an active loop is not archived"),
            RalphError::ActiveLoop(name) if name == "loop"
        ));
        assert!(matches!(
            store
                .execute(parse_command("ralph stop").expect("parse"))
                .expect("stop"),
            CommandResult::Paused(state) if state.status == LoopStatus::Paused
        ));
        assert!(matches!(
            store
                .execute(parse_command("ralph status loop").expect("parse"))
                .expect("status of a paused loop"),
            CommandResult::Status(Some(state)) if state.status == LoopStatus::Paused
        ));
        assert!(matches!(
            store
                .execute(parse_command("ralph archive loop").expect("parse"))
                .expect("archive"),
            CommandResult::Archived(name) if name == "loop"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn task_symlinks_are_refused_and_atomic_writes_leave_no_temp_files() {
        let (store, _root, _config, _workspace) = test_store("safe-write");
        let state = store
            .start("loop", "safe task", LoopOptions::default())
            .expect("start");
        let task_path = store.task_path("loop", false).expect("task path");
        let outside =
            std::env::temp_dir().join(format!("goshcoder-ralph-outside-{}", process::id()));
        fs::write(&outside, "outside").expect("outside");
        fs::remove_file(&task_path).expect("remove task");
        std::os::unix::fs::symlink(&outside, &task_path).expect("link task");
        assert!(matches!(
            store.write_task(&state, "must not escape"),
            Err(RalphError::UnsafePath(_))
        ));
        assert_eq!(
            fs::read_to_string(&outside).expect("outside remains"),
            "outside"
        );
        fs::remove_file(&outside).expect("cleanup outside");

        fs::remove_file(&task_path).expect("remove symlink");
        store
            .write_task(&state, "replaced atomically")
            .expect("write task");
        assert!(matches!(
            store.write_task(&state, &"x".repeat(MAX_RALPH_FILE_BYTES + 1)),
            Err(RalphError::FileTooLarge { .. })
        ));
        let temp_files = fs::read_dir(store.storage_dir())
            .expect("storage")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(temp_files, 0);
    }

    #[test]
    fn read_paths_do_not_create_the_store_directory() {
        let (store, _root, _config, workspace) = test_store("read-only");
        assert!(store.list(false).expect("list").is_empty());
        assert!(store.list(true).expect("list archive").is_empty());
        assert!(store.load("missing", false).expect("load").is_none());
        assert!(store.current().expect("current").is_none());
        assert_eq!(store.status_line().expect("status line"), "");
        assert!(matches!(
            store.resume("missing"),
            Err(RalphError::NotFound(_))
        ));
        assert!(matches!(
            store.delete("missing"),
            Err(RalphError::NotFound(_))
        ));
        assert!(
            store
                .task_path("missing", true)
                .expect("task path")
                .ends_with("archive/missing.md")
        );
        assert!(
            !workspace.join(STORE_DIR).exists(),
            "reading loop state must not leave an empty .ralph behind"
        );

        store
            .start("loop", "task", LoopOptions::default())
            .expect("start");
        assert!(workspace.join(STORE_DIR).is_dir());
        assert!(store.list(true).expect("list archive").is_empty());
        assert!(!store.archive_dir().exists());
    }

    #[cfg(unix)]
    #[test]
    fn store_directory_modes_are_set_only_at_creation() {
        use std::os::unix::fs::PermissionsExt;

        let (store, _root, _config, workspace) = test_store("modes");
        let shared = workspace.join(STORE_DIR);
        fs::create_dir(&shared).expect("create .ralph");
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).expect("share .ralph");
        store
            .start("loop", "task", LoopOptions::default())
            .expect("start");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(
            mode(&shared),
            0o755,
            "an existing .ralph keeps the mode its owner chose"
        );
        store.stop(Some("loop")).expect("pause before archiving");
        store.archive("loop").expect("archive");
        assert_eq!(
            mode(&store.archive_dir()),
            0o700,
            "a directory Ralph creates is private"
        );
        let state_path = store.state_path("loop", true).expect("state path");
        assert_eq!(mode(&state_path), 0o600);
    }

    #[test]
    fn load_rejects_a_state_file_whose_name_disagrees_with_its_stem() {
        let (store, _root, _config, _workspace) = test_store("stem");
        store
            .start("real", "task", LoopOptions::default())
            .expect("start");
        let real_path = store.state_path("real", false).expect("state path");
        let impostor_path = store.state_path("impostor", false).expect("state path");
        fs::copy(&real_path, &impostor_path).expect("copy state");
        assert!(matches!(
            store.load("impostor", false),
            Err(RalphError::InvalidState(message)) if message.contains("impostor")
        ));
        let listed: Vec<String> = store
            .list(false)
            .expect("list")
            .into_iter()
            .map(|state| state.name)
            .collect();
        assert_eq!(listed, ["real"]);
    }

    fn loop_names(states: &[LoopState]) -> Vec<&str> {
        states.iter().map(|state| state.name.as_str()).collect()
    }

    fn status_of(store: &Store, name: &str) -> LoopStatus {
        store
            .load(name, false)
            .expect("load")
            .expect("loop exists")
            .status
    }

    #[test]
    fn a_continued_session_keeps_its_loop_and_other_sessions_leave_it_alone() {
        let (first, _root, _config, workspace) = test_store("restart");
        first
            .start("loop", "task", LoopOptions::default())
            .expect("start");

        // Continuing the session in a new process keeps the session id.
        let continued = Store::new(&workspace, "session-1");
        assert_eq!(
            continued
                .current()
                .expect("current")
                .map(|state| state.name),
            Some("loop".to_owned())
        );
        assert!(continued.active_elsewhere().expect("elsewhere").is_empty());

        let unrelated = Store::new(&workspace, "session-2");
        assert!(unrelated.current().expect("current").is_none());
        assert_eq!(
            loop_names(&unrelated.active_elsewhere().expect("elsewhere")),
            ["loop"]
        );
        assert_eq!(
            first
                .load("loop", false)
                .expect("load")
                .expect("loop")
                .owner_session_id,
            "session-1",
            "looking must not move ownership"
        );
    }

    #[test]
    fn a_session_switch_moves_the_store_with_it() {
        let (_store, _root, _config, workspace) = test_store("switch");
        let agent = agent::Agent::new(agent::AgentOptions::default());
        agent.set_session_id("first");
        let store = Store::for_session(&workspace, agent.session_id_source());
        let started = store
            .start("loop", "task", LoopOptions::default())
            .expect("start");
        assert_eq!(started.owner_session_id, "first");

        agent.set_session_id("second");
        assert!(
            store.current().expect("current").is_none(),
            "another session does not inherit the loop"
        );
        assert_eq!(
            store.resume("loop").expect("resume").owner_session_id,
            "second"
        );

        agent.set_session_id("first");
        assert!(
            store.current().expect("current").is_none(),
            "the former owner lets go once the loop moved"
        );
    }

    #[test]
    fn a_session_without_a_file_owns_loops_under_a_process_id() {
        let (_store, _root, _config, workspace) = test_store("ephemeral");
        let store = Store::new(&workspace, "");
        let expected = format!("ephemeral-{}", process::id());
        assert_eq!(store.session_id().as_deref(), Some(expected.as_str()));
        let started = store
            .start("loop", "task", LoopOptions::default())
            .expect("start");
        assert_eq!(started.owner_session_id, expected);
        assert!(store.current().expect("current").is_some());
    }

    #[test]
    fn cli_loops_are_unowned_until_one_session_claims_them() {
        let (_store, _root, _config, workspace) = test_store("claim");
        let cli = Store::detached(&workspace);
        assert_eq!(cli.session_id(), None);
        let started = cli
            .start("loop", "task", LoopOptions::default())
            .expect("start");
        assert!(started.owner_session_id.is_empty());
        let raw = fs::read(cli.state_path("loop", false).expect("path")).expect("state");
        let json: Value = serde_json::from_slice(&raw).expect("JSON");
        assert!(json.get("ownerSessionId").is_none(), "{json}");
        assert_eq!(
            cli.current().expect("current").map(|state| state.name),
            Some("loop".to_owned()),
            "the CLI reports the workspace's active loop"
        );

        let claimant = Store::new(&workspace, "session-1");
        assert!(claimant.current().expect("claim").is_some());
        assert_eq!(
            cli.load("loop", false)
                .expect("load")
                .expect("loop")
                .owner_session_id,
            "session-1",
            "a claim is written back"
        );
        let latecomer = Store::new(&workspace, "session-2");
        assert!(latecomer.current().expect("current").is_none());

        // Resuming from the CLI releases the loop for the next session.
        assert_eq!(
            cli.stop(Some("loop")).expect("pause").status,
            LoopStatus::Paused
        );
        let resumed = cli.resume("loop").expect("resume");
        assert_eq!(resumed.status, LoopStatus::Active);
        assert!(resumed.owner_session_id.is_empty());
        assert!(latecomer.current().expect("claim").is_some());
    }

    #[test]
    fn the_newest_owned_loop_wins_and_older_duplicates_pause() {
        let (store, _root, _config, workspace) = test_store("duplicates");
        for name in ["older", "newer"] {
            store
                .start(name, "task", LoopOptions::default())
                .expect("start");
        }
        // Two active loops for one session, as state from before activation
        // became exclusive can leave behind.
        let mut older = store.load("older", false).expect("load").expect("older");
        older.status = LoopStatus::Active;
        store.save(&mut older, false).expect("reactivate");
        for (name, seconds) in [("older", 1_000), ("newer", 2_000)] {
            fs::File::options()
                .write(true)
                .open(store.state_path(name, false).expect("path"))
                .expect("open state")
                .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(seconds))
                .expect("set time");
        }

        let continued = Store::new(&workspace, "session-1");
        assert_eq!(
            continued
                .current()
                .expect("current")
                .map(|state| state.name),
            Some("newer".to_owned())
        );
        assert_eq!(status_of(&continued, "older"), LoopStatus::Paused);
        assert_eq!(status_of(&continued, "newer"), LoopStatus::Active);
    }

    #[test]
    fn starting_or_resuming_pauses_only_this_sessions_other_loop() {
        let (store, _root, _config, workspace) = test_store("exclusive");
        let other = Store::new(&workspace, "session-2");
        other
            .start("theirs", "task", LoopOptions::default())
            .expect("start theirs");
        for name in ["first", "second"] {
            store
                .start(name, "task", LoopOptions::default())
                .expect("start");
        }
        assert_eq!(status_of(&store, "first"), LoopStatus::Paused);
        assert_eq!(status_of(&store, "second"), LoopStatus::Active);
        assert_eq!(
            status_of(&store, "theirs"),
            LoopStatus::Active,
            "another session's loop is not touched"
        );

        store.resume("first").expect("resume");
        assert_eq!(status_of(&store, "first"), LoopStatus::Active);
        assert_eq!(status_of(&store, "second"), LoopStatus::Paused);
        assert_eq!(status_of(&store, "theirs"), LoopStatus::Active);
    }

    #[test]
    fn stop_pauses_complete_finishes_and_resume_continues_at_the_next_iteration() {
        let (store, _root, _config, _workspace) = test_store("lifecycle");
        store
            .start(
                "loop",
                "task",
                LoopOptions {
                    max_iterations: 3,
                    reflect_every: 2,
                    ..LoopOptions::default()
                },
            )
            .expect("start");

        let paused = store.stop(None).expect("stop");
        assert_eq!((paused.status, paused.iteration), (LoopStatus::Paused, 1));
        assert!(store.current().expect("current").is_none());
        assert_eq!(
            store.stop(Some("loop")).expect("pausing again").status,
            LoopStatus::Paused
        );

        let resumed = store.resume("loop").expect("resume");
        assert_eq!((resumed.status, resumed.iteration), (LoopStatus::Active, 2));
        assert!(!is_reflection_iteration(&resumed));
        store.stop(None).expect("stop");
        let resumed = store.resume("loop").expect("resume");
        assert_eq!(resumed.iteration, 3);
        assert!(is_reflection_iteration(&resumed));
        assert_eq!(resumed.last_reflection_at, 3);

        store.stop(None).expect("stop");
        assert_eq!(
            store.resume("loop").expect("resume at the limit").iteration,
            3,
            "the last iteration is run again rather than skipped"
        );

        let finished = store.finish(None).expect("complete");
        assert_eq!(finished.status, LoopStatus::Completed);
        assert!(!finished.completed_at.is_empty());
        assert!(matches!(
            store.resume("loop"),
            Err(RalphError::CompletedLoop(_))
        ));
        assert!(matches!(
            store.stop(Some("loop")),
            Err(RalphError::CompletedLoop(_))
        ));
        assert!(matches!(
            store.finish(Some("loop")),
            Err(RalphError::CompletedLoop(_))
        ));
        assert!(matches!(store.stop(None), Err(RalphError::NoActiveLoop)));
    }

    #[test]
    fn resume_refuses_a_missing_or_empty_task_and_changes_nothing() {
        let (store, _root, _config, _workspace) = test_store("resume-task");
        store
            .start("target", "task", LoopOptions::default())
            .expect("start target");
        store.stop(None).expect("pause target");
        store
            .start("running", "task", LoopOptions::default())
            .expect("start running");
        let task_path = store.task_path("target", false).expect("task path");

        fs::write(&task_path, "  \n").expect("empty task");
        assert!(matches!(
            store.resume("target"),
            Err(RalphError::InvalidState(message)) if message.contains("empty")
        ));
        fs::remove_file(&task_path).expect("remove task");
        assert!(store.resume("target").is_err());

        let target = store.load("target", false).expect("load").expect("target");
        assert_eq!((target.status, target.iteration), (LoopStatus::Paused, 1));
        assert_eq!(status_of(&store, "running"), LoopStatus::Active);
        assert_eq!(
            store.current().expect("current").map(|state| state.name),
            Some("running".to_owned())
        );
    }

    #[test]
    fn the_start_tool_refuses_an_empty_task() {
        let (store, _root, _config, _workspace) = test_store("empty-task");
        let queue = Arc::new(TestQueue::default());
        let queue_handle: SharedQueue = queue.clone();
        let result = execute_agent_tool(
            ralph_start(store.clone(), Some(queue_handle)),
            BTreeMap::from([
                ("name".to_owned(), Value::String("loop".to_owned())),
                ("taskContent".to_owned(), Value::String(" \n ".to_owned())),
            ]),
        )
        .expect("a refusal the model can read");
        assert_eq!(
            agent_tool_text(&result),
            "Cannot start a loop with an empty task."
        );
        assert!(store.load("loop", false).expect("load").is_none());
        assert!(queue.prompts().is_empty());
    }

    #[test]
    fn status_stop_and_complete_take_an_optional_name() {
        assert_eq!(
            parse_command("ralph status").expect("status"),
            RalphCommand::Status { name: None }
        );
        assert_eq!(
            parse_command(r#"/ralph status "my loop""#).expect("status name"),
            RalphCommand::Status {
                name: Some("my_loop".to_owned())
            }
        );
        assert_eq!(
            parse_command("ralph pause").expect("pause"),
            RalphCommand::Stop { name: None }
        );
        assert_eq!(
            parse_command("ralph complete loop").expect("complete"),
            RalphCommand::Complete {
                name: Some("loop".to_owned())
            }
        );
        assert_eq!(
            parse_command("ralph finish").expect("finish"),
            RalphCommand::Complete { name: None }
        );
        assert!(parse_command("ralph status a b").is_err());
        assert!(parse_command("ralph complete a b").is_err());

        let (store, _root, _config, _workspace) = test_store("status-name");
        assert!(matches!(
            store.execute(RalphCommand::Status {
                name: Some("missing".to_owned())
            }),
            Err(RalphError::NotFound(_))
        ));
    }

    #[test]
    fn iteration_limits_enforce_exact_substantive_count_and_persisted_ceiling() {
        let (store, _root, _config, _workspace) = test_store("exact-limits");
        for limit in [1_i64, 2, 5, 50, 100, 500] {
            let name = format!("limit-{limit}");
            let mut state = store
                .start(
                    &name,
                    "# Task\n- [ ] work",
                    LoopOptions {
                        max_iterations: limit,
                        ..LoopOptions::default()
                    },
                )
                .expect("start");
            assert_eq!(state.iteration, 1);

            let mut executed = 0_u64;
            loop {
                // Substantive iteration `state.iteration` executes here.
                executed += 1;
                assert!(
                    state.iteration <= limit as u64,
                    "active iteration {} exceeded limit {limit}",
                    state.iteration
                );
                let adv = store.advance(&mut state).expect("advance");
                if adv.done {
                    break;
                }
            }
            assert_eq!(
                executed, limit as u64,
                "substantive iterations executed must equal max_iterations={limit}"
            );
            assert_eq!(state.status, LoopStatus::Completed);
            assert_eq!(
                state.iteration, limit as u64,
                "completed state.iteration must stay at {limit}, never {limit}+1"
            );

            let reloaded = store
                .load(&name, false)
                .expect("reload")
                .expect("persisted state");
            assert_eq!(reloaded.status, LoopStatus::Completed);
            assert_eq!(reloaded.iteration, limit as u64);
            assert_eq!(reloaded.max_iterations, limit);
        }
    }

    #[test]
    fn iteration_limits_hold_across_restart_ownership_transfer_and_interrupted_completion() {
        let (store, _root, _config, workspace) = test_store("limits-lifecycle");
        let mut state = store
            .start(
                "continuity",
                "# Task\n- [ ] work",
                LoopOptions {
                    max_iterations: 5,
                    ..LoopOptions::default()
                },
            )
            .expect("start");
        assert_eq!(state.iteration, 1);

        // Execute iteration 1 -> advance to 2.
        assert!(!store.advance(&mut state).expect("adv 1->2").done);
        assert_eq!(state.iteration, 2);

        // Context rotation / ownership transfer to a new session preserves exact iteration 2.
        let store_s2 = Store::new(workspace.clone(), "session-rotated");
        let state = store_s2
            .transfer_ownership("continuity", "session-rotated")
            .expect("transfer");
        assert_eq!(state.iteration, 2);
        assert_eq!(state.status, LoopStatus::Active);

        // Simulate crash/restart: reload fresh Store for the same session -> still iteration 2!
        let restarted = Store::new(workspace.clone(), "session-rotated");
        let mut state = restarted.current().expect("current").expect("active");
        assert_eq!(state.iteration, 2);

        // Advance through 3, 4, 5.
        assert!(!restarted.advance(&mut state).expect("2->3").done);
        assert!(!restarted.advance(&mut state).expect("3->4").done);
        assert!(!restarted.advance(&mut state).expect("4->5").done);
        assert_eq!(state.iteration, 5);

        // Interrupted completion claim at iteration 5: pause and resume must not push past 5.
        restarted
            .set_claimed_iteration(&mut state, Some(5))
            .expect("claim 5");
        restarted.pause(&mut state).expect("pause at 5");
        let mut resumed = restarted.resume("continuity").expect("resume at 5");
        assert_eq!(
            resumed.iteration, 5,
            "resuming at final iteration must re-run 5, never jump to 6"
        );
        assert_eq!(resumed.claimed_iteration, None);

        // Final advance completes at exact iteration 5 (never 6).
        let done = restarted.advance(&mut resumed).expect("5->done");
        assert!(done.done);
        assert_eq!(resumed.status, LoopStatus::Completed);
        assert_eq!(resumed.iteration, 5);
    }

    #[test]
    fn ralph_done_tool_terminates_at_exact_max_iterations_without_overshoot() {
        let (store, _root, _config, _workspace) = test_store("done-tool-exact");
        let queue = Arc::new(TestQueue::default());
        let queue_handle: SharedQueue = queue.clone();
        store
            .start(
                "exact-5",
                "# Task\n- [ ] work",
                LoopOptions {
                    max_iterations: 5,
                    ..LoopOptions::default()
                },
            )
            .expect("start");

        let mut terminated_on = None;
        for iter in 1..=5 {
            let result = execute_agent_tool(
                ralph_done(store.clone(), Some(queue_handle.clone())),
                BTreeMap::new(),
            )
            .expect("ralph_done");
            if result.terminate {
                terminated_on = Some(iter);
                break;
            }
        }
        assert_eq!(terminated_on, Some(5));
        assert_eq!(
            queue.prompts().len(),
            4,
            "iterations 2..=5 queued (4 follow-ups after initial iteration 1)"
        );
        let persisted = store.load("exact-5", false).expect("load").expect("state");
        assert_eq!(persisted.status, LoopStatus::Completed);
        assert_eq!(persisted.iteration, 5);
        assert_eq!(persisted.max_iterations, 5);
    }
}
