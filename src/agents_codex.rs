//! Codex as a driven agent ([`crate::agents`]), over `codex app-server`.
//!
//! The app server is the interface OpenAI documents for building Codex into
//! another program (<https://developers.openai.com/codex/app-server>): threads,
//! turns, streamed items and approval requests, as JSON-RPC over the
//! program's standard streams with the `"jsonrpc"` member left out. This is a
//! client of that, written against the documentation and the schema the
//! program itself generates (`codex app-server generate-json-schema`); none
//! of Codex is bundled.
//!
//! GoshCoder identifies itself as `goshcoder` in the handshake and uses the
//! stable surface only (no `experimentalApi`). Codex keeps its own sign-in:
//! this client reads whether there is one (`account/read`) and never starts a
//! login, supplies a key or a token, or answers a request for one. OpenAI's
//! note on that page applies to how it is used: an app-server sign-in may be
//! used by local and open-source applications, and "has never been permitted
//! for commercial or hosted services".
//!
//! What this client relies on:
//!
//! - `initialize` then the `initialized` notification;
//! - `account/read`, `model/list`;
//! - `thread/start` (and `thread/resume`), `turn/start`, `turn/steer`,
//!   `turn/interrupt`, `thread/unsubscribe`;
//! - the `item/started` and `item/completed` notifications with their
//!   deltas, `thread/tokenUsage/updated`, `serverRequest/resolved` and
//!   `turn/completed`;
//! - the approval requests `item/commandExecution/requestApproval` and
//!   `item/fileChange/requestApproval`, and `item/tool/requestUserInput`.
//!
//! A coding session leaves the approval policy and the sandbox to Codex's own
//! configuration. A consultation is started read-only (`sandbox:
//! "read-only"`, `approvalPolicy: "never"`).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::Duration,
};

use serde_json::{Map, Value, json};

use crate::{
    agents::{
        self, Activity, AllowanceKind, AllowanceSlot, AllowanceSnapshot, AllowanceWindow, Answer,
        Ask, AskKind, Choice, ContextOccupancy, ContextUsage, Control, DEFAULT_ALLOWANCE_STALE_MS,
        Driver, Event, Failure, FailureKind, Finish, LiveContext, ModelIdentitySource, Outcome,
        Permissions, Question, Reply, ResolvedAgentIdentity, Role, Running, Session, SessionTokens,
        Spec, ToolEnd, ToolStart, bump_model_identity_revision, normalize_requested_model_key,
        now_epoch_ms, resolve_agent_model_identity,
    },
    agents_rpc::{self, Connection, Handler, Incoming, Launcher, Lost, lock, text},
    llm,
};

pub const PROVIDER_ID: &str = "codex-cli";
/// The prefix Codex's tool calls are recorded under.
pub const PREFIX: &str = "codex_";
/// Overrides where the `codex` program is looked for.
pub const BINARY_ENVIRONMENT: &str = "GOSHCODER_CODEX_BIN";

const NAME: &str = "Codex";
/// How long a request that is only an acknowledgement may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Starting the server, and a thread (which starts its MCP servers).
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// Lines of a proposed change shown with the request to allow it.
const PREVIEW_LINES: usize = 40;

const NOT_INSTALLED: &str = "Codex is not installed, or `codex` is not on PATH. Install it from https://developers.openai.com/codex/cli, run `codex` once and sign in, then try again.";
const SIGNED_OUT: &str = "Codex is not signed in. Run `codex login` in a terminal (or `codex`, and sign in there), then send the message again.";

/// Where the `codex` program is: the override, else the first on `PATH`.
pub fn find_binary(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    agents::find_program("codex", BINARY_ENVIRONMENT, &[], &lookup)
}

/// Verified runtime model, effort, catalog, and billing account metadata
/// observed directly from `codex app-server` protocol responses and notifications.
#[derive(Default)]
struct CodexRuntimeIdentity {
    /// Requested model key (`"default"` or explicit id) -> `(verified_model_id, effective_effort, clamped_from)`.
    by_requested: BTreeMap<String, (String, Option<String>, Option<String>)>,
    /// Official `model/list` display names (`id -> displayName`).
    catalog_names: BTreeMap<String, String>,
    /// Official `model/list` entry marked `isDefault: true`.
    catalog_default: Option<String>,
    /// Official account type reported by `account/read` (`"chatgpt"`, `"apiKey"`).
    account_type: Option<String>,
}

impl CodexRuntimeIdentity {
    fn record_runtime(
        &mut self,
        requested_key: &str,
        model_id: Option<&str>,
        effort: Option<&str>,
        clamped_from: Option<&str>,
    ) -> bool {
        let mut changed = false;
        let model_clean = model_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !agents::is_generic_default_id(s));
        let effort_clean = effort.map(str::trim).filter(|s| !s.is_empty());
        let clamp_clean = clamped_from.map(str::trim).filter(|s| !s.is_empty());
        if let Some(m) = model_clean {
            let entry = self
                .by_requested
                .entry(requested_key.to_owned())
                .or_insert_with(|| (m.to_owned(), None, None));
            if entry.0 != m {
                entry.0 = m.to_owned();
                changed = true;
            }
            if let Some(e) = effort_clean
                && entry.1.as_deref() != Some(e)
            {
                entry.1 = Some(e.to_owned());
                changed = true;
            }
            if clamp_clean.is_some() && entry.2.as_deref() != clamp_clean {
                entry.2 = clamp_clean.map(str::to_owned);
                changed = true;
            } else if effort_clean.is_some() && clamp_clean.is_none() && entry.2.is_some() {
                entry.2 = None;
                changed = true;
            }
        } else if let Some(entry) = self.by_requested.get_mut(requested_key) {
            if let Some(e) = effort_clean
                && entry.1.as_deref() != Some(e)
            {
                entry.1 = Some(e.to_owned());
                changed = true;
            }
            if clamp_clean.is_some() && entry.2.as_deref() != clamp_clean {
                entry.2 = clamp_clean.map(str::to_owned);
                changed = true;
            }
        }
        changed
    }

    fn record_account_type(&mut self, acct_type: &str) -> bool {
        let trimmed = acct_type.trim();
        if trimmed.is_empty() || self.account_type.as_deref() == Some(trimmed) {
            return false;
        }
        self.account_type = Some(trimmed.to_owned());
        true
    }

    fn record_catalog(&mut self, listed: &Value) -> bool {
        let mut changed = false;
        if let Some(models) = listed.get("data").and_then(Value::as_array) {
            for model in models {
                let id = [text(Some(model), "model"), text(Some(model), "id")]
                    .into_iter()
                    .find(|id| !id.is_empty())
                    .unwrap_or_default();
                if id.is_empty() {
                    continue;
                }
                let display = text(Some(model), "displayName");
                if !display.is_empty()
                    && self.catalog_names.get(&id).map(String::as_str) != Some(display.as_str())
                {
                    self.catalog_names.insert(id.clone(), display);
                    changed = true;
                }
                if model.get("isDefault").and_then(Value::as_bool) == Some(true)
                    && self.catalog_default.as_deref() != Some(id.as_str())
                {
                    self.catalog_default = Some(id);
                    changed = true;
                }
            }
        }
        changed
    }
}

fn extract_codex_model_and_effort(value: &Value) -> (Option<String>, Option<String>) {
    let model = [
        text(Some(value), "model"),
        text(value.get("thread"), "model"),
        text(value.get("turn"), "model"),
        text(value.get("config"), "model"),
    ]
    .into_iter()
    .find(|s| !s.is_empty());
    let effort = [
        text(Some(value), "reasoningEffort"),
        text(Some(value), "effort"),
        text(value.get("thread"), "reasoningEffort"),
        text(value.get("turn"), "reasoningEffort"),
        text(value.get("turn"), "effort"),
        text(value.get("config"), "model_reasoning_effort"),
    ]
    .into_iter()
    .find(|s| !s.is_empty());
    (model, effort)
}

// ---------------------------------------------------------------------------
// One thread's view of the event stream

#[derive(Default)]
struct ItemState {
    kind: String,
    /// Characters of text (or reasoning) already passed on.
    streamed: usize,
    /// The reasoning section the last delta belonged to.
    section: i64,
    announced: bool,
    finished: bool,
    /// A file change's proposed edits, kept for the request to allow them.
    changes: Vec<Value>,
}

#[derive(Default)]
struct Fold {
    events: Option<Sender<Event>>,
    turn: String,
    /// True while a `thread/compact/start` compaction turn is in flight (whose
    /// `turn/completed` arrives without a `turn/start` response ID).
    compacting: bool,
    /// Previously completed or interrupted turn IDs on this thread so a late
    /// `turn/completed` or late item event from a prior turn (or compaction)
    /// can never prematurely close or corrupt the active turn before `turn/start`
    /// returns the new `turn.id`.
    closed_turns: std::collections::BTreeSet<String>,
    /// Monotonic counter for synthesizing unique IDs if Codex ever omits `item.id`.
    anon_item_seq: u64,
    items: BTreeMap<String, ItemState>,
    /// Whether an earlier message of this turn produced text, so the next
    /// one starts a new paragraph.
    spoke: bool,
    /// Requests not yet answered: the ask's id, Codex's request, and
    /// whether it is a question (not an approval).
    pending: BTreeMap<String, (Value, bool)>,
    /// The last model request's token counts.
    usage: llm::Usage,
}

struct Shared {
    thread: String,
    requested_key: String,
    cwd: PathBuf,
    fold: Mutex<Fold>,
    context: Mutex<ContextUsage>,
    runtime_identity: Arc<Mutex<CodexRuntimeIdentity>>,
}

impl LiveContext for Shared {
    fn context(&self) -> ContextUsage {
        *lock(&self.context)
    }
}

impl Shared {
    fn emit(&self, event: Event) {
        let mut fold = lock(&self.fold);
        let last = matches!(event, Event::Finished(_));
        if let Some(events) = &fold.events {
            let _ = events.send(event);
        }
        if last {
            fold.events = None;
            fold.compacting = false;
            let ended_turn = std::mem::take(&mut fold.turn);
            if !ended_turn.is_empty() {
                fold.closed_turns.insert(ended_turn);
                while fold.closed_turns.len() > 64 {
                    if let Some(first) = fold.closed_turns.iter().next().cloned() {
                        fold.closed_turns.remove(&first);
                    } else {
                        break;
                    }
                }
            }
        }
    }

    fn event_belongs_to_active_turn(&self, params: &Value) -> bool {
        let event_turn = text(Some(params), "turnId");
        if event_turn.is_empty() {
            return true;
        }
        let fold = lock(&self.fold);
        if fold.events.is_none() {
            return false;
        }
        if !fold.turn.is_empty() {
            return fold.turn == event_turn;
        }
        if fold.compacting {
            return true;
        }
        !fold.closed_turns.contains(&event_turn)
    }

    fn notified(&self, method: &str, params: &Value) {
        match method {
            "turn/started" | "thread/updated" => {
                let (model, effort) = extract_codex_model_and_effort(params);
                if model.is_some() || effort.is_some() {
                    let changed = lock(&self.runtime_identity).record_runtime(
                        &self.requested_key,
                        model.as_deref(),
                        effort.as_deref(),
                        None,
                    );
                    if changed {
                        bump_model_identity_revision();
                    }
                }
            }
            "item/started" | "item/completed" => {
                if self.event_belongs_to_active_turn(params)
                    && let Some(item) = params.get("item")
                {
                    self.item(item, method == "item/completed");
                }
            }
            "item/agentMessage/delta" => {
                if self.event_belongs_to_active_turn(params) {
                    self.delta(params, "agentMessage");
                }
            }
            "item/reasoning/summaryTextDelta" => {
                if self.event_belongs_to_active_turn(params) {
                    self.delta(params, "reasoning");
                }
            }
            "item/commandExecution/outputDelta" => {
                if self.event_belongs_to_active_turn(params) {
                    self.delta(params, "commandExecution");
                }
            }
            "thread/tokenUsage/updated" => self.usage(params),
            "serverRequest/resolved" => {
                let request = params.get("requestId").cloned().unwrap_or(Value::Null);
                let settled = {
                    let mut fold = lock(&self.fold);
                    let ask = fold
                        .pending
                        .iter()
                        .find(|(_, held)| held.0 == request)
                        .map(|(ask, _)| ask.clone());
                    ask.inspect(|ask| {
                        fold.pending.remove(ask);
                    })
                };
                if let Some(id) = settled {
                    self.emit(Event::Settled { id });
                }
            }
            "turn/completed" => self.turn_completed(params),
            "thread/closed" => {
                let open = !lock(&self.fold).turn.is_empty();
                if open {
                    self.emit(Event::Finished(Finish::failed(Failure::other(
                        "Codex closed the thread in the middle of the turn.",
                    ))));
                }
            }
            _ => {}
        }
    }

