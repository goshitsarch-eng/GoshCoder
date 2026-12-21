//! Pi-compatible coding tools for a confined workspace.
//!
//! This module intentionally uses only the standard library plus the crate's
//! existing `serde_json` dependency.  It is self-contained so the runtime can
//! opt into it by adding `mod tools;` and constructing a [`Workspace`].
//!
//! ## Confinement model
//!
//! Filesystem tools reject lexical escapes, canonicalize the workspace root,
//! validate every existing path component, and reject symlinked components.
//! New parent directories are created one component at a time and checked
//! after creation.  That prevents ordinary traversal and symlink escapes.
//!
//! Rust's standard library does not expose descriptor-relative `openat` /
//! `O_NOFOLLOW` operations, so it cannot make this guarantee race-free
//! against a malicious concurrent process replacing a checked directory with
//! a symlink.  Run these tools in a workspace not writable by an untrusted
//! concurrent principal.  The Go implementation can use `os.Root` for that
//! stronger platform primitive; this is the closest dependency-free Rust
//! implementation.

use std::{
    collections::{BTreeMap, VecDeque},
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};
#[cfg(any(not(unix), test))]
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::agent::{self, CancellationToken};

/// pi's `DEFAULT_MAX_LINES` (`core/tools/truncate.ts`): the most lines a
/// `read` or `bash` result shows before its notice.
pub const MAX_OUTPUT_LINES: usize = 2_000;
/// pi's `DEFAULT_MAX_BYTES`: the most bytes a tool result shows before its
/// notice.
pub const MAX_OUTPUT_BYTES: usize = 50 * 1024;
/// Maximum bytes returned by one `read` invocation before its notice.
pub const MAX_READ_BYTES: usize = MAX_OUTPUT_BYTES;
/// Maximum bytes held for an exact `edit`.
pub const MAX_EDIT_BYTES: usize = 10 * 1024 * 1024;
/// Maximum bytes accepted from `git ls-files`; a longer list is truncated.
pub const MAX_CANDIDATE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum candidate paths a search inspects; the rest are dropped with a
/// notice rather than failing the whole search.
pub const MAX_CANDIDATE_FILES: usize = 100_000;
/// Maximum bytes read from a single file by `grep`.
pub const MAX_SEARCH_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum bytes shown from a matching source line.
pub const MAX_GREP_LINE_BYTES: usize = 2_000;
/// Maximum entries read from one directory listing.
pub const MAX_DIRECTORY_ENTRIES: usize = 10_000;
/// Maximum bytes rendered by a search or directory listing before its notice.
pub const MAX_LIST_OUTPUT_BYTES: usize = MAX_OUTPUT_BYTES;
/// Timeout of a `bash` call that names none.
///
/// Deliberate deviation: pi's `timeout` parameter has no default, so a
/// command that never ends runs until the user interrupts it. GoshCoder keeps
/// a two-minute ceiling for calls without `timeout`; a call that needs longer
/// says so with the parameter, which accepts up to [`MAX_BASH_TIMEOUT_SECONDS`].
pub const DEFAULT_BASH_TIMEOUT: Duration = Duration::from_secs(120);
/// pi's `MAX_TIMEOUT_MS / 1000` (`core/tools/bash.ts`), Node's largest timer.
pub const MAX_BASH_TIMEOUT_SECONDS: f64 = 2_147_483.647;
/// Environment variable that carries the command to Git Bash on Windows
/// (pi's `SHELL_COMMAND_ENV_VAR`, `utils/shell.ts`).
pub const SHELL_COMMAND_ENV_VAR: &str = "GOSHCODER_BASH_COMMAND";

const GIT_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_secs(2);
/// Drain grace once the whole process group is known dead: only a writer that
/// escaped the group can still hold the pipe, and it will not close it on our
/// account, so collect what is buffered and stop.
const KILLED_DRAIN_GRACE: Duration = Duration::from_millis(250);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MUTATION_WAIT_POLL: Duration = Duration::from_millis(25);
const MAX_CONTEXT_LINES: usize = 100;
const MAX_GLOB_PATTERN_CHARS: usize = 4_096;
const MAX_GLOB_ALTERNATIVES: usize = 256;
const MAX_REGEX_PATTERN_CHARS: usize = 4_096;
const MAX_REGEX_REPEAT: usize = 1_024;
const MAX_REGEX_STATES: usize = 8_192;
const MAX_REGEX_STEPS: usize = 20_000_000;
/// Longest destination-name prefix embedded in a temporary file name, so the
/// `.<name>.goshcoder-<nonce>.tmp` sibling stays under common 255-byte limits.
#[cfg(any(not(unix), test))]
const TEMP_NAME_PREFIX_BYTES: usize = 48;
#[cfg(unix)]
const SIGKILL: i32 = 9;
/// SIGSTOP's number on macOS (it is 19 on Linux, where it is not needed).
#[cfg(target_os = "macos")]
const SIGSTOP: i32 = 17;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

#[cfg(any(not(unix), test))]
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Serialises mutations of one file, mirroring pi's file-mutation-queue: a
/// `write` or `edit` that races another call for the same path waits for it,
/// so neither read-modify-write can overwrite the other's result. Different
/// files still proceed in parallel.
static FILE_MUTATIONS: FileMutationQueue = FileMutationQueue {
    busy: Mutex::new(Vec::new()),
    released: Condvar::new(),
};

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}

struct FileMutationQueue {
    busy: Mutex<Vec<PathBuf>>,
    released: Condvar,
}

/// Holds one path in the mutation queue until dropped.
struct FileMutationGuard {
    key: PathBuf,
}

impl FileMutationQueue {
    fn acquire(&self, key: PathBuf, cancellation: &CancellationToken) -> Result<FileMutationGuard> {
        let mut busy = self.busy.lock().unwrap_or_else(|error| error.into_inner());
        while busy.contains(&key) {
            // Poll instead of blocking indefinitely so a cancelled tool stops
            // queueing behind a slow mutation of the same file.
            check_cancelled(cancellation)?;
            let (guard, _) = self
                .released
                .wait_timeout(busy, MUTATION_WAIT_POLL)
                .unwrap_or_else(|error| error.into_inner());
            busy = guard;
        }
        busy.push(key.clone());
        Ok(FileMutationGuard { key })
    }

    fn release(&self, key: &Path) {
        let mut busy = self.busy.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(index) = busy.iter().position(|busy_key| busy_key == key) {
            busy.swap_remove(index);
        }
        self.released.notify_all();
    }
}

impl Drop for FileMutationGuard {
    fn drop(&mut self) {
        FILE_MUTATIONS.release(&self.key);
    }
}

/// Error returned by workspace construction and tool helpers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolError {
    message: String,
}

impl ToolError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn io(action: &str, path: &Path, error: io::Error) -> Self {
        Self::new(format!("{action} {}: {error}", path.display()))
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

/// Result type used by this module's public helpers.
pub type Result<T> = std::result::Result<T, ToolError>;

/// A workspace to which filesystem tool operations are confined.
///
/// `bash` intentionally remains an arbitrary-command tool: its working
/// directory is this root, but a shell command can access the user's wider
/// machine permissions.  Filesystem confinement applies to `read`, `write`,
/// `edit`, `grep`, `find`, `ls`, and `list`.
#[derive(Clone, Debug)]
pub struct Workspace {
    /// Canonical absolute workspace root.
    pub root: PathBuf,
    /// Per-command shell timeout. A zero duration selects
    /// [`DEFAULT_BASH_TIMEOUT`].
    pub bash_timeout: Duration,
}

impl Workspace {
    /// Creates a workspace rooted at an existing directory.
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let requested = root.as_ref();
        let canonical = canonicalize(requested)
            .map_err(|error| ToolError::io("resolve workspace", requested, error))?;
        let metadata = fs::metadata(&canonical)
            .map_err(|error| ToolError::io("inspect workspace", &canonical, error))?;
        if !metadata.is_dir() {
            return Err(ToolError::new(format!(
                "workspace {} is not a directory",
                requested.display()
            )));
        }

        Ok(Self {
            root: canonical,
            bash_timeout: DEFAULT_BASH_TIMEOUT,
        })
    }

    /// Returns the canonical workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Sets a shell timeout while retaining a fluent construction style.
    pub fn with_bash_timeout(mut self, timeout: Duration) -> Self {
        self.bash_timeout = timeout;
        self
    }

    /// Replaces the timeout used by [`Self::bash_tool`].
    pub fn set_bash_timeout(&mut self, timeout: Duration) {
        self.bash_timeout = timeout;
    }

    /// Returns pi's seven active built-in tools.
    pub fn all(&self) -> Vec<agent::Tool> {
        let mut tools = self.planning();
        tools.push(self.bash_tool());
        tools
    }

    /// Returns the six filesystem tools appropriate for planning mode.
    pub fn planning(&self) -> Vec<agent::Tool> {
        vec![
            self.read_tool(),
            self.write_tool(),
            self.edit_tool(),
            self.ls_tool(),
            self.grep_tool(),
            self.find_tool(),
        ]
    }

    /// Builds the `read` tool.
    pub fn read_tool(&self) -> agent::Tool {
        let workspace = self.clone();
        agent::Tool::new(
            "read",
            "Read",
            "Read the contents of a UTF-8 text file in the workspace. Output is truncated to 2000 lines or 50KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path, relative to the workspace root"},
                    "offset": {"type": "number", "description": "Line number to start reading from (1-indexed)"},
                    "limit": {"type": "number", "description": "Maximum number of lines to read"}
                },
                "required": ["path"]
            }),
            move |cancellation, _, parameters, _| {
                workspace
                    .run_read(&cancellation, &parameters)
                    .map(agent::ToolResult::text)
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// Builds the `write` tool.
    pub fn write_tool(&self) -> agent::Tool {
        let workspace = self.clone();
        agent::Tool::new(
            "write",
            "Write",
            "Write content to a file in the workspace, creating parent directories as needed. Overwrites an existing file.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path, relative to the workspace root"},
                    "content": {"type": "string", "description": "Full file content to write"}
                },
                "required": ["path", "content"]
            }),
            move |cancellation, _, parameters, _| {
                workspace
                    .run_write(&cancellation, &parameters)
                    .map(|outcome| agent::ToolResult {
                        details: Some(json!({
                            "gitProvenance": {
                                "path": outcome.path,
                                "preFingerprint": outcome.pre_fingerprint,
                                "preExisted": outcome.pre_existed,
                                "postFingerprint": outcome.post_fingerprint,
                            }
                        })),
                        ..agent::ToolResult::text(outcome.text)
                    })
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// Builds the `edit` tool.
    pub fn edit_tool(&self) -> agent::Tool {
        let workspace = self.clone();
        let mut tool = agent::Tool::new(
            "edit",
            "Edit",
            // pi's schema and wording (`core/tools/edit.ts`). The legacy
            // `old_text`/`new_text` and `oldText`/`newText` arguments are
            // still accepted, as pi's `prepareEditArguments` does, so older
            // GoshCoder sessions and models that send one edit keep working.
            "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path to the file to edit, relative to the workspace root"},
                    "edits": {
                        "type": "array",
                        "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "oldText": {"type": "string", "description": "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call."},
                                "newText": {"type": "string", "description": "Replacement text for this targeted edit."}
                            },
                            "required": ["oldText", "newText"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }),
            move |cancellation, _, parameters, _| {
                workspace
                    .run_edit(&cancellation, &parameters)
                    .map(|outcome| agent::ToolResult {
                        details: Some(json!({
                            "diff": outcome.diff,
                            "firstChangedLine": outcome.first_changed_line,
                            "gitProvenance": {
                                "path": outcome.path,
                                "preFingerprint": outcome.pre_fingerprint,
                                "preExisted": true,
                                "postFingerprint": outcome.post_fingerprint,
                            }
                        })),
                        ..agent::ToolResult::text(outcome.text)
                    })
                    .map_err(|error| error.to_string())
            },
        );
        tool.prepare_arguments = Some(std::sync::Arc::new(prepare_edit_arguments));
        tool
    }

    /// Builds the legacy `list` alias. It is not included in [`Self::all`];
    /// pi's active seven-tool set calls this capability `ls`.
    pub fn list_tool(&self) -> agent::Tool {
        let workspace = self.clone();
        agent::Tool::new(
            "list",
            "List",
            "List the entries of a directory in the workspace. Directories are suffixed with '/'.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory path, relative to the workspace root. Defaults to the root."}
                }
            }),
            move |cancellation, _, parameters, _| {
                workspace
                    .run_list(&cancellation, &parameters, None)
                    .map(agent::ToolResult::text)
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// Builds pi's `ls` tool.
    pub fn ls_tool(&self) -> agent::Tool {
        let workspace = self.clone();
        agent::Tool::new(
            "ls",
            "ls",
            "List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory to list (default: current directory)"},
                    "limit": {"type": "number", "description": "Maximum number of entries (default: 500)"}
                }
            }),
            move |cancellation, _, parameters, _| {
                let limit = positive_limit(&parameters, "limit", 500, MAX_DIRECTORY_ENTRIES);
                workspace
                    .run_list(&cancellation, &parameters, Some(limit))
                    .map(agent::ToolResult::text)
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// Builds the `grep` tool.
    pub fn grep_tool(&self) -> agent::Tool {
        let workspace = self.clone();
        agent::Tool::new(
            "grep",
            "grep",
            "Search file contents for a regex or literal string. Returns matching lines with file paths relative to the search path and line numbers. Respects .gitignore in git workspaces. Output is limited to 100 matches by default.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Search pattern (regex or literal string)"},
                    "path": {"type": "string", "description": "Directory or file to search (default: current directory)"},
                    "glob": {"type": "string", "description": "Filter files by glob pattern relative to path, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth"},
                    "ignoreCase": {"type": "boolean", "description": "Case-insensitive search"},
                    "literal": {"type": "boolean", "description": "Treat pattern as a literal string"},
                    "context": {"type": "number", "description": "Lines before and after each match"},
                    "limit": {"type": "number", "description": "Maximum matches (default: 100)"}
                },
                "required": ["pattern"]
            }),
            move |cancellation, _, parameters, _| {
                workspace
                    .run_grep(&cancellation, &parameters)
                    .map(agent::ToolResult::text)
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// Builds the `find` tool.
    pub fn find_tool(&self) -> agent::Tool {
        let workspace = self.clone();
        agent::Tool::new(
            "find",
            "find",
            "Search for files by glob pattern. Returns paths relative to the search directory and respects .gitignore. Output is limited to 1000 results by default.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob pattern such as '*.rs' or 'src/**/*.rs'"},
                    "path": {"type": "string", "description": "Directory or file to search (default: current directory)"},
                    "limit": {"type": "number", "description": "Maximum results (default: 1000)"}
                },
                "required": ["pattern"]
            }),
            move |cancellation, _, parameters, _| {
                workspace
                    .run_find(&cancellation, &parameters)
                    .map(agent::ToolResult::text)
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// Builds the `bash` tool.
    pub fn bash_tool(&self) -> agent::Tool {
        let workspace = self.clone();
        agent::Tool::new(
            "bash",
            "Bash",
            // pi's wording (`core/tools/bash.ts`), except that a call without
            // `timeout` stops after DEFAULT_BASH_TIMEOUT (see there).
            "Execute a bash command in the workspace. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Commands stop after 120 seconds unless you provide a timeout in seconds.",
            json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Bash command to execute"},
                    "timeout": {"type": "number", "description": "Timeout in seconds (optional, default 120)"}
                },
                "required": ["command"]
            }),
            move |cancellation, _, parameters, _| {
                workspace
                    .run_bash_result(&cancellation, &parameters)
                    .map_err(|error| error.to_string())
            },
        )
    }

    /// pi's text `read` (`core/tools/read.ts`): the file is streamed and only
    /// the lines that can be shown are kept, so any line of a file of any size
    /// is reachable through `offset` without loading the file. Deviations:
    /// CRLF line breaks are shown as LF (as `edit` matches them), and a
    /// selected line that is not UTF-8 is an error rather than lossy text.
    fn run_read(
        &self,
        cancellation: &CancellationToken,
        parameters: &BTreeMap<String, Value>,
    ) -> Result<String> {
        check_cancelled(cancellation)?;
        let requested = required_string(parameters, "path")?;
        let relative = self.resolve(requested)?;
        let display = self.display(&relative);
        let file = self.open_regular_file(&relative)?;

        let offset = number_param(parameters, "offset", 1).max(1) as usize;
        let start = offset - 1;
        // A missing, null or non-positive limit reads to the end, as before.
        let user_limit = usize::try_from(number_param(parameters, "limit", 0))
            .ok()
            .filter(|limit| *limit > 0);
        let selection = select_lines(file, start, user_limit, cancellation)
            .map_err(|error| ToolError::io("read file", &self.root.join(&relative), error))?;
        if start >= selection.total_lines {
            return Err(ToolError::new(format!(
                "Offset {offset} is beyond end of file ({} lines total)",
                selection.total_lines
            )));
        }

        let lines = selection
            .lines
            .iter()
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect::<Vec<_>>();
        let truncation = truncate_head(&lines, MAX_OUTPUT_LINES, MAX_READ_BYTES);
        // Stored lines past what is shown may be cut mid-character; only the
        // shown ones must be text.
        if selection
            .lines
            .iter()
            .take(truncation.output_lines)
            .any(|line| std::str::from_utf8(line).is_err())
        {
            return Err(ToolError::new(format!("{display} is not valid UTF-8 text")));
        }
        let total = selection.total_lines;
        if truncation.first_line_exceeds_limit {
            return Ok(format!(
                "[Line {offset} is {}, exceeds {} limit. Use bash: sed -n '{offset}p' {display} | head -c {MAX_READ_BYTES}]",
                format_size(selection.first_line_bytes),
                format_size(MAX_READ_BYTES)
            ));
        }
        if let Some(by) = truncation.truncated_by {
            let end = offset + truncation.output_lines.max(1) - 1;
            let limit_note = match by {
                TruncatedBy::Lines => String::new(),
                TruncatedBy::Bytes => format!(" ({} limit)", format_size(MAX_READ_BYTES)),
            };
            return Ok(format!(
                "{}\n\n[Showing lines {offset}-{end} of {total}{limit_note}. Use offset={} to continue.]",
                truncation.content,
                end + 1
            ));
        }
        if let Some(limit) = user_limit {
            let shown_end = start.saturating_add(limit).min(total);
            if shown_end < total {
                return Ok(format!(
                    "{}\n\n[{} more lines in file. Use offset={} to continue.]",
                    truncation.content,
                    total - shown_end,
                    shown_end + 1
                ));
            }
        }
        Ok(truncation.content)
    }

    fn run_write(
        &self,
        cancellation: &CancellationToken,
        parameters: &BTreeMap<String, Value>,
    ) -> Result<WriteOutcome> {
        check_cancelled(cancellation)?;
        let requested = required_string(parameters, "path")?;
        let content = required_string(parameters, "content")?;
        let relative = self.resolve(requested)?;
        let _mutation = FILE_MUTATIONS.acquire(self.mutation_key(&relative), cancellation)?;
        let abs_path = self.root.join(&relative);
        // R8-16 + R9-12: Sample BOTH pre-edit identity/bytes/fingerprint AND inherited
        // permissions from ONE opened file handle (or represent expected absence explicitly so
        // `write_file_atomic` uses atomic `create_new(true)` instead of overwriting an externally
        // created file!).
        self.check_mutation_target(&relative, &abs_path)?;
        let target_snap = read_single_handle_pre_mutation(&abs_path, None)?;
        let pre_existed = target_snap.existed();
        let pre_fingerprint = target_snap.pre_fingerprint().to_owned();
        let post_exec =
            self.write_file_atomic(&relative, content.as_bytes(), &target_snap, cancellation)?;
        let post_fingerprint =
            crate::git_auto::compute_bytes_fingerprint_with_mode(content.as_bytes(), post_exec);
        Ok(WriteOutcome {
            text: format!(
                "Wrote {} bytes to {}",
                content.len(),
                self.display(&relative)
            ),
            path: abs_path.to_string_lossy().into_owned(),
            pre_fingerprint,
            pre_existed,
            post_fingerprint,
        })
    }

    /// Identifies a file for the mutation queue the way pi does: by its real
    /// path when it exists, else by the resolved path it will be created at.
    fn mutation_key(&self, relative: &Path) -> PathBuf {
        let absolute = self.root.join(relative);
        canonicalize(&absolute).unwrap_or(absolute)
    }

    /// pi's `edit` (`core/tools/edit.ts`, `edit-diff.ts`): every edit is
    /// matched against the original file, exactly or after pi's fuzzy
    /// normalisation, and the replacements are spliced into the original
    /// text so untouched lines keep their own line endings (#11751).
    fn run_edit(
        &self,
        cancellation: &CancellationToken,
        parameters: &BTreeMap<String, Value>,
    ) -> Result<EditOutcome> {
        check_cancelled(cancellation)?;
        let requested = required_string(parameters, "path")?;
        let edits = edit_arguments(parameters)?;

        let relative = self.resolve(requested)?;
        let display = self.display(&relative);
        let _mutation = FILE_MUTATIONS.acquire(self.mutation_key(&relative), cancellation)?;
        let abs_path = self.root.join(&relative);
        self.check_mutation_target(&relative, &abs_path)?;
        // R8-16 + R9-12: Read BOTH pre-edit content/fingerprint, inode identity, AND inherited
        // permissions from ONE opened File handle so concurrent replacements/chmod races fail closed!
        let (bytes, target_snap) =
            read_single_handle_edit_source(&abs_path, &display, MAX_EDIT_BYTES, cancellation)?;
        let pre_fingerprint = target_snap.pre_fingerprint().to_owned();
        let raw_content = decode_text(&bytes, false, &display)?;

        // The model never includes an invisible BOM in oldText and writes LF
        // whatever the file uses, so matching runs on BOM-less LF text.
        let (bom, content) = split_bom(&raw_content);
        let normalized = normalize_to_lf(content);
        let applied = apply_edits_to_normalized_content(&normalized, &edits, &display)?;
        check_cancelled(cancellation)?;
        let diff = edit_diff(&applied.base_content, &applied.replacements);

        // Without any CR the original already is the normalized text.
        let spliced = if content == normalized {
            applied.new_content
        } else {
            apply_replacements_to_original(content, &applied.replacements)
        };
        let mut restored = String::with_capacity(bom.len() + spliced.len());
        restored.push_str(bom);
        restored.push_str(&spliced);
        let post_exec =
            self.write_file_atomic(&relative, restored.as_bytes(), &target_snap, cancellation)?;
        let post_fingerprint =
            crate::git_auto::compute_bytes_fingerprint_with_mode(restored.as_bytes(), post_exec);
        Ok(EditOutcome {
            text: format!(
                "Successfully replaced {} block(s) in {display}.",
                edits.len()
            ),
            diff: diff.text,
            first_changed_line: diff.first_changed_line,
            path: abs_path.to_string_lossy().into_owned(),
            pre_fingerprint,
            post_fingerprint,
        })
    }

    fn run_list(
        &self,
        cancellation: &CancellationToken,
        parameters: &BTreeMap<String, Value>,
        limit: Option<usize>,
    ) -> Result<String> {
        check_cancelled(cancellation)?;
        let requested = optional_string(parameters, "path")?.unwrap_or(".");
        let relative = if requested.is_empty() {
            PathBuf::from(".")
        } else {
            self.resolve(requested)?
        };
        let absolute = self.existing_path(&relative)?;
        let metadata = fs::symlink_metadata(&absolute)
            .map_err(|error| ToolError::io("inspect directory", &absolute, error))?;
        if !metadata.is_dir() {
            return Err(ToolError::new(format!(
                "{} is not a directory",
                self.display(&relative)
            )));
        }

        let (mut entries, overflowed) =
            read_directory_entries(&absolute, MAX_DIRECTORY_ENTRIES, cancellation)?;
        entries.sort();
        if entries.is_empty() {
            return Ok("(empty directory)".to_owned());
        }

        let reached_limit = match limit {
            Some(entry_limit) if entries.len() > entry_limit => {
                entries.truncate(entry_limit);
                Some(entry_limit)
            }
            _ => None,
        };
        let mut output = render_lines(&entries, MAX_LIST_OUTPUT_BYTES);
        if let Some(entry_limit) = reached_limit {
            output.push_str(&format!("\n\n[{entry_limit} entries limit reached]"));
        } else if overflowed {
            output.push_str(&format!(
                "\n\n[{} has more than {MAX_DIRECTORY_ENTRIES} entries; only {MAX_DIRECTORY_ENTRIES} were listed]",
                self.display(&relative)
            ));
        }
        Ok(output)
    }

    fn run_grep(
        &self,
        cancellation: &CancellationToken,
        parameters: &BTreeMap<String, Value>,
    ) -> Result<String> {
        check_cancelled(cancellation)?;
        let pattern = required_string(parameters, "pattern")?;
        if pattern.is_empty() {
            return Err(ToolError::new("pattern is required"));
        }
        let ignore_case = bool_param(parameters, "ignoreCase", false)?;
        let literal = bool_param(parameters, "literal", false)?;
        let expression = if literal {
            SearchRegex::literal(pattern, ignore_case)?
        } else {
            SearchRegex::compile(pattern, ignore_case)?
        };

        let requested = optional_string(parameters, "path")?.unwrap_or(".");
        let search_root = if requested.is_empty() {
            PathBuf::from(".")
        } else {
            self.resolve(requested)?
        };
        let candidates = self.candidate_files(cancellation, &search_root)?;
        let root_is_file = candidates.files.len() == 1 && candidates.files[0] == search_root;
        let glob = optional_string(parameters, "glob")?
            .filter(|value| !value.is_empty())
            .map(compile_path_filter)
            .transpose()?;
        let match_limit = positive_limit(parameters, "limit", 100, MAX_CANDIDATE_FILES);
        let context = number_param(parameters, "context", 0).max(0) as usize;
        let context = context.min(MAX_CONTEXT_LINES);

        let mut output = BoundedText::new(MAX_LIST_OUTPUT_BYTES);
        let mut matches = 0usize;
        let mut limit_reached = false;
        let mut skipped_large = 0usize;
        let mut skipped_hard = 0usize;
        let candidate_notice = candidate_truncation_notice(candidates.truncated);
        'files: for candidate in candidates.files {
            check_cancelled(cancellation)?;
            // pi prints paths relative to `path` (a file search prints the
            // file name), and `glob` is matched against that same form, as
            // ripgrep roots globs at its working directory (#11807).
            let shown = if root_is_file {
                candidate
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| candidate.clone())
            } else {
                relative_to_search(&candidate, &search_root)
            };
            let display = match path_to_slash(&shown) {
                Ok(display) => display,
                Err(_) => continue,
            };
            if glob.as_ref().is_some_and(|glob| !glob.is_match(&display)) {
                continue;
            }

            let (bytes, truncated) =
                match self.read_limited(&candidate, MAX_SEARCH_FILE_BYTES, cancellation) {
                    Ok(read) => read,
                    // Candidate enumeration is best effort: a removed,
                    // unreadable, special, or symlinked file must not abort
                    // an otherwise useful search.
                    Err(_) => continue,
                };
            if truncated {
                skipped_large += 1;
                continue;
            }
            // A NUL marks a binary file, which ripgrep also skips silently.
            if bytes.contains(&0) {
                continue;
            }
            let text = match decode_text(&bytes, false, &display) {
                Ok(text) => text,
                Err(_) => continue,
            };
            let normalized = text.replace("\r\n", "\n");
            let lines = normalized.split('\n').collect::<Vec<_>>();

            for (index, line) in lines.iter().enumerate() {
                if index % 256 == 0 {
                    check_cancelled(cancellation)?;
                }
                match expression.is_match(line, cancellation) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    // One line too long to search (a minified bundle) does
                    // not lose what the other files have.
                    Err(_) => {
                        check_cancelled(cancellation)?;
                        skipped_hard += 1;
                        continue 'files;
                    }
                }
                if matches >= match_limit {
                    // Only another match proves the limit cut results off.
                    limit_reached = true;
                    break 'files;
                }
                matches += 1;
                let start = index.saturating_sub(context);
                let end = index
                    .saturating_add(context)
                    .min(lines.len().saturating_sub(1));
                for (row, source_line) in lines
                    .iter()
                    .enumerate()
                    .take(end.saturating_add(1))
                    .skip(start)
                {
                    let separator = if row == index { ':' } else { '-' };
                    let mut value = (*source_line).to_owned();
                    if value.len() > MAX_GREP_LINE_BYTES {
                        value = clip_utf8(&value, MAX_GREP_LINE_BYTES);
                        value.push('…');
                    }
                    output.push_line(&format!(
                        "{display}{separator}{}{separator} {value}",
                        row + 1
                    ));
                }
            }
        }
        let mut notices = Vec::new();
        if limit_reached {
            notices.push(format!(
                "{match_limit} matches limit reached. Use limit={} for more, or refine pattern",
                match_limit.saturating_mul(2)
            ));
        }
        if skipped_large > 0 {
            notices.push(format!(
                "{skipped_large} file(s) over {} were not searched; use bash (rg or grep) for them",
                format_size(MAX_SEARCH_FILE_BYTES)
            ));
        }
        if skipped_hard > 0 {
            notices.push(format!(
                "{skipped_hard} file(s) have a line too long for this pattern and were not searched to the end; use bash (rg or grep) for them"
            ));
        }
        let notice = if notices.is_empty() {
            String::new()
        } else {
            format!("\n\n[{}]", notices.join(". "))
        };
        if matches == 0 {
            Ok(format!("No matches found{notice}{candidate_notice}"))
        } else {
            Ok(output.finish() + &notice + &candidate_notice)
        }
    }

    fn run_find(
        &self,
        cancellation: &CancellationToken,
        parameters: &BTreeMap<String, Value>,
    ) -> Result<String> {
        check_cancelled(cancellation)?;
        let pattern = required_string(parameters, "pattern")?;
        // fd never sees "/./", so pi drops a leading "./" (#12044).
        let pattern = strip_leading_dot_slash(pattern);
        if pattern.is_empty() {
            return Err(ToolError::new("pattern is required"));
        }
        let glob = compile_glob(pattern)?;
        let requested = optional_string(parameters, "path")?.unwrap_or(".");
        let search_root = if requested.is_empty() {
            PathBuf::from(".")
        } else {
            self.resolve(requested)?
        };
        let candidates = self.candidate_files(cancellation, &search_root)?;
        let limit = positive_limit(parameters, "limit", 1_000, MAX_CANDIDATE_FILES);
        let candidate_notice = candidate_truncation_notice(candidates.truncated);

        let mut matches = Vec::new();
        let mut limited = false;
        for candidate in candidates.files {
            check_cancelled(cancellation)?;
            let relative = relative_to_search(&candidate, &search_root);
            let display = match path_to_slash(&relative) {
                Ok(display) => display,
                Err(_) => continue,
            };
            if !glob.is_match(&display) {
                continue;
            }
            if matches.len() >= limit {
                // As pi's find asks fd for limit + 1: only a further result
                // proves the limit cut the list short (#11747).
                limited = true;
                break;
            }
            matches.push(display);
        }
        if matches.is_empty() {
            return Ok(format!("No files found matching pattern{candidate_notice}"));
        }
        matches.sort();
        let mut output = render_lines(&matches, MAX_LIST_OUTPUT_BYTES);
        if limited {
            output.push_str(&format!(
                "\n\n[{limit} results limit reached. Refine the pattern or increase limit.]"
            ));
        }
        output.push_str(&candidate_notice);
        Ok(output)
    }

    /// pi's `bash` (`core/tools/bash.ts`). The environment is inherited
    /// unfiltered, as in pi: provider keys in the environment are visible to
    /// the command (handbook finding F-61), which is what a shell the user
    /// opened would see too.
    fn run_bash_result(
        &self,
        cancellation: &CancellationToken,
        parameters: &BTreeMap<String, Value>,
    ) -> Result<agent::ToolResult> {
        check_cancelled(cancellation)?;
        let source = required_string(parameters, "command")?;
        if source.trim().is_empty() {
            return Err(ToolError::new("command is required"));
        }
        let default_timeout = if self.bash_timeout.is_zero() {
            DEFAULT_BASH_TIMEOUT
        } else {
            self.bash_timeout
        };
        let (timeout, timeout_label) = bash_timeout(parameters, default_timeout)?;

        let shell = resolve_shell(&ShellProbe::system()).map_err(ToolError::new)?;
        let mut command = Command::new(&shell.shell);
        command.args(&shell.args);
        let mut stdin = None;
        match shell.transport {
            CommandTransport::Argv => {
                command.arg(source);
            }
            CommandTransport::Env => {
                command.env(SHELL_COMMAND_ENV_VAR, source);
            }
            CommandTransport::Stdin => stdin = Some(source.as_bytes().to_vec()),
        }
        command.current_dir(&self.root);

        let result = run_process(
            &mut command,
            cancellation,
            timeout,
            ShellOutput::default(),
            None,
            stdin,
        )
        .map_err(|error| ToolError::io("run command with", &shell.shell, error))?;
        let output = result
            .output
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .finish();

        // pi puts the output first and the outcome after it.
        if result.cancelled || cancellation.is_cancelled() {
            return Err(ToolError::new(append_status(&output, "Command aborted")));
        }
        if result.timed_out {
            return Err(ToolError::new(append_status(
                &output,
                &format!("Command timed out after {timeout_label} seconds"),
            )));
        }
        if let Some(error) = result.reader_error {
            return Err(ToolError::new(append_status(
                &output,
                &format!("Failed to read command output: {error}"),
            )));
        }
        if !result.status.success() {
            return Err(ToolError::new(append_status(
                &output,
                &format!("Command exited with code {}", exit_code(&result.status)),
            )));
        }
        if result.output_open || result.background_group_alive {
            let text = if result.output_open {
                if output.trim().is_empty() {
                    "(no output; a background process is still running)".to_owned()
                } else {
                    format!(
                        "{output}\n\n[a background process started by this command is still running]"
                    )
                }
            } else if output.trim().is_empty() {
                format!(
                    "(no output; a background process (pgid {}) is still running)",
                    result.child_pid
                )
            } else {
                format!(
                    "{output}\n\n[a background process (pgid {}) started by this command is still running]",
                    result.child_pid
                )
            };
            let mut tr = agent::ToolResult::text(text);
            tr.details = Some(json!({
                "background": true,
                "backgroundPid": result.child_pid,
                "backgroundPgid": result.child_pid,
                "command": source,
                "outputOpen": result.output_open,
            }));
            return Ok(tr);
        }
        if output.trim().is_empty() {
            Ok(agent::ToolResult::text("(no output)"))
        } else {
            Ok(agent::ToolResult::text(output))
        }
    }

    /// The absolute path of an existing file inside the workspace, refusing
    /// one outside it or reached through a symlinked component, for
    /// integrations that read a file the model names.
    pub fn resolve_existing(&self, requested: &str) -> std::result::Result<PathBuf, String> {
        let relative = self.resolve(requested).map_err(|error| error.to_string())?;
        self.existing_path(&relative)
            .map_err(|error| error.to_string())
    }

    /// Resolves a user supplied path to a normalized path relative to root.
    fn resolve(&self, requested: &str) -> Result<PathBuf> {
        if requested.is_empty() {
            return Err(ToolError::new("path is required"));
        }
        if requested.contains('\0') {
            return Err(ToolError::new("path must not contain a NUL byte"));
        }

        let path = Path::new(requested);
        let relative = if path.is_absolute() {
            // Canonicalize an existing absolute path first so `root/link`
            // cannot disguise an outside target. A new path is resolved as
            // far as it exists: the root is canonical, and the directory a
            // model was told it works in may be written another way.
            let outside = || ToolError::new(format!("path {requested} is outside the workspace"));
            let mut existing = path;
            let mut missing = Vec::new();
            let canonical = loop {
                if let Ok(canonical) = canonicalize(existing) {
                    break canonical;
                }
                let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
                    return Err(outside());
                };
                missing.push(name);
                existing = parent;
            };
            missing
                .iter()
                .rev()
                .fold(canonical, |path, name| path.join(name))
                .strip_prefix(&self.root)
                .map_err(|_| outside())?
                .to_path_buf()
        } else {
            path.to_path_buf()
        };
        normalize_relative(&relative).map_err(|error| {
            ToolError::new(format!(
                "path {requested} is outside the workspace: {error}"
            ))
        })
    }

    /// Refuses, before it is opened, a target that is reached through a
    /// symlink or is not a file: what a link outside points at is not read,
    /// and opening a pipe would wait for its other end.
    fn check_mutation_target(&self, relative: &Path, absolute: &Path) -> Result<()> {
        let Ok(metadata) = fs::symlink_metadata(absolute) else {
            return Ok(());
        };
        self.existing_path(relative)?;
        if !metadata.is_file() {
            return Err(ToolError::new(format!(
                "{} is not a regular file",
                self.display(relative)
            )));
        }
        Ok(())
    }

    /// Checks an existing path and rejects every symlinked component.
    fn existing_path(&self, relative: &Path) -> Result<PathBuf> {
        let absolute = self.root.join(relative);
        self.reject_symlink_components(relative)?;
        let canonical = canonicalize(&absolute)
            .map_err(|error| ToolError::io("resolve path", &absolute, error))?;
        if !canonical.starts_with(&self.root) {
            return Err(ToolError::new(format!(
                "path {} is outside the workspace",
                self.display(relative)
            )));
        }
        Ok(absolute)
    }

    fn reject_symlink_components(&self, relative: &Path) -> Result<()> {
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            current.push(name);
            let metadata = fs::symlink_metadata(&current)
                .map_err(|error| ToolError::io("inspect path", &current, error))?;
            if metadata.file_type().is_symlink() {
                return Err(ToolError::new(format!(
                    "path {} contains a symlinked component",
                    self.display(relative)
                )));
            }
        }
        Ok(())
    }

    /// Creates checked parent directories and returns the destination path.
    fn prepare_write_path(&self, relative: &Path) -> Result<PathBuf> {
        if relative == Path::new(".") {
            return Err(ToolError::new("path must name a file"));
        }
        let parent = relative.parent().unwrap_or_else(|| Path::new("."));
        let mut current = self.root.clone();
        for component in parent.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            current.push(name);
            match fs::symlink_metadata(&current) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() {
                        return Err(ToolError::new(format!(
                            "path {} contains a symlinked component",
                            self.display(relative)
                        )));
                    }
                    if !metadata.is_dir() {
                        return Err(ToolError::new(format!(
                            "parent {} is not a directory",
                            current.display()
                        )));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match fs::create_dir(&current) {
                        Ok(()) => {}
                        Err(create_error)
                            if create_error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(create_error) => {
                            return Err(ToolError::io(
                                "create parent directory",
                                &current,
                                create_error,
                            ));
                        }
                    }
                    let metadata = fs::symlink_metadata(&current).map_err(|error| {
                        ToolError::io("inspect parent directory", &current, error)
                    })?;
                    if metadata.file_type().is_symlink() || !metadata.is_dir() {
                        return Err(ToolError::new(format!(
                            "parent {} is not a safe directory",
                            current.display()
                        )));
                    }
                }
                Err(error) => {
                    return Err(ToolError::io("inspect parent directory", &current, error));
                }
            }
            let canonical = canonicalize(&current)
                .map_err(|error| ToolError::io("resolve parent directory", &current, error))?;
            if !canonical.starts_with(&self.root) {
                return Err(ToolError::new(format!(
                    "path {} is outside the workspace",
                    self.display(relative)
                )));
            }
        }

        let destination = self.root.join(relative);
        match fs::symlink_metadata(&destination) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(ToolError::new(format!(
                        "path {} is a symlink",
                        self.display(relative)
                    )));
                }
                if !metadata.is_file() {
                    return Err(ToolError::new(format!(
                        "path {} is not a regular file",
                        self.display(relative)
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(ToolError::io("inspect destination", &destination, error)),
        }
        Ok(destination)
    }

    /// Opens an existing regular file inside the workspace for reading.
    fn open_regular_file(&self, relative: &Path) -> Result<File> {
        let absolute = self.existing_path(relative)?;
        let metadata = fs::metadata(&absolute)
            .map_err(|error| ToolError::io("inspect file", &absolute, error))?;
        if !metadata.is_file() {
            return Err(ToolError::new(format!(
                "{} is not a regular file",
                self.display(relative)
            )));
        }
        File::open(&absolute).map_err(|error| ToolError::io("open file", &absolute, error))
    }

    fn read_limited(
        &self,
        relative: &Path,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<(Vec<u8>, bool)> {
        check_cancelled(cancellation)?;
        let absolute = self.root.join(relative);
        let mut file = self.open_regular_file(relative)?;
        let mut bytes = Vec::with_capacity(limit.saturating_add(1).min(64 * 1024));
        Read::by_ref(&mut file)
            .take(limit.saturating_add(1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| ToolError::io("read file", &absolute, error))?;
        check_cancelled(cancellation)?;
        let capped = bytes.len() > limit;
        if capped {
            bytes.truncate(limit);
        }
        Ok((bytes, capped))
    }

    /// Writes a sibling temporary file, syncs it, captures the installed executable
    /// bit directly from the temp file handle BEFORE atomic rename (R7-16), then
    /// Writes `content` atomically honoring the sampled [`PreMutationTarget`] (R8-16, R9-12):
    /// - [`PreMutationTarget::Absent`]: creates `destination` exclusively with `create_new(true)`
    ///   (`O_CREAT | O_EXCL`), failing closed if an external process created the file concurrently!
    /// - [`PreMutationTarget::Present`]: preserves the sampled handle's permissions on a temp file,
    ///   verifies destination file identity (`dev`/`ino` on Unix or fingerprint on non-Unix) still
    ///   matches the sampled target immediately before `fs::rename`, and fails closed if replaced!
    fn write_file_atomic(
        &self,
        relative: &Path,
        content: &[u8],
        expected: &PreMutationTarget,
        cancellation: &CancellationToken,
    ) -> Result<bool> {
        check_cancelled(cancellation)?;
        let destination = self.prepare_write_path(relative)?;
        let parent = destination
            .parent()
            .ok_or_else(|| ToolError::new("destination has no parent directory"))?;

        match expected {
            PreMutationTarget::Absent => {
                // R9-12 + R10-12: Write full content to a sibling temporary file FIRST so
                // incomplete bytes are NEVER visible at `destination`, then publish atomically
                // via `fs::hard_link` (which fails closed with `AlreadyExists` if an external
                // file appeared concurrently and NEVER unlinks `destination` on error!). Fall
                // back to ownership-checked `create_new(true)` only on filesystems lacking hard links.
                for attempt in 0..32_u32 {
                    // R24-P1-11: On Unix, stage `Absent` writes inside an exclusively created
                    // `0o700` per-operation staging directory so happy-path post-link cleanup runs
                    // strictly relative to a verified private `O_DIRECTORY | O_NOFOLLOW` fd!
                    #[cfg(unix)]
                    let (stage_dir, temporary) = {
                        use std::os::unix::fs::DirBuilderExt as _;
                        let stage_dir = parent.join(format!(
                            ".goshcoder-stage-{}-{attempt}-{}",
                            std::process::id(),
                            uuid::Uuid::now_v7()
                        ));
                        let mut db = fs::DirBuilder::new();
                        db.mode(0o700);
                        match db.create(&stage_dir) {
                            Ok(()) => {}
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                            Err(error) => {
                                return Err(ToolError::io(
                                    "create private staging directory",
                                    &stage_dir,
                                    error,
                                ));
                            }
                        }
                        let tmp = stage_dir.join("staged.tmp");
                        (stage_dir, tmp)
                    };
                    #[cfg(not(unix))]
                    let temporary = temporary_path(parent, &destination, attempt);
                    let mut options = OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.mode(0o600);
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::OpenOptionsExt;
                        // Request DELETE alongside read/write so early error cleanup can mark
                        // our exact open handle for deletion without any pathname race (R10-12).
                        const GENERIC_READ: u32 = 0x8000_0000;
                        const GENERIC_WRITE: u32 = 0x4000_0000;
                        const DELETE: u32 = 0x0001_0000;
                        options.access_mode(GENERIC_READ | GENERIC_WRITE | DELETE);
                    }
                    let temp_file = match options.open(&temporary) {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(error) => {
                            return Err(ToolError::io("create temporary file", &temporary, error));
                        }
                    };
                    let mut temp_file = Some(temp_file);
                    let mut staged_temp_verification: Option<(SampledFileIdentity, String)> = None;
                    let publish_res = (|| -> Result<bool> {
                        let (installed_exec, verified_id, expected_staged_fp) = {
                            let file = temp_file
                                .as_mut()
                                .expect("temporary file is available until publish");
                            file.write_all(content).map_err(|error| {
                                ToolError::io("write temporary file", &temporary, error)
                            })?;
                            check_cancelled(cancellation)?;
                            set_new_file_permissions(file, &temporary)?;
                            file.sync_all().map_err(|error| {
                                ToolError::io("sync temporary file", &temporary, error)
                            })?;
                            #[cfg(unix)]
                            let exec = {
                                use std::os::unix::fs::PermissionsExt as _;
                                file.metadata()
                                    .map(|m| m.permissions().mode() & 0o111 != 0)
                                    .unwrap_or(false)
                            };
                            #[cfg(not(unix))]
                            let exec = false;
                            let expected_fp =
                                crate::git_auto::compute_bytes_fingerprint_with_mode(content, exec);
                            let (verified_id, verified_fp) =
                                verify_open_temp_handle_matches_path(file, &temporary).ok_or_else(
                                    || {
                                        ToolError::new(format!(
                                            "staged temporary file {} changed identity concurrently before publish; refusing to proceed",
                                            temporary.display()
                                        ))
                                    },
                                )?;
                            if verified_fp != expected_fp {
                                return Err(ToolError::new(format!(
                                    "staged temporary file {} was modified in place before publish; refusing to proceed",
                                    temporary.display()
                                )));
                            }
                            staged_temp_verification =
                                Some((verified_id.clone(), expected_fp.clone()));
                            (exec, verified_id, expected_fp)
                        };
                        #[cfg(test)]
                        invoke_before_absent_publish_hook(&temporary);
                        // R19-P1-02: Re-verify staged handle identity AND exact `expected_staged_fp`
                        // BEFORE `hard_link` so in-place mutation or swap aborts BEFORE creating
                        // `destination` (and still verify `destination` again after `hard_link`!).
                        let pre_hl_ok = temp_file
                            .as_ref()
                            .and_then(|f| verify_open_temp_handle_matches_path(f, &temporary))
                            .is_some_and(|(cur_id, cur_fp)| {
                                cur_id.verified_eq(&verified_id) && cur_fp == expected_staged_fp
                            });
                        if !pre_hl_ok {
                            drop(temp_file.take());
                            staged_temp_verification = None;
                            return Err(ToolError::new(format!(
                                "staged temporary file {} changed identity or contents concurrently before publish into {}; refusing to proceed",
                                temporary.display(),
                                destination.display()
                            )));
                        }
                        #[cfg(test)]
                        invoke_after_pre_hl_verify_before_hardlink_hook(&temporary);
                        // R10-12 + R20-P1-02: Keep `temp_file` OPEN across link publication so:
                        // 1. On Linux we bind publication directly to our verified open fd via
                        //    `linkat("/proc/self/fd/<fd>", destination, AT_SYMLINK_FOLLOW)`,
                        //    immunizing the final check-to-link window against pathname swaps!
                        // 2. After link publication succeeds we re-verify `destination` shares BOTH
                        //    our exact open handle's identity AND `expected_staged_fp`; if an
                        //    in-place mutation landed during the final link window, we remove the
                        //    unintended `destination` entry we just created (preserving `temporary`)
                        //    and fail closed!
                        // 3. On Windows we unlink our exact staged entry via `FileDispositionInfo`
                        //    on the open handle with zero check-to-unlink pathname race!
                        #[cfg(test)]
                        let hardlink_res = if take_force_absent_hardlink_unsupported() {
                            Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                "test-injected hard_link unsupported",
                            ))
                        } else {
                            link_open_staged_file_noreplace(
                                temp_file.as_ref(),
                                &temporary,
                                &destination,
                            )
                        };
                        #[cfg(not(test))]
                        let hardlink_res = link_open_staged_file_noreplace(
                            temp_file.as_ref(),
                            &temporary,
                            &destination,
                        );
                        match hardlink_res {
                            Ok(()) => {
                                let linked_matches_staged = temp_file
                                    .as_ref()
                                    .and_then(|f| {
                                        verify_open_temp_handle_matches_path(f, &destination)
                                    })
                                    .is_some_and(|(dst_id, dst_fp)| {
                                        dst_id.verified_eq(&verified_id)
                                            && dst_fp == expected_staged_fp
                                    });
                                if !linked_matches_staged {
                                    // R20-P1-02 + R21-P1-02: Only roll back `destination` if it
                                    // strictly aliases our verified open handle (NEVER matching
                                    // against an attacker-swapped `temporary` path!) and report
                                    // the exact rollback outcome honestly!
                                    let rollback_note = match rollback_published_absent_destination_if_handle_matches(
                                        temp_file.as_ref(),
                                        &verified_id,
                                        &destination,
                                    ) {
                                        Ok(true) => "rolled back unintended destination",
                                        Ok(false) => {
                                            "destination no longer aliases our staged handle; left external file untouched"
                                        }
                                        Err(ref rb_err) => {
                                            drop(temp_file.take());
                                            staged_temp_verification = None;
                                            return Err(ToolError::new(format!(
                                                "staged temporary file {} changed identity or contents concurrently before publish into {}; rollback failed ({rb_err}) and refusing to report success",
                                                temporary.display(),
                                                destination.display()
                                            )));
                                        }
                                    };
                                    drop(temp_file.take());
                                    staged_temp_verification = None;
                                    return Err(ToolError::new(format!(
                                        "staged temporary file {} changed identity or contents concurrently before publish into {}; {rollback_note} and refusing to report success",
                                        temporary.display(),
                                        destination.display()
                                    )));
                                }
                                #[cfg(unix)]
                                {
                                    drop(temp_file.take());
                                    cleanup_private_unix_stage_after_success(
                                        &stage_dir,
                                        &temporary,
                                        &verified_id,
                                        &expected_staged_fp,
                                    );
                                }
                                #[cfg(not(unix))]
                                cleanup_open_or_staged_temporary_after_error(
                                    &temporary,
                                    temp_file.take(),
                                    false,
                                    staged_temp_verification
                                        .as_ref()
                                        .map(|(id, fp)| (id, fp.as_str())),
                                );
                                sync_directory_best_effort(parent);
                                Ok(installed_exec)
                            }
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                                Err(ToolError::new(format!(
                                    "destination {} was created concurrently after pre-mutation absence check; refusing to overwrite external file",
                                    destination.display()
                                )))
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                                drop(temp_file.take());
                                staged_temp_verification = None;
                                Err(ToolError::new(format!(
                                    "staged temporary file {} changed identity or contents concurrently before publish into {}; destination was never created",
                                    temporary.display(),
                                    destination.display()
                                )))
                            }
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
                                ) || (cfg!(windows)
                                    // ERROR_INVALID_FUNCTION and
                                    // ERROR_NOT_SUPPORTED: exFAT, FAT32.
                                    && matches!(error.raw_os_error(), Some(1 | 50))) =>
                            {
                                // R10-12 (Round 18): Exotic filesystem without hard-link support:
                                // re-verify staged handle identity AND exact `expected_staged_fp`
                                // (NEVER replacing `expected_staged_fp` with a freshly mutated
                                // fingerprint!), close, publish atomically with no-replace, and
                                // re-verify `destination` matches `(verified_id, expected_staged_fp)`.
                                let pre_nr_ok = temp_file
                                    .as_ref()
                                    .and_then(|f| {
                                        verify_open_temp_handle_matches_path(f, &temporary)
                                    })
                                    .is_some_and(|(cur_id, cur_fp)| {
                                        cur_id.verified_eq(&verified_id)
                                            && cur_fp == expected_staged_fp
                                    });
                                if !pre_nr_ok {
                                    drop(temp_file.take());
                                    staged_temp_verification = None;
                                    return Err(ToolError::new(format!(
                                        "staged temporary file {} changed identity or contents concurrently before noreplace publish; refusing to proceed",
                                        temporary.display()
                                    )));
                                }
                                // R21-P1-02: On Unix, keep `temp_file` OPEN across `publish_temp_noreplace`
                                // so post-publish verification checks our exact open handle; on Windows,
                                // close immediately prior to rename and verify via stable file identity.
                                #[cfg(windows)]
                                drop(temp_file.take());
                                #[cfg(test)]
                                record_absent_noreplace_fallback_hit();
                                match publish_temp_noreplace(&temporary, &destination) {
                                    Ok(()) => {
                                        let nr_post_ok = if let Some(ref f) = temp_file {
                                            verify_open_temp_handle_matches_path(f, &destination)
                                                .is_some_and(|(dst_id, dst_fp)| {
                                                    dst_id.verified_eq(&verified_id)
                                                        && dst_fp == expected_staged_fp
                                                })
                                        } else {
                                            verify_existing_target_identity(
                                                &destination,
                                                &verified_id,
                                                &expected_staged_fp,
                                            )
                                            .is_ok()
                                        };
                                        if !nr_post_ok {
                                            let rb_res = rollback_published_absent_destination_if_handle_matches(
                                                temp_file.as_ref(),
                                                &verified_id,
                                                &destination,
                                            );
                                            drop(temp_file.take());
                                            staged_temp_verification = None;
                                            let rb_desc = match rb_res {
                                                Ok(true) => "rolled back unintended destination".to_owned(),
                                                Ok(false) => "destination no longer aliases our staged handle; left external file untouched".to_owned(),
                                                Err(e) => format!("rollback failed ({e})"),
                                            };
                                            return Err(ToolError::new(format!(
                                                "staged temporary file {} changed identity or contents concurrently before noreplace publish into {}; {rb_desc} and refusing to report success",
                                                temporary.display(),
                                                destination.display()
                                            )));
                                        }
                                        drop(temp_file.take());
                                        #[cfg(unix)]
                                        let _ = fs::remove_dir(&stage_dir);
                                        sync_directory_best_effort(parent);
                                        Ok(installed_exec)
                                    }
                                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                                        Err(ToolError::new(format!(
                                            "destination {} was created concurrently after pre-mutation absence check; refusing to overwrite external file",
                                            destination.display()
                                        )))
                                    }
                                    Err(err) => Err(ToolError::io(
                                        "publish destination atomically without overwrite",
                                        &destination,
                                        err,
                                    )),
                                }
                            }
                            Err(error) => Err(ToolError::io(
                                "publish destination atomically",
                                &destination,
                                error,
                            )),
                        }
                    })();
                    if publish_res.is_err() {
                        cleanup_open_or_staged_temporary_after_error(
                            &temporary,
                            temp_file.take(),
                            false,
                            staged_temp_verification
                                .as_ref()
                                .map(|(id, fp)| (id, fp.as_str())),
                        );
                    }
                    return publish_res;
                }
            }
            PreMutationTarget::Present {
                permissions,
                pre_fingerprint,
                identity,
            } => {
                // Windows replaces no read-only file, and the copy staged for
                // it would be read-only as well and stay behind.
                #[cfg(windows)]
                if permissions.readonly() {
                    return Err(ToolError::new(format!(
                        "{} is read-only",
                        destination.display()
                    )));
                }
                for attempt in 0..32_u32 {
                    // R24-P1-11: On Unix, stage `Present` replacements inside an exclusively
                    // created `0o700` per-operation staging directory so happy-path `RENAME_EXCHANGE`
                    // cleanup runs strictly inside an isolated private directory!
                    #[cfg(unix)]
                    let temporary = {
                        use std::os::unix::fs::DirBuilderExt as _;
                        let stage_dir = parent.join(format!(
                            ".goshcoder-stage-{}-{attempt}-{}",
                            std::process::id(),
                            uuid::Uuid::now_v7()
                        ));
                        let mut db = fs::DirBuilder::new();
                        db.mode(0o700);
                        match db.create(&stage_dir) {
                            Ok(()) => {}
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                            Err(error) => {
                                return Err(ToolError::io(
                                    "create private staging directory",
                                    &stage_dir,
                                    error,
                                ));
                            }
                        }
                        stage_dir.join("staged.tmp")
                    };
                    #[cfg(not(unix))]
                    let temporary = temporary_path(parent, &destination, attempt);
                    let mut options = OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.mode(0o600);
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::OpenOptionsExt;
                        const GENERIC_READ: u32 = 0x8000_0000;
                        const GENERIC_WRITE: u32 = 0x4000_0000;
                        const DELETE: u32 = 0x0001_0000;
                        options.access_mode(GENERIC_READ | GENERIC_WRITE | DELETE);
                    }
                    let temporary_file = match options.open(&temporary) {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(error) => {
                            return Err(ToolError::io("create temporary file", &temporary, error));
                        }
                    };
                    let mut temporary_file = Some(temporary_file);

                    let mut preserve_temporary_on_error = false;
                    let mut staged_temp_verification: Option<(SampledFileIdentity, String)> = None;
                    let write_result = (|| -> Result<bool> {
                        let installed_exec = {
                            let file = temporary_file
                                .as_mut()
                                .expect("temporary file is available until the rename");
                            file.write_all(content).map_err(|error| {
                                ToolError::io("write temporary file", &temporary, error)
                            })?;
                            check_cancelled(cancellation)?;
                            file.set_permissions(permissions.clone()).map_err(|error| {
                                ToolError::io("preserve destination permissions", &temporary, error)
                            })?;
                            file.sync_all().map_err(|error| {
                                ToolError::io("sync temporary file", &temporary, error)
                            })?;
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt as _;
                                file.metadata()
                                    .map(|m| m.permissions().mode() & 0o111 != 0)
                                    .unwrap_or(false)
                            }
                            #[cfg(not(unix))]
                            {
                                false
                            }
                        };
                        check_cancelled(cancellation)?;
                        // R9-12 + R10-12: Validate existing destination identity immediately before
                        // atomic lossless compare-and-swap replace (`renameat2(RENAME_EXCHANGE)` on
                        // Linux, `renamex_np(RENAME_SWAP)` on macOS, `ReplaceFileW` with backup on
                        // Windows) so even an external edit landing between pre-check and replace
                        // is detected on the swapped-out inode, restored intact, and NEVER overwritten!
                        verify_existing_target_identity(&destination, identity, pre_fingerprint)?;
                        // R10-12 (Round 16/18): Verify BOTH handle identity AND exact requested
                        // content fingerprint directly from our still-open handle BEFORE closing
                        // it so neither a replaced pathname NOR an in-place content mutation can
                        // ever publish unexpected bytes!
                        let expected_staged_fp =
                            crate::git_auto::compute_bytes_fingerprint_with_mode(
                                content,
                                installed_exec,
                            );
                        let (installed_identity, installed_fp) = temporary_file
                            .as_ref()
                            .and_then(|f| verify_open_temp_handle_matches_path(f, &temporary))
                            .ok_or_else(|| {
                                ToolError::new(format!(
                                    "staged temporary file {} changed identity concurrently before publish; refusing to proceed",
                                    temporary.display()
                                ))
                            })?;
                        if installed_fp != expected_staged_fp {
                            return Err(ToolError::new(format!(
                                "staged temporary file {} was modified in place before publish; refusing to proceed",
                                temporary.display()
                            )));
                        }
                        staged_temp_verification =
                            Some((installed_identity.clone(), expected_staged_fp.clone()));
                        drop(temporary_file.take());
                        #[cfg(test)]
                        invoke_before_existing_publish_hook(&destination);
                        #[cfg(test)]
                        invoke_before_existing_staged_publish_hook(&temporary);
                        publish_existing_target_cas(
                            &temporary,
                            &destination,
                            parent,
                            identity,
                            pre_fingerprint,
                            &installed_identity,
                            &expected_staged_fp,
                            &mut preserve_temporary_on_error,
                        )?;
                        sync_directory_best_effort(parent);
                        Ok(installed_exec)
                    })();

                    if write_result.is_err() {
                        cleanup_open_or_staged_temporary_after_error(
                            &temporary,
                            temporary_file.take(),
                            preserve_temporary_on_error,
                            staged_temp_verification
                                .as_ref()
                                .map(|(id, fp)| (id, fp.as_str())),
                        );
                    }
                    return write_result;
                }
            }
        }

        Err(ToolError::new(
            "could not allocate a unique temporary file after 32 attempts",
        ))
    }

    fn candidate_files(
        &self,
        cancellation: &CancellationToken,
        search_root: &Path,
    ) -> Result<Candidates> {
        self.collect_candidates(cancellation, search_root, MAX_CANDIDATE_FILES)
    }

    fn collect_candidates(
        &self,
        cancellation: &CancellationToken,
        search_root: &Path,
        maximum_files: usize,
    ) -> Result<Candidates> {
        check_cancelled(cancellation)?;
        let absolute = self.existing_path(search_root)?;
        let metadata = fs::symlink_metadata(&absolute)
            .map_err(|error| ToolError::io("inspect search path", &absolute, error))?;
        if metadata.is_file() {
            return Ok(Candidates {
                files: vec![search_root.to_path_buf()],
                truncated: false,
            });
        }
        if !metadata.is_dir() {
            return Err(ToolError::new(format!(
                "not a regular file or directory: {}",
                self.display(search_root)
            )));
        }

        if let Some(candidates) =
            self.git_candidate_files(cancellation, search_root, maximum_files)?
        {
            return Ok(candidates);
        }
        self.walk_candidate_files(cancellation, search_root, maximum_files)
    }

    /// Uses git's ignored-file-aware index when it is available.
    fn git_candidate_files(
        &self,
        cancellation: &CancellationToken,
        search_root: &Path,
        maximum_files: usize,
    ) -> Result<Option<Candidates>> {
        let search_argument = search_root.as_os_str();
        let mut command = Command::new("git");
        command
            .current_dir(&self.root)
            .arg("-C")
            .arg(&self.root)
            .args(["ls-files", "-z", "-co", "--exclude-standard", "--"])
            .arg(search_argument);
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_COMMON_DIR",
        ] {
            command.env_remove(key);
        }

        let result = match run_process(
            &mut command,
            cancellation,
            GIT_TIMEOUT,
            CappedBytes::new(MAX_CANDIDATE_BYTES),
            Some(CappedBytes::new(MAX_CANDIDATE_BYTES)),
            None,
        ) {
            Ok(result) => result,
            // Git may be absent, the workspace may not be a repository, or
            // the executable may fail to start. A bounded recursive walk is
            // the safe fallback in each case.
            Err(_) => return Ok(None),
        };
        if result.cancelled || cancellation.is_cancelled() {
            return Err(ToolError::new("operation cancelled"));
        }
        if result.timed_out || result.output_open || !result.status.success() {
            return Ok(None);
        }
        if let Some(error) = result.reader_error {
            return Err(ToolError::new(format!(
                "could not read git candidate list: {error}"
            )));
        }
        let output = result
            .output
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let mut listing = output.bytes.as_slice();
        let mut truncated = false;
        if output.truncated {
            // The byte cap cut the list mid-entry; keep every complete
            // NUL-terminated entry and report the rest as dropped.
            truncated = true;
            let complete = listing
                .iter()
                .rposition(|byte| *byte == 0)
                .map_or(0, |i| i + 1);
            listing = &listing[..complete];
        }

        let mut files = Vec::new();
        for entry in listing.split(|byte| *byte == 0) {
            if entry.is_empty() {
                continue;
            }
            // A name this text tool cannot show is left out, as in a
            // directory without git.
            let Ok(entry) = std::str::from_utf8(entry) else {
                continue;
            };
            let relative = normalize_relative(Path::new(entry))
                .map_err(|_| ToolError::new("git returned an unsafe candidate path"))?;
            if relative == Path::new(".") {
                continue;
            }
            if !is_under_search_root(&relative, search_root) {
                // Do not accept a surprising file list even if git was
                // launched from a valid workspace. Fall back to a walk that
                // has an independently checked root.
                return Ok(None);
            }
            // A tracked file deleted from the worktree stays in the index
            // until the deletion is staged; listing it would send the model
            // to a path that no longer exists.
            if fs::symlink_metadata(self.root.join(&relative))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            {
                continue;
            }
            if files.len() >= maximum_files {
                truncated = true;
                break;
            }
            files.push(relative);
        }
        files.sort();
        // A file in conflict is in the index once for each side.
        files.dedup();
        Ok(Some(Candidates { files, truncated }))
    }

    /// Conservative, non-symlink-following candidate discovery.
    fn walk_candidate_files(
        &self,
        cancellation: &CancellationToken,
        search_root: &Path,
        maximum_files: usize,
    ) -> Result<Candidates> {
        let mut directories = VecDeque::from([search_root.to_path_buf()]);
        let mut files = Vec::new();
        let mut truncated = false;
        'directories: while let Some(directory_relative) = directories.pop_front() {
            check_cancelled(cancellation)?;
            let directory_absolute = self.root.join(&directory_relative);
            let entries = match fs::read_dir(&directory_absolute) {
                Ok(entries) => entries,
                // The search root itself must be readable; a subdirectory
                // that is not (permissions, removed mid-walk) is skipped so
                // the rest of the tree still gets searched.
                Err(error) if directory_relative == search_root => {
                    return Err(ToolError::io(
                        "read search directory",
                        &directory_absolute,
                        error,
                    ));
                }
                Err(_) => continue,
            };
            for entry in entries {
                check_cancelled(cancellation)?;
                let Ok(entry) = entry else {
                    continue;
                };
                let name = entry.file_name();
                let relative = join_relative(&directory_relative, &name);
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    if !skip_search_dir(&name) {
                        let Ok(canonical) = canonicalize(&entry.path()) else {
                            continue;
                        };
                        if !canonical.starts_with(&self.root) {
                            return Err(ToolError::new(format!(
                                "search directory {} is outside the workspace",
                                relative.display()
                            )));
                        }
                        directories.push_back(relative);
                    }
                    continue;
                }
                if files.len() >= maximum_files {
                    truncated = true;
                    break 'directories;
                }
                files.push(relative);
            }
        }
        files.sort();
        Ok(Candidates { files, truncated })
    }

    fn display(&self, relative: &Path) -> String {
        path_to_slash(relative).unwrap_or_else(|_| relative.to_string_lossy().into_owned())
    }
}

/// Convenience constructor mirroring the Go package's `NewWorkspace`.
pub fn new_workspace(root: impl AsRef<Path>) -> Result<Workspace> {
    Workspace::new(root)
}

/// Candidate paths for a search plus whether the discovery cap dropped some.
struct Candidates {
    files: Vec<PathBuf>,
    truncated: bool,
}

fn candidate_truncation_notice(truncated: bool) -> String {
    if truncated {
        format!(
            "\n\n[only the first {MAX_CANDIDATE_FILES} candidate files were searched; narrow the path to search the rest]"
        )
    } else {
        String::new()
    }
}

/// Reads at most `maximum` names from a directory, reporting whether more
/// remained so a huge directory is listed partially instead of not at all.
fn read_directory_entries(
    absolute: &Path,
    maximum: usize,
    cancellation: &CancellationToken,
) -> Result<(Vec<String>, bool)> {
    let mut entries = Vec::new();
    let directory =
        fs::read_dir(absolute).map_err(|error| ToolError::io("read directory", absolute, error))?;
    for entry in directory {
        check_cancelled(cancellation)?;
        if entries.len() >= maximum {
            return Ok((entries, true));
        }
        let entry =
            entry.map_err(|error| ToolError::io("read directory entry", absolute, error))?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if entry
            .file_type()
            .map_err(|error| ToolError::io("inspect directory entry", &entry.path(), error))?
            .is_dir()
        {
            name.push('/');
        }
        entries.push(name);
    }
    Ok((entries, false))
}

/// `fs::canonicalize` with Windows verbatim prefixes (`\\?\C:\...`) reduced
/// to ordinary paths, so canonical results compare with lexically built ones
/// and a new file under `C:\ws` is not reported as outside `\\?\C:\ws`.
pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        Ok(simplify_verbatim(&canonical))
    }
    #[cfg(not(windows))]
    {
        Ok(canonical)
    }
}

#[cfg(any(windows, test))]
fn simplify_verbatim(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\")
        && let Some((drive, colon)) = rest.chars().next().zip(rest.chars().nth(1))
        && drive.is_ascii_alphabetic()
        && colon == ':'
    {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// How the command reaches the shell (pi's `ShellConfig.commandTransport`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommandTransport {
    /// Appended to the arguments: `bash -c <command>`.
    Argv,
    /// Written to stdin: the legacy WSL launcher takes no `-c` command.
    Stdin,
    /// Put in [`SHELL_COMMAND_ENV_VAR`] for Git Bash and other Windows bash
    /// builds, whose Cygwin runtime cuts quoted arguments after about 8 KB
    /// and splits unquoted ones at newlines, so `bash -c` silently ran part
    /// of a command and exited 0 (pi #12340).
    Env,
}

/// The shell a `bash` call runs (pi's `ShellConfig`, `utils/shell.ts`).
#[derive(Clone, Debug, Eq, PartialEq)]
struct ShellConfig {
    shell: PathBuf,
    args: Vec<String>,
    transport: CommandTransport,
}

/// pi's `WINDOWS_ENV_COMMAND_RUNNER`: fails when the variable is missing,
/// unsets it so children do not inherit it, and keeps `$LINENO` on the
/// command's first line; `--` keeps a command starting with `-` from being
/// read as an option of `eval`.
fn windows_env_command_runner() -> String {
    format!(
        r#": "${{{var}?goshcoder: the command was not passed in {var}}}"; eval -- "unset {var}; ${var}""#,
        var = SHELL_COMMAND_ENV_VAR
    )
}

/// What shell resolution consults. Injected so the Windows search order can
/// be tested on any host.
struct ShellProbe {
    windows: bool,
    env: Box<EnvLookup>,
    exists: Box<dyn Fn(&str) -> bool>,
    /// Runs `<git> var GIT_SHELL_PATH` and returns its output.
    git_shell_path: Box<TextLookup>,
}

type EnvLookup = dyn Fn(&str) -> Option<OsString>;
type TextLookup = dyn Fn(&str) -> Option<String>;

impl ShellProbe {
    fn system() -> Self {
        Self {
            windows: cfg!(windows),
            env: Box::new(|name| std::env::var_os(name)),
            // pi uses access(F_OK): `metadata` on a Microsoft Store alias
            // fails although the alias runs, so a link counts as present.
            exists: Box::new(|path| fs::symlink_metadata(path).is_ok()),
            git_shell_path: Box::new(git_shell_path),
        }
    }

    fn join(&self, directory: &str, name: &str) -> String {
        let separator = if self.windows { '\\' } else { '/' };
        if directory.ends_with(separator) || (self.windows && directory.ends_with('/')) {
            format!("{directory}{name}")
        } else {
            format!("{directory}{separator}{name}")
        }
    }

    /// The first `name` in a `PATH` directory, as `which`/`where` report it.
    fn find_on_path(&self, name: &str) -> Option<String> {
        let path = (self.env)("PATH").or_else(|| (self.env)("Path"))?;
        let path = path.to_string_lossy().into_owned();
        let separator = if self.windows { ';' } else { ':' };
        path.split(separator)
            .filter(|directory| !directory.is_empty())
            .map(|directory| self.join(directory, name))
            .find(|candidate| (self.exists)(candidate))
    }

    fn system_root(&self) -> Option<String> {
        (self.env)("SystemRoot").map(|root| root.to_string_lossy().into_owned())
    }

    /// pi's `getBashShellConfig`.
    fn bash_config(&self, shell: String) -> ShellConfig {
        if is_legacy_wsl_bash(&shell, self.system_root().as_deref()) {
            return ShellConfig {
                shell: PathBuf::from(shell),
                args: vec!["-s".to_owned()],
                transport: CommandTransport::Stdin,
            };
        }
        if self.windows && is_windows_bash_path(&shell) {
            return ShellConfig {
                shell: PathBuf::from(shell),
                args: vec!["-c".to_owned(), windows_env_command_runner()],
                transport: CommandTransport::Env,
            };
        }
        ShellConfig {
            shell: PathBuf::from(shell),
            args: vec!["-c".to_owned()],
            transport: CommandTransport::Argv,
        }
    }

    /// Git Bash of the Git for Windows installation whose `git.exe` is on
    /// PATH: Git reports its own shell (`<root>\usr\bin\sh.exe`, Git 2.47+),
    /// and `<root>\bin\bash.exe` is the launcher that sets up MSYSTEM and
    /// PATH (pi's `findGitBashOfGitOnPath`).
    fn git_bash_of_git_on_path(&self) -> Option<String> {
        const SUFFIX: &str = "\\usr\\bin\\sh.exe";
        let git = self.find_on_path("git.exe")?;
        let shell = (self.git_shell_path)(&git)?.replace('/', "\\");
        if !shell.to_ascii_lowercase().ends_with(SUFFIX) {
            return None;
        }
        let root = &shell[..shell.len() - SUFFIX.len()];
        let bash = format!("{root}\\bin\\bash.exe");
        (self.exists)(&bash).then_some(bash)
    }
}

fn git_shell_path(git: &str) -> Option<String> {
    let mut command = Command::new(git);
    command.args(["var", "GIT_SHELL_PATH"]);
    let result = run_process(
        &mut command,
        &CancellationToken::default(),
        GIT_TIMEOUT,
        CappedBytes::new(64 * 1024),
        Some(CappedBytes::new(64 * 1024)),
        None,
    )
    .ok()?;
    if !result.status.success() || result.timed_out {
        return None;
    }
    let output = result
        .output
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .bytes
        .clone();
    Some(String::from_utf8_lossy(&output).trim().to_owned())
}

/// pi's `getShellConfig` without a configured `shellPath`: on Unix
/// `/bin/bash`, then `bash` on PATH, then `sh`; on Windows Git Bash in Program
/// Files, then the Git Bash of `git` on PATH, then `bash.exe` on PATH, and an
/// error rather than a silent switch to cmd.exe, whose syntax the model does
/// not write.
fn resolve_shell(probe: &ShellProbe) -> std::result::Result<ShellConfig, String> {
    if probe.windows {
        let mut searched = Vec::new();
        for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(directory) = (probe.env)(variable) {
                let candidate = format!("{}\\Git\\bin\\bash.exe", directory.to_string_lossy());
                if (probe.exists)(&candidate) {
                    return Ok(probe.bash_config(candidate));
                }
                searched.push(candidate);
            }
        }
        // Must precede the generic lookup, which usually finds the WSL
        // launcher in System32 first.
        if let Some(bash) = probe.git_bash_of_git_on_path() {
            return Ok(probe.bash_config(bash));
        }
        if let Some(bash) = probe.find_on_path("bash.exe") {
            return Ok(probe.bash_config(bash));
        }
        let searched = searched
            .iter()
            .map(|path| format!("  {path}"))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!(
            "No bash shell found. Options:\n  1. Install Git for Windows: https://git-scm.com/download/win\n  2. Add your bash to PATH (Cygwin, MSYS2, etc.)\n\nSearched Git Bash in:\n{searched}\n  the Git for Windows installation of git.exe on PATH"
        ));
    }
    if (probe.exists)("/bin/bash") {
        return Ok(probe.bash_config("/bin/bash".to_owned()));
    }
    if let Some(bash) = probe.find_on_path("bash") {
        return Ok(probe.bash_config(bash));
    }
    Ok(ShellConfig {
        shell: PathBuf::from("sh"),
        args: vec!["-c".to_owned()],
        transport: CommandTransport::Argv,
    })
}

/// A Windows bash build that takes Windows environment variables. Launchers
/// under WindowsApps start WSL, which does not receive them, so they keep
/// argv (pi's `isWindowsBashPath`).
fn is_windows_bash_path(path: &str) -> bool {
    let normalized = path.replace('/', "\\").to_ascii_lowercase();
    let mut segments = normalized.split('\\').collect::<Vec<_>>();
    let name = segments.pop().unwrap_or_default();
    (name == "bash.exe" || name == "bash") && !segments.contains(&"windowsapps")
}

/// The legacy WSL `bash.exe` in System32 or Sysnative, which reads the
/// command from stdin (pi's `isLegacyWslBashPath`).
fn is_legacy_wsl_bash(path: &str, system_root: Option<&str>) -> bool {
    let normalized = path.replace('/', "\\").to_ascii_lowercase();
    if let Some(root) = system_root {
        let root = root.replace('/', "\\").to_ascii_lowercase();
        let root = root.trim_end_matches('\\');
        let mut characters = root.chars();
        let drive_rooted = characters
            .next()
            .is_some_and(|drive| drive.is_ascii_alphabetic())
            && characters.next() == Some(':')
            && characters.next() == Some('\\');
        if !drive_rooted {
            return false;
        }
        return ["system32", "sysnative"]
            .iter()
            .any(|directory| normalized == format!("{root}\\{directory}\\bash.exe"));
    }
    // Only when the Windows directory is unknown: the conventional paths.
    let mut characters = normalized.chars();
    let Some(drive) = characters.next() else {
        return false;
    };
    if !drive.is_ascii_alphabetic() {
        return false;
    }
    let rest = characters.as_str();
    rest == r":\windows\system32\bash.exe" || rest == r":\windows\sysnative\bash.exe"
}

/// Parses `timeout` (seconds) the way pi's `resolveTimeoutMs` does, falling
/// back to `default` when the call names none. Returns the duration and the
/// number as the error message should print it.
fn bash_timeout(
    parameters: &BTreeMap<String, Value>,
    default: Duration,
) -> Result<(Duration, String)> {
    let seconds = match parameters.get("timeout") {
        None | Some(Value::Null) => {
            let seconds = default.as_secs_f64();
            return Ok((default, format_seconds(seconds)));
        }
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        Some(_) => None,
    };
    let Some(seconds) = seconds.filter(|seconds| seconds.is_finite() && *seconds > 0.0) else {
        return Err(ToolError::new(
            "Invalid timeout: must be a finite number of seconds",
        ));
    };
    if seconds > MAX_BASH_TIMEOUT_SECONDS {
        return Err(ToolError::new(format!(
            "Invalid timeout: maximum is {MAX_BASH_TIMEOUT_SECONDS} seconds"
        )));
    }
    Ok((Duration::from_secs_f64(seconds), format_seconds(seconds)))
}

/// Seconds as JavaScript prints a number: `120`, `0.5`.
fn format_seconds(seconds: f64) -> String {
    format!("{seconds}")
}

/// The exit code a shell reports, with a signal as 128 + its number.
fn exit_code(status: &ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

fn append_status(output: &str, status: &str) -> String {
    if output.is_empty() {
        status.to_owned()
    } else {
        format!("{output}\n\n{status}")
    }
}

/// Permission bits carried over from a replaced file. The setuid, setgid and
/// sticky bits are deliberately dropped: an atomic replace creates a new
/// inode, and silently re-applying them would let an edit mint a setuid
/// binary with the model's content.
fn inheritable_permissions(permissions: fs::Permissions) -> fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = permissions;
        permissions.set_mode(permissions.mode() & 0o777);
        permissions
    }
    #[cfg(not(unix))]
    {
        permissions
    }
}

/// R9-12 + R22-P1-06: Explicit typed pre-mutation target identity sampled from ONE handle so
/// absence vs presence is preserved atomically across write/edit replacement.
/// Deliberately does NOT derive `PartialEq` so every identity comparison MUST flow through
/// [`Self::verified_eq`] or [`Self::same_underlying_object`], which strictly fail closed on
/// Windows whenever `(volume_serial, file_index)` could not be extracted from an open handle!
#[derive(Clone, Debug)]
struct SampledFileIdentity {
    is_symlink: bool,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(windows)]
    volume_serial: Option<u32>,
    #[cfg(windows)]
    file_index: Option<u64>,
    #[cfg(windows)]
    file_size: u64,
    #[cfg(windows)]
    creation_time: u64,
    #[cfg(windows)]
    last_write_time: u64,
    #[cfg(windows)]
    file_attributes: u32,
}

#[cfg(windows)]
fn windows_handle_volume_and_index(file: &fs::File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle as _;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }
    let mut info = ByHandleFileInformation::default();
    // SAFETY: `file.as_raw_handle()` is an open OS handle and `info` is valid writable memory.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return None;
    }
    let idx = (u64::from(info.file_index_high) << 32) | u64::from(info.file_index_low);
    Some((info.volume_serial_number, idx))
}

/// R20-P1-01: Pure replacement-aware Windows metadata compatibility predicate (tested on ALL
/// platforms!). Accounts for `ReplaceFileW` preserving the original destination's `creation_time`
/// while retaining the staged replacement's `(volume_serial, file_index)`, `file_size`, and
/// `last_write_time`.
#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn windows_replaced_identity_compatible(
    actual_vol_idx: Option<(u32, u64)>,
    staged_vol_idx: Option<(u32, u64)>,
    actual_size: u64,
    staged_size: u64,
    actual_write_time: u64,
    staged_write_time: u64,
    actual_creation_time: u64,
    original_creation_time: u64,
    staged_creation_time: u64,
) -> bool {
    // R21-P1-01: Require populated stable `(volume_serial, file_index)` on BOTH sides so a
    // missing file ID can NEVER weaken replacement-target verification!
    let (Some(a_id), Some(s_id)) = (actual_vol_idx, staged_vol_idx) else {
        return false;
    };
    if a_id != s_id {
        return false;
    }
    actual_size == staged_size
        && actual_write_time == staged_write_time
        && (actual_creation_time == original_creation_time
            || actual_creation_time == staged_creation_time)
}

/// R22-P1-06: Pure cross-platform strict equality predicate for Windows sampled identities
/// (tested on ALL platforms!). Fails closed whenever EITHER side lacks stable
/// `(volume_serial, file_index)` even when all metadata fields match!
#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn windows_strict_identity_eq(
    a_symlink: bool,
    b_symlink: bool,
    a_vol_idx: Option<(u32, u64)>,
    b_vol_idx: Option<(u32, u64)>,
    a_size: u64,
    b_size: u64,
    a_creation: u64,
    b_creation: u64,
    a_write: u64,
    b_write: u64,
    a_attrs: u32,
    b_attrs: u32,
) -> bool {
    let (Some(a_id), Some(b_id)) = (a_vol_idx, b_vol_idx) else {
        return false;
    };
    a_symlink == b_symlink
        && a_id == b_id
        && a_size == b_size
        && a_creation == b_creation
        && a_write == b_write
        && a_attrs == b_attrs
}

impl SampledFileIdentity {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                is_symlink: meta.file_type().is_symlink(),
                dev: meta.dev(),
                ino: meta.ino(),
                mode: meta.mode(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            Self {
                is_symlink: meta.file_type().is_symlink(),
                volume_serial: None,
                file_index: None,
                file_size: meta.file_size(),
                creation_time: meta.creation_time(),
                last_write_time: meta.last_write_time(),
                file_attributes: meta.file_attributes(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {
                is_symlink: meta.file_type().is_symlink(),
            }
        }
    }

    fn from_file_and_metadata(file: &fs::File, meta: &fs::Metadata) -> Self {
        #[cfg(windows)]
        {
            let mut id = Self::from_metadata(meta);
            if let Some((vol, idx)) = windows_handle_volume_and_index(file) {
                id.volume_serial = Some(vol);
                id.file_index = Some(idx);
            }
            id
        }
        #[cfg(not(windows))]
        {
            let _ = file;
            Self::from_metadata(meta)
        }
    }

    /// R22-P1-06: Strict identity equality failing closed on Windows whenever EITHER side
    /// lacks a handle-derived `(volume_serial, file_index)`.
    fn verified_eq(&self, other: &Self) -> bool {
        if self.is_symlink != other.is_symlink {
            return false;
        }
        #[cfg(unix)]
        {
            self.dev == other.dev && self.ino == other.ino && self.mode == other.mode
        }
        #[cfg(windows)]
        {
            windows_strict_identity_eq(
                self.is_symlink,
                other.is_symlink,
                self.volume_serial.zip(self.file_index),
                other.volume_serial.zip(other.file_index),
                self.file_size,
                other.file_size,
                self.creation_time,
                other.creation_time,
                self.last_write_time,
                other.last_write_time,
                self.file_attributes,
                other.file_attributes,
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = other;
            false
        }
    }

    /// Checks whether two sampled identities refer to the same underlying filesystem object
    /// (ignoring content-length/mtime changes caused by in-place mutation of that same inode!).
    fn same_underlying_object(a: &Self, b: &Self) -> bool {
        if a.is_symlink != b.is_symlink {
            return false;
        }
        #[cfg(unix)]
        {
            a.dev == b.dev && a.ino == b.ino
        }
        #[cfg(windows)]
        {
            match (a.volume_serial, a.file_index, b.volume_serial, b.file_index) {
                (Some(av), Some(ai), Some(bv), Some(bi)) => av == bv && ai == bi,
                _ => false,
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (a, b);
            false
        }
    }
}

#[derive(Clone, Debug)]
enum PreMutationTarget {
    /// Destination did not exist at pre-mutation check; requires atomic `create_new(true)`.
    Absent,
    /// Destination existed; carries exact single-handle permissions, fingerprint, and identity.
    Present {
        permissions: fs::Permissions,
        pre_fingerprint: String,
        identity: SampledFileIdentity,
    },
}

impl PreMutationTarget {
    fn existed(&self) -> bool {
        matches!(self, Self::Present { .. })
    }

    fn pre_fingerprint(&self) -> &str {
        match self {
            Self::Absent => "missing",
            Self::Present {
                pre_fingerprint, ..
            } => pre_fingerprint.as_str(),
        }
    }
}

/// R10-12: Atomically publishes a completed temporary file into a previously absent destination
/// WITHOUT overwriting any concurrently created file (`renameat2(RENAME_NOREPLACE)` on Linux,
/// `renamex_np(RENAME_EXCL)` on macOS, `MoveFileExW(..., 0)` on Windows), failing closed if
/// atomic no-replace publish is unavailable.
fn publish_temp_noreplace(temporary: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(test)]
    if TEST_FORCE_PRESERVE_NOREPLACE_UNSUPPORTED.with(|c| c.replace(false)) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "test-injected noreplace unsupported",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::{CString, c_long};
        use std::os::unix::ffi::OsStrExt as _;
        const AT_FDCWD: c_long = -100;
        const RENAME_NOREPLACE: c_long = 1;
        #[cfg(target_arch = "x86_64")]
        const SYS_RENAMEAT2: Option<c_long> = Some(316);
        #[cfg(any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        ))]
        const SYS_RENAMEAT2: Option<c_long> = Some(276);
        #[cfg(target_arch = "x86")]
        const SYS_RENAMEAT2: Option<c_long> = Some(353);
        #[cfg(target_arch = "arm")]
        const SYS_RENAMEAT2: Option<c_long> = Some(382);
        #[cfg(not(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "x86",
            target_arch = "arm"
        )))]
        const SYS_RENAMEAT2: Option<c_long> = None;

        let Some(sys_num) = SYS_RENAMEAT2 else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "renameat2 syscall number unavailable on this Linux architecture",
            ));
        };
        unsafe extern "C" {
            fn syscall(number: c_long, ...) -> c_long;
        }
        let src = CString::new(temporary.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in temp path"))?;
        let dst = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in destination path")
        })?;
        // SAFETY: Both C strings are valid NUL-terminated paths for the duration of the syscall;
        // invoking `syscall(SYS_renameat2, ...)` links cleanly on both glibc and static musl.
        let rc = unsafe {
            syscall(
                sys_num,
                AT_FDCWD,
                src.as_ptr(),
                AT_FDCWD,
                dst.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CString, c_char};
        use std::os::unix::ffi::OsStrExt as _;
        const RENAME_EXCL: u32 = 0x0000_0004;
        unsafe extern "C" {
            fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
        }
        let src = CString::new(temporary.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in temp path"))?;
        let dst = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in destination path")
        })?;
        // SAFETY: Both C strings are valid NUL-terminated paths for the duration of the syscall.
        let rc = unsafe { renamex_np(src.as_ptr(), dst.as_ptr(), RENAME_EXCL) };
        if rc == 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        unsafe extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let mut src: Vec<u16> = temporary.as_os_str().encode_wide().collect();
        src.push(0);
        let mut dst: Vec<u16> = destination.as_os_str().encode_wide().collect();
        dst.push(0);
        // SAFETY: Both buffers are valid NUL-terminated UTF-16 paths; flags=0 forbids overwrite.
        let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0) };
        if ok != 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (temporary, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic non-overwriting publication is unsupported on this filesystem",
        ))
    }
}

#[cfg(test)]
type BeforeExistingPublishHook = Box<dyn FnOnce(&Path) + Send>;

#[cfg(test)]
thread_local! {
    static TEST_FORCE_ABSENT_HARDLINK_UNSUPPORTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static TEST_ABSENT_NOREPLACE_FALLBACK_HITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    static TEST_FORCE_EXCHANGE_UNSUPPORTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static TEST_FORCE_PRESERVE_NOREPLACE_UNSUPPORTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static TEST_BEFORE_EXISTING_PUBLISH_HOOK: std::cell::RefCell<Option<BeforeExistingPublishHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_BEFORE_EXISTING_STAGED_PUBLISH_HOOK: std::cell::RefCell<Option<BeforeExistingPublishHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_BEFORE_ABSENT_PUBLISH_HOOK: std::cell::RefCell<Option<BeforeExistingPublishHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_AFTER_PRE_HL_VERIFY_BEFORE_HARDLINK_HOOK: std::cell::RefCell<
        Option<BeforeExistingPublishHook>,
    > = const { std::cell::RefCell::new(None) };
    static TEST_BEFORE_RESTORE_SWAP_HOOK: std::cell::RefCell<Option<BeforeExistingPublishHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_NEXT_PRESERVED_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn take_force_absent_hardlink_unsupported() -> bool {
    TEST_FORCE_ABSENT_HARDLINK_UNSUPPORTED.with(|c| c.replace(false))
}

#[cfg(test)]
fn record_absent_noreplace_fallback_hit() {
    TEST_ABSENT_NOREPLACE_FALLBACK_HITS.with(|c| c.set(c.get().saturating_add(1)));
}

#[cfg(test)]
fn invoke_before_existing_publish_hook(destination: &Path) {
    let hook = TEST_BEFORE_EXISTING_PUBLISH_HOOK.with(|h| h.borrow_mut().take());
    if let Some(f) = hook {
        f(destination);
    }
}

#[cfg(test)]
fn invoke_before_existing_staged_publish_hook(temporary: &Path) {
    let hook = TEST_BEFORE_EXISTING_STAGED_PUBLISH_HOOK.with(|h| h.borrow_mut().take());
    if let Some(f) = hook {
        f(temporary);
    }
}

#[cfg(test)]
fn invoke_before_absent_publish_hook(temporary: &Path) {
    let hook = TEST_BEFORE_ABSENT_PUBLISH_HOOK.with(|h| h.borrow_mut().take());
    if let Some(f) = hook {
        f(temporary);
    }
}

#[cfg(test)]
fn invoke_after_pre_hl_verify_before_hardlink_hook(temporary: &Path) {
    let hook = TEST_AFTER_PRE_HL_VERIFY_BEFORE_HARDLINK_HOOK.with(|h| h.borrow_mut().take());
    if let Some(f) = hook {
        f(temporary);
    }
}

/// R20-P1-02: Publishes our verified open staged file onto an absent `destination` with strict
/// `EEXIST` semantics. On Linux, binds directly to the verified open file descriptor via
/// `linkat(AT_FDCWD, "/proc/self/fd/<fd>", AT_FDCWD, destination, AT_SYMLINK_FOLLOW)` so a
/// concurrent pathname swap at `temporary` cannot hijack publication (falling back to
/// `fs::hard_link` only if `/proc/self/fd` linking is unsupported).
fn link_open_staged_file_noreplace(
    file: Option<&fs::File>,
    temporary: &Path,
    destination: &Path,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(f) = file {
        use std::ffi::{CString, c_char};
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::io::AsRawFd as _;
        const AT_FDCWD: i32 = -100;
        const AT_SYMLINK_FOLLOW: i32 = 0x400;
        unsafe extern "C" {
            fn linkat(
                olddirfd: i32,
                oldpath: *const c_char,
                newdirfd: i32,
                newpath: *const c_char,
                flags: i32,
            ) -> i32;
        }
        let proc_fd = format!("/proc/self/fd/{}", f.as_raw_fd());
        if let (Ok(src), Ok(dst)) = (
            CString::new(proc_fd.as_bytes()),
            CString::new(destination.as_os_str().as_bytes()),
        ) {
            // SAFETY: Both C strings are valid NUL-terminated paths for the syscall duration.
            let rc = unsafe {
                linkat(
                    AT_FDCWD,
                    src.as_ptr(),
                    AT_FDCWD,
                    dst.as_ptr(),
                    AT_SYMLINK_FOLLOW,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Err(err);
            }
            if err.kind() == io::ErrorKind::NotFound && Path::new("/proc/self/fd").is_dir() {
                // On Linux, `linkat("/proc/self/fd/<fd>", dst, AT_SYMLINK_FOLLOW)` returns
                // `ENOENT` when our open staged inode's link count dropped to 0 (i.e., `temporary`
                // was concurrently unlinked or replaced via `rename`). Refuse to fall back to
                // pathname-based `fs::hard_link(temporary, destination)` so the replacement file
                // is NEVER transiently published at `destination`!
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "staged temporary file was unlinked or replaced concurrently before linkat publication",
                ));
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = file;
    fs::hard_link(temporary, destination)
}

/// R21-P1-02: Safely rolls back an unintended newly-published `destination` on
/// `PreMutationTarget::Absent` ONLY when `destination` still strictly aliases our exact
/// verified open staged handle (`expected_id`), reporting the exact outcome honestly:
/// - `Ok(true)`: confirmed handle match AND unlinked cleanly.
/// - `Ok(false)`: `destination` does not exist or now points to a different/external object
///   (left untouched!).
/// - `Err(msg)`: matched our handle but unlink failed.
fn rollback_published_absent_destination_if_handle_matches(
    handle: Option<&fs::File>,
    expected_id: &SampledFileIdentity,
    destination: &Path,
) -> std::result::Result<bool, String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const GENERIC_READ: u32 = 0x8000_0000;
        const DELETE: u32 = 0x0001_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        let _ = handle;
        let path_meta = match fs::symlink_metadata(destination) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.to_string()),
        };
        if path_meta.file_type().is_symlink() {
            return Ok(false);
        }
        let reopened = match OpenOptions::new()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(destination)
        {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.to_string()),
        };
        let handle_meta = reopened.metadata().map_err(|e| e.to_string())?;
        let actual_id = SampledFileIdentity::from_file_and_metadata(&reopened, &handle_meta);
        if !SampledFileIdentity::same_underlying_object(&actual_id, expected_id) {
            return Ok(false);
        }
        if mark_handle_delete_on_close(&reopened) {
            drop(reopened);
            Ok(true)
        } else {
            Err("SetFileInformationByHandle(FileDispositionInfo) failed".to_owned())
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(target_os = "macos")]
        const O_NOFOLLOW: i32 = 0x0100;
        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        const O_NOFOLLOW: i32 = 0o100000;
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "aarch64", target_arch = "arm"))
        ))]
        const O_NOFOLLOW: i32 = 0o400000;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        const O_NOFOLLOW: i32 = 0;
        let path_meta = match fs::symlink_metadata(destination) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.to_string()),
        };
        if path_meta.file_type().is_symlink() {
            return Ok(false);
        }
        let expected_obj = handle
            .and_then(|f| f.metadata().ok())
            .map(|m| SampledFileIdentity::from_metadata(&m))
            .unwrap_or_else(|| expected_id.clone());
        let mut opts = OpenOptions::new();
        opts.read(true);
        if O_NOFOLLOW != 0 {
            opts.custom_flags(O_NOFOLLOW);
        }
        let opened = match opts.open(destination) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Ok(false),
        };
        let actual_meta = opened.metadata().map_err(|e| e.to_string())?;
        let actual_id = SampledFileIdentity::from_metadata(&actual_meta);
        if !SampledFileIdentity::same_underlying_object(&actual_id, &expected_obj) {
            return Ok(false);
        }
        // R22-P1-07: POSIX/Unix provides NO handle-bound unlink (`unlink(path)` always operates
        // on the pathname and would destroy a concurrent external replacement placed at
        // `destination` between our handle verification and unlink). Refuse destructive
        // pathname rollback on Unix and report the refusal honestly so concurrent replacements
        // ALWAYS survive!
        drop(opened);
        Err(
            "Unix provides no handle-bound unlink; refusing pathname unlink of published destination so concurrent replacements survive"
                .to_owned(),
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (handle, expected_id, destination);
        Ok(false)
    }
}

#[cfg(test)]
fn invoke_before_restore_swap_hook(destination: &Path) {
    let hook = TEST_BEFORE_RESTORE_SWAP_HOOK.with(|h| h.borrow_mut().take());
    if let Some(f) = hook {
        f(destination);
    }
}

/// Allocates a collision-resistant non-temporary recovery path outside ordinary
/// temporary-file cleanup using UUIDv7 so a concurrently displaced external edit is
/// NEVER overwritten after PID reuse or deleted on error (R10-12).
fn preserved_external_path(parent: &Path, destination: &Path) -> PathBuf {
    #[cfg(test)]
    if let Some(forced) = TEST_NEXT_PRESERVED_PATH.with(|c| c.borrow_mut().take()) {
        return forced;
    }
    let base = destination
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    let uid = uuid::Uuid::now_v7().simple();
    parent.join(format!(".{base}.goshcoder-preserved-{pid}-{uid}"))
}

/// Allocates a non-existing preserved recovery path for APIs (such as Windows `ReplaceFileW`)
/// that take a destination backup path, retrying on pre-existing filename collision (R10-12).
#[cfg(any(windows, test))]
fn allocate_fresh_preserved_path(parent: &Path, destination: &Path) -> Result<PathBuf> {
    for _ in 0..16 {
        let candidate = preserved_external_path(parent, destination);
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(err) => {
                return Err(ToolError::io(
                    "inspect preserved recovery path",
                    &candidate,
                    err,
                ));
            }
        }
    }
    Err(ToolError::new(format!(
        "could not allocate non-colliding preserved recovery path for {} after 16 attempts",
        destination.display()
    )))
}

/// R10-12: Publishes a displaced external file into a collision-free preserved path using
/// strict no-replace semantics (`hard_link` + unlink or `publish_temp_noreplace`) and
/// retries on `AlreadyExists` so an existing preserved file can NEVER be overwritten!
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn preserve_displaced_file_noreplace(
    source: &Path,
    parent: &Path,
    destination: &Path,
    preserve_source_on_error: &mut bool,
) -> PathBuf {
    for _ in 0..16 {
        let candidate = preserved_external_path(parent, destination);
        match publish_temp_noreplace(source, &candidate) {
            Ok(()) => return candidate,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                match fs::hard_link(source, &candidate) {
                    Ok(()) => {
                        // R25-P1-12: Do NOT call pathname `fs::remove_file(source)` after
                        // hard-link fallback on Unix, because a concurrent replacement at
                        // `source` between `hard_link` and `remove_file` would be deleted.
                        // Preserve `source` safely on error instead!
                        *preserve_source_on_error = true;
                        return candidate;
                    }
                    Err(hl_err) if hl_err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(_) => break,
                }
            }
            Err(_) => break,
        }
    }
    *preserve_source_on_error = true;
    source.to_path_buf()
}

/// R10-12 (Round 16): Confirms that the pathname `temporary` STILL points to the exact
/// open file handle we created before returning `(SampledFileIdentity, content_fingerprint)`.
/// Returns `None` if `temporary` was replaced or unlinked concurrently.
fn verify_open_temp_handle_matches_path(
    file: &fs::File,
    temporary: &Path,
) -> Option<(SampledFileIdentity, String)> {
    let handle_meta = file.metadata().ok()?;
    let path_meta = fs::symlink_metadata(temporary).ok()?;
    if path_meta.file_type().is_symlink() {
        return None;
    }
    let handle_id = SampledFileIdentity::from_file_and_metadata(file, &handle_meta);
    let path_file = fs::File::open(temporary).ok()?;
    let path_open_meta = path_file.metadata().ok()?;
    let path_id = SampledFileIdentity::from_file_and_metadata(&path_file, &path_open_meta);
    if !handle_id.verified_eq(&path_id) {
        return None;
    }
    let fp = crate::git_auto::compute_file_fingerprint(temporary);
    // Re-verify pathname metadata after reading fingerprint to ensure no replacement occurred.
    let after_meta = fs::symlink_metadata(temporary).ok()?;
    if after_meta.file_type().is_symlink() {
        return None;
    }
    let after_file = fs::File::open(temporary).ok()?;
    let after_open_meta = after_file.metadata().ok()?;
    if !SampledFileIdentity::from_file_and_metadata(&after_file, &after_open_meta)
        .verified_eq(&handle_id)
    {
        return None;
    }
    Some((handle_id, fp))
}

/// R10-12 (Round 16): Marks an open Windows temporary file handle for deletion on close
/// (`SetFileInformationByHandle(FileDispositionInfo)`), eliminating any pathname race on
/// early write/cancel/permission/sync errors.
#[cfg(windows)]
fn mark_handle_delete_on_close(file: &fs::File) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    #[repr(C)]
    struct FileDispositionInfo {
        delete_file: u8,
    }
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            file_information_class: u32,
            lp_file_information: *const std::ffi::c_void,
            dw_buffer_size: u32,
        ) -> i32;
    }
    const FILE_DISPOSITION_INFO_CLASS: u32 = 4;
    let info = FileDispositionInfo { delete_file: 1 };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO_CLASS,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<FileDispositionInfo>() as u32,
        )
    };
    ok != 0
}

/// R10-12 (Round 16): Handles error cleanup when the original temporary file handle may
/// still be open (early write/cancel/permission/revalidation errors) OR already closed.
/// - On Windows with an open handle, uses handle-based deletion (`FileDispositionInfo`) so
///   another writer's replacement pathname can NEVER be unlinked.
/// - Otherwise derives positive ownership evidence directly from the open handle matching
///   `temporary`, and fails closed (preserving `temporary`) whenever ownership is uncertain!
fn cleanup_open_or_staged_temporary_after_error(
    temporary: &Path,
    open_file: Option<fs::File>,
    preserve_temporary_on_error: bool,
    staged_verification: Option<(&SampledFileIdentity, &str)>,
) {
    if preserve_temporary_on_error {
        drop(open_file);
        return;
    }
    if let Some(file) = open_file {
        #[cfg(windows)]
        {
            if mark_handle_delete_on_close(&file) {
                drop(file);
                return;
            }
        }
        let derived = verify_open_temp_handle_matches_path(&file, temporary);
        drop(file);
        if let Some((ref id, ref fp)) = derived {
            cleanup_staged_temporary_after_error(temporary, false, Some((id, fp.as_str())));
        }
        // Fail closed when open handle no longer matches `temporary`!
        return;
    }
    cleanup_staged_temporary_after_error(temporary, false, staged_verification);
}

/// R10-12 (Round 15/16/17): Production outer cleanup routine for staged temporary files after
/// an atomic write error. Refuses to delete `temporary` whenever `preserve_temporary_on_error`
/// is set, whenever ownership evidence (`staged_verification`) is absent (`None`), OR when
/// `temporary` no longer matches `(expected_id, expected_fp)` — failing closed on every
/// uncertain or concurrently replaced temporary file!
/// On Windows, reopens with `DELETE` access, verifies handle identity + content SHA-256 on
/// THAT open handle, and uses `SetFileInformationByHandle(FileDispositionInfo)` (never calling
/// raw pathname `remove_file`!).
fn cleanup_staged_temporary_after_error(
    temporary: &Path,
    preserve_temporary_on_error: bool,
    staged_verification: Option<(&SampledFileIdentity, &str)>,
) {
    if preserve_temporary_on_error {
        return;
    }
    let Some((expected_id, expected_fp)) = staged_verification else {
        return;
    };
    #[cfg(windows)]
    {
        use std::io::Read as _;
        use std::os::windows::fs::OpenOptionsExt as _;
        const GENERIC_READ: u32 = 0x8000_0000;
        const DELETE: u32 = 0x0001_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        let Ok(path_meta) = fs::symlink_metadata(temporary) else {
            return;
        };
        if path_meta.file_type().is_symlink() {
            return;
        }
        let Ok(mut reopened) = OpenOptions::new()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(temporary)
        else {
            return;
        };
        let Ok(handle_meta) = reopened.metadata() else {
            return;
        };
        // R21-P2-02 + R22-P1-06: Capture handle-derived `(volume_serial, file_index)` via
        // `from_file_and_metadata` and compare via strict `verified_eq` (failing closed on None)!
        if !SampledFileIdentity::from_file_and_metadata(&reopened, &handle_meta)
            .verified_eq(expected_id)
        {
            return;
        }
        let mut bytes = Vec::new();
        if reopened.read_to_end(&mut bytes).is_err() {
            return;
        }
        let fp = crate::git_auto::compute_bytes_fingerprint_with_mode(&bytes, false);
        if fp != expected_fp {
            return;
        }
        let _ = mark_handle_delete_on_close(&reopened);
        drop(reopened);
        return;
    }
    #[cfg(not(windows))]
    {
        // R24-P1-11: POSIX/Unix provides NO handle-bound unlink (`unlink(path)` always operates
        // on the pathname and can delete a concurrent external replacement placed at `temporary`
        // between final verification and unlink). On error/conflict/recovery paths where exclusive
        // handle-bound deletion is unavailable on Unix, preserve `temporary` untouched instead of
        // risking deletion of an unrelated concurrent replacement!
        let _ = (temporary, expected_id, expected_fp);
    }
}

/// R24-P1-11 + R25-P1-12: Happy-path Unix cleanup ONLY for a staged file inside our own
/// exclusively created `0o700` per-operation staging directory after a verified, conflict-free
/// publish/exchange. Pins the staging directory with `O_DIRECTORY | O_NOFOLLOW`, verifies
/// `uid == geteuid()` and `mode & 0o077 == 0` on the open directory fd, verifies the entry via
/// `openat(dir_fd, name, O_NOFOLLOW)` + identity + content SHA-256, and removes strictly via
/// `unlinkat(dir_fd, name, 0)` followed by `rmdir(stage_dir)` (eliminating ancestor-path TOCTOU
/// races and cross-user interference; POSIX provides no handle-bound `unlink_by_fd`, so a
/// hostile concurrent process running under the exact same UID could theoretically race between
/// `openat` verification and `unlinkat` inside the private `0o700` UUIDv7 directory, whereas
/// all error/conflict/recovery paths on Unix strictly preserve staged files without unlinking).
#[cfg(not(windows))]
fn cleanup_private_unix_stage_after_success(
    stage_dir: &Path,
    temporary: &Path,
    expected_id: &SampledFileIdentity,
    expected_fp: &str,
) {
    #[cfg(unix)]
    {
        use std::ffi::{CString, c_char};
        use std::io::Read as _;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
        use std::os::unix::io::{AsRawFd as _, FromRawFd as _};

        #[cfg(target_os = "macos")]
        const O_NOFOLLOW: i32 = 0x0100;
        #[cfg(target_os = "macos")]
        const O_DIRECTORY: i32 = 0x0010_0000;
        #[cfg(target_os = "macos")]
        const O_CLOEXEC: i32 = 0x0100_0000;

        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        const O_NOFOLLOW: i32 = 0o100000;
        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        const O_DIRECTORY: i32 = 0o40000;
        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        const O_CLOEXEC: i32 = 0o2000000;

        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "aarch64", target_arch = "arm"))
        ))]
        const O_NOFOLLOW: i32 = 0o400000;
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "aarch64", target_arch = "arm"))
        ))]
        const O_DIRECTORY: i32 = 0o200000;
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "aarch64", target_arch = "arm"))
        ))]
        const O_CLOEXEC: i32 = 0o2000000;

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        const O_NOFOLLOW: i32 = 0;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        const O_DIRECTORY: i32 = 0;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        const O_CLOEXEC: i32 = 0;

        unsafe extern "C" {
            fn geteuid() -> u32;
            fn openat(dirfd: i32, pathname: *const c_char, flags: i32) -> i32;
            fn unlinkat(dirfd: i32, pathname: *const c_char, flags: i32) -> i32;
        }

        let Some(file_name) = temporary.file_name() else {
            return;
        };
        let Ok(c_name) = CString::new(file_name.as_bytes()) else {
            return;
        };
        let Ok(dir_file) = OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
            .open(stage_dir)
        else {
            return;
        };
        let Ok(dir_meta) = dir_file.metadata() else {
            return;
        };
        // SAFETY: `geteuid()` takes no arguments and has no memory preconditions.
        let euid = unsafe { geteuid() };
        if !dir_meta.is_dir()
            || dir_meta.uid() != euid
            || (dir_meta.permissions().mode() & 0o077 != 0)
        {
            return;
        }
        // SAFETY: `dir_file` is an open `O_DIRECTORY | O_NOFOLLOW` fd and `c_name` is a valid CString.
        let entry_fd = unsafe {
            openat(
                dir_file.as_raw_fd(),
                c_name.as_ptr(),
                O_NOFOLLOW | O_CLOEXEC,
            )
        };
        if entry_fd < 0 {
            return;
        }
        // SAFETY: `entry_fd` is a freshly opened owned file descriptor returned by `openat`.
        let mut reopened = unsafe { fs::File::from_raw_fd(entry_fd) };
        let Ok(handle_meta) = reopened.metadata() else {
            return;
        };
        if !SampledFileIdentity::from_file_and_metadata(&reopened, &handle_meta)
            .verified_eq(expected_id)
        {
            return;
        }
        let mut bytes = Vec::new();
        if reopened.read_to_end(&mut bytes).is_err() {
            return;
        }
        let executable = handle_meta.permissions().mode() & 0o111 != 0;
        let fp = crate::git_auto::compute_bytes_fingerprint_with_mode(&bytes, executable);
        if fp != expected_fp {
            return;
        }
        drop(reopened);
        // SAFETY: `dir_file` is still open and pinned to our verified `0o700` staging directory.
        let _ = unsafe { unlinkat(dir_file.as_raw_fd(), c_name.as_ptr(), 0) };
        drop(dir_file);
        let _ = fs::remove_dir(stage_dir);
    }
    #[cfg(not(unix))]
    {
        let _ = (stage_dir, temporary, expected_id, expected_fp);
    }
}

/// R10-12: Windows `ReplaceFileW` lossless CAS and partial-failure preservation state machine,
/// extracted over an injectable `replace_file_op(replaced, replacement, backup)` closure so
/// `ERROR_UNABLE_TO_MOVE_REPLACEMENT_2` (1177), restore partial failures, and filename
/// collisions are verified directly under runtime fault injection as well as native Windows!
#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn execute_windows_replace_cas_with_op<F>(
    temporary: &Path,
    destination: &Path,
    parent: &Path,
    expected_identity: &SampledFileIdentity,
    expected_fp: &str,
    installed_identity: &SampledFileIdentity,
    installed_fp: &str,
    preserve_temporary_on_error: &mut bool,
    mut replace_file_op: F,
) -> Result<()>
where
    F: FnMut(&Path, &Path, &Path) -> io::Result<()>,
{
    let backup = allocate_fresh_preserved_path(parent, destination)?;
    if let Err(err) = replace_file_op(destination, temporary, &backup) {
        // R10-12: NEVER unconditionally delete `backup` after a failed `ReplaceFileW`!
        // On `ERROR_UNABLE_TO_MOVE_REPLACEMENT_2` (1177), Windows has ALREADY moved the
        // original `destination` to `backup` while leaving `destination` absent and
        // `temporary` unmoved. Recover losslessly or preserve EVERY uncertain copy!
        let backup_exists = fs::symlink_metadata(&backup).is_ok();
        let dest_exists = fs::symlink_metadata(destination).is_ok();
        if backup_exists && !dest_exists {
            // R24-P1-10: NEVER publish an unverified backup onto an absent destination!
            // Establish exact `(expected_identity, expected_fp)` evidence before restoring.
            if verify_existing_target_identity(&backup, expected_identity, expected_fp).is_err() {
                *preserve_temporary_on_error = true;
                return Err(ToolError::new(format!(
                    "atomically replace destination {} failed ({err}); backup at {} did not match original file identity/content so restoration was refused and both backup and temporary {} were preserved",
                    destination.display(),
                    backup.display(),
                    temporary.display()
                )));
            }
            match publish_temp_noreplace(&backup, destination) {
                Ok(()) => {
                    if verify_existing_target_identity(temporary, installed_identity, installed_fp)
                        .is_err()
                    {
                        *preserve_temporary_on_error = true;
                    }
                    return Err(ToolError::new(format!(
                        "atomically replace destination {} failed ({err}); restored original file intact from backup",
                        destination.display()
                    )));
                }
                Err(restore_err) => {
                    *preserve_temporary_on_error = true;
                    return Err(ToolError::new(format!(
                        "atomically replace destination {} failed ({err}) and automatic restoration from backup failed ({restore_err}); preserved original at {} and replacement at {}",
                        destination.display(),
                        backup.display(),
                        temporary.display()
                    )));
                }
            }
        }
        if backup_exists {
            if verify_existing_target_identity(&backup, installed_identity, installed_fp).is_ok()
                && dest_exists
            {
                // R23-P1-11: Never use raw pathname `fs::remove_file(&backup)` after verification;
                // use handle-bound verified cleanup (`FileDispositionInfo` on Windows)!
                cleanup_staged_temporary_after_error(
                    &backup,
                    false,
                    Some((installed_identity, installed_fp)),
                );
                if verify_existing_target_identity(temporary, installed_identity, installed_fp)
                    .is_err()
                {
                    *preserve_temporary_on_error = true;
                }
            } else {
                // R10-12 (Round 15): Uncertain partial failure where an unverified backup exists;
                // ALWAYS preserve `temporary` whenever its ownership/contents cannot be established
                // (preserving unconditionally on uncertain partial-replace errors!).
                *preserve_temporary_on_error = true;
                return Err(ToolError::new(format!(
                    "atomically replace destination {} failed ({err}); preserved uncertain backup copy at {} and temporary path at {}",
                    destination.display(),
                    backup.display(),
                    temporary.display()
                )));
            }
        } else if !dest_exists {
            *preserve_temporary_on_error = true;
            return Err(ToolError::new(format!(
                "atomically replace destination {} failed ({err}) leaving destination absent; preserved replacement at {}",
                destination.display(),
                temporary.display()
            )));
        } else if verify_existing_target_identity(temporary, installed_identity, installed_fp)
            .is_err()
        {
            *preserve_temporary_on_error = true;
        }
        return Err(ToolError::io(
            "atomically replace destination",
            destination,
            err,
        ));
    }

    match verify_existing_target_identity(&backup, expected_identity, expected_fp) {
        Ok(()) => {
            // R19-P1-02 + R20-P1-01: Verify newly installed `destination` matches our staged
            // replacement using replacement-aware Windows identity rules (`ReplaceFileW`
            // deliberately preserves the original destination's creation_time while retaining
            // the staged replacement's file ID, size, last_write_time, and exact SHA-256!).
            if let Err(staged_mismatch) = verify_installed_replaced_target(
                destination,
                expected_identity,
                installed_identity,
                installed_fp,
            ) {
                *preserve_temporary_on_error = true;
                if let Ok(displaced_mut) = allocate_fresh_preserved_path(parent, destination)
                    && replace_file_op(destination, &backup, &displaced_mut).is_ok()
                {
                    return Err(ToolError::new(format!(
                        "staged temporary file {} changed identity or contents concurrently before replacement; restored original destination {} intact (preserved mutated copy at {}: {staged_mismatch})",
                        temporary.display(),
                        destination.display(),
                        displaced_mut.display()
                    )));
                }
                return Err(ToolError::new(format!(
                    "staged temporary file {} changed identity or contents concurrently before replacement into {}; preserved original backup at {} ({staged_mismatch})",
                    temporary.display(),
                    destination.display(),
                    backup.display()
                )));
            }
            // R23-P1-11: Remove verified `&backup` via handle-bound verified cleanup
            // (`FileDispositionInfo` on Windows) so a concurrent replacement of `&backup`
            // between verification and cleanup can NEVER be unlinked!
            cleanup_staged_temporary_after_error(
                &backup,
                false,
                Some((expected_identity, expected_fp)),
            );
            Ok(())
        }
        Err(mismatch) => {
            // The first replace already consumed `temporary`; never let outer error cleanup
            // unlink any unrelated file later recreated at `temporary`!
            *preserve_temporary_on_error = true;
            // R23 Windows qualification: Sample BOTH the displaced backup's handle-derived
            // identity (failing closed on Windows whenever `(volume_serial, file_index)` is
            // missing!) AND exact content SHA-256 BEFORE attempting restoration! NEVER fall
            // back to `expected_identity` if sampling `&backup` fails!
            let displaced_backup_sample = fs::symlink_metadata(&backup)
                .ok()
                .filter(|m| !m.file_type().is_symlink())
                .and_then(|_| {
                    let mut f = fs::File::open(&backup).ok()?;
                    let meta = f.metadata().ok()?;
                    let id = SampledFileIdentity::from_file_and_metadata(&f, &meta);
                    #[cfg(windows)]
                    if id.volume_serial.is_none() || id.file_index.is_none() {
                        return None;
                    }
                    let mut bytes = Vec::new();
                    f.read_to_end(&mut bytes).ok()?;
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt as _;
                        meta.permissions().mode() & 0o111 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = false;
                    let fp =
                        crate::git_auto::compute_bytes_fingerprint_with_mode(&bytes, executable);
                    Some((id, fp))
                });
            let Some((displaced_backup_identity, displaced_backup_fp)) = displaced_backup_sample
            else {
                return Err(ToolError::new(format!(
                    "destination {} changed concurrently during atomic replace and displaced backup {} could not be verified; refusing restore and preserving backup intact ({mismatch})",
                    destination.display(),
                    backup.display()
                )));
            };
            // R10-12: Restore B via a second lossless `ReplaceFileW` saving whatever is at
            // `destination` into a non-colliding `displaced_c`, removing `displaced_c` ONLY
            // if it still matches our own `installed_identity`/`installed_fp`!
            let displaced_c = match allocate_fresh_preserved_path(parent, destination) {
                Ok(p) => p,
                Err(_) => {
                    return Err(ToolError::new(format!(
                        "destination {} changed concurrently during atomic replace; preserved displaced external copy at {} ({mismatch})",
                        destination.display(),
                        backup.display()
                    )));
                }
            };
            let can_try_restore = verify_installed_replaced_target(
                destination,
                &displaced_backup_identity,
                installed_identity,
                installed_fp,
            )
            .is_ok();
            #[cfg(test)]
            invoke_before_restore_swap_hook(destination);
            // Re-verify `&backup` STILL matches the exact sampled displaced external file B
            // right before executing the restore swap so a concurrent substitution of `&backup`
            // can NEVER overwrite `destination` with an unrelated file!
            let backup_still_intact = verify_existing_target_identity(
                &backup,
                &displaced_backup_identity,
                &displaced_backup_fp,
            )
            .is_ok();
            let restore_res = if can_try_restore && backup_still_intact {
                replace_file_op(destination, &backup, &displaced_c)
            } else if !backup_still_intact {
                Err(io::Error::other(
                    "displaced backup changed concurrently before restore attempt",
                ))
            } else {
                Err(io::Error::other(
                    "destination changed again before restore attempt",
                ))
            };
            match restore_res {
                Ok(()) => {
                    if remove_verified_replaced_target_if_matches(
                        &displaced_c,
                        &displaced_backup_identity,
                        installed_identity,
                        installed_fp,
                    ) {
                        Err(ToolError::new(format!(
                            "destination {} changed concurrently during atomic replace; restored external file intact ({mismatch})",
                            destination.display()
                        )))
                    } else {
                        Err(ToolError::new(format!(
                            "destination {} changed concurrently during atomic replace and restore; restored earlier external file and preserved concurrent external edit at {} ({mismatch})",
                            destination.display(),
                            displaced_c.display()
                        )))
                    }
                }
                Err(restore_err) => {
                    // R10-12: NEVER unconditionally delete `backup` OR `displaced_c` when
                    // restore fails! Verify identity before any cleanup and preserve ALL
                    // displaced external copies (e.g. both B at `backup` and C at `displaced_c`)!
                    let dest_exists = fs::symlink_metadata(destination).is_ok();
                    let disp_exists = fs::symlink_metadata(&displaced_c).is_ok();
                    let bak_exists = fs::symlink_metadata(&backup).is_ok();
                    let mut preserved_paths = Vec::new();
                    if bak_exists {
                        // R24-P1-10: NEVER publish a rejected or re-verification-failing backup
                        // onto an absent destination! Only restore when BOTH pre-swap verification
                        // succeeded AND immediate re-verification confirms `&backup` still matches
                        // the exact sampled displaced external file B!
                        let verified_for_fallback = backup_still_intact
                            && verify_existing_target_identity(
                                &backup,
                                &displaced_backup_identity,
                                &displaced_backup_fp,
                            )
                            .is_ok();
                        if !dest_exists
                            && verified_for_fallback
                            && publish_temp_noreplace(&backup, destination).is_ok()
                        {
                            // Verified B restored back to `destination`!
                        } else {
                            preserved_paths.push(backup.display().to_string());
                        }
                    }
                    if disp_exists {
                        if fs::symlink_metadata(destination).is_ok()
                            && remove_verified_replaced_target_if_matches(
                                &displaced_c,
                                &displaced_backup_identity,
                                installed_identity,
                                installed_fp,
                            )
                        {
                            // Verified our own displaced temp copy and deleted via handle.
                        } else {
                            preserved_paths.push(displaced_c.display().to_string());
                        }
                    }
                    if preserved_paths.is_empty() {
                        Err(ToolError::new(format!(
                            "destination {} changed concurrently during atomic replace; restored external file intact after fallback ({restore_err}; {mismatch})",
                            destination.display()
                        )))
                    } else {
                        Err(ToolError::new(format!(
                            "destination {} changed concurrently during atomic replace and restore failed ({restore_err}); preserved displaced external copy(s) at {} ({mismatch})",
                            destination.display(),
                            preserved_paths.join(", ")
                        )))
                    }
                }
            }
        }
    }
}

/// R10-12: Atomically swaps two existing directory entries (`renameat2(RENAME_EXCHANGE)` on Linux,
/// `renamex_np(RENAME_SWAP)` on macOS) so the displaced file stays intact for post-swap CAS verification.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange_paths_atomic(a: &Path, b: &Path) -> io::Result<()> {
    #[cfg(test)]
    if TEST_FORCE_EXCHANGE_UNSUPPORTED.with(|c| c.replace(false)) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "test-injected atomic exchange unsupported",
        ));
    }
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let src = CString::new(a.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in path"))?;
    let dst = CString::new(b.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in path"))?;
    #[cfg(target_os = "linux")]
    let rc = {
        use std::ffi::c_long;
        const AT_FDCWD: c_long = -100;
        const RENAME_EXCHANGE: c_long = 2;
        #[cfg(target_arch = "x86_64")]
        const SYS_RENAMEAT2: Option<c_long> = Some(316);
        #[cfg(any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        ))]
        const SYS_RENAMEAT2: Option<c_long> = Some(276);
        #[cfg(target_arch = "x86")]
        const SYS_RENAMEAT2: Option<c_long> = Some(353);
        #[cfg(target_arch = "arm")]
        const SYS_RENAMEAT2: Option<c_long> = Some(382);
        #[cfg(not(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "x86",
            target_arch = "arm"
        )))]
        const SYS_RENAMEAT2: Option<c_long> = None;

        let Some(sys_num) = SYS_RENAMEAT2 else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "renameat2 syscall number unavailable on this Linux architecture",
            ));
        };
        unsafe extern "C" {
            fn syscall(number: c_long, ...) -> c_long;
        }
        // SAFETY: Both C strings are valid NUL-terminated paths for the duration of the syscall;
        // invoking `syscall(SYS_renameat2, ...)` links cleanly on both glibc and static musl.
        unsafe {
            syscall(
                sys_num,
                AT_FDCWD,
                src.as_ptr(),
                AT_FDCWD,
                dst.as_ptr(),
                RENAME_EXCHANGE,
            ) as i32
        }
    };
    #[cfg(target_os = "macos")]
    let rc = {
        use std::ffi::c_char;
        const RENAME_SWAP: u32 = 0x0000_0002;
        unsafe extern "C" {
            fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
        }
        // SAFETY: Both C strings are valid NUL-terminated paths for the duration of the syscall.
        unsafe { renamex_np(src.as_ptr(), dst.as_ptr(), RENAME_SWAP) }
    };
    if rc == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

/// R10-12: Lossless atomic compare-and-swap replacement for an existing destination file.
///
/// Swaps/replaces `destination` while preserving the displaced file (`RENAME_EXCHANGE` on Linux,
/// `RENAME_SWAP` on macOS, `ReplaceFileW` with backup on Windows), verifies the displaced file's
/// exact identity and content digest against `(expected_identity, expected_fp)`, and if an
/// external modification landed right before the syscall, atomically restores the displaced
/// external file back to `destination` and returns an error instead of overwriting user edits!
#[allow(clippy::too_many_arguments)]
fn publish_existing_target_cas(
    temporary: &Path,
    destination: &Path,
    parent: &Path,
    expected_identity: &SampledFileIdentity,
    expected_fp: &str,
    installed_identity: &SampledFileIdentity,
    installed_fp: &str,
    preserve_temporary_on_error: &mut bool,
) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        match exchange_paths_atomic(temporary, destination) {
            Ok(()) => {
                // `temporary` now holds the EXACT file that was at `destination` at swap time!
                match verify_existing_target_identity(temporary, expected_identity, expected_fp) {
                    Ok(()) => {
                        // R19-P1-02: Verify newly installed `destination` STILL matches our exact
                        // `(installed_identity, installed_fp)` (catching in-place staged mutation
                        // between closing the staged handle and `RENAME_EXCHANGE` / `RENAME_SWAP`!).
                        if let Err(staged_mismatch) = verify_existing_target_identity(
                            destination,
                            installed_identity,
                            installed_fp,
                        ) {
                            *preserve_temporary_on_error = true;
                            if exchange_paths_atomic(temporary, destination).is_ok() {
                                return Err(ToolError::new(format!(
                                    "staged temporary file {} changed identity or contents concurrently before replacement; restored original destination {} intact ({staged_mismatch})",
                                    temporary.display(),
                                    destination.display()
                                )));
                            }
                            return Err(ToolError::new(format!(
                                "staged temporary file {} changed identity or contents concurrently before replacement into {}; preserved original file at {} ({staged_mismatch})",
                                temporary.display(),
                                destination.display(),
                                temporary.display()
                            )));
                        }
                        // R23-P1-11 + R24-P1-11: On Unix, clean up the swapped-out old file ONLY
                        // when staged inside our own exclusive `0o700` per-operation staging dir!
                        if let Some(stage_dir) = temporary.parent().filter(|p| *p != parent) {
                            cleanup_private_unix_stage_after_success(
                                stage_dir,
                                temporary,
                                expected_identity,
                                expected_fp,
                            );
                        }
                        Ok(())
                    }
                    Err(mismatch) => {
                        // Concurrent external save B detected! Attempt lossless swap-back ONLY
                        // if `destination` still holds our newly installed inode, AND after the
                        // second swap verify that `temporary` STILL holds our installed inode
                        // before removing `temporary` (if a third concurrent edit C arrived right
                        // before the second swap, `temporary` now holds C and MUST be preserved!).
                        let can_try_restore = verify_existing_target_identity(
                            destination,
                            installed_identity,
                            installed_fp,
                        )
                        .is_ok();
                        #[cfg(test)]
                        invoke_before_restore_swap_hook(destination);
                        if can_try_restore && exchange_paths_atomic(temporary, destination).is_ok()
                        {
                            if verify_existing_target_identity(
                                temporary,
                                installed_identity,
                                installed_fp,
                            )
                            .is_ok()
                            {
                                cleanup_staged_temporary_after_error(
                                    temporary,
                                    false,
                                    Some((installed_identity, installed_fp)),
                                );
                                return Err(ToolError::new(format!(
                                    "destination {} changed concurrently during atomic replace; restored external file intact ({mismatch})",
                                    destination.display()
                                )));
                            }
                            // Third external version C arrived between verification and swap-back!
                            // `destination` holds B and `temporary` holds C: preserve C using
                            // collision-free no-replace semantics outside temporary cleanup!
                            let preserved_path = preserve_displaced_file_noreplace(
                                temporary,
                                parent,
                                destination,
                                preserve_temporary_on_error,
                            );
                            return Err(ToolError::new(format!(
                                "destination {} changed concurrently during atomic replace and restore; restored earlier external file and preserved concurrent external edit at {} ({mismatch})",
                                destination.display(),
                                preserved_path.display()
                            )));
                        }
                        // Move displaced external file B to a preserved recovery path using
                        // collision-free no-replace semantics; if all attempts fail, inhibit unlink!
                        let preserved_path = preserve_displaced_file_noreplace(
                            temporary,
                            parent,
                            destination,
                            preserve_temporary_on_error,
                        );
                        Err(ToolError::new(format!(
                            "destination {} changed concurrently during atomic replace; preserved displaced external copy at {} ({mismatch})",
                            destination.display(),
                            preserved_path.display()
                        )))
                    }
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
                ) || err
                    .raw_os_error()
                    .is_some_and(|code| code == 38 || code == 95 || code == 22) =>
            {
                // R10-12: Fail closed when the filesystem cannot provide lossless atomic swap
                // (`RENAME_EXCHANGE` / `RENAME_SWAP`). A hard-link backup + `rename` fallback
                // cannot prevent a concurrent external rename from being overwritten.
                Err(ToolError::io(
                    "atomically replace existing destination losslessly (filesystem does not support atomic exchange; refusing racy rename)",
                    destination,
                    err,
                ))
            }
            Err(err) => Err(ToolError::io(
                "atomically replace destination",
                destination,
                err,
            )),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        const REPLACEFILE_IGNORE_MERGE_ERRORS: u32 = 0x0000_0002;
        unsafe extern "system" {
            fn ReplaceFileW(
                replaced_file_name: *const u16,
                replacement_file_name: *const u16,
                backup_file_name: *const u16,
                replace_flags: u32,
                exclude: *mut std::ffi::c_void,
                reserved: *mut std::ffi::c_void,
            ) -> i32;
        }
        let to_wide = |p: &Path| -> Vec<u16> {
            let mut w: Vec<u16> = p.as_os_str().encode_wide().collect();
            w.push(0);
            w
        };
        execute_windows_replace_cas_with_op(
            temporary,
            destination,
            parent,
            expected_identity,
            expected_fp,
            installed_identity,
            installed_fp,
            preserve_temporary_on_error,
            |replaced, replacement, backup| {
                let dst_w = to_wide(replaced);
                let tmp_w = to_wide(replacement);
                let bak_w = to_wide(backup);
                // SAFETY: All three buffers are valid NUL-terminated UTF-16 paths.
                let ok = unsafe {
                    ReplaceFileW(
                        dst_w.as_ptr(),
                        tmp_w.as_ptr(),
                        bak_w.as_ptr(),
                        REPLACEFILE_IGNORE_MERGE_ERRORS,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if ok != 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            },
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (
            temporary,
            destination,
            parent,
            expected_identity,
            expected_fp,
            installed_identity,
            installed_fp,
            preserve_temporary_on_error,
        );
        Err(ToolError::new(
            "atomic compare-and-swap file replacement is unsupported on this platform",
        ))
    }
}

/// R20-P1-01: Replacement-aware post-`ReplaceFileW` verification of newly installed
/// `destination`. Verifies exact SHA-256 content fingerprint AND stable file identity while
/// allowing Windows `ReplaceFileW` to preserve the original destination's `creation_time` and
/// merged file attributes!
#[cfg(any(windows, test))]
fn verify_installed_replaced_target(
    destination: &Path,
    expected_original: &SampledFileIdentity,
    installed_staged: &SampledFileIdentity,
    installed_fp: &str,
) -> Result<()> {
    #[cfg(not(windows))]
    {
        let _ = expected_original;
        verify_existing_target_identity(destination, installed_staged, installed_fp)
    }
    #[cfg(windows)]
    {
        let link_meta = fs::symlink_metadata(destination).map_err(|err| {
            ToolError::io("verify installed replaced destination", destination, err)
        })?;
        if link_meta.file_type().is_symlink() != installed_staged.is_symlink {
            return Err(ToolError::new(format!(
                "installed destination {} changed file type concurrently during replacement",
                destination.display()
            )));
        }
        let mut f = fs::File::open(destination).map_err(|err| {
            ToolError::io("open installed replaced destination", destination, err)
        })?;
        let meta = f.metadata().map_err(|err| {
            ToolError::io("stat installed replaced destination", destination, err)
        })?;
        let actual = SampledFileIdentity::from_file_and_metadata(&f, &meta);
        let actual_vid = actual.volume_serial.zip(actual.file_index);
        let staged_vid = installed_staged
            .volume_serial
            .zip(installed_staged.file_index);
        if !windows_replaced_identity_compatible(
            actual_vid,
            staged_vid,
            actual.file_size,
            installed_staged.file_size,
            actual.last_write_time,
            installed_staged.last_write_time,
            actual.creation_time,
            expected_original.creation_time,
            installed_staged.creation_time,
        ) {
            return Err(ToolError::new(format!(
                "installed destination {} changed identity or metadata concurrently during replacement",
                destination.display()
            )));
        }
        let mut bytes = Vec::new();
        f.read_to_end(&mut bytes).map_err(|err| {
            ToolError::io("read installed replaced destination", destination, err)
        })?;
        let actual_fp = crate::git_auto::compute_bytes_fingerprint_with_mode(&bytes, false);
        if actual_fp != installed_fp {
            return Err(ToolError::new(format!(
                "installed destination {} changed content concurrently during replacement",
                destination.display()
            )));
        }
        Ok(())
    }
}

/// Handle-bound replacement-aware cleanup for `displaced_c` produced by Windows `ReplaceFileW`
/// rollback. On Windows, reopens with `GENERIC_READ | DELETE`, validates handle-derived
/// `(volume_serial, file_index)` + replacement-aware metadata + exact SHA-256 on THAT SAME
/// OPEN HANDLE, and marks delete-on-close (`FileDispositionInfo`) — failing closed without
/// unlinking if anything fails or differs!
#[cfg(any(windows, test))]
fn remove_verified_replaced_target_if_matches(
    path: &Path,
    expected_original: &SampledFileIdentity,
    installed_staged: &SampledFileIdentity,
    installed_fp: &str,
) -> bool {
    #[cfg(not(windows))]
    {
        if verify_installed_replaced_target(path, expected_original, installed_staged, installed_fp)
            .is_ok()
        {
            let _ = fs::remove_file(path);
            true
        } else {
            false
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const GENERIC_READ: u32 = 0x8000_0000;
        const DELETE: u32 = 0x0001_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        let Ok(link_meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if link_meta.file_type().is_symlink() != installed_staged.is_symlink {
            return false;
        }
        let Ok(mut reopened) = OpenOptions::new()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)
        else {
            return false;
        };
        let Ok(handle_meta) = reopened.metadata() else {
            return false;
        };
        let actual = SampledFileIdentity::from_file_and_metadata(&reopened, &handle_meta);
        if !windows_replaced_identity_compatible(
            actual.volume_serial.zip(actual.file_index),
            installed_staged
                .volume_serial
                .zip(installed_staged.file_index),
            actual.file_size,
            installed_staged.file_size,
            actual.last_write_time,
            installed_staged.last_write_time,
            actual.creation_time,
            expected_original.creation_time,
            installed_staged.creation_time,
        ) {
            return false;
        }
        let mut bytes = Vec::new();
        if reopened.read_to_end(&mut bytes).is_err() {
            return false;
        }
        let actual_fp = crate::git_auto::compute_bytes_fingerprint_with_mode(&bytes, false);
        if actual_fp != installed_fp {
            return false;
        }
        let marked = mark_handle_delete_on_close(&reopened);
        drop(reopened);
        marked
    }
}

/// R9-12 + R10-12: Confirms the destination still corresponds to the exact sampled existing
/// target AND exact sampled content fingerprint immediately prior to atomic rename so external
/// delete, inode-replace, chmod, OR same-inode in-place overwrite races all fail closed!
fn verify_existing_target_identity(
    destination: &Path,
    expected: &SampledFileIdentity,
    expected_fp: &str,
) -> Result<()> {
    let cur = fs::symlink_metadata(destination).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ToolError::new(format!(
                "destination {} was removed concurrently before atomic replace",
                destination.display()
            ))
        } else {
            ToolError::io("revalidate destination before replace", destination, err)
        }
    })?;
    if cur.file_type().is_symlink() != expected.is_symlink {
        return Err(ToolError::new(format!(
            "destination {} changed file type concurrently before atomic replace",
            destination.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if cur.dev() != expected.dev || cur.ino() != expected.ino || cur.mode() != expected.mode {
            return Err(ToolError::new(format!(
                "destination {} changed identity or permissions concurrently before atomic replace",
                destination.display()
            )));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if cur.file_size() != expected.file_size
            || cur.creation_time() != expected.creation_time
            || cur.last_write_time() != expected.last_write_time
            || cur.file_attributes() != expected.file_attributes
        {
            return Err(ToolError::new(format!(
                "destination {} changed metadata or attributes concurrently before atomic replace",
                destination.display()
            )));
        }
        // R21-P1-01: Require populated stable Windows `(volume_serial, file_index)` on BOTH
        // sides so missing handle IDs can never skip identity verification!
        let (Some(ev), Some(ei)) = (expected.volume_serial, expected.file_index) else {
            return Err(ToolError::new(format!(
                "destination {} lacks stable Windows file identity before atomic replace; failing closed",
                destination.display()
            )));
        };
        let f = fs::File::open(destination).map_err(|err| {
            ToolError::io(
                "open destination for Windows file identity verification",
                destination,
                err,
            )
        })?;
        let Some((cv, ci)) = windows_handle_volume_and_index(&f) else {
            return Err(ToolError::new(format!(
                "could not read stable Windows file identity for destination {} before atomic replace; failing closed",
                destination.display()
            )));
        };
        if cv != ev || ci != ei {
            return Err(ToolError::new(format!(
                "destination {} changed Windows file identity concurrently before atomic replace",
                destination.display()
            )));
        }
    }
    // R10-12: On ALL platforms (including Unix!), also verify content fingerprint so a
    // same-inode external write (`O_WRONLY` / truncate-and-rewrite) cannot slip through!
    let cur_fp = crate::git_auto::compute_file_fingerprint(destination);
    if cur_fp != expected_fp {
        return Err(ToolError::new(format!(
            "destination {} changed content concurrently before atomic replace",
            destination.display()
        )));
    }
    Ok(())
}

/// R8-16 + R9-12: Samples pre-edit bytes/fingerprint, inode identity, AND inherited permissions
/// from ONE opened `File` handle (or returns `PreMutationTarget::Absent` explicitly).
fn read_single_handle_pre_mutation(
    abs_path: &Path,
    max_bytes: Option<usize>,
) -> Result<PreMutationTarget> {
    let link_meta = match fs::symlink_metadata(abs_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(PreMutationTarget::Absent);
        }
        Err(err) => return Err(ToolError::io("inspect destination", abs_path, err)),
    };
    if link_meta.file_type().is_symlink() {
        let fp = crate::git_auto::compute_file_fingerprint(abs_path);
        return Ok(PreMutationTarget::Present {
            permissions: inheritable_permissions(link_meta.permissions()),
            pre_fingerprint: fp,
            identity: SampledFileIdentity::from_metadata(&link_meta),
        });
    }
    let mut file = match fs::File::open(abs_path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(PreMutationTarget::Absent);
        }
        Err(err) => return Err(ToolError::io("open destination", abs_path, err)),
    };
    let meta = file
        .metadata()
        .map_err(|err| ToolError::io("stat opened destination", abs_path, err))?;
    let identity = SampledFileIdentity::from_file_and_metadata(&file, &meta);
    #[cfg(unix)]
    let pre_exec = {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let pre_exec = false;
    let permissions = inheritable_permissions(meta.permissions());
    if let Some(limit) = max_bytes
        && meta.len() as usize > limit
    {
        return Ok(PreMutationTarget::Present {
            permissions,
            pre_fingerprint: "unreadable".to_owned(),
            identity,
        });
    }
    let mut bytes = Vec::new();
    let fp = match file.read_to_end(&mut bytes) {
        Ok(_) => crate::git_auto::compute_bytes_fingerprint_with_mode(&bytes, pre_exec),
        Err(_) => "unreadable".to_owned(),
    };
    Ok(PreMutationTarget::Present {
        permissions,
        pre_fingerprint: fp,
        identity,
    })
}

/// R8-16 + R9-12: Single-handle reader for `edit` returning `(bytes, PreMutationTarget)`
/// from ONE opened `File` handle so pre-edit content, fingerprint, inode identity, and
/// inherited executable bit are atomically bound to the exact same inode snapshot.
fn read_single_handle_edit_source(
    abs_path: &Path,
    display: &str,
    limit: usize,
    cancellation: &CancellationToken,
) -> Result<(Vec<u8>, PreMutationTarget)> {
    check_cancelled(cancellation)?;
    let mut file = fs::File::open(abs_path)
        .map_err(|err| ToolError::io("open file for edit", abs_path, err))?;
    let meta = file
        .metadata()
        .map_err(|err| ToolError::io("stat file for edit", abs_path, err))?;
    // R21-P1-01: Populate handle-derived Windows `(volume_serial, file_index)` for edit
    // source verification too (never metadata-only `None`)!
    let identity = SampledFileIdentity::from_file_and_metadata(&file, &meta);
    #[cfg(unix)]
    let pre_exec = {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let pre_exec = false;
    let permissions = inheritable_permissions(meta.permissions());
    let mut bytes = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        check_cancelled(cancellation)?;
        let n = file
            .read(&mut buf)
            .map_err(|err| ToolError::io("read file for edit", abs_path, err))?;
        if n == 0 {
            break;
        }
        if bytes.len().saturating_add(n) > limit {
            return Err(ToolError::new(format!(
                "{display} exceeds the {limit}-byte edit limit"
            )));
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let pre_fingerprint = crate::git_auto::compute_bytes_fingerprint_with_mode(&bytes, pre_exec);
    Ok((
        bytes,
        PreMutationTarget::Present {
            permissions,
            pre_fingerprint,
            identity,
        },
    ))
}

/// Splits a leading byte-order mark off decoded text, as pi does before
/// matching `old_text`.
fn split_bom(content: &str) -> (&str, &str) {
    match content.strip_prefix('\u{FEFF}') {
        Some(text) => ("\u{FEFF}", text),
        None => ("", content),
    }
}

fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// What a successful `edit` reports.
struct WriteOutcome {
    text: String,
    path: String,
    pre_fingerprint: String,
    pre_existed: bool,
    post_fingerprint: String,
}

struct EditOutcome {
    text: String,
    /// Removed and added lines per change, with hunk headers in the new
    /// file's numbering, for interfaces (pi's `details.diff`).
    diff: String,
    /// The first changed line of the new file (pi's `firstChangedLine`).
    first_changed_line: usize,
    path: String,
    pre_fingerprint: String,
    post_fingerprint: String,
}

/// One `edits[]` entry, already LF-normalised.
#[derive(Clone, Debug, Eq, PartialEq)]
struct EditRequest {
    old_text: String,
    new_text: String,
}

/// A replacement of `length` bytes at `index` (pi's `TextReplacement`).
#[derive(Clone, Debug, Eq, PartialEq)]
struct TextReplacement {
    index: usize,
    length: usize,
    new_text: String,
}

struct AppliedEdits {
    base_content: String,
    new_content: String,
    /// Sorted replacements of `base_content` that produce `new_content`.
    replacements: Vec<TextReplacement>,
}

/// Puts the other forms [`edit_arguments`] takes into the one the schema
/// describes, which is what a call is checked against before it runs.
fn prepare_edit_arguments(mut arguments: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let mut edits = match arguments.get("edits") {
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(items)) => items,
            Ok(object @ Value::Object(_)) => vec![object],
            _ => return arguments,
        },
        Some(Value::Array(items)) => items.clone(),
        Some(object @ Value::Object(_)) => vec![object.clone()],
        Some(Value::Null) | None => Vec::new(),
        Some(_) => return arguments,
    };
    for (old, new) in [("oldText", "newText"), ("old_text", "new_text")] {
        if arguments.get(old).is_some_and(Value::is_string)
            && arguments.get(new).is_some_and(Value::is_string)
        {
            let old_text = arguments.remove(old);
            let new_text = arguments.remove(new);
            edits.push(json!({ "oldText": old_text, "newText": new_text }));
            break;
        }
    }
    if !edits.is_empty() {
        arguments.insert("edits".to_owned(), Value::Array(edits));
    }
    arguments
}

/// pi's `prepareEditArguments` plus `validateEditInput`: `edits` may arrive as
/// an array, a JSON string of one, or a single object, and the legacy
/// top-level `oldText`/`newText` (or GoshCoder's earlier `old_text`/
/// `new_text`) pair is appended as one more edit.
fn edit_arguments(parameters: &BTreeMap<String, Value>) -> Result<Vec<EditRequest>> {
    fn pair(value: &Value) -> Option<EditRequest> {
        let field = |camel: &str, snake: &str| {
            value
                .get(camel)
                .or_else(|| value.get(snake))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        Some(EditRequest {
            old_text: field("oldText", "old_text")?,
            new_text: field("newText", "new_text")?,
        })
    }
    let invalid = || {
        ToolError::new(
            "Edit tool input is invalid. edits must contain at least one replacement with string oldText and newText.",
        )
    };

    let mut edits = Vec::new();
    let listed = match parameters.get("edits") {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text).ok(),
        Some(value) => Some(value.clone()),
        None => None,
    };
    match listed {
        Some(Value::Array(items)) => {
            for item in &items {
                edits.push(pair(item).ok_or_else(invalid)?);
            }
        }
        Some(Value::Null) | None => {}
        Some(object @ Value::Object(_)) => edits.push(pair(&object).ok_or_else(invalid)?),
        Some(_) => return Err(invalid()),
    }
    let top_level = Value::Object(
        parameters
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    if let Some(legacy) = pair(&top_level) {
        edits.push(legacy);
    }
    if edits.is_empty() {
        return Err(invalid());
    }
    Ok(edits
        .into_iter()
        .map(|edit| EditRequest {
            old_text: normalize_to_lf(&edit.old_text),
            new_text: normalize_to_lf(&edit.new_text),
        })
        .collect())
}

/// pi's `normalizeForFuzzyMatch`: trailing whitespace per line, smart quotes,
/// Unicode dashes and special spaces. Deviation: pi first applies Unicode
/// NFKC, which needs normalisation tables the standard library does not
/// carry; GoshCoder adds no crate for it.
fn normalize_for_fuzzy_match(text: &str) -> String {
    text.split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .map(|character| match character {
            '\u{2018}'..='\u{201B}' => '\'',
            '\u{201C}'..='\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

/// pi's `fuzzyFindText`: an exact match in `content`, else a match in its
/// fuzzy-normalised form. Returns the index, the matched length and whether
/// the fuzzy form was used (its offsets then refer to that form).
fn fuzzy_find_text(content: &str, old_text: &str) -> Option<(usize, usize, bool)> {
    if let Some(index) = content.find(old_text) {
        return Some((index, old_text.len(), false));
    }
    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old = normalize_for_fuzzy_match(old_text);
    if fuzzy_old.is_empty() {
        return None;
    }
    fuzzy_content
        .find(&fuzzy_old)
        .map(|index| (index, fuzzy_old.len(), true))
}

/// pi's `applyEditsToNormalizedContent`, with its error wording.
fn apply_edits_to_normalized_content(
    normalized: &str,
    edits: &[EditRequest],
    path: &str,
) -> Result<AppliedEdits> {
    let total = edits.len();
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(ToolError::new(if total == 1 {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{index}].oldText must not be empty in {path}.")
            }));
        }
    }

    let used_fuzzy = edits
        .iter()
        .any(|edit| fuzzy_find_text(normalized, &edit.old_text).is_some_and(|(_, _, fuzzy)| fuzzy));
    let replacement_base = if used_fuzzy {
        normalize_for_fuzzy_match(normalized)
    } else {
        normalized.to_owned()
    };
    let fuzzy_base = normalize_for_fuzzy_match(&replacement_base);

    let mut matched = Vec::with_capacity(total);
    for (index, edit) in edits.iter().enumerate() {
        let Some((position, length, _)) = fuzzy_find_text(&replacement_base, &edit.old_text) else {
            return Err(ToolError::new(if total == 1 {
                format!(
                    "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
                )
            } else {
                format!(
                    "Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines."
                )
            }));
        };
        let fuzzy_old = normalize_for_fuzzy_match(&edit.old_text);
        let occurrences = if fuzzy_old.is_empty() {
            1
        } else {
            fuzzy_base.matches(fuzzy_old.as_str()).count()
        };
        if occurrences > 1 {
            return Err(ToolError::new(if total == 1 {
                format!(
                    "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
                )
            } else {
                format!(
                    "Found {occurrences} occurrences of edits[{index}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
                )
            }));
        }
        matched.push((
            index,
            TextReplacement {
                index: position,
                length,
                new_text: edit.new_text.clone(),
            },
        ));
    }

    matched.sort_by_key(|(_, replacement)| replacement.index);
    for pair in matched.windows(2) {
        let (previous_index, previous) = &pair[0];
        let (current_index, current) = &pair[1];
        if previous.index + previous.length > current.index {
            return Err(ToolError::new(format!(
                "edits[{previous_index}] and edits[{current_index}] overlap in {path}. Merge them into one edit or target disjoint regions."
            )));
        }
    }
    let matched = matched
        .into_iter()
        .map(|(_, replacement)| replacement)
        .collect::<Vec<_>>();

    let replacements = if used_fuzzy {
        widen_replacements_to_lines(normalized, &replacement_base, &matched)?
    } else {
        matched
    };
    let new_content = apply_replacements(normalized, &replacements, 0);
    if new_content == normalized {
        return Err(ToolError::new(if total == 1 {
            format!(
                "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        }));
    }
    Ok(AppliedEdits {
        base_content: normalized.to_owned(),
        new_content,
        replacements,
    })
}

/// Byte spans of each line including its `\n` (pi's `getLineSpans`).
fn line_spans(content: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0;
    for (index, byte) in content.bytes().enumerate() {
        if byte == b'\n' {
            spans.push((start, index + 1));
            start = index + 1;
        }
    }
    if start < content.len() {
        spans.push((start, content.len()));
    }
    spans
}

/// pi's `widenReplacementsToLines`: replacements matched in the fuzzy form
/// rewrite only the lines they touch, taken from that form; every other line
/// keeps its original text.
fn widen_replacements_to_lines(
    original: &str,
    base: &str,
    replacements: &[TextReplacement],
) -> Result<Vec<TextReplacement>> {
    let original_lines = line_spans(original);
    let base_lines = line_spans(base);
    if original_lines.len() != base_lines.len() {
        return Err(ToolError::new(
            "Cannot preserve unchanged lines because the base content has a different line count.",
        ));
    }
    let line_range = |replacement: &TextReplacement| -> Result<(usize, usize)> {
        let end = replacement.index + replacement.length;
        let start_line = base_lines
            .iter()
            .position(|(start, stop)| replacement.index >= *start && replacement.index < *stop)
            .ok_or_else(|| ToolError::new("Replacement range is outside the base content."))?;
        let mut end_line = start_line;
        while end_line < base_lines.len() && base_lines[end_line].1 < end {
            end_line += 1;
        }
        if end_line >= base_lines.len() {
            return Err(ToolError::new(
                "Replacement range is outside the base content.",
            ));
        }
        Ok((start_line, end_line + 1))
    };

    let mut groups: Vec<(usize, usize, Vec<TextReplacement>)> = Vec::new();
    for replacement in replacements {
        let (start_line, end_line) = line_range(replacement)?;
        if let Some(current) = groups.last_mut()
            && start_line < current.1
        {
            current.1 = current.1.max(end_line);
            current.2.push(replacement.clone());
            continue;
        }
        groups.push((start_line, end_line, vec![replacement.clone()]));
    }
    Ok(groups
        .into_iter()
        .map(|(start_line, end_line, group)| {
            let group_start = base_lines[start_line].0;
            let group_end = base_lines[end_line - 1].1;
            let original_start = original_lines[start_line].0;
            TextReplacement {
                index: original_start,
                length: original_lines[end_line - 1].1 - original_start,
                new_text: apply_replacements(&base[group_start..group_end], &group, group_start),
            }
        })
        .collect())
}

/// Applies sorted replacements whose indices are `offset` past the start of
/// `content`.
fn apply_replacements(content: &str, replacements: &[TextReplacement], offset: usize) -> String {
    let mut result = String::with_capacity(content.len());
    let mut position = 0;
    for replacement in replacements {
        let start = replacement.index - offset;
        result.push_str(&content[position..start]);
        result.push_str(&replacement.new_text);
        position = start + replacement.length;
    }
    result.push_str(&content[position..]);
    result
}

/// pi's `applyReplacementsToOriginal`: replacements found in
/// `normalize_to_lf(original)` are spliced into `original` itself. Text
/// outside them keeps its bytes, line endings included; line breaks in new
/// text take the ending of the line where the replacement starts.
fn apply_replacements_to_original(original: &str, replacements: &[TextReplacement]) -> String {
    // Only a CRLF changes length when normalising: the LF of the n-th CRLF
    // (at original offset p) sits at p - n in the normalised text.
    let mut crlf_before = 0usize;
    let mut next_crlf = original.find("\r\n");
    let mut to_original = |offset: usize| -> usize {
        while let Some(crlf) = next_crlf {
            if crlf - crlf_before >= offset {
                break;
            }
            crlf_before += 1;
            next_crlf = original[crlf + 2..]
                .find("\r\n")
                .map(|found| found + crlf + 2);
        }
        offset + crlf_before
    };

    let mut result = String::with_capacity(original.len());
    let mut ends_with_cr = false;
    let mut push = |result: &mut String, part: &str| {
        if part.is_empty() {
            return;
        }
        // A CR before a seam and an LF after it would merge into one CRLF;
        // an extra LF keeps the line breaks the diff shows.
        if ends_with_cr && part.starts_with('\n') {
            result.push('\n');
        }
        result.push_str(part);
        ends_with_cr = part.ends_with('\r');
    };
    let mut position = 0;
    for replacement in replacements {
        let start = to_original(replacement.index);
        push(&mut result, &original[position..start]);
        let ending = line_ending_at(original, start);
        if ending == "\n" {
            push(&mut result, &replacement.new_text);
        } else {
            push(&mut result, &replacement.new_text.replace('\n', ending));
        }
        position = to_original(replacement.index + replacement.length);
    }
    push(&mut result, &original[position..]);
    result
}

/// pi's `getLineEndingAt`: the ending of the line holding `offset`, or of the
/// line before for an unterminated last line. A lone CR counts only in files
/// without any LF (classic Mac endings).
fn line_ending_at(content: &str, offset: usize) -> &'static str {
    let bytes = content.as_bytes();
    let line_feed = bytes[offset..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|found| found + offset)
        .or_else(|| {
            bytes[..(offset + 1).min(bytes.len())]
                .iter()
                .rposition(|byte| *byte == b'\n')
        });
    match line_feed {
        None if content.contains('\r') => "\r",
        None => "\n",
        Some(line_feed) if line_feed > 0 && bytes[line_feed - 1] == b'\r' => "\r\n",
        Some(_) => "\n",
    }
}

struct EditDiff {
    text: String,
    first_changed_line: usize,
}

/// A small unified-style diff of the changed lines, one hunk per
/// replacement, numbered as pi's `generateDiffString` numbers them.
fn edit_diff(base: &str, replacements: &[TextReplacement]) -> EditDiff {
    let mut hunks = Vec::new();
    let mut first_changed_line = 0;
    let mut line_delta: isize = 0;
    for replacement in replacements {
        let end = replacement.index + replacement.length;
        let line_start = base[..replacement.index]
            .rfind('\n')
            .map_or(0, |found| found + 1);
        let line_end = base[end..]
            .find('\n')
            .map_or(base.len(), |found| found + end);
        let old_block = &base[line_start..line_end];
        let new_block = format!(
            "{}{}{}",
            &base[line_start..replacement.index],
            replacement.new_text,
            &base[end..line_end]
        );
        let old_lines = old_block.split('\n').collect::<Vec<_>>();
        let new_lines = new_block.split('\n').collect::<Vec<_>>();
        let prefix = old_lines
            .iter()
            .zip(&new_lines)
            .take_while(|(old, new)| old == new)
            .count();
        let suffix = old_lines[prefix..]
            .iter()
            .rev()
            .zip(new_lines[prefix..].iter().rev())
            .take_while(|(old, new)| old == new)
            .count();
        let removed = &old_lines[prefix..old_lines.len() - suffix];
        let added = &new_lines[prefix..new_lines.len() - suffix];
        let old_start = base[..line_start].matches('\n').count() + 1 + prefix;
        let new_start = old_start.saturating_add_signed(line_delta);
        if first_changed_line == 0 {
            first_changed_line = new_start;
        }
        line_delta += new_lines.len() as isize - old_lines.len() as isize;
        let mut hunk = vec![format!(
            "@@ -{old_start},{} +{new_start},{} @@",
            removed.len(),
            added.len()
        )];
        hunk.extend(removed.iter().map(|line| format!("-{line}")));
        hunk.extend(added.iter().map(|line| format!("+{line}")));
        hunks.push(hunk.join("\n"));
    }
    EditDiff {
        text: hunks.join("\n"),
        first_changed_line: first_changed_line.max(1),
    }
}

/// Kills the child's whole process tree, as pi's `killProcessTree` does, and
/// returns whether the tree (not just the immediate child) is known dead.
/// On Unix the child must have been started as the leader of its own
/// process group.
pub(crate) fn kill_process_tree(child: &mut Child) -> bool {
    #[cfg(unix)]
    let group_killed = {
        // `process_group(0)` made the child lead a group whose id equals its
        // pid, so one negative-pid signal reaches every descendant.
        let pid = i32::try_from(child.id()).unwrap_or(0);
        // macOS signals group members one by one, so a killed child can wake
        // its shell before the shell is signalled and `a; b` starts `b`
        // (pi #11252). Stopping the group first narrows that window; SIGKILL
        // still ends stopped processes. Linux signals the group atomically.
        #[cfg(target_os = "macos")]
        if pid > 0 {
            // SAFETY: as for the kill below.
            unsafe { kill(-pid, SIGSTOP) };
        }
        // SAFETY: kill(2) takes two plain integers and has no memory
        // preconditions; a stale pid only yields ESRCH.
        pid > 0 && unsafe { kill(-pid, SIGKILL) } == 0
    };
    #[cfg(windows)]
    let group_killed = {
        // Windows has no process-group signal; taskkill /T walks the tree.
        // Use the System32 copy so cleanup does not depend on PATH.
        let system_root =
            std::env::var_os("SystemRoot").unwrap_or_else(|| OsStr::new(r"C:\Windows").to_owned());
        let taskkill = Path::new(&system_root)
            .join("System32")
            .join("taskkill.exe");
        crate::process::detach_console(&mut Command::new(taskkill))
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    #[cfg(not(any(unix, windows)))]
    let group_killed = false;
    // Always also kill the immediate child: harmless when the group kill
    // already reached it, and the only fallback when it did not.
    let _ = child.kill();
    group_killed
}

fn required_string<'a>(parameters: &'a BTreeMap<String, Value>, name: &str) -> Result<&'a str> {
    match parameters.get(name) {
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(ToolError::new(format!("{name:?} must be a string"))),
        None => Err(ToolError::new(format!("{name:?} is required"))),
    }
}

fn optional_string<'a>(
    parameters: &'a BTreeMap<String, Value>,
    name: &str,
) -> Result<Option<&'a str>> {
    match parameters.get(name) {
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(ToolError::new(format!("{name:?} must be a string"))),
        None => Ok(None),
    }
}

fn bool_param(parameters: &BTreeMap<String, Value>, name: &str, fallback: bool) -> Result<bool> {
    match parameters.get(name) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ToolError::new(format!("{name:?} must be a boolean"))),
        None => Ok(fallback),
    }
}

fn number_param(parameters: &BTreeMap<String, Value>, name: &str, fallback: i64) -> i64 {
    let Some(value) = parameters.get(name) else {
        return fallback;
    };
    if let Some(value) = value.as_i64() {
        return value;
    }
    if let Some(value) = value.as_u64() {
        return i64::try_from(value).unwrap_or(i64::MAX);
    }
    if let Some(value) = value.as_f64()
        && value.is_finite()
    {
        return value.clamp(i64::MIN as f64, i64::MAX as f64) as i64;
    }
    value
        .as_str()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(fallback)
}

fn positive_limit(
    parameters: &BTreeMap<String, Value>,
    name: &str,
    fallback: usize,
    maximum: usize,
) -> usize {
    // A limit below 1 means 1, as in pi's find, grep and ls (#11747); only a
    // missing or unreadable limit takes the default.
    let value = number_param(parameters, name, fallback as i64);
    usize::try_from(value.max(1))
        .unwrap_or(maximum)
        .min(maximum)
}

fn check_cancelled(cancellation: &CancellationToken) -> Result<()> {
    if cancellation.is_cancelled() {
        Err(ToolError::new("operation cancelled"))
    } else {
        Ok(())
    }
}

fn normalize_relative(path: &Path) -> std::result::Result<PathBuf, &'static str> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => normalized.push(name),
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err("parent traversal is not allowed");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("absolute paths are not allowed here");
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        Ok(PathBuf::from("."))
    } else {
        Ok(normalized)
    }
}

fn path_to_slash(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .ok_or_else(|| ToolError::new("path is not valid UTF-8"))?;
    #[cfg(windows)]
    {
        Ok(text.replace('\\', "/"))
    }
    #[cfg(not(windows))]
    {
        Ok(text.to_owned())
    }
}

fn join_relative(parent: &Path, child: &OsStr) -> PathBuf {
    if parent == Path::new(".") {
        PathBuf::from(child)
    } else {
        parent.join(child)
    }
}

fn is_under_search_root(candidate: &Path, search_root: &Path) -> bool {
    search_root == Path::new(".") || candidate == search_root || candidate.starts_with(search_root)
}

fn relative_to_search(candidate: &Path, search_root: &Path) -> PathBuf {
    if search_root == Path::new(".") {
        return candidate.to_path_buf();
    }
    match candidate.strip_prefix(search_root) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.to_path_buf(),
        _ => candidate.to_path_buf(),
    }
}

fn skip_search_dir(name: &OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(
            ".git"
                | "node_modules"
                | "vendor"
                | "dist"
                | "build"
                | ".venv"
                | "target"
                | "__pycache__"
        )
    )
}

/// Clips a string at a Unicode scalar boundary.
pub fn clip_utf8(value: &str, maximum_bytes: usize) -> String {
    utf8_prefix(value, maximum_bytes).to_owned()
}

fn utf8_prefix(value: &str, maximum_bytes: usize) -> &str {
    if value.len() <= maximum_bytes {
        return value;
    }
    let mut end = maximum_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn decode_text(bytes: &[u8], truncated_at_end: bool, display: &str) -> Result<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.to_owned()),
        Err(error) if truncated_at_end && error.error_len().is_none() => {
            Ok(std::str::from_utf8(&bytes[..error.valid_up_to()])
                .expect("the UTF-8 error's valid prefix must be valid")
                .to_owned())
        }
        Err(_) => Err(ToolError::new(format!("{display} is not valid UTF-8 text"))),
    }
}

#[cfg(any(not(unix), test))]
fn temporary_path(parent: &Path, destination: &Path, attempt: u32) -> PathBuf {
    let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let base = destination
        .file_name()
        .unwrap_or_else(|| OsStr::new("file"))
        .to_string_lossy();
    // The nonce already makes the name unique; the destination name is only
    // a hint, so clip it before a long name pushes the sibling past
    // NAME_MAX and the write fails with ENAMETOOLONG.
    let base = utf8_prefix(&base, TEMP_NAME_PREFIX_BYTES);
    parent.join(format!(
        ".{base}.goshcoder-{:x}-{timestamp:x}-{sequence:x}-{attempt:x}.tmp",
        std::process::id()
    ))
}

fn set_new_file_permissions(file: &File, path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(|error| ToolError::io("set new file permissions", path, error))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
    }
    Ok(())
}

fn sync_directory_best_effort(path: &Path) {
    #[cfg(unix)]
    {
        if let Ok(directory) = File::open(path) {
            let _ = directory.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// A byte sink that always returns the caller's full write count while
/// retaining only a bounded prefix.
#[derive(Clone, Debug)]
struct CappedBytes {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl CappedBytes {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let available = self.limit.saturating_sub(self.bytes.len());
        let copied = available.min(bytes.len());
        self.bytes.extend_from_slice(&bytes[..copied]);
        if copied < bytes.len() {
            self.truncated = true;
        }
    }
}

/// Where [`run_process`] puts what a child writes.
trait OutputSink: Send + 'static {
    fn push(&mut self, bytes: &[u8]);
}

impl OutputSink for CappedBytes {
    fn push(&mut self, bytes: &[u8]) {
        CappedBytes::push(self, bytes);
    }
}

/// `bash` output kept the way pi's `OutputAccumulator` keeps it
/// (`core/tools/output-accumulator.ts`): the start until the output outgrows
/// what a result shows, then a rolling tail for the result while the whole
/// output goes to a user-only temp file the notice names.
#[derive(Default)]
struct ShellOutput {
    /// Everything so far, until the output first outgrows a result.
    head: Vec<u8>,
    /// The last [`SHELL_TAIL_BYTES`] to twice that many bytes.
    tail: Vec<u8>,
    /// Whether `tail` was cut at a line start rather than mid-line.
    tail_cut_mid_line: bool,
    total_bytes: usize,
    newlines: usize,
    /// Bytes of the line being written, and whether it has non-blank text.
    line_bytes: usize,
    line_has_text: bool,
    /// Size of the last line with text, for the over-long-line notice.
    last_text_line_bytes: usize,
    spill: Spill,
}

/// Where the full output of a long command went.
#[derive(Default)]
enum Spill {
    #[default]
    None,
    Saved(PathBuf, Option<File>),
    Failed(String),
}

/// Rolling tail kept for the result: twice what a result shows, as pi's
/// `maxRollingBytes`, so line and byte truncation always have enough text.
const SHELL_TAIL_BYTES: usize = 2 * MAX_OUTPUT_BYTES;

impl OutputSink for ShellOutput {
    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total_bytes += bytes.len();
        for byte in bytes {
            if *byte == b'\n' {
                self.newlines += 1;
                if self.line_has_text {
                    self.last_text_line_bytes = self.line_bytes;
                }
                self.line_bytes = 0;
                self.line_has_text = false;
            } else {
                self.line_bytes += 1;
                self.line_has_text |= !matches!(byte, b' ' | b'\t' | b'\r');
            }
        }

        self.tail.extend_from_slice(bytes);
        if self.tail.len() > 2 * SHELL_TAIL_BYTES {
            let mut start = self.tail.len() - SHELL_TAIL_BYTES;
            while start < self.tail.len() && (self.tail[start] & 0xC0) == 0x80 {
                start += 1;
            }
            self.tail_cut_mid_line = self.tail[start - 1] != b'\n';
            self.tail.drain(..start);
        }

        let outgrew = self.outgrew_result();
        match &mut self.spill {
            Spill::Saved(path, Some(file)) => {
                if let Err(error) = file.write_all(bytes) {
                    let reason = format!("{}: {error}", path.display());
                    self.spill = Spill::Failed(reason);
                }
            }
            Spill::Saved(_, None) | Spill::Failed(_) => {}
            Spill::None if outgrew => {
                let mut head = std::mem::take(&mut self.head);
                head.extend_from_slice(bytes);
                self.spill = match create_output_file("bash") {
                    Ok((path, mut file)) => match file.write_all(&head) {
                        Ok(()) => Spill::Saved(path, Some(file)),
                        Err(error) => Spill::Failed(format!("{}: {error}", path.display())),
                    },
                    Err(error) => Spill::Failed(error.to_string()),
                };
            }
            Spill::None => self.head.extend_from_slice(bytes),
        }
    }
}

impl ShellOutput {
    fn total_lines(&self) -> usize {
        self.newlines + usize::from(self.line_bytes > 0)
    }

    fn outgrew_result(&self) -> bool {
        self.total_bytes > MAX_OUTPUT_BYTES || self.total_lines() > MAX_OUTPUT_LINES
    }

    /// The text a result shows, with pi's notice when it is truncated.
    fn finish(&mut self) -> String {
        if let Spill::Saved(_, file) = &mut self.spill
            && let Some(mut file) = file.take()
            && let Err(error) = file.flush().and_then(|()| file.sync_all())
            && let Spill::Saved(path, _) = &self.spill
        {
            self.spill = Spill::Failed(format!("{}: {error}", path.display()));
        }
        if !self.outgrew_result() {
            return String::from_utf8_lossy(&self.head).into_owned();
        }

        let whole_tail = String::from_utf8_lossy(&self.tail).into_owned();
        // A tail cut mid-line starts with a fragment; drop it unless the tail
        // is nothing but the end of one over-long line (pi #12062).
        let retained = if self.tail_cut_mid_line {
            match whole_tail.find('\n') {
                Some(newline) if !whole_tail[newline + 1..].trim().is_empty() => {
                    whole_tail[newline + 1..].to_owned()
                }
                _ => whole_tail,
            }
        } else {
            whole_tail
        };
        let truncation = truncate_tail(&retained, MAX_OUTPUT_LINES, MAX_OUTPUT_BYTES);
        let total_lines = self.total_lines();
        let start_line = (total_lines + 1).saturating_sub(truncation.output_lines.max(1));
        let full_output = match &self.spill {
            Spill::Saved(path, _) => format!("Full output: {}", path.display()),
            Spill::Failed(reason) => format!("Could not save the full output: {reason}"),
            Spill::None => "The full output was not saved".to_owned(),
        };
        let truncated_by =
            truncation
                .truncated_by
                .unwrap_or(if self.total_bytes > MAX_OUTPUT_BYTES {
                    TruncatedBy::Bytes
                } else {
                    TruncatedBy::Lines
                });
        let notice = if truncation.last_line_partial {
            format!(
                "[Showing last {} of line {start_line} (line is {}). {full_output}]",
                format_size(truncation.output_bytes),
                format_size(self.last_text_line_bytes.max(self.line_bytes))
            )
        } else if truncated_by == TruncatedBy::Lines {
            format!("[Showing lines {start_line}-{total_lines} of {total_lines}. {full_output}]")
        } else {
            format!(
                "[Showing lines {start_line}-{total_lines} of {total_lines} ({} limit). {full_output}]",
                format_size(MAX_OUTPUT_BYTES)
            )
        };
        format!("{}\n\n{notice}", truncation.content)
    }
}

/// Creates `goshcoder-<kind>-<id>.log` in the temp directory, readable only
/// by the user, as pi's output files are (`utils/output-files.ts`).
fn create_output_file(kind: &str) -> io::Result<(PathBuf, File)> {
    let path = std::env::temp_dir().join(format!(
        "goshcoder-{kind}-{}.log",
        uuid::Uuid::now_v7().simple()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path)?;
    Ok((path, file))
}

/// pi's `formatSize`.
fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TruncatedBy {
    Lines,
    Bytes,
}

/// The part of pi's `TruncationResult` the tools use.
#[derive(Debug, Eq, PartialEq)]
struct Truncation {
    content: String,
    truncated_by: Option<TruncatedBy>,
    output_lines: usize,
    output_bytes: usize,
    last_line_partial: bool,
    first_line_exceeds_limit: bool,
}

/// pi's `splitLinesForCounting`: a trailing newline ends the last line
/// rather than starting another.
fn counted_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines = content.split('\n').collect::<Vec<_>>();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

/// pi's `truncateTail`: the last lines within both limits. When the last
/// line with text does not fit, followed by nothing or blank lines only, its
/// end is kept so the result is not empty (pi #12092, #12355).
fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> Truncation {
    let lines = counted_lines(content);
    if lines.len() <= max_lines && content.len() <= max_bytes {
        return Truncation {
            content: content.to_owned(),
            truncated_by: None,
            output_lines: lines.len(),
            output_bytes: content.len(),
            last_line_partial: false,
            first_line_exceeds_limit: false,
        };
    }
    let mut kept: VecDeque<String> = VecDeque::new();
    let mut kept_bytes = 0usize;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;
    for line in lines.iter().rev() {
        if kept.len() >= max_lines {
            break;
        }
        let separator = usize::from(!kept.is_empty());
        if kept_bytes + line.len() + separator > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            let remaining = max_bytes.saturating_sub(kept_bytes + separator);
            let only_blank_after = kept.iter().all(|kept| kept.trim().is_empty());
            if kept.is_empty() || (!line.trim().is_empty() && only_blank_after && remaining > 0) {
                let mut start = line.len().saturating_sub(remaining);
                while !line.is_char_boundary(start) {
                    start += 1;
                }
                kept_bytes += separator + line.len() - start;
                kept.push_front(line[start..].to_owned());
                last_line_partial = true;
            }
            break;
        }
        kept.push_front((*line).to_owned());
        kept_bytes += line.len() + separator;
    }
    if kept.len() >= max_lines && kept_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }
    let output_lines = kept.len();
    let content = kept.into_iter().collect::<Vec<_>>().join("\n");
    Truncation {
        output_lines,
        output_bytes: content.len(),
        content,
        truncated_by: Some(truncated_by),
        last_line_partial,
        first_line_exceeds_limit: false,
    }
}

/// pi's `truncateHead` over already split lines: whole lines from the start
/// within both limits, or nothing when the first line alone is too long.
fn truncate_head(lines: &[String], max_lines: usize, max_bytes: usize) -> Truncation {
    let content = lines.join("\n");
    let counted = counted_lines(&content);
    if counted.len() <= max_lines && content.len() <= max_bytes {
        return Truncation {
            output_lines: counted.len(),
            output_bytes: content.len(),
            content,
            truncated_by: None,
            last_line_partial: false,
            first_line_exceeds_limit: false,
        };
    }
    if counted.first().is_some_and(|first| first.len() > max_bytes) {
        return Truncation {
            content: String::new(),
            truncated_by: Some(TruncatedBy::Bytes),
            output_lines: 0,
            output_bytes: 0,
            last_line_partial: false,
            first_line_exceeds_limit: true,
        };
    }
    let mut kept = Vec::new();
    let mut kept_bytes = 0usize;
    let mut truncated_by = TruncatedBy::Lines;
    for (index, line) in counted.iter().enumerate().take(max_lines) {
        let line_bytes = line.len() + usize::from(index > 0);
        if kept_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            break;
        }
        kept.push(*line);
        kept_bytes += line_bytes;
    }
    if kept.len() >= max_lines && kept_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }
    let content = kept.join("\n");
    Truncation {
        output_lines: kept.len(),
        output_bytes: content.len(),
        content,
        truncated_by: Some(truncated_by),
        last_line_partial: false,
        first_line_exceeds_limit: false,
    }
}

/// The lines a `read` shows and the file's line count, gathered in one pass
/// over the file with memory bounded by what a result can show (pi's
/// `selectLinesFromStream`).
struct LineSelection {
    /// Lines as `split('\n')` counts them.
    total_lines: usize,
    /// Selected lines, each cut after `MAX_READ_BYTES + 1` bytes; storage
    /// stops one line past the result's limits. CRLF endings are removed.
    lines: Vec<Vec<u8>>,
    /// Size of the first selected line, for the notice when it alone is too
    /// long to show.
    first_line_bytes: usize,
}

fn select_lines(
    mut file: impl Read,
    start: usize,
    limit: Option<usize>,
    cancellation: &CancellationToken,
) -> io::Result<LineSelection> {
    let end = limit.map_or(usize::MAX, |limit| start.saturating_add(limit));
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut selector = LineSelector::default();
    let mut line = 0usize;
    loop {
        if cancellation.is_cancelled() {
            return Err(io::Error::other("operation cancelled"));
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let mut chunk = &buffer[..read];
        while !chunk.is_empty() {
            let newline = chunk.iter().position(|byte| *byte == b'\n');
            let selected = line >= start && line < end;
            if selected {
                selector.append(&chunk[..newline.unwrap_or(chunk.len())]);
            }
            match newline {
                Some(index) => {
                    if selected {
                        selector.finish_line(true);
                    }
                    line += 1;
                    chunk = &chunk[index + 1..];
                }
                None => chunk = &[],
            }
        }
    }
    if line >= start && line < end {
        selector.finish_line(false);
    }
    Ok(LineSelection {
        total_lines: line + 1,
        lines: selector.lines,
        first_line_bytes: selector.first_line_bytes,
    })
}

#[derive(Default)]
struct LineSelector {
    lines: Vec<Vec<u8>>,
    first_line_bytes: usize,
    current: Vec<u8>,
    current_bytes: usize,
    selected: usize,
    stored_bytes: usize,
    past_caps: bool,
}

impl LineSelector {
    fn append(&mut self, segment: &[u8]) {
        // A line too long to show is only measured: never hold all of a
        // 1 GB line.
        if !self.past_caps && self.current.len() <= MAX_READ_BYTES {
            let take = segment.len().min(MAX_READ_BYTES + 1 - self.current.len());
            self.current.extend_from_slice(&segment[..take]);
        }
        self.current_bytes += segment.len();
    }

    fn finish_line(&mut self, terminated: bool) {
        if self.selected == 0 {
            self.first_line_bytes = self.current_bytes;
        }
        if !self.past_caps {
            // pi stores one line past the caps so truncation decides as it
            // would on the whole text.
            if self.lines.len() > MAX_OUTPUT_LINES || self.stored_bytes > MAX_READ_BYTES {
                self.past_caps = true;
            }
            let mut line = std::mem::take(&mut self.current);
            if terminated && self.current_bytes == line.len() && line.last() == Some(&b'\r') {
                line.pop();
            }
            self.stored_bytes += line.len() + usize::from(!self.lines.is_empty());
            self.lines.push(line);
        }
        self.current.clear();
        self.current_bytes = 0;
        self.selected += 1;
    }
}

/// Drops a leading `./` (or several), which never matches a relative path.
fn strip_leading_dot_slash(pattern: &str) -> &str {
    let mut rest = pattern;
    while let Some(stripped) = rest.strip_prefix("./") {
        rest = stripped;
    }
    rest
}

/// A `grep` glob as ripgrep reads it: a leading `!` excludes what the rest
/// matches, and a leading `./` is ignored (pi #11807).
struct PathFilter {
    glob: GlobPattern,
    negated: bool,
}

impl PathFilter {
    fn is_match(&self, path: &str) -> bool {
        self.glob.is_match(path) != self.negated
    }
}

fn compile_path_filter(pattern: &str) -> Result<PathFilter> {
    let (negated, rest) = match pattern.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, pattern),
    };
    Ok(PathFilter {
        glob: compile_glob(strip_leading_dot_slash(rest))?,
        negated,
    })
}

/// A UTF-8 text sink with a bounded prefix and an explicit truncation notice.
struct BoundedText {
    text: String,
    limit: usize,
    truncated: bool,
}

impl BoundedText {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, value: &str) {
        let available = self.limit.saturating_sub(self.text.len());
        if available == 0 {
            self.truncated |= !value.is_empty();
            return;
        }
        let prefix = utf8_prefix(value, available);
        self.text.push_str(prefix);
        if prefix.len() != value.len() {
            self.truncated = true;
        }
    }

    fn push_line(&mut self, value: &str) {
        if !self.text.is_empty() {
            self.push("\n");
        }
        self.push(value);
    }

    fn finish(mut self) -> String {
        if self.truncated {
            if !self.text.is_empty() {
                self.text.push('\n');
            }
            self.text.push_str("[output truncated]");
        }
        self.text
    }
}

fn render_lines(lines: &[String], limit: usize) -> String {
    let mut output = BoundedText::new(limit);
    for line in lines {
        output.push_line(line);
    }
    output.finish()
}

struct Reader {
    done: Receiver<std::result::Result<(), String>>,
    handle: Option<thread::JoinHandle<()>>,
}

fn spawn_reader<R, S>(mut reader: R, captured: Arc<Mutex<S>>) -> Reader
where
    R: Read + Send + 'static,
    S: OutputSink,
{
    let (sender, receiver) = mpsc::sync_channel(1);
    let handle = thread::spawn(move || {
        let mut buffer = [0_u8; 8_192];
        let result = loop {
            match reader.read(&mut buffer) {
                Ok(0) => break Ok(()),
                Ok(read) => {
                    let mut output = captured.lock().unwrap_or_else(|error| error.into_inner());
                    output.push(&buffer[..read]);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => break Err(error.to_string()),
            }
        };
        let _ = sender.send(result);
    });
    Reader {
        done: receiver,
        handle: Some(handle),
    }
}

fn await_reader(mut reader: Reader, deadline: Instant) -> (bool, Option<String>) {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let received = if remaining.is_zero() {
        reader.done.try_recv().ok()
    } else {
        reader.done.recv_timeout(remaining).ok()
    };
    match received {
        Some(result) => {
            if let Some(handle) = reader.handle.take() {
                let _ = handle.join();
            }
            (false, result.err())
        }
        None => {
            // Dropping a JoinHandle detaches the reader. It keeps draining a
            // pipe held by a background grandchild without retaining
            // unbounded output or blocking this tool result forever.
            (true, None)
        }
    }
}

struct ProcessResult<S> {
    status: ExitStatus,
    /// PID of the spawned shell (also its process-group ID on Unix).
    child_pid: u32,
    /// The sink stdout (and, without a separate one, stderr) went to. A
    /// reader detached after the drain grace may still be writing to it.
    output: Arc<Mutex<S>>,
    timed_out: bool,
    cancelled: bool,
    output_open: bool,
    /// True on Unix when a backgrounded descendant in the shell's process group
    /// is still running after the shell itself exited (even when stdout/stderr
    /// were redirected to `/dev/null`).
    background_group_alive: bool,
    reader_error: Option<String>,
}

/// Runs a child while polling the agent cancellation token and a deadline.
///
/// The child leads its own process group so a timeout or cancellation tears
/// down everything it spawned, not just the shell. A command that exits
/// normally while a descendant it backgrounded still holds the pipe is
/// detected by the bounded drain grace and reported as a background-process
/// notice instead of hanging.
///
/// `stderr_output` keeps stderr apart; without it both streams share
/// `output`. `stdin`, when given, is written to the child and closed.
fn run_process<S: OutputSink>(
    command: &mut Command,
    cancellation: &CancellationToken,
    timeout: Duration,
    output: S,
    stderr_output: Option<S>,
    stdin: Option<Vec<u8>>,
) -> io::Result<ProcessResult<S>> {
    // A tool command must never read the agent's own terminal: an inherited
    // stdin lets `cat` or an interactive prompt hang until the timeout and
    // steal keystrokes meant for the UI. Input the call supplies goes
    // through a pipe that is closed once written.
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Detach from this console's Ctrl+C group so a Ctrl+C aimed at the
        // agent does not also interrupt the command the model is running,
        // and from the console itself: a command that sets console modes
        // (PowerShell does) would otherwise change them under the interface,
        // which then shows its own colour codes as text.
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | crate::process::CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let child_pid = child.id();
    let stdout = child
        .stdout
        .take()
        .expect("piped stdout must be available after spawn");
    let stderr = child
        .stderr
        .take()
        .expect("piped stderr must be available after spawn");
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A writer thread, so a child that stops reading cannot block the
        // timeout and cancellation polling below.
        thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let output = Arc::new(Mutex::new(output));
    let stderr_output = match stderr_output {
        Some(sink) => Arc::new(Mutex::new(sink)),
        None => output.clone(),
    };
    let stdout_reader = spawn_reader(stdout, output.clone());
    let stderr_reader = spawn_reader(stderr, stderr_output);

    let started = Instant::now();
    let (status, timed_out, cancelled, group_killed) = loop {
        if let Some(status) = child.try_wait()? {
            break (status, false, cancellation.is_cancelled(), false);
        }
        if cancellation.is_cancelled() {
            let group_killed = kill_process_tree(&mut child);
            break (child.wait()?, false, true, group_killed);
        }
        if started.elapsed() >= timeout {
            let group_killed = kill_process_tree(&mut child);
            break (child.wait()?, true, false, group_killed);
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    };

    let drain_grace = if group_killed {
        KILLED_DRAIN_GRACE
    } else {
        OUTPUT_DRAIN_GRACE
    };
    let drain_deadline = Instant::now() + drain_grace;
    let (stdout_open, stdout_error) = await_reader(stdout_reader, drain_deadline);
    let (stderr_open, stderr_error) = await_reader(stderr_reader, drain_deadline);
    let background_group_alive = if !timed_out && !cancelled && status.success() {
        process_group_has_survivor(child_pid)
    } else {
        false
    };

    Ok(ProcessResult {
        status,
        child_pid,
        output,
        timed_out,
        cancelled,
        output_open: stdout_open || stderr_open,
        background_group_alive,
        reader_error: stdout_error.or(stderr_error),
    })
}

fn process_group_has_survivor(pgid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(g) = i32::try_from(pgid) else {
            return false;
        };
        if g <= 1 {
            return false;
        }
        // SAFETY: kill(-pgid, 0) checks whether any member of the shell's
        // process group is still running without sending a signal.
        let rc = unsafe { kill(-g, 0) };
        rc == 0 || io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        false
    }
}

/// A compiled glob with pi-style basename fallback and Unicode-safe matching.
///
/// `{a,b}` groups are expanded up front into alternative token lists, which
/// is what fd and ripgrep (pi's find/grep backends) accept.
#[derive(Clone, Debug)]
pub struct GlobPattern {
    alternatives: Vec<Vec<GlobToken>>,
    basename_too: bool,
}

#[derive(Clone, Debug)]
enum GlobToken {
    Literal(char),
    /// `[abc]`, `[a-z]`, or with `negated` `[!abc]`.
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
    One,
    Star,
    GlobStar,
    GlobStarSlash,
}

/// Compiles `*`, `**`, `**/`, `?`, `[a-z]`, and `{a,b}` glob syntax. Brackets
/// match themselves as well: `app/[id]/page.tsx` is a file's name.
pub fn compile_glob(pattern: &str) -> Result<GlobPattern> {
    if pattern.chars().count() > MAX_GLOB_PATTERN_CHARS {
        return Err(ToolError::new(format!(
            "glob pattern exceeds {MAX_GLOB_PATTERN_CHARS} characters"
        )));
    }
    let normalized = normalize_glob_separators(pattern);
    let mut expanded = Vec::new();
    expand_glob_braces(&normalized, &mut expanded)?;
    Ok(GlobPattern {
        alternatives: expanded
            .iter()
            .flat_map(|text| {
                let literal = text.contains('[').then(|| tokenize_glob(text, false));
                std::iter::once(tokenize_glob(text, true)).chain(literal)
            })
            .collect(),
        basename_too: !normalized.contains('/'),
    })
}

/// Expands the first balanced `{...}` group and recurses into the results so
/// nested groups and several groups in one pattern all multiply out. An
/// unbalanced brace is an ordinary character.
fn expand_glob_braces(pattern: &str, output: &mut Vec<String>) -> Result<()> {
    let Some((prefix, body, suffix)) = split_first_brace_group(pattern) else {
        output.push(pattern.to_owned());
        return Ok(());
    };
    for alternative in split_top_level_commas(body) {
        expand_glob_braces(&format!("{prefix}{alternative}{suffix}"), output)?;
        if output.len() > MAX_GLOB_ALTERNATIVES {
            return Err(ToolError::new(format!(
                "glob pattern expands to more than {MAX_GLOB_ALTERNATIVES} alternatives"
            )));
        }
    }
    Ok(())
}

fn split_first_brace_group(pattern: &str) -> Option<(&str, &str, &str)> {
    let open = pattern.find('{')?;
    let mut depth = 0usize;
    for (offset, character) in pattern[open..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let close = open + offset;
                    return Some((
                        &pattern[..open],
                        &pattern[open + 1..close],
                        &pattern[close + 1..],
                    ));
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(body: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (offset, character) in body.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&body[start..offset]);
                start = offset + 1;
            }
            _ => {}
        }
    }
    parts.push(&body[start..]);
    parts
}

/// Reads the class that begins at `open`, and says where it ends.
fn glob_class(characters: &[char], open: usize) -> Option<(GlobToken, usize)> {
    let mut index = open + 1;
    let negated = matches!(characters.get(index), Some('!' | '^'));
    if negated {
        index += 1;
    }
    let first = index;
    let mut ranges = Vec::new();
    loop {
        let from = *characters.get(index)?;
        if from == ']' && index > first {
            return Some((GlobToken::Class { negated, ranges }, index + 1));
        }
        if characters.get(index + 1) == Some(&'-')
            && let Some(&to) = characters.get(index + 2)
            && to != ']'
        {
            ranges.push((from, to));
            index += 3;
        } else {
            ranges.push((from, from));
            index += 1;
        }
    }
}

fn tokenize_glob(pattern: &str, classes: bool) -> Vec<GlobToken> {
    let characters = pattern.chars().collect::<Vec<_>>();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < characters.len() {
        match characters[index] {
            '*' if characters.get(index + 1) == Some(&'*') => {
                index += 2;
                if characters.get(index) == Some(&'/') {
                    index += 1;
                    tokens.push(GlobToken::GlobStarSlash);
                } else {
                    tokens.push(GlobToken::GlobStar);
                }
            }
            '*' => {
                index += 1;
                tokens.push(GlobToken::Star);
            }
            '?' => {
                index += 1;
                tokens.push(GlobToken::One);
            }
            '[' if classes && let Some((class, end)) = glob_class(&characters, index) => {
                index = end;
                tokens.push(class);
            }
            literal => {
                index += 1;
                tokens.push(GlobToken::Literal(literal));
            }
        }
    }
    tokens
}

impl GlobPattern {
    /// Returns whether a slash-separated candidate path matches this glob.
    pub fn is_match(&self, name: &str) -> bool {
        let normalized = normalize_glob_separators(name);
        self.matches_full(&normalized)
            || (self.basename_too
                && normalized
                    .rsplit('/')
                    .next()
                    .is_some_and(|base| self.matches_full(base)))
    }

    fn matches_full(&self, name: &str) -> bool {
        self.alternatives
            .iter()
            .any(|tokens| glob_tokens_match(tokens, name))
    }
}

fn glob_tokens_match(tokens: &[GlobToken], name: &str) -> bool {
    let mut current = vec![false; tokens.len() + 1];
    add_glob_closure(tokens, &mut current, 0);

    for character in name.chars() {
        let mut next = vec![false; tokens.len() + 1];
        for (index, active) in current.iter().enumerate().take(tokens.len()) {
            if !*active {
                continue;
            }
            match &tokens[index] {
                GlobToken::Literal(expected) if *expected == character => {
                    add_glob_closure(tokens, &mut next, index + 1);
                }
                GlobToken::Class { negated, ranges }
                    if character != '/'
                        && *negated
                            != ranges
                                .iter()
                                .any(|(from, to)| (*from..=*to).contains(&character)) =>
                {
                    add_glob_closure(tokens, &mut next, index + 1);
                }
                GlobToken::One if character != '/' => {
                    add_glob_closure(tokens, &mut next, index + 1);
                }
                GlobToken::Star if character != '/' => {
                    add_glob_closure(tokens, &mut next, index);
                }
                GlobToken::GlobStar => {
                    add_glob_closure(tokens, &mut next, index);
                }
                GlobToken::GlobStarSlash => {
                    add_glob_closure(tokens, &mut next, index);
                    if character == '/' {
                        add_glob_closure(tokens, &mut next, index + 1);
                    }
                }
                _ => {}
            }
        }
        current = next;
    }
    current[tokens.len()]
}

fn add_glob_closure(tokens: &[GlobToken], states: &mut [bool], start: usize) {
    let mut pending = vec![start];
    while let Some(index) = pending.pop() {
        if states[index] {
            continue;
        }
        states[index] = true;
        if let Some(GlobToken::Star | GlobToken::GlobStar | GlobToken::GlobStarSlash) =
            tokens.get(index)
        {
            pending.push(index + 1);
        }
    }
}

fn normalize_glob_separators(value: &str) -> String {
    #[cfg(windows)]
    {
        value.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        value.to_owned()
    }
}

// A small Thompson-NFA regex implementation avoids a new dependency while
// supporting the practical grep subset: literals, '.', grouping, alternation,
// anchors, word boundaries, character classes, escapes, and normal (or lazy)
// quantifiers. It is bounded by state and work limits so model-provided
// patterns cannot backtrack exponentially or consume unbounded CPU.

#[derive(Clone, Debug)]
struct SearchRegex {
    states: Vec<RegexState>,
    start: usize,
    ignore_case: bool,
}

#[derive(Clone, Debug)]
enum RegexState {
    Consume { matcher: CharMatcher, next: usize },
    Split { left: usize, right: usize },
    Jump { next: usize },
    Start { next: usize },
    End { next: usize },
    WordBoundary { negated: bool, next: usize },
    Accept,
}

#[derive(Clone, Debug)]
enum CharMatcher {
    Literal(char),
    Any,
    Class(CharClass),
}

impl CharMatcher {
    fn matches(&self, character: char, ignore_case: bool) -> bool {
        match self {
            Self::Literal(expected) => chars_equal(*expected, character, ignore_case),
            Self::Any => true,
            Self::Class(class) => class.matches(character, ignore_case),
        }
    }
}

#[derive(Clone, Debug)]
struct CharClass {
    negated: bool,
    items: Vec<ClassItem>,
}

#[derive(Clone, Debug)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Kind(CharacterKind, bool),
}

#[derive(Clone, Copy, Debug)]
enum CharacterKind {
    Digit,
    Whitespace,
    Word,
}

impl CharClass {
    fn matches(&self, character: char, ignore_case: bool) -> bool {
        let matched = self.items.iter().any(|item| match item {
            ClassItem::Char(expected) => chars_equal(*expected, character, ignore_case),
            ClassItem::Range(start, end) => char_in_range(character, *start, *end, ignore_case),
            ClassItem::Kind(kind, inverted) => {
                let matched = match kind {
                    CharacterKind::Digit => character.is_ascii_digit(),
                    // Keep the Perl-style escapes aligned with Go's RE2
                    // subset rather than treating every Unicode separator or
                    // letter as `\s`/`\w`.
                    CharacterKind::Whitespace => {
                        matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' ')
                    }
                    CharacterKind::Word => character.is_ascii_alphanumeric() || character == '_',
                };
                if *inverted { !matched } else { matched }
            }
        });
        if self.negated { !matched } else { matched }
    }
}

fn chars_equal(left: char, right: char, ignore_case: bool) -> bool {
    left == right || (ignore_case && left.to_lowercase().eq(right.to_lowercase()))
}

fn char_in_range(character: char, start: char, end: char, ignore_case: bool) -> bool {
    if ignore_case && character.is_ascii() && start.is_ascii() && end.is_ascii() {
        let character = character.to_ascii_lowercase();
        let start = start.to_ascii_lowercase();
        let end = end.to_ascii_lowercase();
        return start <= character && character <= end;
    }
    start <= character && character <= end
}

#[derive(Clone, Debug)]
enum RegexExpr {
    Empty,
    Consume(CharMatcher),
    Concat(Vec<RegexExpr>),
    Alternation(Vec<RegexExpr>),
    Repeat(Box<RegexExpr>, Repetition),
    Start,
    End,
    WordBoundary { negated: bool },
}

fn is_word_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

/// `\b` in RE2's sense: a `\w` on exactly one side of the position.
fn at_word_boundary(characters: &[char], position: usize) -> bool {
    let before = position
        .checked_sub(1)
        .and_then(|index| characters.get(index))
        .is_some_and(|character| is_word_char(*character));
    let after = characters
        .get(position)
        .is_some_and(|character| is_word_char(*character));
    before != after
}

#[derive(Clone, Copy, Debug)]
enum Repetition {
    ZeroOrMore,
    OneOrMore,
    ZeroOrOne,
    Counted {
        minimum: usize,
        maximum: Option<usize>,
    },
}

impl SearchRegex {
    fn literal(pattern: &str, ignore_case: bool) -> Result<Self> {
        if pattern.chars().count() > MAX_REGEX_PATTERN_CHARS {
            return Err(ToolError::new(format!(
                "pattern exceeds {MAX_REGEX_PATTERN_CHARS} characters"
            )));
        }
        let expression = RegexExpr::Concat(
            pattern
                .chars()
                .map(|character| RegexExpr::Consume(CharMatcher::Literal(character)))
                .collect(),
        );
        Self::from_expression(expression, ignore_case)
    }

    fn compile(pattern: &str, ignore_case: bool) -> Result<Self> {
        let mut source = pattern;
        let mut ignore_case = ignore_case;
        while let Some(rest) = source.strip_prefix("(?i)") {
            ignore_case = true;
            source = rest;
        }
        while let Some(rest) = source.strip_prefix("(?-i)") {
            ignore_case = false;
            source = rest;
        }
        if source.chars().count() > MAX_REGEX_PATTERN_CHARS {
            return Err(ToolError::new(format!(
                "pattern exceeds {MAX_REGEX_PATTERN_CHARS} characters"
            )));
        }
        let expression = RegexParser::new(source).parse()?;
        Self::from_expression(expression, ignore_case)
    }

    fn from_expression(expression: RegexExpr, ignore_case: bool) -> Result<Self> {
        let (states, start) = RegexCompiler::default().compile(&expression)?;
        Ok(Self {
            states,
            start,
            ignore_case,
        })
    }

    fn is_match(&self, text: &str, cancellation: &CancellationToken) -> Result<bool> {
        let characters = text.chars().collect::<Vec<_>>();
        let mut marks = vec![0usize; self.states.len()];
        let mut generation = next_generation(&mut marks, 0);
        let mut current = Vec::new();
        let mut work = 0usize;

        for position in 0..=characters.len() {
            if position % 256 == 0 {
                check_cancelled(cancellation)?;
            }
            self.add_closure(
                self.start,
                position,
                &characters,
                generation,
                &mut marks,
                &mut current,
                &mut work,
                cancellation,
            )?;
            if current
                .iter()
                .any(|state| matches!(self.states[*state], RegexState::Accept))
            {
                return Ok(true);
            }
            if position == characters.len() {
                break;
            }

            let mut next = Vec::new();
            generation = next_generation(&mut marks, generation);
            for state in &current {
                work = work.saturating_add(1);
                if work > MAX_REGEX_STEPS {
                    return Err(ToolError::new(format!(
                        "regex exceeded the {MAX_REGEX_STEPS}-step safety limit"
                    )));
                }
                if work.is_multiple_of(1_024) {
                    check_cancelled(cancellation)?;
                }
                if let RegexState::Consume {
                    matcher,
                    next: target,
                } = &self.states[*state]
                    && matcher.matches(characters[position], self.ignore_case)
                {
                    self.add_closure(
                        *target,
                        position + 1,
                        &characters,
                        generation,
                        &mut marks,
                        &mut next,
                        &mut work,
                        cancellation,
                    )?;
                }
            }
            current = next;
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_closure(
        &self,
        start: usize,
        position: usize,
        characters: &[char],
        generation: usize,
        marks: &mut [usize],
        destination: &mut Vec<usize>,
        work: &mut usize,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        let mut pending = vec![start];
        while let Some(state) = pending.pop() {
            *work = work.saturating_add(1);
            if *work > MAX_REGEX_STEPS {
                return Err(ToolError::new(format!(
                    "regex exceeded the {MAX_REGEX_STEPS}-step safety limit"
                )));
            }
            if (*work).is_multiple_of(1_024) {
                check_cancelled(cancellation)?;
            }
            if marks[state] == generation {
                continue;
            }
            marks[state] = generation;
            match self.states[state] {
                RegexState::Split { left, right } => {
                    pending.push(left);
                    pending.push(right);
                }
                RegexState::Jump { next } => pending.push(next),
                RegexState::Start { next } if position == 0 => pending.push(next),
                RegexState::End { next } if position == characters.len() => pending.push(next),
                RegexState::WordBoundary { negated, next }
                    if at_word_boundary(characters, position) != negated =>
                {
                    pending.push(next);
                }
                RegexState::Start { .. }
                | RegexState::End { .. }
                | RegexState::WordBoundary { .. } => {}
                RegexState::Consume { .. } | RegexState::Accept => destination.push(state),
            }
        }
        Ok(())
    }
}

fn next_generation(marks: &mut [usize], current: usize) -> usize {
    let next = current.wrapping_add(1);
    if next == 0 {
        marks.fill(0);
        1
    } else {
        next
    }
}

struct RegexParser {
    characters: Vec<char>,
    cursor: usize,
    group_depth: usize,
}

impl RegexParser {
    fn new(pattern: &str) -> Self {
        Self {
            characters: pattern.chars().collect(),
            cursor: 0,
            group_depth: 0,
        }
    }

    fn parse(mut self) -> Result<RegexExpr> {
        let expression = self.parse_alternation()?;
        if let Some(character) = self.peek() {
            return Err(ToolError::new(format!(
                "unexpected regex character {character:?}"
            )));
        }
        Ok(expression)
    }

    fn parse_alternation(&mut self) -> Result<RegexExpr> {
        let mut alternatives = vec![self.parse_concat()?];
        while self.consume_if('|') {
            alternatives.push(self.parse_concat()?);
        }
        if alternatives.len() == 1 {
            Ok(alternatives.pop().expect("one alternative"))
        } else {
            Ok(RegexExpr::Alternation(alternatives))
        }
    }

    fn parse_concat(&mut self) -> Result<RegexExpr> {
        let mut expressions = Vec::new();
        while !matches!(self.peek(), None | Some(')') | Some('|')) {
            expressions.push(self.parse_repetition()?);
        }
        match expressions.len() {
            0 => Ok(RegexExpr::Empty),
            1 => Ok(expressions.pop().expect("one expression")),
            _ => Ok(RegexExpr::Concat(expressions)),
        }
    }

    fn parse_repetition(&mut self) -> Result<RegexExpr> {
        let mut expression = self.parse_atom()?;
        let mut quantified = false;
        loop {
            let repetition = match self.peek() {
                Some('*') => {
                    self.cursor += 1;
                    Some(Repetition::ZeroOrMore)
                }
                Some('+') => {
                    self.cursor += 1;
                    Some(Repetition::OneOrMore)
                }
                Some('?') => {
                    self.cursor += 1;
                    Some(Repetition::ZeroOrOne)
                }
                Some('{') => self.parse_counted_repetition()?,
                _ => None,
            };
            let Some(repetition) = repetition else {
                break;
            };
            if quantified {
                return Err(ToolError::new("repeated regex quantifier"));
            }
            quantified = true;
            // A lazy suffix (`*?`, `+?`, `??`, `{n,m}?`) changes which match
            // is preferred, not whether a line matches, so accept and ignore
            // it rather than rejecting a pattern any other grep takes.
            self.consume_if('?');
            expression = RegexExpr::Repeat(Box::new(expression), repetition);
        }
        Ok(expression)
    }

    fn parse_atom(&mut self) -> Result<RegexExpr> {
        let character = self
            .next()
            .ok_or_else(|| ToolError::new("expected a regex atom"))?;
        match character {
            '(' => {
                self.group_depth += 1;
                if self.group_depth > 64 {
                    return Err(ToolError::new("regex nesting exceeds 64 groups"));
                }
                if self.consume_if('?') && !self.consume_if(':') {
                    return Err(ToolError::new("unsupported regex group syntax"));
                }
                let expression = self.parse_alternation()?;
                if !self.consume_if(')') {
                    return Err(ToolError::new("unclosed regex group"));
                }
                self.group_depth -= 1;
                Ok(expression)
            }
            '[' => self
                .parse_class()
                .map(|class| RegexExpr::Consume(CharMatcher::Class(class))),
            '\\' => self.parse_escape(),
            '.' => Ok(RegexExpr::Consume(CharMatcher::Any)),
            '^' => Ok(RegexExpr::Start),
            '$' => Ok(RegexExpr::End),
            '*' | '+' | '?' | ')' | '|' => Err(ToolError::new(format!(
                "regex quantifier or delimiter {character:?} has no target"
            ))),
            literal => Ok(RegexExpr::Consume(CharMatcher::Literal(literal))),
        }
    }

    fn parse_escape(&mut self) -> Result<RegexExpr> {
        let character = self
            .next()
            .ok_or_else(|| ToolError::new("trailing regex escape"))?;
        match character {
            'b' => Ok(RegexExpr::WordBoundary { negated: false }),
            'B' => Ok(RegexExpr::WordBoundary { negated: true }),
            'A' => Ok(RegexExpr::Start),
            'z' => Ok(RegexExpr::End),
            escaped => parse_class_escape(escaped).map(|item| {
                RegexExpr::Consume(match item {
                    ClassItem::Kind(kind, inverted) => {
                        CharMatcher::Class(kind_class(kind, inverted))
                    }
                    ClassItem::Char(literal) | ClassItem::Range(literal, _) => {
                        CharMatcher::Literal(literal)
                    }
                })
            }),
        }
    }

    fn parse_class(&mut self) -> Result<CharClass> {
        let negated = self.consume_if('^');
        let mut items = Vec::new();
        let mut closed = false;
        while let Some(character) = self.peek() {
            if character == ']' && !items.is_empty() {
                self.cursor += 1;
                closed = true;
                break;
            }
            let left = self.parse_class_item()?;
            if let ClassItem::Char(start) = left
                && self.peek() == Some('-')
                && self.characters.get(self.cursor + 1) != Some(&']')
            {
                self.cursor += 1;
                let right = self.parse_class_item()?;
                let ClassItem::Char(end) = right else {
                    return Err(ToolError::new("regex range endpoint must be a character"));
                };
                if end < start {
                    return Err(ToolError::new("regex range is descending"));
                }
                items.push(ClassItem::Range(start, end));
            } else {
                items.push(left);
            }
        }
        if !closed {
            return Err(ToolError::new("unclosed regex character class"));
        }
        Ok(CharClass { negated, items })
    }

    fn parse_class_item(&mut self) -> Result<ClassItem> {
        let character = self
            .next()
            .ok_or_else(|| ToolError::new("unclosed regex character class"))?;
        if character != '\\' {
            return Ok(ClassItem::Char(character));
        }
        let escaped = self
            .next()
            .ok_or_else(|| ToolError::new("trailing regex escape in character class"))?;
        parse_class_escape(escaped)
    }

    fn parse_counted_repetition(&mut self) -> Result<Option<Repetition>> {
        let original = self.cursor;
        self.cursor += 1; // '{'
        if !self
            .peek()
            .is_some_and(|character| character.is_ascii_digit())
        {
            self.cursor = original;
            return Ok(None);
        }
        let minimum = self.parse_decimal()?;
        if minimum > MAX_REGEX_REPEAT {
            return Err(ToolError::new(format!(
                "regex repetition exceeds {MAX_REGEX_REPEAT}"
            )));
        }
        let maximum = if self.consume_if('}') {
            Some(minimum)
        } else if self.consume_if(',') {
            if self.consume_if('}') {
                None
            } else {
                let maximum = self.parse_decimal()?;
                if maximum > MAX_REGEX_REPEAT {
                    return Err(ToolError::new(format!(
                        "regex repetition exceeds {MAX_REGEX_REPEAT}"
                    )));
                }
                if !self.consume_if('}') {
                    return Err(ToolError::new("unclosed regex repetition"));
                }
                if maximum < minimum {
                    return Err(ToolError::new("regex repetition maximum is below minimum"));
                }
                Some(maximum)
            }
        } else {
            return Err(ToolError::new("invalid regex repetition"));
        };
        Ok(Some(Repetition::Counted { minimum, maximum }))
    }

    fn parse_decimal(&mut self) -> Result<usize> {
        let mut value = 0usize;
        let mut consumed = false;
        while let Some(character) = self.peek() {
            if !character.is_ascii_digit() {
                break;
            }
            consumed = true;
            self.cursor += 1;
            value = value
                .checked_mul(10)
                .and_then(|value| value.checked_add((character as u8 - b'0') as usize))
                .ok_or_else(|| ToolError::new("regex repetition is too large"))?;
        }
        if consumed {
            Ok(value)
        } else {
            Err(ToolError::new("expected a regex repetition count"))
        }
    }

    fn peek(&self) -> Option<char> {
        self.characters.get(self.cursor).copied()
    }

    fn next(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.cursor += 1;
        Some(character)
    }

    fn consume_if(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.cursor += 1;
            true
        } else {
            false
        }
    }
}

fn kind_class(kind: CharacterKind, inverted: bool) -> CharClass {
    CharClass {
        negated: false,
        items: vec![ClassItem::Kind(kind, inverted)],
    }
}

/// Escapes that stand for a character (class). Any other letter or digit is
/// rejected: silently matching `\p{L}` or `\x41` as a literal `p` or `x`
/// would report "no matches" for a pattern the model believed was valid.
fn parse_class_escape(escaped: char) -> Result<ClassItem> {
    match escaped {
        'd' => Ok(ClassItem::Kind(CharacterKind::Digit, false)),
        'D' => Ok(ClassItem::Kind(CharacterKind::Digit, true)),
        's' => Ok(ClassItem::Kind(CharacterKind::Whitespace, false)),
        'S' => Ok(ClassItem::Kind(CharacterKind::Whitespace, true)),
        'w' => Ok(ClassItem::Kind(CharacterKind::Word, false)),
        'W' => Ok(ClassItem::Kind(CharacterKind::Word, true)),
        'n' => Ok(ClassItem::Char('\n')),
        'r' => Ok(ClassItem::Char('\r')),
        't' => Ok(ClassItem::Char('\t')),
        'f' => Ok(ClassItem::Char('\u{000C}')),
        'v' => Ok(ClassItem::Char('\u{000B}')),
        'a' => Ok(ClassItem::Char('\u{0007}')),
        'e' => Ok(ClassItem::Char('\u{001B}')),
        unsupported if unsupported.is_ascii_alphanumeric() => Err(ToolError::new(format!(
            "unsupported regex escape \\{unsupported}"
        ))),
        literal => Ok(ClassItem::Char(literal)),
    }
}

#[derive(Default)]
struct RegexCompiler {
    states: Vec<BuildState>,
}

#[derive(Clone, Debug)]
enum BuildState {
    Consume {
        matcher: CharMatcher,
        next: Option<usize>,
    },
    Split {
        left: Option<usize>,
        right: Option<usize>,
    },
    Jump {
        next: Option<usize>,
    },
    Start {
        next: Option<usize>,
    },
    End {
        next: Option<usize>,
    },
    WordBoundary {
        negated: bool,
        next: Option<usize>,
    },
    Accept,
}

#[derive(Clone, Copy)]
enum PatchSlot {
    Next,
    Right,
}

#[derive(Clone, Copy)]
struct Patch {
    state: usize,
    slot: PatchSlot,
}

struct Fragment {
    start: usize,
    outputs: Vec<Patch>,
}

impl RegexCompiler {
    fn compile(mut self, expression: &RegexExpr) -> Result<(Vec<RegexState>, usize)> {
        let fragment = self.compile_expression(expression)?;
        let accept = self.add_state(BuildState::Accept)?;
        self.patch(fragment.outputs, accept);

        let states = self
            .states
            .into_iter()
            .map(|state| match state {
                BuildState::Consume { matcher, next } => next
                    .map(|next| RegexState::Consume { matcher, next })
                    .ok_or_else(|| ToolError::new("unpatched regex consume state")),
                BuildState::Split { left, right } => match (left, right) {
                    (Some(left), Some(right)) => Ok(RegexState::Split { left, right }),
                    _ => Err(ToolError::new("unpatched regex split state")),
                },
                BuildState::Jump { next } => next
                    .map(|next| RegexState::Jump { next })
                    .ok_or_else(|| ToolError::new("unpatched regex jump state")),
                BuildState::Start { next } => next
                    .map(|next| RegexState::Start { next })
                    .ok_or_else(|| ToolError::new("unpatched regex start anchor")),
                BuildState::End { next } => next
                    .map(|next| RegexState::End { next })
                    .ok_or_else(|| ToolError::new("unpatched regex end anchor")),
                BuildState::WordBoundary { negated, next } => next
                    .map(|next| RegexState::WordBoundary { negated, next })
                    .ok_or_else(|| ToolError::new("unpatched regex word boundary")),
                BuildState::Accept => Ok(RegexState::Accept),
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((states, fragment.start))
    }

    fn compile_expression(&mut self, expression: &RegexExpr) -> Result<Fragment> {
        match expression {
            RegexExpr::Empty => self.empty_fragment(),
            RegexExpr::Consume(matcher) => {
                let state = self.add_state(BuildState::Consume {
                    matcher: matcher.clone(),
                    next: None,
                })?;
                Ok(Fragment {
                    start: state,
                    outputs: vec![Patch {
                        state,
                        slot: PatchSlot::Next,
                    }],
                })
            }
            RegexExpr::Start => self.single_out_fragment(BuildState::Start { next: None }),
            RegexExpr::End => self.single_out_fragment(BuildState::End { next: None }),
            RegexExpr::WordBoundary { negated } => {
                self.single_out_fragment(BuildState::WordBoundary {
                    negated: *negated,
                    next: None,
                })
            }
            RegexExpr::Concat(expressions) => {
                let mut fragment = self.empty_fragment()?;
                for expression in expressions {
                    let next = self.compile_expression(expression)?;
                    fragment = self.concat(fragment, next);
                }
                Ok(fragment)
            }
            RegexExpr::Alternation(expressions) => {
                let mut expressions = expressions.iter();
                let mut fragment = match expressions.next() {
                    Some(expression) => self.compile_expression(expression)?,
                    None => return self.empty_fragment(),
                };
                for expression in expressions {
                    let other = self.compile_expression(expression)?;
                    let split = self.add_state(BuildState::Split {
                        left: Some(fragment.start),
                        right: Some(other.start),
                    })?;
                    let mut outputs = fragment.outputs;
                    outputs.extend(other.outputs);
                    fragment = Fragment {
                        start: split,
                        outputs,
                    };
                }
                Ok(fragment)
            }
            RegexExpr::Repeat(expression, repetition) => {
                self.compile_repetition(expression, *repetition)
            }
        }
    }

    fn compile_repetition(
        &mut self,
        expression: &RegexExpr,
        repetition: Repetition,
    ) -> Result<Fragment> {
        match repetition {
            Repetition::ZeroOrMore => {
                let inner = self.compile_expression(expression)?;
                let split = self.add_state(BuildState::Split {
                    left: Some(inner.start),
                    right: None,
                })?;
                self.patch(inner.outputs, split);
                Ok(Fragment {
                    start: split,
                    outputs: vec![Patch {
                        state: split,
                        slot: PatchSlot::Right,
                    }],
                })
            }
            Repetition::OneOrMore => {
                let inner = self.compile_expression(expression)?;
                let split = self.add_state(BuildState::Split {
                    left: Some(inner.start),
                    right: None,
                })?;
                self.patch(inner.outputs, split);
                Ok(Fragment {
                    start: inner.start,
                    outputs: vec![Patch {
                        state: split,
                        slot: PatchSlot::Right,
                    }],
                })
            }
            Repetition::ZeroOrOne => {
                let inner = self.compile_expression(expression)?;
                let split = self.add_state(BuildState::Split {
                    left: Some(inner.start),
                    right: None,
                })?;
                let mut outputs = inner.outputs;
                outputs.push(Patch {
                    state: split,
                    slot: PatchSlot::Right,
                });
                Ok(Fragment {
                    start: split,
                    outputs,
                })
            }
            Repetition::Counted { minimum, maximum } => {
                let mut result = self.empty_fragment()?;
                for _ in 0..minimum {
                    let next = self.compile_expression(expression)?;
                    result = self.concat(result, next);
                }
                match maximum {
                    Some(maximum) => {
                        for _ in minimum..maximum {
                            let optional =
                                self.compile_repetition(expression, Repetition::ZeroOrOne)?;
                            result = self.concat(result, optional);
                        }
                    }
                    None => {
                        let tail = self.compile_repetition(expression, Repetition::ZeroOrMore)?;
                        result = self.concat(result, tail);
                    }
                }
                Ok(result)
            }
        }
    }

    fn empty_fragment(&mut self) -> Result<Fragment> {
        self.single_out_fragment(BuildState::Jump { next: None })
    }

    fn single_out_fragment(&mut self, state: BuildState) -> Result<Fragment> {
        let state = self.add_state(state)?;
        Ok(Fragment {
            start: state,
            outputs: vec![Patch {
                state,
                slot: PatchSlot::Next,
            }],
        })
    }

    fn concat(&mut self, left: Fragment, right: Fragment) -> Fragment {
        self.patch(left.outputs, right.start);
        Fragment {
            start: left.start,
            outputs: right.outputs,
        }
    }

    fn add_state(&mut self, state: BuildState) -> Result<usize> {
        if self.states.len() >= MAX_REGEX_STATES {
            return Err(ToolError::new(format!(
                "regex exceeds the {MAX_REGEX_STATES}-state safety limit"
            )));
        }
        let index = self.states.len();
        self.states.push(state);
        Ok(index)
    }

    fn patch(&mut self, patches: Vec<Patch>, destination: usize) {
        for patch in patches {
            match (&mut self.states[patch.state], patch.slot) {
                (BuildState::Consume { next, .. }, PatchSlot::Next)
                | (BuildState::Jump { next }, PatchSlot::Next)
                | (BuildState::Start { next }, PatchSlot::Next)
                | (BuildState::End { next }, PatchSlot::Next)
                | (BuildState::WordBoundary { next, .. }, PatchSlot::Next) => {
                    *next = Some(destination);
                }
                (BuildState::Split { right, .. }, PatchSlot::Right) => *right = Some(destination),
                _ => unreachable!("regex patch slot does not match state"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs, path::PathBuf, sync::Arc, thread, time::Duration};

    struct TempDirectory {
        path: PathBuf,
    }

    impl TempDirectory {
        fn new() -> Self {
            let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "goshcoder-tools-test-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temporary workspace");
            Self { path }
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn workspace() -> (TempDirectory, Workspace) {
        let directory = TempDirectory::new();
        let workspace = Workspace::new(&directory.path).expect("workspace");
        (directory, workspace)
    }

    fn parameters(
        values: impl IntoIterator<Item = (&'static str, Value)>,
    ) -> BTreeMap<String, Value> {
        values
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    }

    fn run(
        tool: agent::Tool,
        parameters: BTreeMap<String, Value>,
    ) -> std::result::Result<String, String> {
        let result = (tool.execute)(
            CancellationToken::default(),
            "test-call".to_owned(),
            parameters,
            Arc::new(|_| {}),
        )?;
        Ok(result
            .content
            .iter()
            .filter_map(|block| block.plain_text())
            .collect::<Vec<_>>()
            .join("\n"))
    }

    #[test]
    fn glob_classes_match_and_bracketed_names_still_do() {
        let glob = |pattern: &str, name: &str| compile_glob(pattern).unwrap().is_match(name);
        assert!(glob("*.[jt]s", "a.ts"));
        assert!(!glob("*.[jt]s", "a.rs"));
        assert!(glob("*.[!a-m]s", "a.rs"));
        assert!(glob("app/[id]/page.tsx", "app/[id]/page.tsx"));
    }

    #[test]
    fn edit_accepts_the_forms_models_send() {
        for arguments in [
            json!({"path": "a", "oldText": "x", "newText": "y"}),
            json!({"path": "a", "old_text": "x", "new_text": "y"}),
            json!({"path": "a", "edits": "[{\"oldText\":\"x\",\"newText\":\"y\"}]"}),
            json!({"path": "a", "edits": {"oldText": "x", "newText": "y"}}),
        ] {
            let arguments = serde_json::from_value(arguments).unwrap();
            let prepared = prepare_edit_arguments(arguments);
            assert_eq!(prepared["edits"], json!([{"oldText": "x", "newText": "y"}]));
            assert_eq!(prepared.len(), 2);
        }
    }

    #[test]
    fn workspace_rejects_missing_paths_and_files() {
        let directory = TempDirectory::new();
        let file = directory.path.join("file");
        fs::write(&file, "x").expect("write file");
        assert!(Workspace::new(&file).is_err());
        assert!(Workspace::new(directory.path.join("missing")).is_err());
    }

    #[test]
    fn active_tool_set_has_the_seven_pi_tool_names_and_schemas() {
        let (_directory, workspace) = workspace();
        let planning = workspace.planning();
        let all = workspace.all();
        assert_eq!(planning.len(), 6);
        assert_eq!(all.len(), 7);
        assert_eq!(
            all.iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["read", "write", "edit", "ls", "grep", "find", "bash"]
        );
        assert!(planning.iter().all(|tool| tool.name != "bash"));
        assert!(all.iter().all(|tool| {
            !tool.description.is_empty()
                && tool.parameters.get("type") == Some(&Value::String("object".to_owned()))
        }));
        assert_eq!(workspace.list_tool().name, "list");
    }

    #[test]
    fn write_read_and_offset_round_trip() {
        let (_directory, workspace) = workspace();
        let write = run(
            workspace.write_tool(),
            parameters([
                ("path", json!("notes/todo.txt")),
                ("content", json!("one\ntwo\nthree\nfour\n")),
            ]),
        )
        .expect("write");
        assert!(write.contains("Wrote 19 bytes to notes/todo.txt"));

        let read = run(
            workspace.read_tool(),
            parameters([
                ("path", json!("notes/todo.txt")),
                ("offset", json!(2)),
                ("limit", json!(2)),
            ]),
        )
        .expect("read");
        assert!(read.starts_with("two\nthree"));
        assert!(read.contains("offset=4"));
    }

    #[test]
    fn paths_cannot_escape_or_follow_an_ancestor_symlink() {
        let (directory, workspace) = workspace();
        let outside = directory
            .path
            .parent()
            .expect("temporary parent")
            .join(format!("outside-{}", std::process::id()));
        fs::write(&outside, "secret").expect("write outside");
        for path in [
            "../outside",
            "../../outside",
            outside.to_str().expect("UTF-8 temporary path"),
        ] {
            assert!(
                run(
                    workspace.write_tool(),
                    parameters([("path", json!(path)), ("content", json!("pwned"))]),
                )
                .is_err(),
                "{path} escaped the workspace"
            );
        }
        assert_eq!(
            fs::read_to_string(&outside).expect("read outside"),
            "secret"
        );
        let _ = fs::remove_file(&outside);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let target = TempDirectory::new();
            symlink(&target.path, directory.path.join("link")).expect("create symlink");
            fs::write(target.path.join("secret.txt"), "outside").expect("write symlink target");
            assert!(
                run(
                    workspace.write_tool(),
                    parameters([
                        ("path", json!("link/escaped.txt")),
                        ("content", json!("secret")),
                    ]),
                )
                .is_err()
            );
            assert!(!target.path.join("escaped.txt").exists());
            assert!(
                run(
                    workspace.read_tool(),
                    parameters([("path", json!("link/secret.txt"))]),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn edit_requires_one_exact_match_and_keeps_failed_edits_unchanged() {
        let (directory, workspace) = workspace();
        let path = directory.path.join("code.txt");
        fs::write(&path, "repeat\nrepeat\n").expect("write fixture");

        let ambiguous = run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("code.txt")),
                ("old_text", json!("repeat")),
                ("new_text", json!("changed")),
            ]),
        )
        .expect_err("ambiguous edit must fail");
        assert!(
            ambiguous.starts_with("Found 2 occurrences of the text in code.txt."),
            "{ambiguous}"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read fixture"),
            "repeat\nrepeat\n"
        );

        run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("code.txt")),
                ("old_text", json!("repeat\nrepeat")),
                ("new_text", json!("changed")),
            ]),
        )
        .expect("unique edit");
        assert_eq!(
            fs::read_to_string(&path).expect("read fixture"),
            "changed\n"
        );
    }

    #[test]
    fn atomic_writes_preserve_existing_permissions_and_leave_no_temp_file() {
        let (directory, workspace) = workspace();
        let path = directory.path.join("file.txt");
        fs::write(&path, "old").expect("write fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("set mode");
        }

        run(
            workspace.write_tool(),
            parameters([
                ("path", json!("file.txt")),
                ("content", json!("replacement")),
            ]),
        )
        .expect("atomic write");
        assert_eq!(
            fs::read_to_string(&path).expect("read replacement"),
            "replacement"
        );
        assert!(
            fs::read_dir(&directory.path)
                .expect("read workspace")
                .all(|entry| {
                    let name = entry
                        .expect("entry")
                        .file_name()
                        .to_string_lossy()
                        .into_owned();
                    !(name.contains(".goshcoder-") && name.ends_with(".tmp"))
                })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn reads_and_output_clipping_do_not_split_unicode_scalars() {
        assert_eq!(clip_utf8("你", 1), "");
        assert_eq!(clip_utf8("你你", 4), "你");
        assert_eq!(
            decode_text(&"你".as_bytes()[..2], true, "partial").expect("partial UTF-8 prefix"),
            ""
        );
        let tail = truncate_tail("你你", 10, 4);
        assert_eq!(tail.content, "你");
        assert!(tail.last_line_partial);

        let (directory, workspace) = workspace();
        let content = format!("{}{}", "你".repeat(MAX_READ_BYTES / 3 + 2), "tail");
        fs::write(directory.path.join("unicode.txt"), content).expect("write unicode fixture");
        let read = run(
            workspace.read_tool(),
            parameters([("path", json!("unicode.txt"))]),
        )
        .expect("read unicode");
        // One line over the limit: pi points at bash instead of a fragment.
        assert!(read.starts_with("[Line 1 is "), "{read}");
        assert!(read.contains("exceeds 50.0KB limit. Use bash: sed -n '1p' unicode.txt"));
    }

    #[test]
    fn read_streams_any_line_of_a_large_file_with_pis_notices() {
        let (directory, workspace) = workspace();
        // Over 4 MiB, past the old 2 MiB scan cap (pi #9654, #11750).
        let mut content = String::new();
        for index in 1..=70_000 {
            content.push_str(&format!("line {index:06} {}\r\n", "x".repeat(52)));
        }
        fs::write(directory.path.join("large.txt"), &content).expect("write large fixture");

        let deep = run(
            workspace.read_tool(),
            parameters([
                ("path", json!("large.txt")),
                ("offset", json!(69_998)),
                ("limit", json!(2)),
            ]),
        )
        .expect("read deep lines");
        assert!(deep.starts_with("line 069998 "), "{deep}");
        assert!(!deep.contains('\r'), "CRLF is shown as LF");
        // pi counts the empty line after the final newline too.
        assert!(
            deep.ends_with("[2 more lines in file. Use offset=70000 to continue.]"),
            "{deep}"
        );

        let head = run(
            workspace.read_tool(),
            parameters([("path", json!("large.txt"))]),
        )
        .expect("read head");
        assert!(head.starts_with("line 000001 "));
        // 2000 lines would be 120 KB, so the 50 KB byte limit decides.
        assert!(
            head.contains("of 70001 (50.0KB limit). Use offset="),
            "{}",
            &head[head.len() - 120..]
        );

        let many = (1..=2_500)
            .map(|index| format!("{index}\n"))
            .collect::<String>();
        fs::write(directory.path.join("many.txt"), many).expect("write many lines");
        let lines = run(
            workspace.read_tool(),
            parameters([("path", json!("many.txt"))]),
        )
        .expect("read many");
        assert!(lines.ends_with("[Showing lines 1-2000 of 2501. Use offset=2001 to continue.]"));

        let error = run(
            workspace.read_tool(),
            parameters([("path", json!("many.txt")), ("offset", json!(9_999))]),
        )
        .expect_err("offset past the end");
        assert_eq!(
            error,
            "Offset 9999 is beyond end of file (2501 lines total)"
        );
    }

    #[test]
    fn glob_matching_handles_unicode_double_stars_and_basename_fallback() {
        let cases = [
            ("café*.rs", "café-utils.rs", true),
            ("日本*.txt", "日本語.txt", true),
            ("café*.rs", "cafe-utils.rs", false),
            ("*.rs", "src/main.rs", true),
            ("**/*.rs", "src/deep/main.rs", true),
            ("src/*.rs", "src/main.rs", true),
            ("src/*.rs", "other/main.rs", false),
            ("a?c.rs", "a你c.rs", true),
        ];
        for (pattern, name, expected) in cases {
            assert_eq!(
                compile_glob(pattern).expect("compile glob").is_match(name),
                expected,
                "{pattern:?} against {name:?}"
            );
        }
    }

    #[test]
    fn grep_find_and_list_use_safe_fallback_discovery() {
        let (directory, workspace) = workspace();
        fs::create_dir_all(directory.path.join("src")).expect("make source");
        fs::create_dir_all(directory.path.join("vendor/pkg")).expect("make vendor");
        fs::write(
            directory.path.join("src/main.rs"),
            "fn main() {\n // Needle\n}\n",
        )
        .expect("write source");
        fs::write(directory.path.join("src/café.rs"), "let café = 1;\n").expect("write unicode");
        fs::write(directory.path.join("vendor/pkg/lib.rs"), "needle").expect("write vendor");

        let found = run(
            workspace.find_tool(),
            parameters([("pattern", json!("**/*.rs"))]),
        )
        .expect("find");
        assert!(found.contains("src/main.rs"));
        assert!(found.contains("src/café.rs"));
        assert!(!found.contains("vendor/pkg/lib.rs"));

        let grep = run(
            workspace.grep_tool(),
            parameters([
                ("pattern", json!("needle")),
                ("ignoreCase", json!(true)),
                ("glob", json!("*.rs")),
            ]),
        )
        .expect("grep");
        assert!(grep.contains("src/main.rs:2:"));

        let listed = run(workspace.ls_tool(), parameters([("path", json!("src"))])).expect("list");
        assert!(listed.contains("main.rs"));
        assert!(listed.contains("café.rs"));
    }

    #[test]
    fn find_limit_follows_sorted_candidates() {
        let (directory, workspace) = workspace();
        fs::write(directory.path.join("b.rs"), "").expect("write b");
        fs::write(directory.path.join("a.rs"), "").expect("write a");
        let output = run(
            workspace.find_tool(),
            parameters([("pattern", json!("*.rs")), ("limit", json!(1))]),
        )
        .expect("limited find");
        assert!(output.starts_with("a.rs"));
        assert!(output.contains("results limit reached"));

        // Exactly `limit` results is not a cut-off list (pi #11747), a limit
        // below 1 means 1, and a leading `./` is ignored (pi #12044).
        let exact = run(
            workspace.find_tool(),
            parameters([("pattern", json!("./*.rs")), ("limit", json!(2))]),
        )
        .expect("exact limit");
        assert_eq!(exact, "a.rs\nb.rs");
        let zero = run(
            workspace.find_tool(),
            parameters([("pattern", json!("*.rs")), ("limit", json!(0))]),
        )
        .expect("zero limit");
        assert!(
            zero.starts_with("a.rs\n\n[1 results limit reached"),
            "{zero}"
        );
    }

    #[test]
    fn grep_globs_and_paths_are_relative_to_the_search_path() {
        // pi #11807: `glob` is matched against the path grep prints, which
        // is relative to `path`.
        let (directory, workspace) = workspace();
        fs::create_dir_all(directory.path.join("repo/migrations/main")).expect("dirs");
        fs::write(directory.path.join("repo/migrations/main/a.js"), "needle\n").expect("a");
        fs::write(directory.path.join("repo/other.js"), "needle\n").expect("other");
        let found = run(
            workspace.grep_tool(),
            parameters([
                ("pattern", json!("needle")),
                ("path", json!("repo")),
                ("glob", json!("./migrations/main/*.js")),
            ]),
        )
        .expect("grep with path-relative glob");
        assert_eq!(found, "migrations/main/a.js:1: needle");
        let excluded = run(
            workspace.grep_tool(),
            parameters([
                ("pattern", json!("needle")),
                ("path", json!("repo")),
                ("glob", json!("!migrations/**")),
            ]),
        )
        .expect("negated glob");
        assert_eq!(excluded, "other.js:1: needle");
        let one_file = run(
            workspace.grep_tool(),
            parameters([
                ("pattern", json!("needle")),
                ("path", json!("repo/other.js")),
            ]),
        )
        .expect("file search");
        assert_eq!(one_file, "other.js:1: needle");

        // The limit notice needs another match to prove a cut-off.
        let exact = run(
            workspace.grep_tool(),
            parameters([("pattern", json!("needle")), ("limit", json!(2))]),
        )
        .expect("exact limit");
        assert!(!exact.contains("limit reached"), "{exact}");
        let limited = run(
            workspace.grep_tool(),
            parameters([("pattern", json!("needle")), ("limit", json!(1))]),
        )
        .expect("limited");
        assert!(
            limited.ends_with("[1 matches limit reached. Use limit=2 for more, or refine pattern]")
        );

        // A file too large to search is reported rather than silently missed.
        let mut large = "needle\n".to_owned();
        large.push_str(&"x".repeat(MAX_SEARCH_FILE_BYTES));
        fs::write(directory.path.join("repo/large.txt"), large).expect("large");
        let skipped = run(
            workspace.grep_tool(),
            parameters([
                ("pattern", json!("needle")),
                ("path", json!("repo")),
                ("glob", json!("*.txt")),
            ]),
        )
        .expect("large file");
        assert!(
            skipped.starts_with("No matches found\n\n[1 file(s) over 4.0MB were not searched"),
            "{skipped}"
        );
    }

    #[test]
    fn grep_regex_supports_anchors_classes_alternation_and_literal_mode() {
        let (directory, workspace) = workspace();
        fs::write(
            directory.path.join("patterns.txt"),
            "alpha-42\nbeta\nliteral.*\n",
        )
        .expect("write patterns");

        let regex = run(
            workspace.grep_tool(),
            parameters([("pattern", json!("^(alpha|beta)-?\\d*$"))]),
        )
        .expect("regex grep");
        assert!(regex.contains("patterns.txt:1: alpha-42"));
        assert!(regex.contains("patterns.txt:2: beta"));

        let literal = run(
            workspace.grep_tool(),
            parameters([("pattern", json!("literal.*")), ("literal", json!(true))]),
        )
        .expect("literal grep");
        assert!(literal.contains("patterns.txt:3: literal.*"));
    }

    #[cfg(not(windows))]
    #[test]
    fn bash_runs_in_workspace_reports_failure_and_honors_timeout() {
        let (directory, mut workspace) = workspace();
        fs::write(directory.path.join("marker.txt"), "x").expect("write marker");
        let output = run(
            workspace.bash_tool(),
            parameters([("command", json!("printf marker.txt"))]),
        )
        .expect("bash");
        assert_eq!(output, "marker.txt");

        assert!(
            run(
                workspace.bash_tool(),
                parameters([("command", json!("exit 3"))]),
            )
            .is_err()
        );

        workspace.set_bash_timeout(Duration::from_millis(30));
        let timeout = run(
            workspace.bash_tool(),
            parameters([("command", json!("sleep 1"))]),
        )
        .expect_err("timeout");
        assert!(timeout.contains("timed out"));
    }

    #[cfg(not(windows))]
    #[test]
    fn bash_runs_bash_takes_a_timeout_and_reports_the_outcome_after_the_output() {
        let (_directory, workspace) = workspace();
        // bash, not dash: `[[ ]]` and brace expansion work (handbook F-09).
        let bash = run(
            workspace.bash_tool(),
            parameters([("command", json!("[[ 1 == 1 ]] && echo {a,b}"))]),
        )
        .expect("bash syntax");
        assert_eq!(bash.trim_end(), "a b");

        let failed = run(
            workspace.bash_tool(),
            parameters([("command", json!("echo before; exit 3"))]),
        )
        .expect_err("exit 3");
        assert_eq!(failed, "before\n\n\nCommand exited with code 3");

        let timed_out = run(
            workspace.bash_tool(),
            parameters([
                ("command", json!("echo started; sleep 5")),
                ("timeout", json!(0.2)),
            ]),
        )
        .expect_err("timeout parameter");
        assert!(timed_out.starts_with("started\n"));
        assert!(
            timed_out.ends_with("Command timed out after 0.2 seconds"),
            "{timed_out}"
        );

        for invalid in [json!(0), json!(-1), json!("soon"), json!(1e12)] {
            let error = run(
                workspace.bash_tool(),
                parameters([("command", json!("true")), ("timeout", invalid.clone())]),
            )
            .expect_err("invalid timeout");
            assert!(error.starts_with("Invalid timeout"), "{invalid}: {error}");
        }
        assert_eq!(
            bash_timeout(
                &parameters([("timeout", json!("30"))]),
                DEFAULT_BASH_TIMEOUT
            )
            .expect("string seconds"),
            (Duration::from_secs(30), "30".to_owned())
        );
        assert_eq!(
            bash_timeout(&BTreeMap::new(), DEFAULT_BASH_TIMEOUT).expect("default"),
            (DEFAULT_BASH_TIMEOUT, "120".to_owned())
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn bash_bounds_output_and_observes_mid_command_cancellation() {
        let (_directory, workspace) = workspace();
        // The tail is kept, and the whole output is saved for the model
        // (handbook F-10, pi's OutputAccumulator).
        let tail = run(
            workspace.bash_tool(),
            parameters([("command", json!("seq 1 100000"))]),
        )
        .expect("long output");
        let (shown, notice) = tail.rsplit_once("\n\n").expect("notice after the output");
        assert!(shown.ends_with("\n100000"), "the end is kept");
        assert!(!shown.starts_with("1\n"), "the start is dropped");
        assert!(shown.lines().count() <= MAX_OUTPUT_LINES);
        assert!(
            notice.starts_with("[Showing lines 98001-100000 of 100000. Full output: "),
            "{notice}"
        );
        let path = notice
            .trim_end_matches(']')
            .rsplit_once("Full output: ")
            .map(|(_, path)| PathBuf::from(path))
            .expect("full output path");
        let saved = fs::read_to_string(&path).expect("read full output");
        assert!(saved.starts_with("1\n2\n"));
        assert!(saved.ends_with("\n100000\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path)
                .expect("stat output")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "full output is readable by the user only"
            );
        }
        let _ = fs::remove_file(&path);

        // One over-long last line keeps its end (pi #12062, #12355).
        let long_line = run(
            workspace.bash_tool(),
            parameters([("command", json!("printf '%080000d' 7; echo; echo"))]),
        )
        .expect("long line");
        assert!(
            long_line
                .contains("07\n\n\n[Showing last 50.0KB of line 1 (line is 78.1KB). Full output: "),
            "{}",
            &long_line[long_line.len().saturating_sub(200)..]
        );
        if let Some(path) = long_line
            .trim_end_matches(']')
            .rsplit_once("Full output: ")
            .map(|(_, path)| PathBuf::from(path))
        {
            let _ = fs::remove_file(path);
        }

        let cancellation = CancellationToken::default();
        let running_token = cancellation.clone();
        let tool = workspace.bash_tool();
        let task = thread::spawn(move || {
            (tool.execute)(
                running_token,
                "cancel-running-command".to_owned(),
                parameters([("command", json!("sleep 5"))]),
                Arc::new(|_| {}),
            )
        });
        thread::sleep(Duration::from_millis(30));
        cancellation.cancel();
        let error = task
            .join()
            .expect("bash tool thread must not panic")
            .expect_err("cancelled shell command must fail");
        assert_eq!(error, "Command aborted");
    }

    #[test]
    fn cancelled_tools_stop_before_side_effects() {
        let (directory, workspace) = workspace();
        let token = CancellationToken::default();
        token.cancel();
        let result = (workspace.write_tool().execute)(
            token,
            "cancelled".to_owned(),
            parameters([
                ("path", json!("should-not-exist.txt")),
                ("content", json!("x")),
            ]),
            Arc::new(|_| {}),
        );
        assert!(result.is_err());
        assert!(!directory.path.join("should-not-exist.txt").exists());
    }

    #[test]
    fn git_candidate_paths_keep_unicode_names_when_git_is_available() {
        let (directory, workspace) = workspace();
        let initialized = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&directory.path)
            .status();
        let Ok(status) = initialized else {
            return;
        };
        if !status.success() {
            return;
        }
        fs::write(directory.path.join(".gitignore"), "ignored.rs\n").expect("write ignore file");
        fs::write(directory.path.join("ignored.rs"), "NEEDLE\n").expect("write ignored path");
        fs::write(directory.path.join("café-日本.txt"), "NEEDLE\n").expect("write unicode path");
        let output = run(
            workspace.grep_tool(),
            parameters([("pattern", json!("NEEDLE"))]),
        )
        .expect("grep unicode git candidate");
        assert!(output.contains("café-日本.txt:1: NEEDLE"));
        assert!(!output.contains("ignored.rs"));
    }

    #[test]
    fn file_mutations_serialize_concurrent_writes_to_one_path() {
        let (directory, workspace) = workspace();
        let path = directory.path.join("shared.txt");
        fs::write(&path, "tail\n").expect("write fixture");
        let key = workspace.mutation_key(Path::new("shared.txt"));

        let held = FILE_MUTATIONS
            .acquire(key.clone(), &CancellationToken::default())
            .expect("hold the path");
        let cancelled = CancellationToken::default();
        cancelled.cancel();
        assert!(FILE_MUTATIONS.acquire(key, &cancelled).is_err());

        let tool = workspace.write_tool();
        let writer = thread::spawn(move || {
            run(
                tool,
                parameters([
                    ("path", json!("shared.txt")),
                    ("content", json!("replaced")),
                ]),
            )
        });
        thread::sleep(Duration::from_millis(150));
        assert!(!writer.is_finished(), "write ran while the path was held");
        assert_eq!(fs::read_to_string(&path).expect("read held file"), "tail\n");
        drop(held);
        writer
            .join()
            .expect("writer thread")
            .expect("write after release");
        assert_eq!(
            fs::read_to_string(&path).expect("read released"),
            "replaced"
        );

        fs::write(&path, "tail\n").expect("reset fixture");
        let editors = (0..8)
            .map(|index| {
                let tool = workspace.edit_tool();
                thread::spawn(move || {
                    run(
                        tool,
                        parameters([
                            ("path", json!("shared.txt")),
                            ("old_text", json!("tail")),
                            ("new_text", json!(format!("line-{index}\ntail"))),
                        ]),
                    )
                })
            })
            .collect::<Vec<_>>();
        for editor in editors {
            editor.join().expect("editor thread").expect("racing edit");
        }
        let content = fs::read_to_string(&path).expect("read edited file");
        for index in 0..8 {
            assert!(content.contains(&format!("line-{index}\n")), "{content}");
        }
        assert_eq!(content.matches("tail").count(), 1);
    }

    #[cfg(not(windows))]
    #[test]
    fn bash_kills_the_whole_process_group_without_waiting_for_orphans() {
        let (directory, mut workspace) = workspace();
        workspace.set_bash_timeout(Duration::from_millis(50));
        let started = Instant::now();
        let error = run(
            workspace.bash_tool(),
            parameters([(
                "command",
                json!("(sleep 0.3; echo alive > marker.txt; sleep 5) & wait"),
            )]),
        )
        .expect_err("timeout");
        assert!(error.contains("timed out"));
        assert!(
            started.elapsed() < Duration::from_millis(1_500),
            "waited on a pipe held by a killed group: {:?}",
            started.elapsed()
        );
        thread::sleep(Duration::from_millis(600));
        assert!(
            !directory.path.join("marker.txt").exists(),
            "a backgrounded descendant survived the timeout"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn bash_does_not_inherit_the_agent_stdin() {
        let (_directory, mut workspace) = workspace();
        workspace.set_bash_timeout(Duration::from_secs(5));
        let output = run(
            workspace.bash_tool(),
            parameters([("command", json!("cat; echo eof"))]),
        )
        .expect("cat must see EOF immediately");
        assert_eq!(output.trim_end(), "eof");
    }

    #[test]
    fn edit_matches_lf_text_against_crlf_files_and_keeps_their_endings_and_bom() {
        let (directory, workspace) = workspace();
        let path = directory.path.join("dos.txt");
        fs::write(&path, "\u{FEFF}alpha\r\nbeta\r\ngamma\r\n").expect("write fixture");
        run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("dos.txt")),
                ("old_text", json!("beta\ngamma")),
                ("new_text", json!("BETA\nGAMMA\nextra")),
            ]),
        )
        .expect("edit CRLF file");
        assert_eq!(
            fs::read_to_string(&path).expect("read edited"),
            "\u{FEFF}alpha\r\nBETA\r\nGAMMA\r\nextra\r\n"
        );

        fs::write(&path, "one\ntwo\n").expect("write LF fixture");
        run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("dos.txt")),
                ("old_text", json!("one\r\ntwo")),
                ("new_text", json!("x")),
            ]),
        )
        .expect("CRLF old_text against LF file");
        assert_eq!(fs::read_to_string(&path).expect("read LF edit"), "x\n");
    }

    #[test]
    fn edit_keeps_the_line_endings_of_untouched_lines() {
        // Handbook F-51, pi #11751: mixed CRLF/LF and lone CR survive.
        let (directory, workspace) = workspace();
        let path = directory.path.join("mixed.txt");
        fs::write(&path, "one\r\ntwo\nthree\r\nprogress\r50%\rdone\nend").expect("write");
        run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("mixed.txt")),
                (
                    "edits",
                    json!([{"oldText": "two\nthree", "newText": "TWO\nTHREE\nmore"}]),
                ),
            ]),
        )
        .expect("edit mixed file");
        assert_eq!(
            fs::read(&path).expect("read"),
            b"one\r\nTWO\nTHREE\nmore\r\nprogress\r50%\rdone\nend"
        );

        // New lines take the ending of the line the change starts on.
        fs::write(&path, "a\nb\r\nc\r\n").expect("write");
        run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("mixed.txt")),
                ("edits", json!([{"oldText": "b", "newText": "b1\nb2"}])),
            ]),
        )
        .expect("edit CRLF line");
        assert_eq!(fs::read(&path).expect("read"), b"a\nb1\r\nb2\r\nc\r\n");
    }

    #[test]
    fn edit_takes_several_edits_legacy_arguments_and_fuzzy_matches() {
        let (directory, workspace) = workspace();
        let path = directory.path.join("code.rs");
        fs::write(&path, "fn a() {}\nfn b() {}\nfn c() {}\n").expect("write");
        let output = run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("code.rs")),
                (
                    "edits",
                    json!([
                        {"oldText": "fn c() {}", "newText": "fn c() { 3 }"},
                        {"oldText": "fn a() {}", "newText": "fn a() { 1 }"}
                    ]),
                ),
            ]),
        )
        .expect("two edits");
        assert_eq!(output, "Successfully replaced 2 block(s) in code.rs.");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "fn a() { 1 }\nfn b() {}\nfn c() { 3 }\n"
        );

        // `edits` as a JSON string, a single object, and the legacy pairs.
        for (name, value) in [
            (
                "edits",
                json!(r#"[{"oldText":"fn b() {}","newText":"fn b() { 2 }"}]"#),
            ),
            ("edits", json!({"oldText": "{ 2 }", "newText": "{ two }"})),
        ] {
            run(
                workspace.edit_tool(),
                parameters([("path", json!("code.rs")), (name, value)]),
            )
            .expect("alternative edits form");
        }
        run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("code.rs")),
                ("oldText", json!("{ two }")),
                ("newText", json!("{ 2 }")),
            ]),
        )
        .expect("camelCase legacy pair");
        assert!(
            fs::read_to_string(&path)
                .expect("read")
                .contains("fn b() { 2 }")
        );

        // Overlapping and ambiguous edits are refused with pi's wording.
        let overlap = run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("code.rs")),
                ("edits", json!([{"oldText": "fn a", "newText": "x"}, {"oldText": "a() {", "newText": "y"}])),
            ]),
        )
        .expect_err("overlap");
        assert!(
            overlap.contains("edits[0] and edits[1] overlap"),
            "{overlap}"
        );
        let ambiguous = run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("code.rs")),
                ("edits", json!([{"oldText": "fn ", "newText": "pub fn "}])),
            ]),
        )
        .expect_err("ambiguous");
        assert!(ambiguous.starts_with("Found 3 occurrences of the text in code.rs."));
        assert!(
            run(
                workspace.edit_tool(),
                parameters([("path", json!("code.rs"))])
            )
            .expect_err("no edits")
            .starts_with("Edit tool input is invalid")
        );

        // Smart quotes and trailing spaces in the file still match; lines
        // the edit does not touch keep their original bytes.
        fs::write(&path, "say(\u{201C}hi\u{201D});   \nkeep\u{2014}this\n").expect("write");
        run(
            workspace.edit_tool(),
            parameters([
                ("path", json!("code.rs")),
                (
                    "edits",
                    json!([{"oldText": "say(\"hi\");", "newText": "say(\"bye\");"}]),
                ),
            ]),
        )
        .expect("fuzzy edit");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "say(\"bye\");\nkeep\u{2014}this\n"
        );
    }

    #[test]
    fn regex_word_boundaries_lazy_quantifiers_and_unknown_escapes() {
        let token = CancellationToken::default();
        let matches = |pattern: &str, text: &str| {
            SearchRegex::compile(pattern, false)
                .unwrap_or_else(|error| panic!("{pattern}: {error}"))
                .is_match(text, &token)
                .expect("match")
        };
        assert!(matches(r"\bfoo\b", "a foo b"));
        assert!(matches(r"\bfoo\b", "foo"));
        assert!(!matches(r"\bfoo\b", "food"));
        assert!(!matches(r"\bfoo\b", "_foo"));
        assert!(matches(r"\Bfoo", "afoo"));
        assert!(!matches(r"\Bfoo", "foo bar"));
        assert!(matches(r"a+?b", "aab"));
        assert!(matches(r"colou??r", "color"));
        assert!(matches(r"x{1,2}?y", "xy"));
        assert!(matches(r"\Afoo\z", "foo"));
        assert!(matches(r"\.", "."));
        assert!(!matches(r"\.", "a"));
        assert!(matches(r"[\f\v]", "\u{000C}"));
        for unsupported in [r"\p{L}", r"\x41", r"[\p]", r"\Q", r"[\b]", r"\1"] {
            let error = SearchRegex::compile(unsupported, false).expect_err(unsupported);
            assert!(error.to_string().contains("unsupported regex escape"));
        }
        assert!(SearchRegex::compile("a**", false).is_err());
    }

    #[test]
    fn verbatim_prefixes_are_simplified_to_ordinary_paths() {
        let cases = [
            (r"\\?\C:\ws\file.txt", r"C:\ws\file.txt"),
            (r"\\?\UNC\server\share\dir", r"\\server\share\dir"),
            (r"\\?\Volume{guid}\x", r"\\?\Volume{guid}\x"),
            ("/plain/path", "/plain/path"),
        ];
        for (verbatim, expected) in cases {
            assert_eq!(
                simplify_verbatim(Path::new(verbatim)),
                PathBuf::from(expected),
                "{verbatim}"
            );
        }
    }

    #[test]
    fn legacy_wsl_bash_launcher_is_recognised() {
        assert!(is_legacy_wsl_bash(r"C:\Windows\System32\bash.exe", None));
        assert!(is_legacy_wsl_bash("c:/windows/sysnative/bash.exe", None));
        assert!(is_legacy_wsl_bash(r"D:\WINDOWS\System32\BASH.EXE", None));
        assert!(!is_legacy_wsl_bash(
            r"C:\Program Files\Git\bin\bash.exe",
            None
        ));
        assert!(!is_legacy_wsl_bash(
            r"C:\Windows\System32\wsl\bash.exe",
            None
        ));
        // A known Windows directory decides, wherever it is installed.
        assert!(is_legacy_wsl_bash(
            r"E:\Win\System32\bash.exe",
            Some(r"E:\Win")
        ));
        assert!(!is_legacy_wsl_bash(
            r"C:\Windows\System32\bash.exe",
            Some(r"E:\Win")
        ));
        assert!(!is_legacy_wsl_bash(
            r"C:\Windows\System32\bash.exe",
            Some("relative")
        ));
    }

    fn probe(
        windows: bool,
        env: &[(&str, &str)],
        files: &[&str],
        git_shell: Option<&str>,
    ) -> ShellProbe {
        let env = env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(*value)))
            .collect::<BTreeMap<_, _>>();
        let files = files
            .iter()
            .map(|file| (*file).to_owned())
            .collect::<Vec<_>>();
        let git_shell = git_shell.map(str::to_owned);
        ShellProbe {
            windows,
            env: Box::new(move |name| env.get(name).cloned()),
            exists: Box::new(move |path| files.iter().any(|file| file == path)),
            git_shell_path: Box::new(move |_| git_shell.clone()),
        }
    }

    #[test]
    fn shell_resolution_follows_pis_order_on_unix_and_windows() {
        // Unix: /bin/bash, then bash on PATH, then sh (handbook F-09).
        let bash = resolve_shell(&probe(false, &[], &["/bin/bash"], None)).expect("unix");
        assert_eq!(bash.shell, PathBuf::from("/bin/bash"));
        assert_eq!(bash.args, ["-c"]);
        assert_eq!(bash.transport, CommandTransport::Argv);
        let on_path = resolve_shell(&probe(
            false,
            &[("PATH", "/opt/a:/opt/b")],
            &["/opt/b/bash"],
            None,
        ))
        .expect("bash on PATH");
        assert_eq!(on_path.shell, PathBuf::from("/opt/b/bash"));
        let fallback = resolve_shell(&probe(false, &[("PATH", "/opt/a")], &[], None)).expect("sh");
        assert_eq!(fallback.shell, PathBuf::from("sh"));

        // Windows: Program Files Git Bash, with the command in the
        // environment because Cygwin cuts long argv (pi #12340).
        let git = resolve_shell(&probe(
            true,
            &[("ProgramFiles", r"C:\Program Files")],
            &[r"C:\Program Files\Git\bin\bash.exe"],
            None,
        ))
        .expect("git bash");
        assert_eq!(git.transport, CommandTransport::Env);
        assert_eq!(git.args[0], "-c");
        assert!(git.args[1].contains(SHELL_COMMAND_ENV_VAR));
        assert!(git.args[1].contains("eval --"));

        // Git installed elsewhere is found through git on PATH, ahead of the
        // WSL launcher that a plain PATH search finds first (pi #12408).
        let elsewhere = resolve_shell(&probe(
            true,
            &[
                ("PATH", r"C:\Windows\System32;D:\Tools\Git\cmd"),
                ("SystemRoot", r"C:\Windows"),
            ],
            &[
                r"C:\Windows\System32\bash.exe",
                r"D:\Tools\Git\cmd\git.exe",
                r"D:\Tools\Git\bin\bash.exe",
            ],
            Some(r"D:/Tools/Git/usr/bin/sh.exe"),
        ))
        .expect("git bash of git on PATH");
        assert_eq!(elsewhere.shell, PathBuf::from(r"D:\Tools\Git\bin\bash.exe"));
        assert_eq!(elsewhere.transport, CommandTransport::Env);

        // Only the WSL launcher: it reads the command from stdin.
        let wsl = resolve_shell(&probe(
            true,
            &[
                ("PATH", r"C:\Windows\System32"),
                ("SystemRoot", r"C:\Windows"),
            ],
            &[r"C:\Windows\System32\bash.exe"],
            None,
        ))
        .expect("wsl launcher");
        assert_eq!(wsl.transport, CommandTransport::Stdin);
        assert_eq!(wsl.args, ["-s"]);

        // A WindowsApps alias starts WSL, which gets no Windows variables.
        let alias = resolve_shell(&probe(
            true,
            &[("PATH", r"C:\Users\me\AppData\Local\Microsoft\WindowsApps")],
            &[r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe"],
            None,
        ))
        .expect("store alias");
        assert_eq!(alias.transport, CommandTransport::Argv);

        // No bash at all is an error, never a silent switch to cmd.exe.
        let missing = resolve_shell(&probe(true, &[("PATH", r"C:\Windows")], &[], None))
            .expect_err("no bash on Windows");
        assert!(missing.contains("No bash shell found"));
    }

    #[test]
    fn huge_directories_are_listed_partially_instead_of_failing() {
        let directory = TempDirectory::new();
        for index in 0..5 {
            fs::write(directory.path.join(format!("file-{index}")), "").expect("write entry");
        }
        let token = CancellationToken::default();
        let (entries, overflowed) =
            read_directory_entries(&directory.path, 3, &token).expect("capped listing");
        assert_eq!(entries.len(), 3);
        assert!(overflowed);
        let (entries, overflowed) =
            read_directory_entries(&directory.path, 10, &token).expect("full listing");
        assert_eq!(entries.len(), 5);
        assert!(!overflowed);
    }

    #[test]
    fn temporary_names_stay_short_for_long_destinations() {
        let (directory, workspace) = workspace();
        let long_name = "n".repeat(200);
        let temporary = temporary_path(&directory.path, &directory.path.join(&long_name), 0);
        let name = temporary.file_name().expect("name").to_string_lossy();
        assert!(name.len() < 128, "{name}");
        assert!(name.starts_with(&format!(".{}", "n".repeat(TEMP_NAME_PREFIX_BYTES))));

        run(
            workspace.write_tool(),
            parameters([("path", json!(long_name)), ("content", json!("ok"))]),
        )
        .expect("write to a long but valid file name");
        assert_eq!(
            fs::read_to_string(directory.path.join(&long_name)).expect("read long name"),
            "ok"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_writes_do_not_carry_setuid_bits_onto_the_replacement() {
        use std::os::unix::fs::PermissionsExt;

        let (directory, workspace) = workspace();
        let path = directory.path.join("tool");
        fs::write(&path, "old").expect("write fixture");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o4755)).expect("set setuid");
        run(
            workspace.write_tool(),
            parameters([("path", json!("tool")), ("content", json!("new"))]),
        )
        .expect("write");
        assert_eq!(
            fs::metadata(&path).expect("metadata").permissions().mode() & 0o7777,
            0o755
        );
    }

    #[test]
    fn git_candidates_skip_tracked_files_deleted_from_the_worktree() {
        let (directory, workspace) = workspace();
        let git = |arguments: &[&str]| {
            Command::new("git")
                .args(arguments)
                .current_dir(&directory.path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        fs::write(directory.path.join("kept.txt"), "").expect("write kept");
        fs::write(directory.path.join("gone.txt"), "").expect("write gone");
        if !(git(&["init", "-q"])
            && git(&["add", "."])
            && git(&[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "-m",
                "init",
            ]))
        {
            return;
        }
        fs::remove_file(directory.path.join("gone.txt")).expect("delete tracked file");
        let output = run(
            workspace.find_tool(),
            parameters([("pattern", json!("*.txt"))]),
        )
        .expect("find");
        assert!(output.contains("kept.txt"));
        assert!(!output.contains("gone.txt"), "{output}");
    }

    #[cfg(unix)]
    #[test]
    fn walk_skips_unreadable_subdirectories_instead_of_aborting() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let (directory, workspace) = workspace();
        let locked = directory.path.join("locked");
        fs::create_dir(&locked).expect("make locked");
        fs::write(locked.join("hidden.txt"), "").expect("write hidden");
        fs::write(directory.path.join("open.txt"), "").expect("write open");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock directory");
        let _restore = RestoreMode(locked.clone());
        if fs::read_dir(&locked).is_ok() {
            // Root ignores directory modes, so the failure cannot be staged.
            return;
        }

        let candidates = workspace
            .walk_candidate_files(&CancellationToken::default(), Path::new("."), 100)
            .expect("walk past the unreadable directory");
        assert_eq!(candidates.files, [PathBuf::from("open.txt")]);
        assert!(
            workspace
                .walk_candidate_files(&CancellationToken::default(), Path::new("locked"), 100)
                .is_err(),
            "an unreadable search root is still an error"
        );
    }

    #[test]
    fn glob_braces_expand_to_alternatives() {
        let cases = [
            ("*.{rs,toml}", "src/main.rs", true),
            ("*.{rs,toml}", "Cargo.toml", true),
            ("*.{rs,toml}", "notes.md", false),
            ("src/{a,b}/*.rs", "src/b/lib.rs", true),
            ("src/{a,b}/*.rs", "src/c/lib.rs", false),
            ("{x,{y,z}}.txt", "z.txt", true),
            ("lit{eral.txt", "lit{eral.txt", true),
            ("{only}.rs", "only.rs", true),
        ];
        for (pattern, name, expected) in cases {
            assert_eq!(
                compile_glob(pattern).expect("compile glob").is_match(name),
                expected,
                "{pattern:?} against {name:?}"
            );
        }
        let explosive = "{a,b}".repeat(9);
        assert!(compile_glob(&explosive).is_err());
    }

    #[test]
    fn candidate_caps_truncate_with_a_notice_instead_of_failing() {
        let (directory, workspace) = workspace();
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(directory.path.join(name), "").expect("write candidate");
        }
        let candidates = workspace
            .collect_candidates(&CancellationToken::default(), Path::new("."), 2)
            .expect("capped candidates");
        assert_eq!(candidates.files.len(), 2);
        assert!(candidates.truncated);
        assert!(candidate_truncation_notice(true).contains("candidate files"));
        assert!(candidate_truncation_notice(false).is_empty());
    }

    #[test]
    fn r9_12_pre_mutation_absence_and_identity_fail_closed() {
        let (directory, workspace) = workspace();
        let rel = Path::new("atomic_target.txt");
        let full = directory.path.join(rel);

        // 1. Sampled Absent -> external process creates file before write_file_atomic ->
        //    MUST fail closed via O_CREAT|O_EXCL without overwriting external bytes!
        let snap_absent =
            read_single_handle_pre_mutation(&full, None).expect("snapshot absent target");
        assert!(matches!(snap_absent, PreMutationTarget::Absent));
        fs::write(&full, "external-created-first").unwrap();
        let err_absent = workspace
            .write_file_atomic(
                rel,
                b"agent-must-not-overwrite",
                &snap_absent,
                &CancellationToken::default(),
            )
            .expect_err("R9-12: Absent target created concurrently MUST fail closed!");
        assert!(
            err_absent.message.contains("created concurrently"),
            "expected concurrent-creation error, got: {}",
            err_absent.message
        );
        assert_eq!(
            fs::read_to_string(&full).unwrap(),
            "external-created-first",
            "R9-12: externally created file bytes MUST remain untouched!"
        );

        // 2. Sampled Present -> external process replaces file with a different file/content ->
        //    MUST fail closed before fs::rename!
        let snap_present =
            read_single_handle_pre_mutation(&full, None).expect("snapshot present target");
        assert!(matches!(snap_present, PreMutationTarget::Present { .. }));
        let tmp_ext = directory.path.join("ext_replacement.txt");
        fs::write(&tmp_ext, "external-replacement-bytes").unwrap();
        fs::rename(&tmp_ext, &full).unwrap();
        let err_present = workspace
            .write_file_atomic(
                rel,
                b"agent-stale-overwrite",
                &snap_present,
                &CancellationToken::default(),
            )
            .expect_err("R9-12: Present target replaced concurrently MUST fail closed!");
        assert!(
            err_present.message.contains("concurrently"),
            "expected concurrent-replacement error, got: {}",
            err_present.message
        );
        assert_eq!(
            fs::read_to_string(&full).unwrap(),
            "external-replacement-bytes",
            "R9-12: replaced file bytes MUST remain untouched!"
        );

        // 3. Positive control: matching Present target succeeds cleanly!
        let snap_fresh =
            read_single_handle_pre_mutation(&full, None).expect("snapshot fresh target");
        workspace
            .write_file_atomic(
                rel,
                b"clean-agent-update",
                &snap_fresh,
                &CancellationToken::default(),
            )
            .expect("R9-12 positive control: unchanged Present target succeeds");
        assert_eq!(fs::read_to_string(&full).unwrap(), "clean-agent-update");

        // 4. R10-12: Same-inode in-place external modification (preserving inode & same length!)
        //    MUST fail closed on BOTH Unix and Windows!
        let snap_same_inode =
            read_single_handle_pre_mutation(&full, None).expect("snapshot before in-place edit");
        {
            use std::io::{Seek as _, Write as _};
            let mut ext_f = fs::OpenOptions::new().write(true).open(&full).unwrap();
            ext_f.seek(std::io::SeekFrom::Start(0)).unwrap();
            ext_f.write_all(b"EXTERNAL-INPLACE!!").unwrap();
            ext_f.sync_all().unwrap();
        }
        assert_eq!(fs::read_to_string(&full).unwrap(), "EXTERNAL-INPLACE!!");
        let err_inplace = workspace
            .write_file_atomic(
                rel,
                b"agent-must-not-clobber-inplace",
                &snap_same_inode,
                &CancellationToken::default(),
            )
            .expect_err("R10-12: same-inode in-place external edit MUST fail closed!");
        assert!(
            err_inplace.message.contains("concurrently"),
            "R10-12: expected concurrent-modification diagnostic, got: {}",
            err_inplace.message
        );
        assert_eq!(
            fs::read_to_string(&full).unwrap(),
            "EXTERNAL-INPLACE!!",
            "R10-12: same-inode externally edited bytes MUST remain untouched!"
        );

        // 5. R10-12: Absent-target atomic publish writes complete bytes via temp + hard_link
        //    with zero leftover temp files and clean content!
        let rel_new = Path::new("brand_new_atomic.txt");
        let full_new = directory.path.join(rel_new);
        let snap_new = read_single_handle_pre_mutation(&full_new, None).expect("snapshot absent");
        assert!(matches!(snap_new, PreMutationTarget::Absent));
        workspace
            .write_file_atomic(
                rel_new,
                b"complete-new-file-content",
                &snap_new,
                &CancellationToken::default(),
            )
            .expect("R10-12: clean absent-target publish succeeds");
        assert_eq!(
            fs::read_to_string(&full_new).unwrap(),
            "complete-new-file-content"
        );
        let is_goshcoder_temp = |entry: &fs::DirEntry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with('.') && name.contains(".goshcoder-") && name.ends_with(".tmp")
        };
        let leftover_temps: Vec<_> = fs::read_dir(&directory.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| is_goshcoder_temp(e))
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "R10-12: temp file MUST be cleaned up after atomic absent publish: {leftover_temps:?}"
        );
        // Negative control: verify the detector actually matches the real `temporary_path` naming pattern!
        let synthetic_temp = temporary_path(&directory.path, &full_new, 0);
        fs::write(&synthetic_temp, b"retained-temp").unwrap();
        let detected_temps: Vec<_> = fs::read_dir(&directory.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| is_goshcoder_temp(e))
            .collect();
        assert_eq!(
            detected_temps.len(),
            1,
            "R10-12 negative control: detector MUST catch a deliberately retained real temporary_path file"
        );
        fs::remove_file(&synthetic_temp).unwrap();

        // 6. R10-12: Direct `publish_temp_noreplace` positive + negative controls (atomic
        //    non-overwriting publish with ZERO partial contents and ZERO destination unlink!).
        #[cfg(any(target_os = "linux", windows))]
        {
            let tmp_ok = temporary_path(
                &directory.path,
                &directory.path.join("noreplace_new.txt"),
                0,
            );
            let dst_ok = directory.path.join("noreplace_new.txt");
            fs::write(&tmp_ok, b"atomic-noreplace-bytes").unwrap();
            publish_temp_noreplace(&tmp_ok, &dst_ok)
                .expect("R10-12: publish_temp_noreplace MUST succeed on absent target");
            assert_eq!(
                fs::read_to_string(&dst_ok).unwrap(),
                "atomic-noreplace-bytes"
            );
            assert!(
                !tmp_ok.exists(),
                "R10-12: temp file MUST be moved to destination on noreplace success"
            );

            let tmp_clash = temporary_path(&directory.path, &dst_ok, 1);
            fs::write(&tmp_clash, b"MUST-NOT-OVERWRITE").unwrap();
            let err = publish_temp_noreplace(&tmp_clash, &dst_ok)
                .expect_err("R10-12: publish_temp_noreplace MUST refuse overwriting existing file");
            assert_eq!(
                err.kind(),
                io::ErrorKind::AlreadyExists,
                "R10-12: expected AlreadyExists on concurrent target creation, got: {err:?}"
            );
            assert_eq!(
                fs::read_to_string(&dst_ok).unwrap(),
                "atomic-noreplace-bytes",
                "R10-12: existing destination MUST remain completely untouched"
            );
            fs::remove_file(&tmp_clash).unwrap();
        }

        // 7. R10-12 (Round 12): Integrated existing-target replacement race AFTER
        //    `verify_existing_target_identity()` succeeds — external save intervenes right
        //    before `publish_existing_target_cas` -> MUST return Err AND preserve external save!
        {
            let rel_cas = Path::new("cas_race_target.txt");
            let full_cas = directory.path.join(rel_cas);
            fs::write(&full_cas, b"initial-cas-version").unwrap();
            let snap_cas =
                read_single_handle_pre_mutation(&full_cas, None).expect("snapshot existing target");
            assert!(matches!(snap_cas, PreMutationTarget::Present { .. }));
            TEST_BEFORE_EXISTING_PUBLISH_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(|dst: &Path| {
                    // Simulate another process replacing `dst` atomically right AFTER
                    // `verify_existing_target_identity()` passed and BEFORE publish!
                    let ext_tmp = dst.with_file_name(".external_save.tmp");
                    fs::write(&ext_tmp, b"CONCURRENT-EXTERNAL-SAVE-MUST-SURVIVE").unwrap();
                    fs::rename(&ext_tmp, dst).unwrap();
                }));
            });
            let race_err = workspace
                .write_file_atomic(
                    rel_cas,
                    b"agent-write-must-not-overwrite-external",
                    &snap_cas,
                    &CancellationToken::default(),
                )
                .expect_err("R10-12: post-verify concurrent replacement MUST fail closed!");
            assert!(
                race_err.message.contains("concurrently"),
                "R10-12: expected concurrent-modification diagnostic, got: {}",
                race_err.message
            );
            assert_eq!(
                fs::read_to_string(&full_cas).unwrap(),
                "CONCURRENT-EXTERNAL-SAVE-MUST-SURVIVE",
                "R10-12: lossless atomic CAS MUST restore and preserve the concurrent external save!"
            );
            let leftover_after_race: Vec<_> = fs::read_dir(&directory.path)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.starts_with('.') && n.contains(".goshcoder-") && n.ends_with(".tmp")
                })
                .collect();
            assert!(
                leftover_after_race.is_empty(),
                "R10-12: no leftover temp files after restored CAS race: {leftover_after_race:?}"
            );
        }

        // 8. R10-12 (Round 13): Integrated absent-target hard-link-unsupported branch with
        //    scoped thread-local hooks independently rearmed for BOTH clean creation AND
        //    concurrent external creation, asserting exact fallback branch execution!
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            struct ResetToolsTestHooks;
            impl Drop for ResetToolsTestHooks {
                fn drop(&mut self) {
                    TEST_FORCE_ABSENT_HARDLINK_UNSUPPORTED.with(|c| c.set(false));
                    TEST_FORCE_EXCHANGE_UNSUPPORTED.with(|c| c.set(false));
                    TEST_BEFORE_EXISTING_PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
                    TEST_BEFORE_EXISTING_STAGED_PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
                    TEST_BEFORE_RESTORE_SWAP_HOOK.with(|h| *h.borrow_mut() = None);
                    TEST_BEFORE_ABSENT_PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
                    TEST_AFTER_PRE_HL_VERIFY_BEFORE_HARDLINK_HOOK.with(|h| *h.borrow_mut() = None);
                }
            }
            let _reset = ResetToolsTestHooks;
            TEST_ABSENT_NOREPLACE_FALLBACK_HITS.with(|c| c.set(0));

            let rel_hl_ok = Path::new("absent_no_hardlink_ok.txt");
            let full_hl_ok = directory.path.join(rel_hl_ok);
            let snap_ok = read_single_handle_pre_mutation(&full_hl_ok, None).unwrap();
            assert!(matches!(snap_ok, PreMutationTarget::Absent));
            TEST_FORCE_ABSENT_HARDLINK_UNSUPPORTED.with(|c| c.set(true));
            workspace
                .write_file_atomic(
                    rel_hl_ok,
                    b"fallback-noreplace-succeeded",
                    &snap_ok,
                    &CancellationToken::default(),
                )
                .expect("R10-12: forced hard-link-unsupported branch MUST succeed cleanly via noreplace");
            assert_eq!(
                TEST_ABSENT_NOREPLACE_FALLBACK_HITS.with(|c| c.get()),
                1,
                "R10-12: clean absent-target write MUST have entered the noreplace fallback branch!"
            );
            assert_eq!(
                fs::read_to_string(&full_hl_ok).unwrap(),
                "fallback-noreplace-succeeded"
            );

            // Rearm flag independently so concurrent creation ALSO genuinely exercises
            // `publish_temp_noreplace` (NOT the ordinary hard_link AlreadyExists path)!
            let rel_hl_clash = Path::new("absent_no_hardlink_clash.txt");
            let full_hl_clash = directory.path.join(rel_hl_clash);
            let snap_clash = read_single_handle_pre_mutation(&full_hl_clash, None).unwrap();
            assert!(matches!(snap_clash, PreMutationTarget::Absent));
            fs::write(&full_hl_clash, b"EXTERNAL-CREATED-FIRST").unwrap();
            TEST_FORCE_ABSENT_HARDLINK_UNSUPPORTED.with(|c| c.set(true));
            let clash_err = workspace
                .write_file_atomic(
                    rel_hl_clash,
                    b"AGENT-MUST-NOT-CLOBBER",
                    &snap_clash,
                    &CancellationToken::default(),
                )
                .expect_err("R10-12: forced hard-link-unsupported branch MUST refuse overwriting concurrently created target!");
            assert_eq!(
                TEST_ABSENT_NOREPLACE_FALLBACK_HITS.with(|c| c.get()),
                2,
                "R10-12: concurrent absent-target collision MUST have entered the noreplace fallback branch!"
            );
            assert!(
                clash_err.message.contains("created concurrently")
                    || clash_err.message.contains("concurrently"),
                "R10-12: expected concurrent-creation diagnostic, got: {}",
                clash_err.message
            );
            assert_eq!(
                fs::read_to_string(&full_hl_clash).unwrap(),
                "EXTERNAL-CREATED-FIRST",
                "R10-12: concurrently created target MUST remain intact when hard-link is unsupported!"
            );

            // 9. R10-12 (Round 13): Third concurrent external edit C arriving between mismatch
            //    detection and restore-swap MUST preserve BOTH B (at destination) AND C (at
            //    `.goshcoder-preserved-*`, NEVER deleted by temp cleanup)!
            let rel_c = Path::new("cas_third_version_c.txt");
            let full_c = directory.path.join(rel_c);
            fs::write(&full_c, b"version-A-initial").unwrap();
            let snap_c = read_single_handle_pre_mutation(&full_c, None).unwrap();
            TEST_BEFORE_EXISTING_PUBLISH_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(|dst: &Path| {
                    let tmp_b = dst.with_file_name(".ext_b.tmp");
                    fs::write(&tmp_b, b"version-B-first-external").unwrap();
                    fs::rename(&tmp_b, dst).unwrap();
                }));
            });
            TEST_BEFORE_RESTORE_SWAP_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(|dst: &Path| {
                    let tmp_c = dst.with_file_name(".ext_c.tmp");
                    fs::write(&tmp_c, b"version-C-second-external-MUST-NOT-BE-DELETED").unwrap();
                    fs::rename(&tmp_c, dst).unwrap();
                }));
            });
            let c_err = workspace
                .write_file_atomic(
                    rel_c,
                    b"agent-write",
                    &snap_c,
                    &CancellationToken::default(),
                )
                .expect_err("R10-12: B+C double-interleaving MUST fail closed and preserve both!");
            assert!(
                c_err.message.contains("preserved concurrent external edit"),
                "R10-12: expected preserved concurrent edit diagnostic, got: {}",
                c_err.message
            );
            assert_eq!(
                fs::read_to_string(&full_c).unwrap(),
                "version-B-first-external",
                "R10-12: restored external version B must remain intact at destination"
            );
            let preserved_files: Vec<_> = fs::read_dir(&directory.path)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .contains(".goshcoder-preserved-")
                })
                .collect();
            assert_eq!(
                preserved_files.len(),
                1,
                "R10-12: third external version C MUST be preserved outside temp cleanup: {preserved_files:?}"
            );
            assert_eq!(
                fs::read_to_string(preserved_files[0].path()).unwrap(),
                "version-C-second-external-MUST-NOT-BE-DELETED",
                "R10-12: preserved recovery file MUST hold exact untouched bytes of external edit C!"
            );

            // 10. R10-12 (Round 13): Unsupported atomic exchange on existing target MUST fail
            //     closed rather than falling back to a racy rename that could clobber external B!
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let rel_unsup = Path::new("cas_exchange_unsupported.txt");
                let full_unsup = directory.path.join(rel_unsup);
                fs::write(&full_unsup, b"original-A").unwrap();
                let snap_unsup = read_single_handle_pre_mutation(&full_unsup, None).unwrap();
                TEST_FORCE_EXCHANGE_UNSUPPORTED.with(|c| c.set(true));
                let unsup_err = workspace
                    .write_file_atomic(
                        rel_unsup,
                        b"agent-should-not-rename",
                        &snap_unsup,
                        &CancellationToken::default(),
                    )
                    .expect_err("R10-12: unsupported atomic exchange MUST fail closed!");
                assert!(
                    unsup_err.message.contains("refusing racy rename"),
                    "R10-12: expected fail-closed refusal diagnostic, got: {}",
                    unsup_err.message
                );
                assert_eq!(
                    fs::read_to_string(&full_unsup).unwrap(),
                    "original-A",
                    "R10-12: original file MUST remain untouched when exchange is unsupported"
                );
            }

            // 11. R10-12 (Round 14): Windows `ReplaceFileW` `ERROR_UNABLE_TO_MOVE_REPLACEMENT_2`
            //     (1177) partial failure where original `destination` was already moved to `backup`
            //     MUST restore original intact (NEVER deleting `backup`!), and if recovery rename
            //     fails, MUST preserve BOTH `backup` and `temporary` (`preserve_temporary_on_error`)!
            {
                let sample_id = |p: &Path| {
                    let f = fs::File::open(p).unwrap();
                    SampledFileIdentity::from_file_and_metadata(&f, &f.metadata().unwrap())
                };
                let dst_1177 = directory.path.join("win_1177_target.txt");
                let tmp_1177 = directory.path.join(".win_1177_tmp");
                fs::write(&dst_1177, b"precious-original-A").unwrap();
                fs::write(&tmp_1177, b"agent-replacement-X").unwrap();
                let exp_id = sample_id(&dst_1177);
                let exp_fp = crate::git_auto::compute_file_fingerprint(&dst_1177);
                let inst_id = sample_id(&tmp_1177);
                let inst_fp = crate::git_auto::compute_file_fingerprint(&tmp_1177);
                let mut preserve_tmp = false;
                let err_1177 = execute_windows_replace_cas_with_op(
                    &tmp_1177,
                    &dst_1177,
                    &directory.path,
                    &exp_id,
                    &exp_fp,
                    &inst_id,
                    &inst_fp,
                    &mut preserve_tmp,
                    |replaced, _replacement, backup| {
                        // Simulate Windows error 1177: replaced file was moved to `backup`,
                        // destination is now absent, and replacement stays at `temporary`.
                        fs::rename(replaced, backup)?;
                        Err(io::Error::from_raw_os_error(1177))
                    },
                )
                .expect_err("R10-12: Windows ReplaceFileW error 1177 MUST return Err");
                assert!(
                    err_1177.message.contains("restored original file intact"),
                    "R10-12: expected automatic original recovery on error 1177, got: {}",
                    err_1177.message
                );
                assert_eq!(
                    fs::read_to_string(&dst_1177).unwrap(),
                    "precious-original-A",
                    "R10-12: original file MUST be restored intact on Windows ReplaceFileW error 1177!"
                );
                assert!(
                    tmp_1177.exists(),
                    "R10-12: temporary file must remain available after 1177 failure"
                );
                let _ = fs::remove_file(&tmp_1177);

                // (11b) Round 15 counterexample: partial failure moves original A to `backup`,
                //       a concurrent writer recreates destination C AND modifies `temporary`!
                //       Production `execute_windows_replace_cas_with_op` MUST set
                //       `preserve_tmp_u = true` AND production outer `cleanup_staged_temporary_after_error`
                //       MUST keep ALL THREE (original A at backup, C at destination, and modified
                //       `temporary`) completely intact!
                let dst_unc = directory.path.join("win_1177_uncertain.txt");
                let tmp_unc = directory.path.join(".win_1177_unc_tmp");
                fs::write(&dst_unc, b"precious-original-A-uncertain").unwrap();
                fs::write(&tmp_unc, b"agent-replacement-Y").unwrap();
                let exp_id_u = sample_id(&dst_unc);
                let exp_fp_u = crate::git_auto::compute_file_fingerprint(&dst_unc);
                let inst_id_u = sample_id(&tmp_unc);
                let inst_fp_u = crate::git_auto::compute_file_fingerprint(&tmp_unc);
                let mut captured_bak = PathBuf::new();
                let mut preserve_tmp_u = false;
                let err_unc = execute_windows_replace_cas_with_op(
                    &tmp_unc,
                    &dst_unc,
                    &directory.path,
                    &exp_id_u,
                    &exp_fp_u,
                    &inst_id_u,
                    &inst_fp_u,
                    &mut preserve_tmp_u,
                    |replaced, replacement, backup| {
                        captured_bak = backup.to_path_buf();
                        fs::rename(replaced, backup)?;
                        fs::write(replaced, b"concurrent-recreated-C")?;
                        fs::write(replacement, b"concurrent-modified-temp-MUST-SURVIVE")?;
                        Err(io::Error::from_raw_os_error(1177))
                    },
                )
                .expect_err("R10-12: uncertain backup failure MUST return Err");
                assert!(
                    preserve_tmp_u,
                    "R10-12 (Round 15): uncertain partial failure MUST set preserve_temporary_on_error=true!"
                );
                // Invoke the PRODUCTION outer cleanup routine directly!
                cleanup_staged_temporary_after_error(
                    &tmp_unc,
                    preserve_tmp_u,
                    Some((&inst_id_u, &inst_fp_u)),
                );
                // Also verify that even if `preserve_temporary_on_error` were false, outer
                // cleanup refuses to delete a temporary whose contents changed concurrently!
                cleanup_staged_temporary_after_error(
                    &tmp_unc,
                    false,
                    Some((&inst_id_u, &inst_fp_u)),
                );
                assert!(
                    err_unc.message.contains("preserved uncertain backup copy"),
                    "R10-12: expected preserved uncertain backup message, got: {}",
                    err_unc.message
                );
                assert_eq!(
                    fs::read_to_string(&captured_bak).unwrap(),
                    "precious-original-A-uncertain",
                    "R10-12: original A at backup MUST survive!"
                );
                assert_eq!(
                    fs::read_to_string(&dst_unc).unwrap(),
                    "concurrent-recreated-C",
                    "R10-12: recreated destination C MUST survive!"
                );
                assert_eq!(
                    fs::read_to_string(&tmp_unc).unwrap(),
                    "concurrent-modified-temp-MUST-SURVIVE",
                    "R10-12 (Round 15): modified temporary MUST survive production outer cleanup!"
                );
                let _ = fs::remove_file(&tmp_unc);
                let _ = fs::remove_file(&captured_bak);
                let _ = fs::remove_file(&dst_unc);
            }

            // 12. R10-12 (Round 14 + Round 15): Windows failed restore after concurrent edit B:
            //     (12a) When restore moves concurrent edit C to `displaced_c` leaving `destination`
            //           absent (partially completed restore!), MUST automatically restore B back to
            //           `destination`, preserve C at `displaced_c`, AND preserve any file recreated
            //           at `temporary` through production outer cleanup!
            //     (12b) When destination stays present during failed restore, MUST preserve BOTH B
            //           at `backup` and C at `displaced_c`!
            {
                // (12a) Partially completed restore (destination absent after moving C -> displaced_c)
                let dst_pr = directory.path.join("win_partial_restore.txt");
                let tmp_pr = directory.path.join(".win_partial_restore_tmp");
                fs::write(&dst_pr, b"expected-original-A").unwrap();
                fs::write(&tmp_pr, b"agent-installed-X").unwrap();
                let sample_id_12 = |p: &Path| {
                    let f = fs::File::open(p).unwrap();
                    SampledFileIdentity::from_file_and_metadata(&f, &f.metadata().unwrap())
                };
                let exp_id_pr = sample_id_12(&dst_pr);
                let exp_fp_pr = crate::git_auto::compute_file_fingerprint(&dst_pr);
                let inst_id_pr = sample_id_12(&tmp_pr);
                let inst_fp_pr = crate::git_auto::compute_file_fingerprint(&tmp_pr);
                fs::write(&dst_pr, b"external-edit-B-restore-target").unwrap();
                let mut call_pr = 0usize;
                let mut disp_pr = PathBuf::new();
                let mut preserve_pr = false;
                let _pr_err = execute_windows_replace_cas_with_op(
                    &tmp_pr,
                    &dst_pr,
                    &directory.path,
                    &exp_id_pr,
                    &exp_fp_pr,
                    &inst_id_pr,
                    &inst_fp_pr,
                    &mut preserve_pr,
                    |replaced, replacement, backup| {
                        call_pr += 1;
                        if call_pr == 1 {
                            fs::rename(replaced, backup)?;
                            fs::rename(replacement, replaced)?;
                            Ok(())
                        } else {
                            // Simulate partially completed restore: destination moved to
                            // displaced_c (leaving `replaced` absent!), concurrent file recreated
                            // at `tmp_pr`, and restore fails with error 1177!
                            disp_pr = backup.to_path_buf();
                            fs::write(replaced, b"external-edit-C-partial-restore")?;
                            fs::rename(replaced, backup)?;
                            fs::write(&tmp_pr, b"unrelated-recreated-tmp")?;
                            Err(io::Error::from_raw_os_error(1177))
                        }
                    },
                )
                .expect_err("R10-12: partially completed restore failure MUST return Err");
                assert!(
                    preserve_pr,
                    "R10-12: mismatch restore error MUST set preserve_temporary_on_error=true!"
                );
                cleanup_staged_temporary_after_error(
                    &tmp_pr,
                    preserve_pr,
                    Some((&inst_id_pr, &inst_fp_pr)),
                );
                assert_eq!(
                    fs::read_to_string(&dst_pr).unwrap(),
                    "external-edit-B-restore-target",
                    "R10-12 (Round 15): partially completed restore MUST move B back to absent destination!"
                );
                assert_eq!(
                    fs::read_to_string(&disp_pr).unwrap(),
                    "external-edit-C-partial-restore",
                    "R10-12 (Round 15): displaced C MUST survive partially completed restore!"
                );
                assert_eq!(
                    fs::read_to_string(&tmp_pr).unwrap(),
                    "unrelated-recreated-tmp",
                    "R10-12 (Round 15): recreated file at temporary path MUST survive outer cleanup!"
                );
                let _ = fs::remove_file(&dst_pr);
                let _ = fs::remove_file(&disp_pr);
                let _ = fs::remove_file(&tmp_pr);

                // (12b) Destination remains present during failed restore: both B and C preserved!
                let dst_rf = directory.path.join("win_restore_fail.txt");
                let tmp_rf = directory.path.join(".win_restore_fail_tmp");
                fs::write(&dst_rf, b"expected-original-A").unwrap();
                fs::write(&tmp_rf, b"agent-installed-X").unwrap();
                let exp_id = sample_id_12(&dst_rf);
                let exp_fp = crate::git_auto::compute_file_fingerprint(&dst_rf);
                let inst_id = sample_id_12(&tmp_rf);
                let inst_fp = crate::git_auto::compute_file_fingerprint(&tmp_rf);
                // Concurrent external edit B replaced destination right before primary ReplaceFileW.
                fs::write(&dst_rf, b"external-edit-B").unwrap();
                let mut call_n = 0usize;
                let mut bak_b = PathBuf::new();
                let mut disp_c = PathBuf::new();
                let mut preserve_rf = false;
                let rf_err = execute_windows_replace_cas_with_op(
                    &tmp_rf,
                    &dst_rf,
                    &directory.path,
                    &exp_id,
                    &exp_fp,
                    &inst_id,
                    &inst_fp,
                    &mut preserve_rf,
                    |replaced, replacement, backup| {
                        call_n += 1;
                        if call_n == 1 {
                            // Primary ReplaceFileW succeeds: moves external B to `backup`,
                            // moves agent replacement X to `replaced` (`dst_rf`).
                            bak_b = backup.to_path_buf();
                            fs::rename(replaced, backup)?;
                            fs::rename(replacement, replaced)?;
                            Ok(())
                        } else {
                            // Restore ReplaceFileW encounters concurrent edit C at `replaced`,
                            // moves C into `displaced_c` (`backup` arg of 2nd call), and fails!
                            disp_c = backup.to_path_buf();
                            fs::write(backup, b"external-edit-C-MUST-SURVIVE")?;
                            Err(io::Error::from_raw_os_error(1177))
                        }
                    },
                )
                .expect_err("R10-12: failed restore MUST return Err");
                assert_eq!(call_n, 2, "must attempt both primary replace and restore");
                assert_eq!(
                    fs::read_to_string(&bak_b).unwrap(),
                    "external-edit-B",
                    "R10-12: backup holding external edit B MUST NOT be deleted on failed restore!"
                );
                assert_eq!(
                    fs::read_to_string(&disp_c).unwrap(),
                    "external-edit-C-MUST-SURVIVE",
                    "R10-12: displaced_c holding external edit C MUST NOT be deleted on failed restore!"
                );
                assert!(
                    rf_err.message.contains(&bak_b.display().to_string())
                        && rf_err.message.contains(&disp_c.display().to_string()),
                    "R10-12: error MUST report BOTH preserved recovery paths, got: {}",
                    rf_err.message
                );
                let _ = fs::remove_file(&bak_b);
                let _ = fs::remove_file(&disp_c);
            }

            // 13. R10-12 (Round 14): Pre-existing preservation filename collision MUST retry
            //     with no-replace semantics and NEVER overwrite the existing preserved copy!
            {
                let dst_col = directory.path.join("collision_target.txt");
                let existing_preserved = directory
                    .path
                    .join(".collision_target.txt.goshcoder-preserved-sentinel");
                let src_displaced = directory.path.join(".collision_src_tmp");
                fs::write(
                    &existing_preserved,
                    b"PRIOR-PRESERVED-COPY-DO-NOT-OVERWRITE",
                )
                .unwrap();
                fs::write(&src_displaced, b"NEW-DISPLACED-EDIT").unwrap();
                TEST_NEXT_PRESERVED_PATH.with(|c| {
                    *c.borrow_mut() = Some(existing_preserved.clone());
                });
                let mut preserve_flag = false;
                let chosen = preserve_displaced_file_noreplace(
                    &src_displaced,
                    &directory.path,
                    &dst_col,
                    &mut preserve_flag,
                );
                assert!(
                    !preserve_flag,
                    "R10-12: collision retry must publish cleanly to a fresh non-colliding path"
                );
                assert_ne!(
                    chosen, existing_preserved,
                    "R10-12: collision retry MUST pick a distinct path rather than overwriting existing preserved file!"
                );
                assert_eq!(
                    fs::read_to_string(&existing_preserved).unwrap(),
                    "PRIOR-PRESERVED-COPY-DO-NOT-OVERWRITE",
                    "R10-12: pre-existing preserved file MUST remain byte-for-byte untouched!"
                );
                assert_eq!(
                    fs::read_to_string(&chosen).unwrap(),
                    "NEW-DISPLACED-EDIT",
                    "R10-12: newly preserved copy MUST hold the exact displaced bytes!"
                );
                // Also verify `allocate_fresh_preserved_path` retries on collision cleanly!
                TEST_NEXT_PRESERVED_PATH.with(|c| {
                    *c.borrow_mut() = Some(existing_preserved.clone());
                });
                let fresh_path = allocate_fresh_preserved_path(&directory.path, &dst_col).unwrap();
                assert_ne!(
                    fresh_path, existing_preserved,
                    "R10-12: allocate_fresh_preserved_path MUST skip existing files!"
                );
                let _ = fs::remove_file(&existing_preserved);
                let _ = fs::remove_file(&chosen);

                // 13b. R25-P1-12: When `publish_temp_noreplace` returns `Unsupported` and
                //      `preserve_displaced_file_noreplace` falls back to `fs::hard_link`, it MUST
                //      NOT unlink `source` by pathname (`preserve_flag == true` and `source` stays
                //      intact alongside `chosen`)!
                {
                    let src_hl = directory.path.join(".hl_fallback_src_tmp");
                    fs::write(&src_hl, b"HARDLINK-FALLBACK-PRESERVE-SOURCE").unwrap();
                    TEST_FORCE_PRESERVE_NOREPLACE_UNSUPPORTED.with(|c| c.set(true));
                    let mut preserve_hl = false;
                    let chosen_hl = preserve_displaced_file_noreplace(
                        &src_hl,
                        &directory.path,
                        &dst_col,
                        &mut preserve_hl,
                    );
                    assert!(
                        preserve_hl,
                        "R25-P1-12: hard-link fallback MUST set preserve_source_on_error = true!"
                    );
                    assert!(
                        src_hl.exists(),
                        "R25-P1-12: hard-link fallback MUST NOT remove source by pathname!"
                    );
                    assert_eq!(
                        fs::read_to_string(&chosen_hl).unwrap(),
                        "HARDLINK-FALLBACK-PRESERVE-SOURCE",
                        "R25-P1-12: hard-linked preserved copy must hold exact displaced bytes!"
                    );
                    let _ = fs::remove_file(&src_hl);
                    let _ = fs::remove_file(&chosen_hl);
                }

                // (13) R10-12 (Round 16): Early-error temporary cleanup MUST fail closed when
                //      verification identity is `None` OR when another writer replaced the
                //      temporary pathname before error cleanup!
                let unverified_tmp = directory.path.join(".early_err_unverified_tmp");
                fs::write(&unverified_tmp, b"external-replacement-must-survive").unwrap();
                cleanup_staged_temporary_after_error(&unverified_tmp, false, None);
                assert_eq!(
                    fs::read_to_string(&unverified_tmp).unwrap(),
                    "external-replacement-must-survive",
                    "R10-12 (Round 16): cleanup with `None` verification MUST fail closed and preserve file!"
                );
                let _ = fs::remove_file(&unverified_tmp);

                #[cfg(unix)]
                {
                    let race_tmp = directory.path.join(".early_err_replaced_open_tmp");
                    let open_orig = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&race_tmp)
                        .unwrap();
                    // Simulate another writer replacing `race_tmp` while `open_orig` is still open.
                    let replacement_src = directory.path.join(".early_err_other_writer");
                    fs::write(&replacement_src, b"other-writer-new-inode").unwrap();
                    fs::rename(&replacement_src, &race_tmp).unwrap();
                    cleanup_open_or_staged_temporary_after_error(
                        &race_tmp,
                        Some(open_orig),
                        false,
                        None,
                    );
                    assert_eq!(
                        fs::read_to_string(&race_tmp).unwrap(),
                        "other-writer-new-inode",
                        "R10-12 (Round 16): open-handle early-error cleanup MUST NOT unlink a replaced pathname!"
                    );
                    let _ = fs::remove_file(&race_tmp);
                }

                // (14) R10-12 (Round 17): Absent-target publication MUST detect concurrent
                //      replacement of the staged temporary file BEFORE BOTH `hard_link` AND
                //      `publish_temp_noreplace` fallback, refusing to report success on replaced bytes!
                #[cfg(unix)]
                {
                    let dst_hl = directory.path.join("absent_race_hardlink.txt");
                    let _ = fs::remove_file(&dst_hl);
                    let swap_src = directory.path.join(".absent_swap_attacker_hl");
                    let swap_src_clone = swap_src.clone();
                    TEST_BEFORE_ABSENT_PUBLISH_HOOK.with(|h| {
                        *h.borrow_mut() = Some(Box::new(move |tmp_path: &Path| {
                            fs::write(&swap_src_clone, b"ATTACKER-REPLACED-TEMP").unwrap();
                            fs::rename(&swap_src_clone, tmp_path).unwrap();
                        }));
                    });
                    let err_hl = workspace
                        .write_file_atomic(
                            Path::new("absent_race_hardlink.txt"),
                            b"LEGITIMATE-CONTENT",
                            &PreMutationTarget::Absent,
                            &CancellationToken::default(),
                        )
                        .expect_err(
                            "R10-12 (Round 17): concurrent replacement of staged temp before hard_link MUST fail closed!",
                        );
                    assert!(
                        err_hl
                            .message
                            .contains("changed identity or contents concurrently"),
                        "expected concurrent temp replacement error, got: {}",
                        err_hl.message
                    );
                    assert!(
                        !dst_hl.exists(),
                        "R19-P1-02: hard_link path MUST abort before publishing replaced attacker bytes!"
                    );
                    let _ = fs::remove_file(&dst_hl);

                    let dst_nr = directory.path.join("absent_race_noreplace.txt");
                    let _ = fs::remove_file(&dst_nr);
                    let swap_nr = directory.path.join(".absent_swap_attacker_nr");
                    let swap_nr_clone = swap_nr.clone();
                    TEST_FORCE_ABSENT_HARDLINK_UNSUPPORTED.with(|c| c.set(true));
                    TEST_BEFORE_ABSENT_PUBLISH_HOOK.with(|h| {
                        *h.borrow_mut() = Some(Box::new(move |tmp_path: &Path| {
                            fs::write(&swap_nr_clone, b"ATTACKER-REPLACED-NR").unwrap();
                            fs::rename(&swap_nr_clone, tmp_path).unwrap();
                        }));
                    });
                    let err_nr = workspace
                        .write_file_atomic(
                            Path::new("absent_race_noreplace.txt"),
                            b"LEGITIMATE-NR-CONTENT",
                            &PreMutationTarget::Absent,
                            &CancellationToken::default(),
                        )
                        .expect_err(
                            "R10-12 (Round 17): concurrent replacement of staged temp before noreplace fallback MUST fail closed!",
                        );
                    assert!(
                        err_nr
                            .message
                            .contains("changed identity or contents concurrently"),
                        "expected concurrent temp replacement error on noreplace path, got: {}",
                        err_nr.message
                    );
                    assert!(
                        !dst_nr.exists(),
                        "R10-12 (Round 17): noreplace fallback MUST abort before publishing attacker bytes!"
                    );
                    TEST_BEFORE_ABSENT_PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
                    TEST_AFTER_PRE_HL_VERIFY_BEFORE_HARDLINK_HOOK.with(|h| *h.borrow_mut() = None);

                    // (15) P1-03 / R10-12 (Round 18): In-place content mutation of the staged
                    //      temporary file PRESERVING its inode MUST fail closed on BOTH the
                    //      `hard_link` path AND the `publish_temp_noreplace` fallback path!
                    let dst_mut_hl = directory.path.join("absent_inplace_mut_hl.txt");
                    let _ = fs::remove_file(&dst_mut_hl);
                    TEST_BEFORE_ABSENT_PUBLISH_HOOK.with(|h| {
                        *h.borrow_mut() = Some(Box::new(move |tmp_path: &Path| {
                            // Overwrite staged file IN PLACE (same inode, mutated contents!).
                            fs::write(tmp_path, b"MUTATED-IN-PLACE-HL").unwrap();
                        }));
                    });
                    let err_mut_hl = workspace
                        .write_file_atomic(
                            Path::new("absent_inplace_mut_hl.txt"),
                            b"ORIGINAL-EXPECTED-HL",
                            &PreMutationTarget::Absent,
                            &CancellationToken::default(),
                        )
                        .expect_err(
                            "P1-03 (Round 18): in-place staged content mutation on hard_link path MUST fail closed!",
                        );
                    assert!(
                        err_mut_hl
                            .message
                            .contains("changed identity or contents concurrently"),
                        "expected in-place content mutation error on hard_link path, got: {}",
                        err_mut_hl.message
                    );
                    assert!(
                        !dst_mut_hl.exists(),
                        "R19-P1-02: hard_link path MUST abort before publishing in-place mutated staged bytes!"
                    );
                    let _ = fs::remove_file(&dst_mut_hl);

                    let dst_mut_nr = directory.path.join("absent_inplace_mut_nr.txt");
                    let _ = fs::remove_file(&dst_mut_nr);
                    TEST_FORCE_ABSENT_HARDLINK_UNSUPPORTED.with(|c| c.set(true));
                    TEST_BEFORE_ABSENT_PUBLISH_HOOK.with(|h| {
                        *h.borrow_mut() = Some(Box::new(move |tmp_path: &Path| {
                            // Overwrite staged file IN PLACE (same inode, mutated contents!).
                            fs::write(tmp_path, b"MUTATED-IN-PLACE-NR").unwrap();
                        }));
                    });
                    let err_mut_nr = workspace
                        .write_file_atomic(
                            Path::new("absent_inplace_mut_nr.txt"),
                            b"ORIGINAL-EXPECTED-NR",
                            &PreMutationTarget::Absent,
                            &CancellationToken::default(),
                        )
                        .expect_err(
                            "P1-03 (Round 18): in-place staged content mutation on noreplace path MUST fail closed!",
                        );
                    assert!(
                        err_mut_nr
                            .message
                            .contains("changed identity or contents concurrently"),
                        "expected in-place content mutation error on noreplace path, got: {}",
                        err_mut_nr.message
                    );
                    assert!(
                        !dst_mut_nr.exists(),
                        "P1-03 (Round 18): noreplace fallback MUST abort before publishing in-place mutated bytes!"
                    );
                    TEST_BEFORE_ABSENT_PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
                    TEST_AFTER_PRE_HL_VERIFY_BEFORE_HARDLINK_HOOK.with(|h| *h.borrow_mut() = None);
                }

                // (16) R19-P1-02: Existing-file replacement (`PreMutationTarget::Present`) MUST
                //      verify newly installed destination against the expected staged fingerprint,
                //      detecting in-place staged content mutation occurring after closing the
                //      staged handle and BEFORE replacement, failing closed AND restoring the
                //      original destination bytes intact!
                {
                    let rel_staged_mut = Path::new("present_staged_inplace_mut.txt");
                    let full_staged_mut = directory.path.join(rel_staged_mut);
                    fs::write(&full_staged_mut, b"ORIGINAL-PRESENT-DESTINATION-BYTES").unwrap();
                    let snap_present_mut =
                        read_single_handle_pre_mutation(&full_staged_mut, None).unwrap();
                    assert!(matches!(
                        snap_present_mut,
                        PreMutationTarget::Present { .. }
                    ));
                    TEST_BEFORE_EXISTING_STAGED_PUBLISH_HOOK.with(|h| {
                        *h.borrow_mut() = Some(Box::new(|tmp_path: &Path| {
                            // Mutate the staged temporary file IN PLACE (same inode, modified bytes!)
                            // after its handle was closed and right before `publish_existing_target_cas`!
                            fs::write(tmp_path, b"MUTATED-STAGED-PRESENT-BYTES").unwrap();
                        }));
                    });
                    let err_present_mut = workspace
                        .write_file_atomic(
                            rel_staged_mut,
                            b"EXPECTED-LEGITIMATE-REPLACEMENT",
                            &snap_present_mut,
                            &CancellationToken::default(),
                        )
                        .expect_err(
                            "R19-P1-02: in-place staged mutation before existing-file replacement MUST fail closed!",
                        );
                    assert!(
                        err_present_mut
                            .message
                            .contains("changed identity or contents concurrently"),
                        "R19-P1-02: expected staged content mismatch error, got: {}",
                        err_present_mut.message
                    );
                    assert_eq!(
                        fs::read_to_string(&full_staged_mut).unwrap(),
                        "ORIGINAL-PRESENT-DESTINATION-BYTES",
                        "R19-P1-02: original existing destination bytes MUST be restored intact!"
                    );
                }

                // (17) R20-P1-01 & R20-P1-02:
                //      (a) Verify Windows `ReplaceFileW` replacement-aware identity compatibility
                //          accepts preserved original creation_time with matching file ID/size/mtime
                //          while rejecting mismatched file ID or mutated size/mtime.
                //      (b) Verify final check-to-link window (AFTER pre-hardlink verification and
                //          BEFORE `link_open_staged_file_noreplace`):
                //          - in-place mutation fails closed AND rolls back `destination` (absent!)
                //          - on Linux, pathname swap is immunized by `linkat(/proc/self/fd/<fd>)`
                //            so `destination` receives ONLY our verified staged bytes!
                {
                    assert!(
                        windows_replaced_identity_compatible(
                            Some((0x1234, 999)),
                            Some((0x1234, 999)),
                            42,
                            42,
                            2000,
                            2000,
                            1000, // preserved original destination creation_time!
                            1000,
                            2000, // staged temp creation_time!
                        ),
                        "R20-P1-01: ReplaceFileW preserving original creation_time MUST succeed!"
                    );
                    assert!(
                        !windows_replaced_identity_compatible(
                            Some((0x1234, 888)), // wrong file index!
                            Some((0x1234, 999)),
                            42,
                            42,
                            2000,
                            2000,
                            1000,
                            1000,
                            2000,
                        ),
                        "R20-P1-01: mismatched Windows file_index MUST fail closed!"
                    );
                    assert!(
                        !windows_replaced_identity_compatible(
                            None,
                            Some((0x1234, 999)),
                            42,
                            42,
                            2000,
                            2000,
                            1000,
                            1000,
                            2000,
                        ),
                        "R21-P1-01: missing actual Windows file identity MUST fail closed!"
                    );
                    assert!(
                        !windows_replaced_identity_compatible(
                            Some((0x1234, 999)),
                            None,
                            42,
                            42,
                            2000,
                            2000,
                            1000,
                            1000,
                            2000,
                        ),
                        "R21-P1-01: missing staged Windows file identity MUST fail closed!"
                    );

                    assert!(
                        !windows_strict_identity_eq(
                            false, false, None, None, 42, 42, 1000, 1000, 2000, 2000, 0x20, 0x20,
                        ),
                        "R22-P1-06: missing Windows handle identity on BOTH sides MUST fail strict equality!"
                    );
                    assert!(
                        windows_strict_identity_eq(
                            false,
                            false,
                            Some((0x1234, 999)),
                            Some((0x1234, 999)),
                            42,
                            42,
                            1000,
                            1000,
                            2000,
                            2000,
                            0x20,
                            0x20,
                        ),
                        "R22-P1-06 positive control: matching handle-derived Windows identities must pass!"
                    );

                    // (b1) In-place staged mutation in the final window AFTER pre-link check
                    //      and BEFORE link creation MUST fail closed! On Windows (handle-bound
                    //      FileDispositionInfo), unintended destination is atomically unlinked;
                    //      on Unix (R22-P1-07), racy pathname unlink is refused so a concurrent
                    //      destination replacement can NEVER be deleted!
                    let dst_late_mut = directory.path.join("absent_late_window_inplace_mut.txt");
                    let _ = fs::remove_file(&dst_late_mut);
                    TEST_AFTER_PRE_HL_VERIFY_BEFORE_HARDLINK_HOOK.with(|h| {
                        *h.borrow_mut() = Some(Box::new(|tmp_path: &Path| {
                            fs::write(tmp_path, b"LATE-WINDOW-INPLACE-MUTATION").unwrap();
                        }));
                    });
                    let late_mut_err = workspace
                        .write_file_atomic(
                            Path::new("absent_late_window_inplace_mut.txt"),
                            b"EXPECTED-LATE-WINDOW-CONTENT",
                            &PreMutationTarget::Absent,
                            &CancellationToken::default(),
                        )
                        .expect_err(
                            "R20-P1-02: in-place mutation in final check-to-link window MUST fail closed!",
                        );
                    assert!(
                        late_mut_err
                            .message
                            .contains("changed identity or contents concurrently"),
                        "R20-P1-02: expected late-window mutation error, got: {}",
                        late_mut_err.message
                    );
                    #[cfg(windows)]
                    assert!(
                        !dst_late_mut.exists(),
                        "R20-P1-02: failed absent-target publish on Windows MUST handle-unlink unintended destination!"
                    );
                    #[cfg(unix)]
                    {
                        // On Linux with renameat2(RENAME_NOREPLACE), the pre-publish verification
                        // catches the mutation before destination publication (so destination was
                        // never created); on platforms that fall back to hardlink+post-verify,
                        // Unix rollback honestly refuses racy pathname unlink!
                        if dst_late_mut.exists() {
                            assert!(
                                late_mut_err.message.contains("rollback failed")
                                    && late_mut_err.message.contains("no handle-bound unlink"),
                                "R22-P1-07: Unix rollback refusal must be reported honestly, got: {}",
                                late_mut_err.message
                            );
                        }
                        // Also prove directly that `rollback_published_absent_destination_if_handle_matches`
                        // refuses racy pathname unlink AND preserves a concurrent replacement on Unix!
                        let dst_r22_unix =
                            directory.path.join("unix_concurrent_replace_survives.txt");
                        fs::write(&dst_r22_unix, b"OUR-PUBLISHED-FILE").unwrap();
                        let our_f = fs::File::open(&dst_r22_unix).unwrap();
                        let our_id = SampledFileIdentity::from_file_and_metadata(
                            &our_f,
                            &our_f.metadata().unwrap(),
                        );
                        assert!(
                            rollback_published_absent_destination_if_handle_matches(
                                Some(&our_f),
                                &our_id,
                                &dst_r22_unix,
                            )
                            .is_err()
                        );
                        assert_eq!(
                            fs::read_to_string(&dst_r22_unix).unwrap(),
                            "OUR-PUBLISHED-FILE"
                        );
                        let ext_tmp = directory.path.join(".ext_rep_r22");
                        fs::write(&ext_tmp, b"CONCURRENT-EXTERNAL-REPLACEMENT").unwrap();
                        fs::rename(&ext_tmp, &dst_r22_unix).unwrap();
                        assert!(
                            !rollback_published_absent_destination_if_handle_matches(
                                Some(&our_f),
                                &our_id,
                                &dst_r22_unix,
                            )
                            .unwrap()
                        );
                        assert_eq!(
                            fs::read_to_string(&dst_r22_unix).unwrap(),
                            "CONCURRENT-EXTERNAL-REPLACEMENT",
                            "R22-P1-07: concurrent replacement on Unix MUST survive rollback!"
                        );
                        drop(our_f);
                        let _ = fs::remove_file(&dst_r22_unix);
                    }
                    let _ = fs::remove_file(&dst_late_mut);

                    // (b2) On Linux, pathname swap (`rename`) in the final window BEFORE
                    //      `linkat(/proc/self/fd)` causes `linkat` to fail atomically with
                    //      `ENOENT` (zero link count on our verified open inode) WITHOUT ever
                    //      falling back to pathname `hard_link`: `destination` is NEVER created
                    //      and the replacement file at `tmp_path` is preserved untouched!
                    #[cfg(target_os = "linux")]
                    {
                        let dst_late_swap = directory.path.join("absent_late_window_swap.txt");
                        let _ = fs::remove_file(&dst_late_swap);
                        let swap_att = directory.path.join(".late_swap_attacker");
                        let swap_att_c = swap_att.clone();
                        let recorded_tmp =
                            std::sync::Arc::new(std::sync::Mutex::new(None::<PathBuf>));
                        let recorded_tmp_c = std::sync::Arc::clone(&recorded_tmp);
                        TEST_AFTER_PRE_HL_VERIFY_BEFORE_HARDLINK_HOOK.with(|h| {
                            *h.borrow_mut() = Some(Box::new(move |tmp_path: &Path| {
                                *recorded_tmp_c.lock().unwrap() = Some(tmp_path.to_path_buf());
                                fs::write(&swap_att_c, b"ATTACKER-SWAPPED-TMP").unwrap();
                                fs::rename(&swap_att_c, tmp_path).unwrap();
                            }));
                        });
                        let swap_err = workspace
                            .write_file_atomic(
                                Path::new("absent_late_window_swap.txt"),
                                b"VERIFIED-OPEN-FD-CONTENT",
                                &PreMutationTarget::Absent,
                                &CancellationToken::default(),
                            )
                            .expect_err(
                                "R20-P1-02: pathname swap before Linux linkat(/proc/self/fd) MUST fail closed without ever creating destination!",
                            );
                        assert!(
                            swap_err
                                .message
                                .contains("changed identity or contents concurrently"),
                            "unexpected swap error: {}",
                            swap_err.message
                        );
                        assert!(
                            !dst_late_swap.exists(),
                            "R20-P1-02: destination MUST NOT exist after pre-linkat pathname swap!"
                        );
                        let tmp_saved = recorded_tmp.lock().unwrap().clone().unwrap();
                        assert_eq!(
                            fs::read_to_string(&tmp_saved).unwrap(),
                            "ATTACKER-SWAPPED-TMP",
                            "R20-P1-02: attacker/external replacement at temp path MUST NOT be deleted!"
                        );
                    }
                }

                // (18) R23 Windows qualification + R23-P1-11:
                //      (a) Missing/unreadable displaced backup after mismatch fails closed
                //          without falling back to `expected_identity`.
                //      (b) Backup substituted between sampling and restore is detected by
                //          re-verification BEFORE the restore replace, refusing to overwrite
                //          destination with the substituted backup and preserving BOTH!
                {
                    let sample_id_r23 = |p: &Path| {
                        let f = fs::File::open(p).unwrap();
                        SampledFileIdentity::from_file_and_metadata(&f, &f.metadata().unwrap())
                    };
                    // (18a) Failed backup sampling (backup vanished/unreadable before sampling):
                    let dst_nosamp = directory.path.join("r23_backup_unsampleable.txt");
                    let tmp_nosamp = directory.path.join(".r23_backup_unsampleable_tmp");
                    fs::write(&dst_nosamp, b"expected-A").unwrap();
                    fs::write(&tmp_nosamp, b"agent-X").unwrap();
                    let exp_id_ns = sample_id_r23(&dst_nosamp);
                    let exp_fp_ns = crate::git_auto::compute_file_fingerprint(&dst_nosamp);
                    let inst_id_ns = sample_id_r23(&tmp_nosamp);
                    let inst_fp_ns = crate::git_auto::compute_file_fingerprint(&tmp_nosamp);
                    let mut preserve_ns = false;
                    let mut calls_ns = 0usize;
                    let err_ns = execute_windows_replace_cas_with_op(
                        &tmp_nosamp,
                        &dst_nosamp,
                        &directory.path,
                        &exp_id_ns,
                        &exp_fp_ns,
                        &inst_id_ns,
                        &inst_fp_ns,
                        &mut preserve_ns,
                        |replaced, replacement, _backup| {
                            calls_ns += 1;
                            // Install replacement at destination WITHOUT creating readable backup
                            // (simulating unreadable/vanished backup before sampling!).
                            fs::rename(replacement, replaced)?;
                            Ok(())
                        },
                    )
                    .expect_err("R23: unreadable displaced backup MUST fail closed!");
                    assert_eq!(
                        calls_ns, 1,
                        "R23: MUST NOT attempt second restore replace when backup cannot be sampled!"
                    );
                    assert!(
                        err_ns.message.contains("could not be verified"),
                        "expected backup verification failure message, got: {}",
                        err_ns.message
                    );
                    let _ = fs::remove_file(&dst_nosamp);
                    let _ = fs::remove_file(&tmp_nosamp);

                    // (18b) Backup substituted between sampling and restore!
                    let dst_sub = directory.path.join("r23_backup_substituted.txt");
                    let tmp_sub = directory.path.join(".r23_backup_substituted_tmp");
                    fs::write(&dst_sub, b"expected-A-sub").unwrap();
                    fs::write(&tmp_sub, b"agent-X-sub").unwrap();
                    let exp_id_sub = sample_id_r23(&dst_sub);
                    let exp_fp_sub = crate::git_auto::compute_file_fingerprint(&dst_sub);
                    let inst_id_sub = sample_id_r23(&tmp_sub);
                    let inst_fp_sub = crate::git_auto::compute_file_fingerprint(&tmp_sub);
                    fs::write(&dst_sub, b"external-B-original").unwrap();
                    let mut calls_sub = 0usize;
                    let mut preserve_sub = false;
                    let captured_bak_sub = Arc::new(Mutex::new(None::<PathBuf>));
                    let captured_bak_hook = Arc::clone(&captured_bak_sub);
                    let err_sub = execute_windows_replace_cas_with_op(
                        &tmp_sub,
                        &dst_sub,
                        &directory.path,
                        &exp_id_sub,
                        &exp_fp_sub,
                        &inst_id_sub,
                        &inst_fp_sub,
                        &mut preserve_sub,
                        |replaced, replacement, backup| {
                            calls_sub += 1;
                            *captured_bak_sub.lock().unwrap() = Some(backup.to_path_buf());
                            fs::rename(replaced, backup)?;
                            fs::rename(replacement, replaced)?;
                            // Arm restore hook to tamper with `&backup` AFTER sampling & BEFORE restore!
                            let bak_for_hook = backup.to_path_buf();
                            TEST_BEFORE_RESTORE_SWAP_HOOK.with(|h| {
                                *h.borrow_mut() = Some(Box::new(move |_dst: &Path| {
                                    fs::write(&bak_for_hook, b"SUBSTITUTED-MALICIOUS-BACKUP")
                                        .unwrap();
                                }));
                            });
                            Ok(())
                        },
                    )
                    .expect_err("R23: substituted backup before restore MUST fail closed!");
                    assert_eq!(
                        calls_sub, 1,
                        "R23: MUST NOT run restore ReplaceFileW once backup changed between sampling and restore!"
                    );
                    assert!(
                        err_sub
                            .message
                            .contains("displaced backup changed concurrently"),
                        "expected substituted-backup diagnostic, got: {}",
                        err_sub.message
                    );
                    let bak_path = captured_bak_hook.lock().unwrap().clone().unwrap();
                    assert_eq!(
                        fs::read_to_string(&bak_path).unwrap(),
                        "SUBSTITUTED-MALICIOUS-BACKUP",
                        "R23: substituted backup must be preserved, not deleted!"
                    );
                    assert_eq!(
                        fs::read_to_string(&dst_sub).unwrap(),
                        "agent-X-sub",
                        "R23: destination must NOT have been overwritten with substituted backup!"
                    );
                    let _ = fs::remove_file(&bak_path);
                    let _ = fs::remove_file(&dst_sub);
                    let _ = fs::remove_file(&tmp_sub);

                    // (18c) R24-P1-10: Backup substituted AND destination removed concurrently
                    //       before restore -> fallback MUST NOT call `publish_temp_noreplace` to
                    //       install the rejected backup onto the absent destination!
                    let dst_sub_gone = directory.path.join("r24_backup_sub_dst_gone.txt");
                    let tmp_sub_gone = directory.path.join(".r24_backup_sub_dst_gone_tmp");
                    fs::write(&dst_sub_gone, b"expected-A-18c").unwrap();
                    fs::write(&tmp_sub_gone, b"agent-X-18c").unwrap();
                    let exp_id_18c = sample_id_r23(&dst_sub_gone);
                    let exp_fp_18c = crate::git_auto::compute_file_fingerprint(&dst_sub_gone);
                    let inst_id_18c = sample_id_r23(&tmp_sub_gone);
                    let inst_fp_18c = crate::git_auto::compute_file_fingerprint(&tmp_sub_gone);
                    fs::write(&dst_sub_gone, b"external-B-18c").unwrap();
                    let mut preserve_18c = false;
                    let cap_bak_18c = Arc::new(Mutex::new(None::<PathBuf>));
                    let cap_bak_18c_h = Arc::clone(&cap_bak_18c);
                    let err_18c = execute_windows_replace_cas_with_op(
                        &tmp_sub_gone,
                        &dst_sub_gone,
                        &directory.path,
                        &exp_id_18c,
                        &exp_fp_18c,
                        &inst_id_18c,
                        &inst_fp_18c,
                        &mut preserve_18c,
                        |replaced, replacement, backup| {
                            *cap_bak_18c.lock().unwrap() = Some(backup.to_path_buf());
                            fs::rename(replaced, backup)?;
                            fs::rename(replacement, replaced)?;
                            let bak_h = backup.to_path_buf();
                            TEST_BEFORE_RESTORE_SWAP_HOOK.with(|h| {
                                *h.borrow_mut() = Some(Box::new(move |dst: &Path| {
                                    fs::write(&bak_h, b"REJECTED-SUB-BACKUP-18c").unwrap();
                                    let _ = fs::remove_file(dst);
                                }));
                            });
                            Ok(())
                        },
                    )
                    .expect_err(
                        "R24-P1-10: rejected backup + absent destination MUST fail closed!",
                    );
                    assert!(
                        !dst_sub_gone.exists(),
                        "R24-P1-10: rejected backup MUST NOT be installed onto absent destination!"
                    );
                    assert!(
                        !err_18c.message.contains("restored external file intact"),
                        "R24-P1-10: MUST NOT claim intact restoration when rejected backup was preserved: {}",
                        err_18c.message
                    );
                    let bak_18c_path = cap_bak_18c_h.lock().unwrap().clone().unwrap();
                    assert_eq!(
                        fs::read_to_string(&bak_18c_path).unwrap(),
                        "REJECTED-SUB-BACKUP-18c"
                    );
                    let _ = fs::remove_file(&bak_18c_path);
                    let _ = fs::remove_file(&tmp_sub_gone);

                    // (18d) R24-P1-10: Initial replacement error with unverified/substituted backup
                    //       and absent destination MUST refuse `publish_temp_noreplace(&backup, dst)`!
                    let dst_init_bad = directory.path.join("r24_init_bad_bak.txt");
                    let tmp_init_bad = directory.path.join(".r24_init_bad_bak_tmp");
                    fs::write(&dst_init_bad, b"expected-A-18d").unwrap();
                    fs::write(&tmp_init_bad, b"agent-X-18d").unwrap();
                    let exp_id_18d = sample_id_r23(&dst_init_bad);
                    let exp_fp_18d = crate::git_auto::compute_file_fingerprint(&dst_init_bad);
                    let inst_id_18d = sample_id_r23(&tmp_init_bad);
                    let inst_fp_18d = crate::git_auto::compute_file_fingerprint(&tmp_init_bad);
                    let mut preserve_18d = false;
                    let cap_bak_18d = Arc::new(Mutex::new(None::<PathBuf>));
                    let cap_bak_18d_h = Arc::clone(&cap_bak_18d);
                    let err_18d = execute_windows_replace_cas_with_op(
                        &tmp_init_bad,
                        &dst_init_bad,
                        &directory.path,
                        &exp_id_18d,
                        &exp_fp_18d,
                        &inst_id_18d,
                        &inst_fp_18d,
                        &mut preserve_18d,
                        |replaced, _replacement, backup| {
                            *cap_bak_18d.lock().unwrap() = Some(backup.to_path_buf());
                            let _ = fs::remove_file(replaced);
                            fs::write(backup, b"UNVERIFIED-FOREIGN-BACKUP-18d")?;
                            Err(io::Error::other("simulated error 1177"))
                        },
                    )
                    .expect_err("R24-P1-10: unverified backup on initial error MUST fail closed!");
                    assert!(
                        !dst_init_bad.exists(),
                        "R24-P1-10: unverified backup MUST NOT be installed on initial failure!"
                    );
                    assert!(preserve_18d);
                    assert!(err_18d.message.contains("restoration was refused"));
                    let bak_18d_path = cap_bak_18d_h.lock().unwrap().clone().unwrap();
                    assert_eq!(
                        fs::read_to_string(&bak_18d_path).unwrap(),
                        "UNVERIFIED-FOREIGN-BACKUP-18d"
                    );
                    let _ = fs::remove_file(&bak_18d_path);
                    let _ = fs::remove_file(&tmp_init_bad);
                }
            }
        }
    }
}