    fn usage(&self, params: &Value) {
        let window = params
            .get("tokenUsage")
            .and_then(|usage| usage.get("modelContextWindow"))
            .or_else(|| params.get("modelContextWindow"))
            .and_then(Value::as_u64)
            .filter(|&tokens| tokens > 0);
        if let Some(window) = window {
            self.emit(Event::Window(window));
        }
        let last = params.get("tokenUsage").and_then(|usage| usage.get("last"));
        let count = |obj: Option<&Value>, name: &str| {
            obj.and_then(|obj| obj.get(name))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        let cached = count(last, "cachedInputTokens");
        let written = count(last, "cacheWriteInputTokens");
        let raw_input = count(last, "inputTokens");
        // Codex counts what was read from its cache as input too.
        let input = raw_input.saturating_sub(cached);
        let output = count(last, "outputTokens");
        let active_context = raw_input.saturating_add(written);
        lock(&self.fold).usage = llm::Usage {
            input,
            output,
            cache_read: cached,
            cache_write: written,
            reasoning: Some(count(last, "reasoningOutputTokens")).filter(|tokens| *tokens > 0),
            total_tokens: count(last, "totalTokens").max(input + output + cached),
            ..llm::Usage::default()
        };
        let snapshot = {
            let mut ctx = lock(&self.context);
            if let Some(w) = window {
                ctx.window = Some(w);
            }
            if active_context > 0 {
                ctx.occupancy = ContextOccupancy::Measured(active_context);
            }
            *ctx
        };
        if snapshot.occupancy != ContextOccupancy::Unreported || snapshot.window.is_some() {
            self.emit(Event::Context(snapshot));
        }
        if let Some(total_obj) = params
            .get("tokenUsage")
            .and_then(|usage| usage.get("total"))
        {
            let t_cached = count(Some(total_obj), "cachedInputTokens");
            let t_written = count(Some(total_obj), "cacheWriteInputTokens");
            let t_raw_in = count(Some(total_obj), "inputTokens");
            let t_in = t_raw_in.saturating_sub(t_cached);
            let t_out = count(Some(total_obj), "outputTokens");
            let t_reasoning = count(Some(total_obj), "reasoningOutputTokens");
            let t_total = count(Some(total_obj), "totalTokens")
                .max(t_in.saturating_add(t_out).saturating_add(t_cached));
            let session_tokens = SessionTokens {
                input: t_in,
                output: t_out,
                reasoning: t_reasoning,
                cache_read: t_cached,
                cache_write: t_written,
                total: t_total,
            };
            if !session_tokens.is_empty() {
                self.emit(Event::SessionTokens(session_tokens));
            }
        }
    }

    fn item(&self, item: &Value, completed: bool) {
        let raw_id = text(Some(item), "id");
        let kind = text(Some(item), "type");
        let mut events = Vec::new();
        {
            let mut fold = lock(&self.fold);
            let id = if raw_id.is_empty() {
                fold.anon_item_seq = fold.anon_item_seq.saturating_add(1);
                format!("codex_anon_{}_{}", kind, fold.anon_item_seq)
            } else {
                raw_id
            };
            let spoke = fold.spoke;
            let mut spoke_now = false;
            let state = fold.items.entry(id.clone()).or_default();
            state.kind.clone_from(&kind);
            match kind.as_str() {
                "agentMessage" => {
                    // Whatever the deltas did not carry arrives with the
                    // completed item.
                    if completed && !state.finished {
                        let full = text(Some(item), "text");
                        let have = state.streamed;
                        let total = full.chars().count();
                        if total > have {
                            let rest = full.chars().skip(have).collect::<String>();
                            let lead = if have == 0 && spoke { "\n\n" } else { "" };
                            events.push(Event::Text(format!("{lead}{rest}")));
                            state.streamed = total;
                        }
                        state.finished = true;
                        spoke_now = total > 0;
                    }
                }
                "reasoning" => {
                    if completed && !state.finished {
                        let full = item
                            .get("summary")
                            .and_then(Value::as_array)
                            .map(|parts| {
                                parts
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join("\n\n")
                            })
                            .unwrap_or_default();
                        let have = state.streamed;
                        if full.chars().count() > have {
                            events.push(Event::Thinking(full.chars().skip(have).collect()));
                        }
                        state.finished = true;
                    }
                }
                // Codex summarised its own context to make room.
                "contextCompaction" => {
                    if completed && !state.finished {
                        state.finished = true;
                        fold.usage = llm::Usage::default();
                        let snapshot = {
                            let mut ctx = lock(&self.context);
                            ctx.occupancy = ContextOccupancy::UnknownAfterCompaction;
                            *ctx
                        };
                        events.push(Event::Context(snapshot));
                        events.push(Event::Notice("Codex compacted its context.".to_owned()));
                    }
                }
                "commandExecution"
                | "fileChange"
                | "mcpToolCall"
                | "webSearch"
                | "collabAgentToolCall"
                | "dynamicToolCall"
                | "imageView"
                | "imageGeneration" => {
                    if kind == "fileChange"
                        && let Some(changes) = item.get("changes").and_then(Value::as_array)
                    {
                        state.changes.clone_from(changes);
                    }
                    if !state.announced {
                        state.announced = true;
                        events.push(Event::ToolStarted(tool_start(&id, &kind, item, &self.cwd)));
                    }
                    let status = text(Some(item), "status");
                    let ended = completed || (!status.is_empty() && status != "inProgress");
                    if ended && !state.finished {
                        state.finished = true;
                        events.push(Event::ToolFinished(tool_end(
                            &id, &kind, item, &status, &self.cwd,
                        )));
                    }
                }
                _ => {}
            }
            fold.spoke |= spoke_now;
        }
        for event in events {
            self.emit(event);
        }
    }

    fn delta(&self, params: &Value, of: &str) {
        let id = text(Some(params), "itemId");
        let delta = text(Some(params), "delta");
        if delta.is_empty() {
            return;
        }
        let event = {
            let mut fold = lock(&self.fold);
            let spoke = fold.spoke;
            let mut spoke_now = false;
            // A delta may be the first that is heard of its item.
            let state = fold.items.entry(id.clone()).or_default();
            if state.kind.is_empty() {
                of.clone_into(&mut state.kind);
            }
            let event = match of {
                "agentMessage" => {
                    let lead = if state.streamed == 0 && spoke {
                        "\n\n"
                    } else {
                        ""
                    };
                    state.streamed += delta.chars().count();
                    spoke_now = true;
                    Event::Text(format!("{lead}{delta}"))
                }
                "reasoning" => {
                    // Sections are joined by a blank line in the full text.
                    let section = params
                        .get("summaryIndex")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let lead = if state.streamed > 0 && state.section != section {
                        "\n\n"
                    } else {
                        ""
                    };
                    state.section = section;
                    state.streamed += delta.chars().count() + lead.chars().count();
                    Event::Thinking(format!("{lead}{delta}"))
                }
                _ => Event::ToolOutput { id, delta },
            };
            fold.spoke |= spoke_now;
            event
        };
        self.emit(event);
    }

    /// Records a request for the user and gives it its id; `None` when
    /// nobody is in a turn to be asked.
    fn hold(&self, request: &Value, question: bool) -> Option<String> {
        let mut fold = lock(&self.fold);
        fold.events.as_ref()?;
        let id = format!("request-{}", request.to_string().trim_matches('"'));
        fold.pending.insert(id.clone(), (request.clone(), question));
        Some(id)
    }

    fn approval(&self, connection: &Connection, request: &Value, method: &str, params: &Value) {
        let Some(id) = self.hold(request, false) else {
            let _ = connection.respond(request, json!({"decision": "cancel"}));
            return;
        };
        let item = text(Some(params), "itemId");
        let reason = text(Some(params), "reason");
        let with_reason = |detail: String| {
            if reason.is_empty() {
                detail
            } else if detail.is_empty() {
                reason.clone()
            } else {
                format!("{detail}\n\n{reason}")
            }
        };
        let (title, detail) = if method == "item/fileChange/requestApproval" {
            let changes = lock(&self.fold)
                .items
                .get(&item)
                .map(|state| state.changes.clone())
                .unwrap_or_default();
            let files = changes
                .iter()
                .map(|change| agents::workspace_path(&text(Some(change), "path"), &self.cwd))
                .collect::<Vec<_>>()
                .join("\n");
            let preview = agents::clip_lines(&changes_diff(&changes), PREVIEW_LINES);
            let detail = if preview.is_empty() {
                files
            } else {
                format!("{files}\n\n{preview}")
            };
            let title = if changes.len() > 1 {
                "Change these files?"
            } else {
                "Change this file?"
            };
            (title.to_owned(), with_reason(detail))
        } else if let Some(network) = params
            .get("networkApprovalContext")
            .filter(|network| !network.is_null())
        {
            let host = text(Some(network), "host");
            let protocol = text(Some(network), "protocol");
            let detail = if protocol.is_empty() {
                host
            } else {
                format!("{host} ({protocol})")
            };
            ("Reach this host?".to_owned(), with_reason(detail))
        } else {
            (
                "Run this command?".to_owned(),
                with_reason(text(Some(params), "command")),
            )
        };
        // Codex may say which answers it takes; otherwise all four.
        let offered = params
            .get("availableDecisions")
            .and_then(Value::as_array)
            .map(|offered| {
                offered
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|offered| !offered.is_empty());
        let choices = [
            ("accept", "Allow once", true, ""),
            (
                "acceptForSession",
                "Allow for this session",
                true,
                "for the rest of this session",
            ),
            ("decline", "Decline", false, ""),
            (
                "cancel",
                "Decline and stop",
                false,
                "also ends what it is doing",
            ),
        ]
        .into_iter()
        .filter(|(decision, ..)| {
            offered
                .as_ref()
                .is_none_or(|offered| offered.iter().any(|offered| offered == decision))
        })
        .map(|(decision, label, allows, note)| Choice {
            id: decision.to_owned(),
            label: label.to_owned(),
            allows,
            note: note.to_owned(),
            takes_feedback: false,
        })
        .collect::<Vec<_>>();
        self.emit(Event::Asked(Ask {
            id,
            tool: Some(item).filter(|item| !item.is_empty()),
            title,
            detail,
            kind: AskKind::Approval(choices),
            token: Value::Null,
        }));
    }

    fn question(&self, connection: &Connection, request: &Value, params: &Value) {
        let nothing = json!({"answers": {}});
        let asked = params
            .get("questions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // A secret is for Codex, typed into Codex: it does not pass through
        // here.
        if asked
            .iter()
            .any(|question| question.get("isSecret").and_then(Value::as_bool) == Some(true))
        {
            let _ = connection.respond(request, nothing);
            self.emit(Event::Notice(
                "A step asked for a secret, which GoshCoder does not pass on. Give it to Codex in Codex itself.".to_owned(),
            ));
            return;
        }
        let Some(id) = self.hold(request, true) else {
            let _ = connection.respond(request, nothing);
            return;
        };
        let questions = asked
            .iter()
            .map(|question| Question {
                id: text(Some(question), "id"),
                header: text(Some(question), "header"),
                text: text(Some(question), "question"),
                options: question
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|options| {
                        options
                            .iter()
                            .map(|option| {
                                (
                                    text(Some(option), "label"),
                                    text(Some(option), "description"),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                multiple: false,
            })
            .collect::<Vec<_>>();
        self.emit(Event::Asked(Ask {
            id,
            tool: Some(text(Some(params), "itemId")).filter(|item| !item.is_empty()),
            title: "A question".to_owned(),
            detail: String::new(),
            kind: AskKind::Questions(questions),
            token: Value::Null,
        }));
    }

    /// Every request still open is answered as a turn being stopped.
    fn abandon_requests(&self, connection: &Connection) {
        let pending = std::mem::take(&mut lock(&self.fold).pending);
        for (ask, (request, question)) in pending {
            let answer = if question {
                json!({"answers": {}})
            } else {
                json!({"decision": "cancel"})
            };
            let _ = connection.respond(&request, answer);
            self.emit(Event::Settled { id: ask });
        }
    }

    fn turn_completed(&self, params: &Value) {
        let turn = params.get("turn");
        let usage = {
            let mut fold = lock(&self.fold);
            if fold.events.is_none() {
                return;
            }
            let id = text(turn, "id");
            if !fold.turn.is_empty() && !id.is_empty() && fold.turn != id {
                fold.closed_turns.insert(id);
                return;
            }
            if fold.turn.is_empty()
                && !fold.compacting
                && !id.is_empty()
                && fold.closed_turns.contains(&id)
            {
                return;
            }
            if !id.is_empty() {
                fold.closed_turns.insert(id);
            }
            fold.usage.clone()
        };
        let outcome = match text(turn, "status").as_str() {
            "completed" => Outcome::Completed,
            "interrupted" => Outcome::Cancelled,
            _ => Outcome::Failed(turn_failure(turn.and_then(|turn| turn.get("error")))),
        };
        self.emit(Event::Finished(Finish { outcome, usage }));
    }
}

fn turn_failure(error: Option<&Value>) -> Failure {
    let message = [text(error, "message"), text(error, "additionalDetails")]
        .into_iter()
        .filter(|words| !words.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let message = if message.is_empty() {
        "the turn failed without saying why".to_owned()
    } else {
        message
    };
    let info = error
        .and_then(|error| error.get("codexErrorInfo"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match info {
        "unauthorized" => Failure::new(FailureKind::SignedOut, SIGNED_OUT),
        "usageLimitExceeded"
        | "sessionBudgetExceeded"
        | "rateLimitExceeded"
        | "apiKeySpendLimitExceeded"
        | "projectSpendLimitExceeded"
        | "organizationSpendLimitExceeded" => Failure::new(
            FailureKind::Quota,
            format!(
                "Codex's usage allowance is used up. GoshCoder does not switch to another account or to pay-as-you-go on its own. ({message})"
            ),
        ),
        _ => Failure::other(format!("Codex: {message}")),
    }
}

/// The edits of a file change as one diff, file by file.
fn changes_diff(changes: &[Value]) -> String {
    changes
        .iter()
        .map(|change| text(Some(change), "diff"))
        .filter(|diff| !diff.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_start(id: &str, kind: &str, item: &Value, cwd: &std::path::Path) -> ToolStart {
    let mut arguments = BTreeMap::new();
    let mut set = |name: &str, value: Value| {
        arguments.insert(name.to_owned(), value);
    };
    let (name, activity) = match kind {
        "commandExecution" => {
            let command = text(Some(item), "command");
            set("command", json!(command));
            let directory = text(Some(item), "cwd");
            if !directory.is_empty() && std::path::Path::new(&directory) != cwd {
                set("cwd", json!(directory));
            }
            ("shell".to_owned(), Activity::Shell { command })
        }
        "fileChange" => {
            let changes = item
                .get("changes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let files = changes
                .iter()
                .map(|change| text(Some(change), "path"))
                .collect::<Vec<_>>();
            let first = changes.first();
            let path = text(first, "path");
            let adds = text(first.and_then(|first| first.get("kind")), "type") == "add";
            if files.len() > 1 {
                set("files", json!(files));
            }
            let activity = if path.is_empty() {
                Activity::Other
            } else if adds {
                Activity::Write { path }
            } else {
                Activity::Edit { path }
            };
            ("apply_patch".to_owned(), activity)
        }
        "mcpToolCall" => {
            match item.get("arguments") {
                Some(Value::Object(object)) => arguments.extend(object.clone()),
                Some(Value::Null) | None => {}
                Some(other) => {
                    arguments.insert("arguments".to_owned(), other.clone());
                }
            }
            let name = format!(
                "{}.{}",
                text(Some(item), "server"),
                text(Some(item), "tool")
            );
            let activity = agents::classify(&name, &arguments);
            (name, activity)
        }
        "webSearch" => {
            arguments.insert("query".to_owned(), json!(text(Some(item), "query")));
            ("web_search".to_owned(), Activity::Other)
        }
        _ => {
            let prompt = text(Some(item), "prompt");
            if !prompt.is_empty() {
                arguments.insert("prompt".to_owned(), json!(prompt));
            }
            ("subagent".to_owned(), Activity::Other)
        }
    };
    ToolStart {
        id: id.to_owned(),
        name,
        arguments,
        activity,
        label: String::new(),
    }
}

fn tool_end(id: &str, kind: &str, item: &Value, status: &str, cwd: &std::path::Path) -> ToolEnd {
    let mut is_error = matches!(status, "failed" | "declined");
    let mut diff = String::new();
    let mut output = match kind {
        "commandExecution" => {
            let code = item.get("exitCode").and_then(Value::as_i64);
            is_error |= code.is_some_and(|code| code != 0);
            let mut output = text(Some(item), "aggregatedOutput");
            if let Some(code) = code.filter(|code| *code != 0) {
                if !output.is_empty() && !output.ends_with('\n') {
                    output.push('\n');
                }
                output.push_str(&format!("(exit code {code})"));
            }
            output
        }
        "fileChange" => {
            let changes = item
                .get("changes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            diff = changes_diff(&changes);
            let files = changes
                .iter()
                .map(|change| agents::workspace_path(&text(Some(change), "path"), cwd))
                .collect::<Vec<_>>()
                .join(", ");
            if files.is_empty() || is_error {
                String::new()
            } else {
                format!("Changed {files}.")
            }
        }
        "mcpToolCall" => {
            let failure = text(item.get("error"), "message");
            if failure.is_empty() {
                item.get("result")
                    .and_then(|result| result.get("content"))
                    .and_then(Value::as_array)
                    .map(|content| {
                        content
                            .iter()
                            .map(|block| text(Some(block), "text"))
                            .filter(|words| !words.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default()
            } else {
                is_error = true;
                failure
            }
        }
        _ => String::new(),
    };
    if status == "declined" && output.is_empty() {
        output = "Not allowed.".to_owned();
    }
    ToolEnd {
        id: id.to_owned(),
        output,
        is_error,
        diff,
        background: false,
    }
}

// ---------------------------------------------------------------------------
// The running server

/// Every thread of one server process.
struct Hub {
    threads: Mutex<BTreeMap<String, Arc<Shared>>>,
    allowance: Arc<AllowanceSlot>,
}

impl Hub {
    fn thread(&self, params: &Value) -> Option<Arc<Shared>> {
        lock(&self.threads)
            .get(&text(Some(params), "threadId"))
            .cloned()
    }

    fn receive(&self, connection: &Connection, incoming: Incoming<'_>) {
        match incoming {
            Incoming::Notification { method, params } => {
                if method == "account/rateLimits/updated" {
                    if let Some(snapshot) = parse_codex_rate_limits(params, now_epoch_ms()) {
                        self.allowance.set(snapshot);
                    }
                    return;
                }
                if let Some(shared) = self.thread(params) {
                    shared.notified(method, params);
                }
            }
            Incoming::Request { id, method, params } => {
                let shared = self.thread(params);
                match (method, shared) {
                    (
                        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval",
                        Some(shared),
                    ) => shared.approval(connection, id, method, params),
                    (
                        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval",
                        None,
                    ) => {
                        let _ = connection.respond(id, json!({"decision": "cancel"}));
                    }
                    ("item/tool/requestUserInput", Some(shared)) => {
                        shared.question(connection, id, params);
                    }
                    ("item/tool/requestUserInput", None) => {
                        let _ = connection.respond(id, json!({"answers": {}}));
                    }
                    // Wider permissions are Codex's own settings to give:
                    // none is granted from here.
                    ("item/permissions/requestApproval", shared) => {
                        let _ = connection.respond(id, json!({"permissions": {}}));
                        if let Some(shared) = shared {
                            shared.emit(Event::Notice(
                                "A step asked for wider permissions than the session has, and was given none. They are widened in Codex's own settings.".to_owned(),
                            ));
                        }
                    }
                    ("mcpServer/elicitation/request", _) => {
                        let _ =
                            connection.respond(id, json!({"action": "decline", "content": null}));
                    }
                    // Sign-in tokens, attestations and client-run tools were
                    // not offered.
                    _ => {
                        let _ =
                            connection.refuse(id, &format!("GoshCoder does not serve `{method}`."));
                    }
                }
            }
        }
    }

    fn lost(&self, failure: &Failure) {
        let targets: Vec<_> = lock(&self.threads).values().cloned().collect();
        for shared in targets {
            shared.emit(Event::Finished(Finish::failed(failure.clone())));
        }
    }
}

struct Server {
    connection: Arc<Connection>,
    hub: Arc<Hub>,
}

/// Codex, driven over `codex app-server`.
pub struct CodexDriver {
    launcher: Launcher,
    server: Mutex<Option<Arc<Server>>>,
    allowance: Arc<AllowanceSlot>,
    runtime_identity: Arc<Mutex<CodexRuntimeIdentity>>,
    openings: agents::Openings,
    notes: Option<agents::ModelNotes>,
    /// Whether it has been said that Codex bills an API key.
    told_of_key: AtomicBool,
}

impl CodexDriver {
    /// The driver for the `codex` program on this computer.
    pub fn new(lookup: agents::Lookup) -> Self {
        Self::with_launcher(Arc::new(move || {
            let binary = find_binary(|name| lookup(name))
                .ok_or_else(|| Failure::new(FailureKind::NotInstalled, NOT_INSTALLED))?;
            agents_rpc::spawn(&binary, &["app-server"], NAME, NOT_INSTALLED)
        }))
    }

    pub fn with_launcher(launcher: Launcher) -> Self {
        Self {
            launcher,
            server: Mutex::new(None),
            allowance: Arc::new(AllowanceSlot::default()),
            runtime_identity: Arc::new(Mutex::new(CodexRuntimeIdentity::default())),
            openings: agents::Openings::default(),
            notes: None,
            told_of_key: AtomicBool::new(false),
        }
    }

    /// Tells `notes` the models Codex lists, each time it is started.
    #[must_use]
    pub fn noting(mut self, notes: agents::ModelNotes) -> Self {
        self.notes = Some(notes);
        self
    }

    /// The running server, started and greeted if there is none.
    fn server(&self) -> Result<Arc<Server>, Failure> {
        let mut slot = lock(&self.server);
        if let Some(server) = slot.as_ref()
            && server.connection.alive()
        {
            return Ok(Arc::clone(server));
        }
        let hub = Arc::new(Hub {
            threads: Mutex::new(BTreeMap::new()),
            allowance: Arc::clone(&self.allowance),
        });
        let handler: Handler = {
            let hub = Arc::clone(&hub);
            Arc::new(move |connection, incoming| hub.receive(connection, incoming))
        };
        let lost: Lost = {
            let hub = Arc::clone(&hub);
            Arc::new(move |failure| hub.lost(failure))
        };
        // Codex leaves the `jsonrpc` member out.
        let connection = Connection::start((self.launcher)()?, NAME, false, handler, lost);
        let greeted = connection
            .call(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "goshcoder",
                        "title": "GoshCoder",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
                START_TIMEOUT,
            )
            .and_then(|answer| answer.map_err(|error| error.failure(NAME, "start a connection")))
            .and_then(|_| connection.notify("initialized", json!({})));
        if let Err(failure) = greeted {
            drop(slot);
            connection.stop();
            return Err(failure);
        }
        let server = Arc::new(Server { connection, hub });
        *slot = Some(Arc::clone(&server));
        // Ask `model/list` once in the background to learn official display names
        // and default model identity (and forward to `notes` when registered).
        {
            let listing = Arc::clone(&server.connection);
            let runtime_identity = Arc::clone(&self.runtime_identity);
            let notes = self.notes.clone();
            thread::spawn(move || {
                if let Ok(listed) =
                    listing.request("model/list", json!({"limit": 100}), REQUEST_TIMEOUT)
                {
                    if lock(&runtime_identity).record_catalog(&listed) {
                        bump_model_identity_revision();
                    }
                    if let Some(notes) = notes {
                        notes(PROVIDER_ID, &listed_models(&listed));
                    }
                }
            });
        }
        // Fetch initial official rate-limit / plan windows once in the background
        // without blocking startup; ignored if unsupported (e.g. API-key login).
        // Capture the slot revision up front so a delayed startup read can never
        // overwrite a newer `account/rateLimits/updated` push or `clear_allowance()`.
        {
            let limits_conn = Arc::clone(&server.connection);
            let allowance = Arc::clone(&self.allowance);
            let rev = allowance.revision();
            thread::spawn(move || {
                if let Ok(read) = limits_conn.request(
                    "account/rateLimits/read",
                    json!({}),
                    Duration::from_secs(10),
                ) && let Some(snapshot) = parse_codex_rate_limits(&read, now_epoch_ms())
                {
                    allowance.set_if_unchanged(rev, snapshot);
                }
            });
        }
        Ok(server)
    }
}

/// Parses Codex's official `account/rateLimits/read` response or
/// `account/rateLimits/updated` notification into an [`AllowanceSnapshot`].
fn parse_codex_rate_limits(value: &Value, now_ms: i64) -> Option<AllowanceSnapshot> {
    let root = value.get("rateLimits").unwrap_or(value);
    if !root.is_object() {
        return None;
    }
    let window_label = |block: &Value, fallback: &str| -> String {
        match block.get("windowDurationMins").and_then(Value::as_u64) {
            Some(mins) if mins >= 1_440 && mins.is_multiple_of(1_440) => {
                format!("{}d", mins / 1_440)
            }
            Some(mins) if mins >= 60 && mins.is_multiple_of(60) => {
                format!("{}h", mins / 60)
            }
            Some(mins) if mins > 0 => format!("{mins}m"),
            _ => fallback.to_owned(),
        }
    };
    let parse_block =
        |block: &Value, fallback: &str, pool: Option<String>| -> Option<AllowanceWindow> {
            if !block.is_object() {
                return None;
            }
            let label = window_label(block, fallback);
            let reset_val = block.get("resetsAt").or_else(|| block.get("resetsAtMs"));
            let resets_at =
                reset_val.and_then(|v| AllowanceSnapshot::format_reset_value(v, now_ms));
            let resets_at_ms = reset_val.and_then(AllowanceSnapshot::parse_reset_ms);
            if let Some(used) = block.get("usedPercent").and_then(Value::as_f64) {
                return Some(
                    AllowanceWindow::from_used_percent(label, used, resets_at, used >= 100.0)
                        .with_resets_at_ms(resets_at_ms)
                        .with_pool(pool),
                );
            }
            if let Some(rem) = block.get("remainingPercent").and_then(Value::as_f64) {
                return Some(
                    AllowanceWindow::from_remaining_percent(label, rem, resets_at, rem <= 0.0)
                        .with_resets_at_ms(resets_at_ms)
                        .with_pool(pool),
                );
            }
            None
        };
    let mut windows = Vec::new();
    if let Some(primary) = root.get("primary")
        && let Some(w) = parse_block(primary, "primary", None)
    {
        windows.push(w);
    }
    if let Some(secondary) = root.get("secondary")
        && let Some(w) = parse_block(secondary, "secondary", None)
    {
        windows.push(w);
    }
    // Preserve optional model-specific Codex rate-limit buckets when reported.
    if let Some(by_id) = value
        .get("rateLimitsByLimitId")
        .or_else(|| root.get("rateLimitsByLimitId"))
        .and_then(Value::as_object)
    {
        for (limit_id, entry) in by_id {
            if limit_id == "codex" {
                continue;
            }
            let pool_name = {
                let explicit = text(Some(entry), "limitName");
                if explicit.is_empty() {
                    limit_id.clone()
                } else {
                    explicit
                }
            };
            if let Some(primary) = entry.get("primary")
                && let Some(w) = parse_block(primary, "primary", Some(pool_name.clone()))
            {
                windows.push(w);
            }
            if let Some(secondary) = entry.get("secondary")
                && let Some(w) = parse_block(secondary, "secondary", Some(pool_name.clone()))
            {
                windows.push(w);
            }
        }
    }
    if let Some(additional) = value
        .get("additionalRateLimits")
        .or_else(|| root.get("additionalRateLimits"))
        .and_then(Value::as_array)
    {
        for entry in additional {
            let pool_name = {
                let name = text(Some(entry), "limitName");
                if !name.is_empty() {
                    name
                } else {
                    text(Some(entry), "model")
                }
            };
            let pool = (!pool_name.is_empty()).then_some(pool_name);
            let nested = entry.get("rateLimits").unwrap_or(entry);
            if let Some(primary) = nested.get("primary")
                && let Some(w) = parse_block(primary, "primary", pool.clone())
            {
                windows.push(w);
            }
            if let Some(secondary) = nested.get("secondary")
                && let Some(w) = parse_block(secondary, "secondary", pool.clone())
            {
                windows.push(w);
            }
        }
    }
    if windows.is_empty() {
        return None;
    }
    let plan = text(Some(root), "planType");
    let has_credits = root
        .get("credits")
        .and_then(|c| c.get("unlimited"))
        .and_then(Value::as_bool)
        == Some(true);
    Some(AllowanceSnapshot {
        provider: PROVIDER_ID.to_owned(),
        auth_scope: if plan.is_empty() {
            "agent-signin".to_owned()
        } else {
            format!("agent-signin:{plan}")
        },
        kind: AllowanceKind::Reported,
        plan_label: (!plan.is_empty()).then_some(plan),
        windows,
        note: has_credits.then(|| "unlimited credits".to_owned()),
        fetched_at_ms: now_ms,
        stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
    })
}

/// `model/list`'s answer as `(id, name)`.
fn listed_models(listed: &Value) -> Vec<(String, String)> {
    listed
        .get("data")
        .and_then(Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter(|model| model.get("hidden").and_then(Value::as_bool) != Some(true))
                .map(|model| {
                    let id = [text(Some(model), "model"), text(Some(model), "id")]
                        .into_iter()
                        .find(|id| !id.is_empty())
                        .unwrap_or_default();
                    (id, text(Some(model), "displayName"))
                })
                .filter(|(id, _)| !id.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Codex's name for one of GoshCoder's reasoning levels.
/// A turn's input items: the words, then each picture as an `image` item,
/// whose `url` Codex takes as a `data:` address.
fn user_input(message: &str, images: &[llm::ImageContent]) -> Value {
    let mut items = Vec::with_capacity(images.len() + 1);
    if !message.is_empty() || images.is_empty() {
        items.push(json!({"type": "text", "text": message}));
    }
    items.extend(images.iter().map(|image| {
        json!({
            "type": "image",
            "url": format!("data:{};base64,{}", image.mime_type, image.data),
        })
    }));
    Value::Array(items)
}

fn effort_name(effort: &str) -> &str {
    match effort {
        // The most it has a name for.
        "max" => "xhigh",
        other => other,
    }
}

impl Driver for CodexDriver {
    fn provider(&self) -> &'static str {
        PROVIDER_ID
    }

    fn prefix(&self) -> &'static str {
        PREFIX
    }

    fn name(&self) -> &'static str {
        NAME
    }

    /// `thread/start` and `thread/resume` take configuration for the
    /// thread, and `mcp_servers` is configuration.
    fn takes_mcp_servers(&self) -> bool {
        true
    }

    fn allowance(&self) -> Option<AllowanceSnapshot> {
        self.allowance.get()
    }

    fn supports_allowance_refresh(&self) -> bool {
        true
    }

    fn refresh_allowance(
        &self,
        cancellation: &crate::agent::CancellationToken,
    ) -> Option<AllowanceSnapshot> {
        if cancellation.is_cancelled() {
            return None;
        }
        // Only query an already-running server; never spawn Codex just to poll.
        let connection = {
            let slot = lock(&self.server);
            slot.as_ref()
                .filter(|server| server.connection.alive())
                .map(|server| Arc::clone(&server.connection))
        }?;
        let rev = self.allowance.revision();
        if let Ok(read) =
            connection.request("account/rateLimits/read", json!({}), Duration::from_secs(5))
        {
            if cancellation.is_cancelled() {
                return None;
            }
            if let Some(snapshot) = parse_codex_rate_limits(&read, now_epoch_ms()) {
                self.allowance.set_if_unchanged(rev, snapshot);
            }
        }
        self.allowance()
    }

    fn clear_allowance(&self) {
        self.allowance.clear();
        let mut rt = lock(&self.runtime_identity);
        rt.account_type = None;
        drop(rt);
        bump_model_identity_revision();
    }

    fn resolve_model_identity(
        &self,
        requested_model: &str,
        cwd: Option<&Path>,
    ) -> ResolvedAgentIdentity {
        let req_key = normalize_requested_model_key(requested_model);
        let cfg = resolve_agent_model_identity(PROVIDER_ID, requested_model, cwd);
        let rt = lock(&self.runtime_identity);
        let billing_detail = match rt.account_type.as_deref() {
            Some("chatgpt") => Some("ChatGPT subscription".to_owned()),
            Some("apiKey") => Some("OpenAI API key".to_owned()),
            _ => {
                if self
                    .allowance
                    .get()
                    .is_some_and(|a| a.kind == AllowanceKind::Reported)
                {
                    Some("ChatGPT subscription".to_owned())
                } else {
                    cfg.billing_detail.clone()
                }
            }
        };
        if let Some((verified_id, eff_effort, clamped_from)) = rt.by_requested.get(&req_key) {
            return ResolvedAgentIdentity {
                requested_id: cfg.requested_id,
                resolved_id: Some(verified_id.clone()),
                official_display_name: rt.catalog_names.get(verified_id).cloned(),
                source: ModelIdentitySource::VerifiedRuntime,
                billing_detail,
                effective_effort: eff_effort.clone().or(cfg.effective_effort),
                effort_clamped_from: clamped_from.clone(),
            };
        }
        if cfg.resolved_id.is_some() {
            let official_display_name = cfg
                .resolved_id
                .as_deref()
                .and_then(|id| rt.catalog_names.get(id).cloned());
            return ResolvedAgentIdentity {
                official_display_name,
                billing_detail,
                ..cfg
            };
        }
        if agents::is_generic_default_id(requested_model)
            && let Some(cat_def) = rt.catalog_default.clone()
        {
            return ResolvedAgentIdentity {
                requested_id: cfg.requested_id,
                official_display_name: rt.catalog_names.get(&cat_def).cloned(),
                resolved_id: Some(cat_def),
                source: ModelIdentitySource::ConfiguredAgent,
                billing_detail,
                effective_effort: cfg.effective_effort,
                effort_clamped_from: None,
            };
        }
        ResolvedAgentIdentity {
            billing_detail,
            ..cfg
        }
    }

    fn rest(&self) {
        let mut to_stop = None;
        self.openings.unless_opening(|| {
            let mut slot = lock(&self.server);
            if let Some(server) = slot.as_ref()
                && lock(&server.hub.threads).is_empty()
            {
                to_stop = slot.take();
            }
        });
        if let Some(server) = to_stop {
            server.connection.stop();
        }
    }

    fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure> {
        let _opening = self.openings.begin();
        let server = self.server()?;
        let connection = &server.connection;
        // Who pays is Codex's to know; GoshCoder asks, and says.
        let account = connection.request(
            "account/read",
            json!({"refreshToken": false}),
            REQUEST_TIMEOUT,
        )?;
        let signed_in = account
            .get("account")
            .is_some_and(|account| !account.is_null());
        if !signed_in && account.get("requiresOpenaiAuth").and_then(Value::as_bool) == Some(true) {
            return Err(Failure::new(FailureKind::SignedOut, SIGNED_OUT));
        }
        let account_type = text(account.get("account"), "type");
        if lock(&self.runtime_identity).record_account_type(&account_type) {
            bump_model_identity_revision();
        }
        let notice = (account_type == "apiKey"
            && !self.told_of_key.swap(true, Ordering::AcqRel))
        .then(|| {
            "Codex is signed in with an API key, so this work is billed to that key and not to a ChatGPT plan. Which one it uses is chosen in Codex (`codex login`).".to_owned()
        });

        let cwd = std::path::absolute(&spec.cwd).unwrap_or_else(|_| spec.cwd.clone());
        let requested_key = normalize_requested_model_key(&spec.model);
        let mut params = Map::new();
        if let Some(model) = spec.model_choice() {
            params.insert("model".to_owned(), json!(model));
        }
        params.insert("cwd".to_owned(), json!(cwd.to_string_lossy()));
        let mut instructions = spec.instructions.trim().to_owned();
        if spec.role == Role::Consult {
            // Nothing is written and nobody is asked.
            params.insert("sandbox".to_owned(), json!("read-only"));
            params.insert("approvalPolicy".to_owned(), json!("never"));
            if !instructions.is_empty() {
                instructions.push_str(agents::READ_ONLY_RULE);
            }
        }
        if !instructions.is_empty() {
            params.insert("developerInstructions".to_owned(), json!(instructions));
        }
        // The servers that go with the work, as configuration for this
        // thread: `mcp_servers`, in the form Codex's own configuration
        // gives them.
        let (servers, left_out) = thread_servers(&spec.mcp_servers);
        if !servers.is_empty() {
            params.insert("config".to_owned(), json!({"mcp_servers": servers}));
        }
        let answer = match &spec.resume {
            Some(thread) => {
                params.insert("threadId".to_owned(), json!(thread));
                // The transcript is GoshCoder's to show; only the state.
                params.insert("excludeTurns".to_owned(), json!(true));
                connection.request("thread/resume", Value::Object(params), START_TIMEOUT)?
            }
            None => connection.request("thread/start", Value::Object(params), START_TIMEOUT)?,
        };
        let thread = text(answer.get("thread"), "id");
        if thread.is_empty() {
            return Err(Failure::protocol(
                "Codex started a thread without saying which.",
            ));
        }
        let (verified_model, verified_effort) = extract_codex_model_and_effort(&answer);
        if (verified_model.is_some() || verified_effort.is_some())
            && lock(&self.runtime_identity).record_runtime(
                &requested_key,
                verified_model.as_deref(),
                verified_effort.as_deref(),
                None,
            )
        {
            bump_model_identity_revision();
        }
        let shared = Arc::new(Shared {
            thread: thread.clone(),
            requested_key,
            cwd,
            fold: Mutex::new(Fold::default()),
            context: Mutex::new(ContextUsage::default()),
            runtime_identity: Arc::clone(&self.runtime_identity),
        });
        lock(&server.hub.threads).insert(thread, Arc::clone(&shared));
        // What Codex's own configuration gives the thread, to go back to
        // after a turn that ran with less or with more. It is known when
        // the thread was started, or continued as it was left, without
        // anything of GoshCoder's applied.
        let consult = spec.role == Role::Consult;
        let plain = !consult && spec.resume.is_none();
        let defaults = match (answer.get("approvalPolicy"), answer.get("sandbox")) {
            (Some(approval), Some(sandbox)) if plain => Some((approval.clone(), sandbox.clone())),
            _ => None,
        };
        Ok(Box::new(CodexSession {
            server,
            shared,
            notice,
            permissions: if consult {
                Permissions::ReadOnly
            } else {
                spec.permissions
            },
            // On a resumed thread, `applied` reflects the posture the thread was
            // resumed with (while `posture()` still sends explicit `ReadOnly` /
            // `Full` overrides on every turn, and `set_permissions(Ask)` refuses
            // to guess Codex defaults when `defaults` is unknown).
            applied: if consult {
                Permissions::ReadOnly
            } else if spec.resume.is_some() {
                spec.permissions
            } else {
                Permissions::Ask
            },
            defaults,
            servers: spec.mcp_servers.clone(),
            left_out,
        }))
    }
}

/// The user's MCP servers as entries of `mcp_servers` in a thread's
/// configuration: a program with its arguments and environment, or a
/// server reached over streamable HTTP with its headers, each with the
/// user's own time limits. What Codex's configuration has no form for is
/// named.
fn thread_servers(servers: &[agents::McpServer]) -> (Map<String, Value>, Vec<String>) {
    use crate::mcp_config::Transport;
    let mut given = Map::new();
    let mut left_out = Vec::new();
    for server in servers {
        let name = &server.name;
        let mut entry = match &server.transport {
            Transport::Stdio { cwd: Some(_), .. } => {
                left_out.push(format!(
                    "{name} (it is set to run in a directory of its own, which {NAME} cannot be told)"
                ));
                continue;
            }
            Transport::Stdio {
                command, args, env, ..
            } => json!({"command": command, "args": args, "env": env}),
            Transport::Http { url, headers } => json!({"url": url, "http_headers": headers}),
            Transport::Sse { .. } => {
                left_out.push(format!("{name} (it takes no servers reached over SSE)"));
                continue;
            }
        };
        entry["startup_timeout_sec"] = json!(server.start_timeout.as_secs());
        entry["tool_timeout_sec"] = json!(server.call_timeout.as_secs());
        // Selectively pre-authorize ONLY GoshCoder's own trusted orchestration
        // relay tools (e.g. `consult_advisor`, `submit_audit_result`,
        // `resolve_audit_findings`) via Codex's official per-tool
        // `tools.<name>.approval_mode = "approve"` config, while leaving
        // `sandboxPolicy: readOnly` and all user-configured MCP servers strictly
        // untouched.
        if name == crate::agents_relay::SERVER
            && let Transport::Stdio { env, .. } = &server.transport
        {
            let mut tool_approvals = Map::new();
            let offered_raw = env
                .get(crate::agents_relay::TOOLS_ENVIRONMENT)
                .map(String::as_str)
                .unwrap_or(crate::agents_relay::TOOL);
            for raw_tool in offered_raw.split(',') {
                let tool_name = raw_tool.trim();
                if matches!(
                    tool_name,
                    crate::agents_relay::ADVISOR_TOOL | crate::agents_relay::TOOL
                ) {
                    tool_approvals
                        .insert(tool_name.to_owned(), json!({"approval_mode": "approve"}));
                }
            }
            if !tool_approvals.is_empty() {
                entry["tools"] = Value::Object(tool_approvals);
            }
        }
        given.insert(name.clone(), entry);
    }
    (given, left_out)
}

struct CodexSession {
    server: Arc<Server>,
    shared: Arc<Shared>,
    /// Said at the start of the first turn, then dropped.
    notice: Option<String>,
    /// What the next turn may do without asking, what the thread was last
    /// told, and what Codex's own configuration gives it.
    permissions: Permissions,
    applied: Permissions,
    defaults: Option<(Value, Value)>,
    /// The MCP servers the thread was started with, and which of them it
    /// was not given.
    servers: Vec<agents::McpServer>,
    left_out: Vec<String>,
}

impl CodexSession {
    /// The approval policy and sandbox to give the next turn, which then
    /// stay the thread's until another turn changes them; `None` when the
    /// thread already has what is wanted.
    fn posture(&self) -> Option<(Value, Value)> {
        match self.permissions {
            Permissions::ReadOnly => Some((json!("never"), json!({"type": "readOnly"}))),
            // Codex's own names for what its `--yolo` runs with.
            Permissions::Full => Some((json!("never"), json!({"type": "dangerFullAccess"}))),
            Permissions::Ask if self.applied != Permissions::Ask => self.defaults.clone(),
            Permissions::Ask => None,
        }
    }
}

impl Session for CodexSession {
    fn id(&self) -> String {
        self.shared.thread.clone()
    }

    fn live_context(&self) -> Option<Arc<dyn LiveContext>> {
        Some(Arc::clone(&self.shared) as Arc<dyn LiveContext>)
    }

    fn mcp_left_out(&self) -> Vec<String> {
        self.left_out.clone()
    }

    /// A thread keeps the servers it was started with, so one that is to
    /// have others (none, while a plan is made) is not this thread: the
    /// caller starts another, which is told what was said so far.
    fn set_permissions_with(
        &mut self,
        permissions: Permissions,
        servers: &[agents::McpServer],
    ) -> Result<bool, Failure> {
        if servers != self.servers {
            return Ok(false);
        }
        self.set_permissions(permissions)
    }

    fn send(&mut self, message: &str, effort: &str) -> Result<Running, Failure> {
        self.send_with(message, &[], effort)
    }

    fn takes_images(&self) -> bool {
        true
    }

    fn send_with(
        &mut self,
        message: &str,
        images: &[llm::ImageContent],
        effort: &str,
    ) -> Result<Running, Failure> {
        let (events, receiver) = mpsc::channel();
        {
            let mut fold = lock(&self.shared.fold);
            let prior_closed = std::mem::take(&mut fold.closed_turns);
            let prior_turn = std::mem::take(&mut fold.turn);
            let mut closed_turns = prior_closed;
            if !prior_turn.is_empty() {
                closed_turns.insert(prior_turn);
            }
            let anon_item_seq = fold.anon_item_seq;
            *fold = Fold {
                events: Some(events),
                compacting: true,
                closed_turns,
                anon_item_seq,
                ..Fold::default()
            };
        }
        if let Some(notice) = self.notice.take() {
            self.shared.emit(Event::Notice(notice));
        }
        let connection = &self.server.connection;
        let posture = self.posture();
        let params = |effort: &str| {
            let mut params = json!({
                "threadId": self.shared.thread,
                "input": user_input(message, images),
            });
            if !effort.is_empty() {
                params["effort"] = json!(effort_name(effort));
            }
            if let Some((approval, sandbox)) = &posture {
                params["approvalPolicy"] = approval.clone();
                params["sandboxPolicy"] = sandbox.clone();
            }
            params
        };
        let mut clamped_from: Option<&str> = None;
        let started = match connection.call("turn/start", params(effort), REQUEST_TIMEOUT) {
            Ok(Ok(started)) => {
                if !effort.is_empty() && effort_name(effort) != effort {
                    clamped_from = Some(effort);
                }
                Ok(started)
            }
            // A level this model does not take leaves the one it has.
            Ok(Err(_)) if !effort.is_empty() => {
                clamped_from = Some(effort);
                connection.request("turn/start", params(""), REQUEST_TIMEOUT)
            }
            Ok(Err(error)) => Err(error.failure(NAME, "start a turn")),
            Err(failure) => Err(failure),
        };
        let started = match started {
            Ok(started) => started,
            Err(failure) => {
                lock(&self.shared.fold).events = None;
                return Err(failure);
            }
        };
        let (turn_model, turn_effort) = extract_codex_model_and_effort(&started);
        let eff_reported = turn_effort.or_else(|| {
            if clamped_from.is_none() && !effort.is_empty() {
                Some(effort_name(effort).to_owned())
            } else {
                None
            }
        });
        if (turn_model.is_some() || eff_reported.is_some() || clamped_from.is_some())
            && lock(&self.shared.runtime_identity).record_runtime(
                &self.shared.requested_key,
                turn_model.as_deref(),
                eff_reported.as_deref(),
                clamped_from,
            )
        {
            bump_model_identity_revision();
        }
        let turn = text(started.get("turn"), "id");
        {
            let mut fold = lock(&self.shared.fold);
            if !turn.is_empty() {
                fold.closed_turns.remove(&turn);
            }
            fold.turn.clone_from(&turn);
        }
        self.applied = self.permissions;
        Ok(Running {
            events: receiver,
            control: Arc::new(CodexControl {
                connection: Arc::clone(connection),
                shared: Arc::clone(&self.shared),
                turn,
            }),
        })
    }

    /// A turn carries its own approval policy and sandbox, so the change
    /// is made with the next one. Going back to asking needs what Codex's
    /// configuration gives the thread, which is not known for a thread that
    /// was continued while it had something else.
    fn set_permissions(&mut self, permissions: Permissions) -> Result<bool, Failure> {
        if permissions == Permissions::Ask
            && self.applied != Permissions::Ask
            && self.defaults.is_none()
        {
            return Ok(false);
        }
        self.permissions = permissions;
        Ok(true)
    }

    /// `thread/compact/start`: Codex reports it as a turn of its own.
    fn compact(&mut self, _instructions: &str) -> Result<Option<Running>, Failure> {
        let (events, receiver) = mpsc::channel();
        {
            let mut fold = lock(&self.shared.fold);
            let prior_closed = std::mem::take(&mut fold.closed_turns);
            let prior_turn = std::mem::take(&mut fold.turn);
            let mut closed_turns = prior_closed;
            if !prior_turn.is_empty() {
                closed_turns.insert(prior_turn);
            }
            let anon_item_seq = fold.anon_item_seq;
            *fold = Fold {
                events: Some(events),
                compacting: true,
                closed_turns,
                anon_item_seq,
                ..Fold::default()
            };
        }
        let connection = &self.server.connection;
        let asked = connection.request(
            "thread/compact/start",
            json!({"threadId": self.shared.thread}),
            REQUEST_TIMEOUT,
        );
        if let Err(failure) = asked {
            lock(&self.shared.fold).events = None;
            return Err(failure);
        }
        Ok(Some(Running {
            events: receiver,
            control: Arc::new(CodexControl {
                connection: Arc::clone(connection),
                shared: Arc::clone(&self.shared),
                turn: String::new(),
            }),
        }))
    }

    fn close(&mut self) {
        lock(&self.server.hub.threads).remove(&self.shared.thread);
        let connection = Arc::clone(&self.server.connection);
        if connection.alive() {
            let turn = lock(&self.shared.fold).turn.clone();
            self.shared.abandon_requests(&connection);
            // Stops what runs and lets go of the thread. Nothing depends on
            // the answers.
            let thread = self.shared.thread.clone();
            let hub = Arc::clone(&self.server.hub);
            thread::spawn(move || {
                if !turn.is_empty() {
                    let _ = connection.call(
                        "turn/interrupt",
                        json!({"threadId": thread, "turnId": turn}),
                        Duration::from_secs(10),
                    );
                }
                // Resumed here meanwhile: letting go now would silence it.
                if lock(&hub.threads).contains_key(&thread) {
                    return;
                }
                let _ = connection.call(
                    "thread/unsubscribe",
                    json!({"threadId": thread}),
                    Duration::from_secs(10),
                );
            });
        }
        self.shared
            .emit(Event::Finished(Finish::failed(Failure::other(
                "The session was closed.",
            ))));
    }
}

struct CodexControl {
    connection: Arc<Connection>,
    shared: Arc<Shared>,
    turn: String,
}

impl Control for CodexControl {
    fn reply(&self, ask: &Ask, reply: &Reply) -> Result<(), Failure> {
        // Already answered: the turn was stopped meanwhile.
        let Some((request, _)) = lock(&self.shared.fold).pending.remove(&ask.id) else {
            return Ok(());
        };
        let result = match (&ask.kind, reply) {
            (AskKind::Approval(_), Reply::Choice { id, .. }) => json!({"decision": id}),
            // An approval nobody can refuse is refused by stopping.
            (AskKind::Approval(_), _) => json!({"decision": "cancel"}),
            (AskKind::Questions(_), Reply::Answers(answers)) => {
                json!({"answers": answers.iter().map(answer_entry).collect::<Map<_, _>>()})
            }
            (AskKind::Questions(_), _) => json!({"answers": {}}),
        };
        self.connection.respond(&request, result)
    }

    fn interrupt(&self) -> Result<(), Failure> {
        self.shared.abandon_requests(&self.connection);
        // Bound `turn/interrupt` to a short grace window so a hung child does
        // not stall advisor timeout cancellation for 60s before `close()` fires.
        self.connection
            .request(
                "turn/interrupt",
                json!({"threadId": self.shared.thread, "turnId": self.turn}),
                Duration::from_secs(3),
            )
            .map(|_| ())
    }

    fn steer(&self, message: &str) -> Result<(), Failure> {
        self.connection
            .request(
                "turn/steer",
                json!({
                    "threadId": self.shared.thread,
                    "expectedTurnId": self.turn,
                    "input": [{"type": "text", "text": message}],
                }),
                REQUEST_TIMEOUT,
            )
            .map(|_| ())
    }
}

/// One question's answer as Codex takes it: the labels chosen, or what was
/// typed.
fn answer_entry(answer: &Answer) -> (String, Value) {
    let given = if answer.selected.is_empty() {
        vec![answer.text.clone()]
    } else {
        answer.selected.clone()
    };
    (answer.question.clone(), json!({"answers": given}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents_rpc::test_support::{FakeAgent, Respond, Send, agent};
    use std::sync::mpsc::Receiver;

    /// A server that greets, reports `account`, opens threads, and plays
    /// `turn` for each turn.
    fn playing(
        account: Value,
        turn: impl Fn(&Value, &Send) + std::marker::Send + Sync + 'static,
    ) -> Respond {
        Arc::new(move |frame, send| {
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            match frame.get("method").and_then(Value::as_str) {
                Some("initialize") => send(json!({"id": id, "result": {
                    "userAgent": "codex/0", "platformFamily": "unix", "platformOs": "linux"}})),
                Some("account/read") => send(json!({"id": id, "result": account})),
                Some("model/list") => send(json!({"id": id, "result": {"data": [
                    {"id": "gpt-sol", "model": "gpt-sol", "displayName": "GPT Sol", "hidden": false},
                    {"id": "gpt-old", "model": "gpt-old", "displayName": "GPT Old", "hidden": true}],
                    "nextCursor": null}})),
                Some("thread/start" | "thread/resume") => {
                    let thread = frame["params"]
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or("thr_1");
                    send(
                        json!({"id": id, "result": {"thread": {"id": thread, "sessionId": thread}}}),
                    );
                }
                Some("turn/start") => {
                    send(
                        json!({"id": id, "result": {"turn": {"id": "turn_1", "status": "inProgress", "items": [], "error": null}}}),
                    );
                    turn(frame, send);
                }
                Some("turn/steer") => send(json!({"id": id, "result": {"turnId": "turn_1"}})),
                Some("turn/interrupt" | "thread/unsubscribe") => {
                    send(json!({"id": id, "result": {}}));
                }
                _ => {}
            }
        })
    }

    fn plan() -> Value {
        json!({"account": {"type": "chatgpt", "email": null, "planType": "plus"}, "requiresOpenaiAuth": true})
    }

    fn notify(send: &Send, method: &str, mut params: Value) {
        params["threadId"] = json!("thr_1");
        params["turnId"] = json!("turn_1");
        send(json!({"method": method, "params": params}));
    }

    fn completed(send: &Send, status: &str, error: Value) {
        notify(
            send,
            "thread/tokenUsage/updated",
            json!({"tokenUsage": {
                "modelContextWindow": 272_000,
                "last": {"inputTokens": 1000, "cachedInputTokens": 600, "outputTokens": 50,
                         "reasoningOutputTokens": 20, "totalTokens": 1050},
                "total": {"inputTokens": 9000, "cachedInputTokens": 600, "outputTokens": 500,
                          "reasoningOutputTokens": 20, "totalTokens": 9500}}}),
        );
        send(
            json!({"method": "turn/completed", "params": {"threadId": "thr_1",
            "turn": {"id": "turn_1", "status": status, "items": [], "error": error}}}),
        );
    }

    fn driver(fake: &FakeAgent) -> CodexDriver {
        CodexDriver::with_launcher(Arc::clone(&fake.launcher))
    }

    fn spec(role: Role) -> Spec {
        Spec {
            cwd: std::env::temp_dir(),
            model: agents::DEFAULT_MODEL.to_owned(),
            role,
            permissions: match role {
                Role::Consult => Permissions::ReadOnly,
                Role::Coding => Permissions::Ask,
            },
            resume: None,
            instructions: String::new(),
            mcp_servers: Vec::new(),
        }
    }

    fn collect(events: &Receiver<Event>) -> Vec<Event> {
        let mut collected = Vec::new();
        loop {
            let event = events
                .recv_timeout(Duration::from_secs(5))
                .expect("the turn ends");
            let last = matches!(event, Event::Finished(_));
            collected.push(event);
            if last {
                return collected;
            }
        }
    }

    fn next(events: &Receiver<Event>, wanted: impl Fn(&Event) -> bool) -> Event {
        loop {
            let event = events
                .recv_timeout(Duration::from_secs(5))
                .expect("an event");
            if wanted(&event) {
                return event;
            }
        }
    }

    #[test]
    fn a_turn_is_started_as_goshcoder_and_read_back_as_events() {
        let fake = agent(
            false,
            playing(plan(), |_, send| {
                notify(
                    send,
                    "item/started",
                    json!({"item": {"type": "reasoning", "id": "r1", "summary": [], "content": []}}),
                );
                notify(
                    send,
                    "item/reasoning/summaryTextDelta",
                    json!({"itemId": "r1", "delta": "Tests first.", "summaryIndex": 0}),
                );
                notify(
                    send,
                    "item/completed",
                    json!({"item": {"type": "reasoning", "id": "r1", "summary": ["Tests first."], "content": []}}),
                );
                notify(
                    send,
                    "item/started",
                    json!({"item": {"type": "agentMessage", "id": "m1", "text": ""}}),
                );
                notify(
                    send,
                    "item/agentMessage/delta",
                    json!({"itemId": "m1", "delta": "Running "}),
                );
                notify(
                    send,
                    "item/completed",
                    json!({"item": {"type": "agentMessage", "id": "m1", "text": "Running the tests."}}),
                );
                notify(
                    send,
                    "item/started",
                    json!({"item": {"type": "commandExecution", "id": "c1",
                    "command": "cargo test", "cwd": "/work", "status": "inProgress", "commandActions": []}}),
                );
                notify(
                    send,
                    "item/commandExecution/outputDelta",
                    json!({"itemId": "c1", "delta": "running 3 tests\n"}),
                );
                notify(
                    send,
                    "item/completed",
                    json!({"item": {"type": "commandExecution", "id": "c1",
                    "command": "cargo test", "cwd": "/work", "status": "failed", "commandActions": [],
                    "aggregatedOutput": "running 3 tests\n1 failed", "exitCode": 101}}),
                );
                notify(
                    send,
                    "item/started",
                    json!({"item": {"type": "agentMessage", "id": "m2", "text": ""}}),
                );
                notify(
                    send,
                    "item/agentMessage/delta",
                    json!({"itemId": "m2", "delta": "One fails."}),
                );
                notify(
                    send,
                    "item/completed",
                    json!({"item": {"type": "agentMessage", "id": "m2", "text": "One fails."}}),
                );
                completed(send, "completed", Value::Null);
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a thread");
        assert_eq!(session.id(), "thr_1");
        let running = session.send("run the tests", "max").expect("a turn");
        let events = collect(&running.events);

        // No `jsonrpc` member, as Codex writes its own frames.
        let greeting = &fake.frames("initialize")[0];
        assert!(greeting.get("jsonrpc").is_none());
        assert_eq!(greeting["params"]["clientInfo"]["name"], "goshcoder");
        // Only the stable surface is asked for.
        assert!(greeting["params"].get("capabilities").is_none());
        assert_eq!(fake.frames("initialized").len(), 1);
        // A coding thread is left to Codex's own approval policy and sandbox.
        let started = &fake.frames("thread/start")[0]["params"];
        assert!(started.get("sandbox").is_none() && started.get("approvalPolicy").is_none());
        assert!(started.get("model").is_none());
        let turn = &fake.frames("turn/start")[0]["params"];
        assert_eq!(
            turn["input"],
            json!([{"type": "text", "text": "run the tests"}])
        );
        assert_eq!(turn["effort"], "xhigh");

        let texts = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(texts, "Running the tests.\n\nOne fails.");
        assert!(events.contains(&Event::Thinking("Tests first.".to_owned())));
        let start = events
            .iter()
            .find_map(|event| match event {
                Event::ToolStarted(start) => Some(start.clone()),
                _ => None,
            })
            .expect("a command");
        assert_eq!(start.name, "shell");
        assert_eq!(
            start.activity,
            Activity::Shell {
                command: "cargo test".to_owned()
            }
        );
        assert!(events.contains(&Event::ToolOutput {
            id: "c1".to_owned(),
            delta: "running 3 tests\n".to_owned()
        }));
        assert!(events.contains(&Event::ToolFinished(ToolEnd {
            id: "c1".to_owned(),
            output: "running 3 tests\n1 failed\n(exit code 101)".to_owned(),
            is_error: true,
            diff: String::new(),
            background: false,
        })));
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert_eq!(finish.outcome, Outcome::Completed);
        // The last request's counts; what came from the cache is not input
        // twice.
        assert_eq!(
            (
                finish.usage.input,
                finish.usage.cache_read,
                finish.usage.output
            ),
            (400, 600, 50)
        );
        assert!(events.contains(&Event::Window(272_000)), "{events:?}");
    }

    /// A turn's input is items: the words, then each picture as an `image`
    /// item with a `data:` address.
    #[test]
    fn pictures_go_as_image_items_after_the_words() {
        let picture = llm::ImageContent {
            data: "AAAA".to_owned(),
            mime_type: "image/png".to_owned(),
        };
        let item = json!({"type": "image", "url": "data:image/png;base64,AAAA"});
        assert_eq!(
            user_input("hello", &[]),
            json!([{"type": "text", "text": "hello"}])
        );
        assert_eq!(
            user_input("what is this?", std::slice::from_ref(&picture)),
            json!([{"type": "text", "text": "what is this?"}, item])
        );
        assert_eq!(user_input("", &[picture]), json!([item]));
    }

    #[test]
    fn approvals_and_questions_are_asked_and_answered_as_codex_takes_them() {
        let fake = agent(
            false,
            Arc::new(|frame, send| {
                playing(plan(), |_, send| {
                    notify(
                        send,
                        "item/started",
                        json!({"item": {"type": "fileChange", "id": "f1", "status": "inProgress",
                        "changes": [{"path": "/work/a.rs", "kind": {"type": "update", "move_path": null},
                                     "diff": "@@ -1 +1 @@\n-old\n+new"}]}}),
                    );
                    send(
                        json!({"id": 40, "method": "item/fileChange/requestApproval", "params": {
                        "threadId": "thr_1", "turnId": "turn_1", "itemId": "f1", "startedAtMs": 1,
                        "reason": "outside the writable roots"}}),
                    );
                })(frame, send);
                if frame.get("method").is_some() {
                    return;
                }
                // Each answer brings the next request, then the end.
                if frame["id"] == 40 {
                    notify(send, "serverRequest/resolved", json!({"requestId": 40}));
                    notify(
                        send,
                        "item/completed",
                        json!({"item": {"type": "fileChange", "id": "f1", "status": "completed",
                        "changes": [{"path": "/work/a.rs", "kind": {"type": "update", "move_path": null},
                                     "diff": "@@ -1 +1 @@\n-old\n+new"}]}}),
                    );
                    send(
                        json!({"id": 41, "method": "item/tool/requestUserInput", "params": {
                        "threadId": "thr_1", "turnId": "turn_1", "itemId": "q1", "isBlocking": true, "autoResolutionMs": null,
                        "questions": [{"id": "style", "header": "Style", "question": "Tabs or spaces?",
                                       "options": [{"label": "tabs", "description": "as it is"}, {"label": "spaces", "description": ""}]}]}}),
                    );
                } else if frame["id"] == 41 {
                    completed(send, "completed", Value::Null);
                }
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a thread");
        let running = session.send("fix it", "").expect("a turn");

        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        assert_eq!(ask.title, "Change this file?");
        assert!(
            ask.detail.starts_with("/work/a.rs\n\n@@ -1 +1 @@"),
            "{}",
            ask.detail
        );
        assert!(ask.detail.ends_with("outside the writable roots"));
        let AskKind::Approval(choices) = &ask.kind else {
            panic!("not an approval");
        };
        assert_eq!(
            choices
                .iter()
                .map(|choice| (choice.id.as_str(), choice.allows))
                .collect::<Vec<_>>(),
            [
                ("accept", true),
                ("acceptForSession", true),
                ("decline", false),
                ("cancel", false)
            ]
        );
        running
            .control
            .reply(
                &ask,
                &Reply::Choice {
                    id: "acceptForSession".to_owned(),
                    feedback: String::new(),
                },
            )
            .expect("answered");

        // The change is made before the question is put.
        let mut seen = Vec::new();
        let question = loop {
            match next(&running.events, |_| true) {
                Event::Asked(question) => break question,
                event => seen.push(event),
            }
        };
        let AskKind::Questions(questions) = &question.kind else {
            panic!("not a question");
        };
        assert_eq!(questions[0].text, "Tabs or spaces?");
        assert_eq!(
            questions[0].options[0],
            ("tabs".to_owned(), "as it is".to_owned())
        );
        running
            .control
            .reply(
                &question,
                &Reply::Answers(vec![Answer {
                    question: "style".to_owned(),
                    selected: vec!["spaces".to_owned()],
                    text: String::new(),
                }]),
            )
            .expect("answered");
        collect(&running.events);
        let events = seen;
        let answers = fake.await_answers(2);
        assert_eq!(
            answers[0],
            json!({"id": 40, "result": {"decision": "acceptForSession"}})
        );
        assert_eq!(
            answers[1],
            json!({"id": 41, "result": {"answers": {"style": {"answers": ["spaces"]}}}})
        );
        let end = events
            .iter()
            .find_map(|event| match event {
                Event::ToolFinished(end) => Some(end.clone()),
                _ => None,
            })
            .expect("the change ends");
        assert_eq!(end.output, "Changed /work/a.rs.");
        assert_eq!(end.diff, "@@ -1 +1 @@\n-old\n+new");
    }

    #[test]
    fn stopping_a_turn_answers_what_is_open_and_interrupts() {
        let fake = agent(
            false,
            Arc::new(|frame, send| {
                playing(plan(), |_, send| {
                    send(
                        json!({"id": 7, "method": "item/commandExecution/requestApproval", "params": {
                        "threadId": "thr_1", "turnId": "turn_1", "itemId": "c9", "startedAtMs": 1,
                        "command": "rm -rf build", "cwd": "/work", "availableDecisions": ["accept", "decline"]}}),
                    );
                })(frame, send);
                if frame.get("method").and_then(Value::as_str) == Some("turn/interrupt") {
                    completed(send, "interrupted", Value::Null);
                }
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a thread");
        let running = session.send("clean", "").expect("a turn");
        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        assert_eq!(ask.title, "Run this command?");
        assert_eq!(ask.detail, "rm -rf build");
        // Only what Codex said it takes is offered.
        let AskKind::Approval(choices) = &ask.kind else {
            panic!("not an approval");
        };
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["accept", "decline"]
        );
        running.control.interrupt().expect("interrupted");
        let events = collect(&running.events);
        assert!(events.contains(&Event::Settled { id: ask.id.clone() }));
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert_eq!(finish.outcome, Outcome::Cancelled);
        assert_eq!(fake.await_answers(1)[0]["result"]["decision"], "cancel");
        let interrupt = fake.await_frame("turn/interrupt");
        assert_eq!(
            interrupt["params"],
            json!({"threadId": "thr_1", "turnId": "turn_1"})
        );
    }

    #[test]
    fn a_consultation_is_read_only_and_a_thread_is_continued_by_its_id() {
        let fake = agent(
            false,
            playing(plan(), |_, send| completed(send, "completed", Value::Null)),
        );
        let noted = Arc::new(Mutex::new(Vec::new()));
        let notes: agents::ModelNotes = {
            let noted = Arc::clone(&noted);
            Arc::new(move |provider, models| {
                lock(&noted).push((provider.to_owned(), models.to_vec()));
            })
        };
        let driver = driver(&fake).noting(notes);
        let mut consult = spec(Role::Consult);
        consult.model = "gpt-sol".to_owned();
        consult.instructions = "You review plans.".to_owned();
        let mut session = driver.open(&consult).expect("a thread");
        let started = &fake.frames("thread/start")[0]["params"];
        assert_eq!(started["sandbox"], "read-only");
        assert_eq!(started["approvalPolicy"], "never");
        assert_eq!(started["model"], "gpt-sol");
        let standing = started["developerInstructions"]
            .as_str()
            .expect("instructions");
        assert!(
            standing.starts_with("You review plans.") && standing.contains("only read and answer")
        );
        collect(&session.send("is this sound?", "").expect("a turn").events);
        // Standing instructions are not repeated in the message.
        assert_eq!(
            fake.frames("turn/start")[0]["params"]["input"][0]["text"],
            "is this sound?"
        );

        let mut earlier = spec(Role::Coding);
        earlier.resume = Some("thr_old".to_owned());
        let resumed = driver.open(&earlier).expect("resumed");
        assert_eq!(resumed.id(), "thr_old");
        let resume = &fake.frames("thread/resume")[0]["params"];
        assert_eq!(resume["threadId"], "thr_old");
        assert_eq!(resume["excludeTurns"], true);

        // The models it lists, without the ones it hides.
        fake.await_frame("model/list");
        for _ in 0..400 {
            if !lock(&noted).is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            *lock(&noted),
            [(
                PROVIDER_ID.to_owned(),
                vec![("gpt-sol".to_owned(), "GPT Sol".to_owned())]
            )]
        );
    }

    #[test]
    fn what_a_turn_may_do_without_asking_goes_with_the_turn_and_can_be_put_back() {
        // A server that reports what its configuration gives a thread.
        let fake = agent(
            false,
            Arc::new(|frame, send| {
                let id = frame.get("id").cloned().unwrap_or(Value::Null);
                match frame.get("method").and_then(Value::as_str) {
                    Some("thread/start" | "thread/resume") => send(json!({"id": id, "result": {
                        "thread": {"id": "thr_1"}, "approvalPolicy": "on-request",
                        "sandbox": {"type": "workspaceWrite", "networkAccess": false}}})),
                    Some("thread/compact/start") => {
                        send(json!({"id": id, "result": {}}));
                        notify(
                            send,
                            "item/completed",
                            json!({"item": {"type": "contextCompaction", "id": "k1"}}),
                        );
                        completed(send, "completed", Value::Null);
                    }
                    _ => playing(plan(), |_, send| completed(send, "completed", Value::Null))(
                        frame, send,
                    ),
                }
            }),
        );
        let driver = driver(&fake);
        let mut session = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Coding)
            })
            .expect("a thread");
        // The thread itself is started as Codex is configured.
        let started = &fake.frames("thread/start")[0]["params"];
        assert!(started.get("sandbox").is_none() && started.get("approvalPolicy").is_none());
        collect(&session.send("go", "").expect("a turn").events);
        let full = &fake.frames("turn/start")[0]["params"];
        assert_eq!(full["approvalPolicy"], "never");
        assert_eq!(full["sandboxPolicy"], json!({"type": "dangerFullAccess"}));

        // Back to asking: what the configuration gave is put back.
        assert!(
            session
                .set_permissions(Permissions::Ask)
                .expect("an answer")
        );
        collect(&session.send("again", "").expect("a turn").events);
        let asking = &fake.frames("turn/start")[1]["params"];
        assert_eq!(asking["approvalPolicy"], "on-request");
        assert_eq!(
            asking["sandboxPolicy"],
            json!({"type": "workspaceWrite", "networkAccess": false})
        );
        // Still asking: nothing more to say.
        collect(&session.send("more", "").expect("a turn").events);
        assert!(
            fake.frames("turn/start")[2]["params"]
                .get("approvalPolicy")
                .is_none()
        );
        // Planning: read-only, and nobody asked.
        assert!(
            session
                .set_permissions(Permissions::ReadOnly)
                .expect("an answer")
        );
        collect(&session.send("plan", "").expect("a turn").events);
        let planning = &fake.frames("turn/start")[3]["params"];
        assert_eq!(planning["approvalPolicy"], "never");
        assert_eq!(planning["sandboxPolicy"], json!({"type": "readOnly"}));

        // Compaction is Codex's own, asked for by its own request.
        let running = session.compact("").expect("asked").expect("it can");
        let events = collect(&running.events);
        assert_eq!(
            fake.frames("thread/compact/start")[0]["params"]["threadId"],
            "thr_1"
        );
        assert!(events.contains(&Event::Notice("Codex compacted its context.".to_owned())));

        // A thread continued while it ran without asking: what Codex's
        // configuration would give it is not known, so asking again is
        // another thread's to do.
        let mut resumed = driver
            .open(&Spec {
                permissions: Permissions::Full,
                resume: Some("thr_1".to_owned()),
                ..spec(Role::Coding)
            })
            .expect("a thread");
        assert!(
            !resumed
                .set_permissions(Permissions::Ask)
                .expect("an answer")
        );
    }

    #[test]
    fn who_pays_is_asked_of_codex_and_failures_say_what_they_are() {
        // Nobody signed in.
        let nobody = agent(
            false,
            playing(
                json!({"account": null, "requiresOpenaiAuth": true}),
                |_, _| {},
            ),
        );
        let failure = driver(&nobody)
            .open(&spec(Role::Coding))
            .err()
            .expect("signed out");
        assert_eq!(failure.kind, FailureKind::SignedOut);
        assert!(failure.message.contains("codex login"));
        assert!(nobody.frames("thread/start").is_empty());

        // A key is said once, as what it is: paid by the key.
        let key = agent(
            false,
            playing(
                json!({"account": {"type": "apiKey"}, "requiresOpenaiAuth": true}),
                |_, send| completed(send, "completed", Value::Null),
            ),
        );
        let keyed = driver(&key);
        let mut session = keyed.open(&spec(Role::Coding)).expect("a thread");
        let events = collect(&session.send("hello", "").expect("a turn").events);
        assert!(events.iter().any(
            |event| matches!(event, Event::Notice(notice) if notice.contains("billed to that key"))
        ));
        let mut again = keyed.open(&spec(Role::Consult)).expect("a thread");
        let events = collect(&again.send("hello", "").expect("a turn").events);
        assert!(!events.iter().any(|event| matches!(event, Event::Notice(_))));

        let spent = agent(
            false,
            playing(plan(), |_, send| {
                completed(
                    send,
                    "failed",
                    json!({"message": "You've hit your usage limit.", "codexErrorInfo": "usageLimitExceeded"}),
                );
            }),
        );
        let driver = driver(&spent);
        let mut session = driver.open(&spec(Role::Coding)).expect("a thread");
        let events = collect(&session.send("hello", "").expect("a turn").events);
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        let Outcome::Failed(failure) = &finish.outcome else {
            panic!("not a failure");
        };
        assert_eq!(failure.kind, FailureKind::Quota);
        assert!(
            failure
                .message
                .contains("does not switch to another account")
        );
        assert!(failure.message.contains("usage limit"));
    }

    #[test]
    fn what_was_not_offered_is_refused_and_wider_permissions_are_not_given() {
        let fake = agent(
            false,
            Arc::new(|frame, send| {
                playing(plan(), |_, send| {
                    send(
                        json!({"id": 50, "method": "item/permissions/requestApproval", "params": {
                        "threadId": "thr_1", "turnId": "turn_1", "itemId": "p1", "cwd": "/work",
                        "permissions": {"network": {"enabled": true}}}}),
                    );
                    send(
                        json!({"id": 51, "method": "account/chatgptAuthTokens/refresh", "params": {"reason": "unauthorized"}}),
                    );
                    send(
                        json!({"id": 52, "method": "item/tool/requestUserInput", "params": {
                        "threadId": "thr_1", "turnId": "turn_1", "itemId": "q2", "isBlocking": true, "autoResolutionMs": null,
                        "questions": [{"id": "token", "header": "Token", "question": "Paste the token", "isSecret": true}]}}),
                    );
                })(frame, send);
                if frame.get("method").is_none() && frame["id"] == 52 {
                    completed(send, "completed", Value::Null);
                }
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a thread");
        let events = collect(&session.send("go", "").expect("a turn").events);
        let answers = fake.await_answers(3);
        assert_eq!(answers[0], json!({"id": 50, "result": {"permissions": {}}}));
        // A request for sign-in tokens is not one GoshCoder serves.
        assert_eq!(answers[1]["id"], 51);
        assert_eq!(answers[1]["error"]["code"], -32601);
        // A secret is never asked for here.
        assert_eq!(answers[2], json!({"id": 52, "result": {"answers": {}}}));
        assert!(!events.iter().any(|event| matches!(event, Event::Asked(_))));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Notice(_)))
                .count(),
            2
        );
    }

    #[test]
    fn a_new_file_is_a_write_and_the_program_is_found_on_the_path() {
        let start = tool_start(
            "f",
            "fileChange",
            &json!({"changes": [{"path": "/work/new.rs", "kind": {"type": "add"}, "diff": "+x"},
                                {"path": "/work/b.rs", "kind": {"type": "update"}, "diff": "-y"}]}),
            std::path::Path::new("/work"),
        );
        assert_eq!(
            start.activity,
            Activity::Write {
                path: "/work/new.rs".to_owned()
            }
        );
        assert_eq!(
            start.arguments["files"],
            json!(["/work/new.rs", "/work/b.rs"])
        );
        let declined = tool_end(
            "c",
            "commandExecution",
            &json!({"status": "declined", "aggregatedOutput": null, "exitCode": null}),
            "declined",
            std::path::Path::new("/work"),
        );
        assert_eq!(
            (declined.output.as_str(), declined.is_error),
            ("Not allowed.", true)
        );

        let said = |name: &str| (name == BINARY_ENVIRONMENT).then(|| "/opt/codex/codex".to_owned());
        assert_eq!(find_binary(said), Some(PathBuf::from("/opt/codex/codex")));
        let nowhere = |name: &str| (name == "PATH").then(|| "/nonexistent".to_owned());
        assert_eq!(find_binary(nowhere), None);
        assert!(!agents::installed(PROVIDER_ID, &nowhere));
    }

    #[test]
    fn codex_compaction_marks_context_unknown_after_compaction() {
        let fake = agent(
            false,
            Arc::new(|frame, send| {
                playing(plan(), |_, send| {
                    send(json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": "thr_1",
                            "item": {"id": "cmp_1", "type": "contextCompaction", "status": "completed"}
                        }
                    }));
                    completed(send, "completed", Value::Null);
                })(frame, send);
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("thread");
        let events = collect(&session.send("go", "").expect("turn").events);
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Context(usage) if usage.occupancy == agents::ContextOccupancy::UnknownAfterCompaction
            )),
            "Codex contextCompaction must emit UnknownAfterCompaction: {events:?}"
        );
    }

    #[test]
    fn codex_reports_rate_limits_and_separates_context_from_session_tokens() {
        let now_secs = agents::now_epoch_ms() / 1_000;
        let fake = agent(
            false,
            Arc::new(
                move |frame, send| match frame.get("method").and_then(Value::as_str) {
                    Some("account/rateLimits/read") => send(json!({
                        "id": frame["id"],
                        "result": {
                            "rateLimits": {
                                "planType": "plus",
                                "primary": {"usedPercent": 35.0, "windowDurationMins": 300, "resetsAt": now_secs + 7200},
                                "secondary": {"usedPercent": 20.0, "windowDurationMins": 10080, "resetsAt": now_secs + 172800}
                            }
                        }
                    })),
                    _ => playing(plan(), move |_, send| {
                        send(json!({
                            "method": "thread/tokenUsage/updated",
                            "params": {
                                "threadId": "thr_1",
                                "tokenUsage": {
                                    "modelContextWindow": 272_000,
                                    "last": {"inputTokens": 42_000, "outputTokens": 1_500, "totalTokens": 43_500},
                                    "total": {"inputTokens": 310_000, "outputTokens": 25_000, "reasoningOutputTokens": 15_000, "totalTokens": 350_000}
                                }
                            }
                        }));
                        send(json!({
                            "method": "account/rateLimits/updated",
                            "params": {
                                "rateLimits": {
                                    "planType": "plus",
                                    "primary": {"usedPercent": 40.0, "windowDurationMins": 300, "resetsAt": now_secs + 7000},
                                    "secondary": {"usedPercent": 22.0, "windowDurationMins": 10080, "resetsAt": now_secs + 172000}
                                }
                            }
                        }));
                        completed(send, "completed", Value::Null);
                    })(frame, send),
                },
            ),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("thread");
        let events = collect(&session.send("go", "").expect("turn").events);
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Context(ctx) if ctx.occupancy == agents::ContextOccupancy::Measured(42_000) && ctx.window == Some(272_000)
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::SessionTokens(t) if t.effective_total() == 350_000 && t.reasoning == 15_000
        )));
        let snap = driver.allowance().expect("codex allowance");
        assert_eq!(snap.kind, agents::AllowanceKind::Reported);
        assert_eq!(snap.plan_label.as_deref(), Some("plus"));
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].label, "5h");
        assert_eq!(snap.windows[0].remaining_percent, Some(60.0));
        assert_eq!(snap.windows[1].label, "7d");
        assert_eq!(snap.windows[1].remaining_percent, Some(78.0));

        let cancel = crate::agent::CancellationToken::default();
        cancel.cancel();
        assert!(driver.refresh_allowance(&cancel).is_none());
        driver.clear_allowance();
        assert!(driver.allowance().is_none());
    }

    #[test]
    fn codex_stale_initial_rate_limits_read_does_not_clobber_newer_push_or_clear() {
        let now_secs = agents::now_epoch_ms() / 1_000;

        // 1. Delayed initial `account/rateLimits/read` must not overwrite newer
        //    `account/rateLimits/updated` push.
        {
            let (read_seen_tx, read_seen_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let fake = agent(
                false,
                Arc::new(
                    move |frame, send| match frame.get("method").and_then(Value::as_str) {
                        Some("account/rateLimits/read") => {
                            let id = frame["id"].clone();
                            let send = Arc::clone(send);
                            let seen = read_seen_tx.clone();
                            let rx = Arc::clone(&release_rx);
                            thread::spawn(move || {
                                let _ = seen.send(());
                                let _ = lock(&rx).recv_timeout(Duration::from_secs(5));
                                send(json!({
                                    "id": id,
                                    "result": {
                                        "rateLimits": {
                                            "planType": "plus",
                                            "primary": {"usedPercent": 35.0, "windowDurationMins": 300, "resetsAt": now_secs + 7200}
                                        }
                                    }
                                }));
                            });
                        }
                        _ => playing(plan(), move |_, send| {
                            send(json!({
                                "method": "account/rateLimits/updated",
                                "params": {
                                    "rateLimits": {
                                        "planType": "plus",
                                        "primary": {"usedPercent": 40.0, "windowDurationMins": 300, "resetsAt": now_secs + 7000}
                                    }
                                }
                            }));
                            completed(send, "completed", Value::Null);
                        })(frame, send),
                    },
                ),
            );
            let driver = driver(&fake);
            let mut session = driver.open(&spec(Role::Coding)).expect("thread");
            read_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("startup rateLimits/read arrived");
            let _ = collect(&session.send("go", "").expect("turn").events);
            assert_eq!(
                driver.allowance().expect("push snapshot").windows[0].remaining_percent,
                Some(60.0)
            );
            let _ = release_tx.send(());
            thread::sleep(Duration::from_millis(50));
            assert_eq!(
                driver.allowance().expect("codex allowance").windows[0].remaining_percent,
                Some(60.0),
                "stale startup account/rateLimits/read must never overwrite newer push"
            );
        }

        // 2. Delayed initial `account/rateLimits/read` must not resurrect cleared allowance.
        {
            let (read_seen_tx, read_seen_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let fake = agent(
                false,
                Arc::new(
                    move |frame, send| match frame.get("method").and_then(Value::as_str) {
                        Some("account/rateLimits/read") => {
                            let id = frame["id"].clone();
                            let send = Arc::clone(send);
                            let seen = read_seen_tx.clone();
                            let rx = Arc::clone(&release_rx);
                            thread::spawn(move || {
                                let _ = seen.send(());
                                let _ = lock(&rx).recv_timeout(Duration::from_secs(5));
                                send(json!({
                                    "id": id,
                                    "result": {
                                        "rateLimits": {
                                            "planType": "plus",
                                            "primary": {"usedPercent": 35.0, "windowDurationMins": 300, "resetsAt": now_secs + 7200}
                                        }
                                    }
                                }));
                            });
                        }
                        _ => playing(plan(), |_, send| {
                            completed(send, "completed", Value::Null);
                        })(frame, send),
                    },
                ),
            );
            let driver = driver(&fake);
            let _session = driver.open(&spec(Role::Coding)).expect("thread");
            read_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("startup rateLimits/read arrived");
            driver.clear_allowance();
            let _ = release_tx.send(());
            thread::sleep(Duration::from_millis(50));
            assert!(
                driver.allowance().is_none(),
                "stale startup account/rateLimits/read must never resurrect cleared allowance"
            );
        }
    }

    #[test]
    fn codex_rate_limits_preserve_resets_at_ms_and_model_specific_pools() {
        let now_secs = agents::now_epoch_ms() / 1_000;
        let reset_5h = now_secs + 3 * 3_600;
        let reset_7d = now_secs + 6 * 86_400;
        let payload = json!({
            "rateLimits": {
                "planType": "pro",
                "primary": { "usedPercent": 20.0, "windowDurationMins": 300, "resetsAt": reset_5h },
                "secondary": { "usedPercent": 45.0, "windowDurationMins": 10080, "resetsAt": reset_7d }
            },
            "additionalRateLimits": [
                {
                    "limitName": "Codex Spark",
                    "primary": { "usedPercent": 70.0, "windowDurationMins": 300, "resetsAt": reset_5h }
                }
            ]
        });
        let snap = parse_codex_rate_limits(&payload, now_secs * 1_000).expect("codex limits");
        assert_eq!(snap.windows.len(), 3);
        assert_eq!(snap.windows[0].resets_at_ms, Some(reset_5h * 1_000));
        assert_eq!(snap.windows[1].resets_at_ms, Some(reset_7d * 1_000));
        assert_eq!(snap.windows[2].pool.as_deref(), Some("Codex Spark"));
        assert!((snap.windows[2].remaining_percent.unwrap() - 30.0).abs() < 0.01);
    }

    #[test]
    fn codex_driver_verifies_runtime_model_identity_billing_and_effort_clamping() {
        let rev_before = agents::model_identity_revision();
        let fake = agent(
            false,
            Arc::new(move |frame, send| {
                let id = frame.get("id").cloned().unwrap_or(Value::Null);
                match frame.get("method").and_then(Value::as_str) {
                    Some("initialize") => {
                        send(json!({"id": id, "result": {"userAgent": "codex/1.0"}}))
                    }
                    Some("account/read") => send(json!({"id": id, "result": plan()})),
                    Some("account/rateLimits/read") => {
                        send(json!({"id": id, "result": {"rateLimits": null}}))
                    }
                    Some("model/list") => send(json!({
                        "id": id,
                        "result": {
                            "data": [{
                                "id": "gpt-6.3-astra",
                                "model": "gpt-6.3-astra",
                                "displayName": "Astra 6.3",
                                "isDefault": true
                            }]
                        }
                    })),
                    Some("thread/start") => send(json!({
                        "id": id,
                        "result": {
                            "thread": {"id": "thr_1"},
                            "model": "gpt-6.3-astra",
                            "reasoningEffort": "xhigh"
                        }
                    })),
                    Some("turn/start") => {
                        let effort = frame["params"]
                            .get("effort")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if effort == "xhigh" {
                            send(json!({
                                "id": id,
                                "error": {
                                    "code": -32602,
                                    "message": "unsupported effort: xhigh"
                                }
                            }));
                        } else {
                            let effective = if effort.is_empty() { "high" } else { effort };
                            send(json!({
                                "id": id,
                                "result": {
                                    "turn": {
                                        "id": "turn_1",
                                        "model": "gpt-6.3-astra",
                                        "reasoningEffort": effective
                                    }
                                }
                            }));
                            completed(send, "completed", Value::Null);
                        }
                    }
                    Some("turn/interrupt" | "thread/unsubscribe") => {
                        send(json!({"id": id, "result": {}}));
                    }
                    _ => {}
                }
            }),
        );

        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("open thread");
        let after_open = driver.resolve_model_identity("default", None);
        assert_eq!(
            after_open.source,
            agents::ModelIdentitySource::VerifiedRuntime
        );
        assert_eq!(after_open.resolved_id.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(after_open.display_model_name(), "Astra 6.3");
        assert_eq!(
            after_open.billing_detail.as_deref(),
            Some("ChatGPT subscription")
        );
        assert_eq!(after_open.effective_effort.as_deref(), Some("xhigh"));
        assert!(agents::model_identity_revision() > rev_before);

        // Sending `xhigh` when the server rejects xhigh clamps to `high` and records the clamp!
        let running = session.send("audit kernel", "xhigh").expect("clamped turn");
        let _ = collect(&running.events);
        let after_clamp = driver.resolve_model_identity("default", None);
        assert_eq!(after_clamp.effective_effort.as_deref(), Some("high"));
        assert_eq!(after_clamp.effort_clamped_from.as_deref(), Some("xhigh"));
    }
}
