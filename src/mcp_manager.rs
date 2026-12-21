//! The user's MCP servers, run for one session.
//!
//! - **Nothing costs anything until it is used.** A session without servers
//!   has no thread and no process of this module's; the configuration is one
//!   small file read.
//! - **Nothing waits on a server but the request that could use it.** Each
//!   server starts on a thread of its own when the session does. The
//!   session and the interface never wait. The first model request does,
//!   for the servers still starting and no longer than they are allowed to
//!   take; after that a slow server's tools join whichever request follows
//!   its being ready. Waiting is on a condition variable, never a loop
//!   that looks again.
//! - **A session that is on a coding agent starts nothing.** The agent is
//!   handed the servers and runs its own copies; two of one server would
//!   only get in each other's way. The servers start here with the first
//!   request to one of GoshCoder's own models.
//! - **What is started is ended.** A server belongs to the session from the
//!   moment its process runs, and goes when the session does, when it is
//!   taken out of the configuration, and when it is started again.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    agent::CancellationToken,
    agents_rpc::lock,
    markdown::sanitize_terminal_text,
    mcp::session_tools,
    mcp_client::{Client, Deadline, Error, Events, RemoteTool},
    mcp_config::{Loaded, Server, Source, Standing, Transport},
};

/// How long a request waits for servers before the user is told it does.
const SAY_WAITING_AFTER: Duration = Duration::from_millis(1_500);
/// How far past a server's own allowance a request waits for it to settle.
const SETTLE_MARGIN: Duration = Duration::from_secs(2);
/// How a server on the older HTTP transport stands.
const SSE_NOT_RUN: &str = "not run here: GoshCoder's own client does not speak the older SSE transport. A coding agent that speaks it is still given this server";

/// How tools reach the session and leave it, from any thread. Neither may
/// call back into the [`Manager`].
#[derive(Clone)]
pub struct ToolSink {
    /// Adds tools; one whose name is taken is not added.
    pub add: crate::runtime::ToolRegistrar,
    /// Takes the tools of these names out.
    pub remove: crate::runtime::ToolRemover,
}

/// Tells the user something, as a notice of the session.
pub type Notify = Arc<dyn Fn(String) + Send + Sync>;

/// Which servers [`Manager::apply`] starts again though nothing about them
/// changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Restart<'a> {
    /// None: only what is new or was changed starts.
    Changed,
    All,
    Named(&'a str),
}

/// Where a server stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    /// Set up, and not started: the session has not asked one of
    /// GoshCoder's own models anything yet.
    Waiting,
    Starting,
    Ready,
    /// It did not start, or stopped, and why.
    Failed(String),
}

/// One server as `/mcp` shows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerView {
    pub name: String,
    pub source: Source,
    pub status: Status,
    /// The names its tools are offered under.
    pub tools: Vec<String>,
}

struct Slot {
    server: Server,
    source: Source,
    /// Which start of this server is the current one: what an earlier
    /// start's thread finds is not its own to change.
    generation: u64,
    /// R23-P1-09: Monotonic per-slot tool-list revision reconciled against
    /// `State.published_slots` so stale async starts/relists NEVER overwrite a
    /// newer `pause`, `apply`, `stopped`, or `shutdown`!
    tools_rev: u64,
    status: Status,
    /// When a start is given up on.
    due: Instant,
    client: Option<Arc<Client>>,
    /// The names its tools are offered under.
    tools: Vec<String>,
    /// R23-P1-09: Authoritative tool objects currently offered by this `Ready` slot.
    offered_tools: Vec<crate::agent::Tool>,
    /// Whether its tools are being listed again, and whether the server
    /// said they changed once more meanwhile.
    relisting: bool,
    relist_again: bool,
    /// Whether the user asked for this start and is told how it went.
    announced: bool,
    /// R27-P1-06: True once `before_request()` has given up waiting for this `Starting` slot's
    /// start deadline so future requests skip waiting for this slow server WITHOUT clearing
    /// `unsettled` while another `Ready` server still has pending `ToolSink` publication!
    start_timed_out: bool,
}

#[derive(Default)]
struct State {
    loaded: Loaded,
    slots: BTreeMap<String, Slot>,
    /// Whether servers start as they are set up. Not before one of
    /// GoshCoder's own models is to be asked something.
    started: bool,
    closed: bool,
    generations: u64,
    /// R23-P1-09: Last tool set published to `Inner.sink` per server:
    /// `server_name -> (slot_generation, tools_rev, published_tool_names)`.
    published_slots: BTreeMap<String, (u64, u64, Vec<String>)>,
    /// R25-P1-09: Tool names whose `sink.add` call was initiated and may have applied side
    /// effects before unwinding on panic. Reconciled via `sink.remove` on the next flush
    /// even if the slot was subsequently paused or shut down!
    tentatively_published: BTreeMap<String, Vec<String>>,
    /// R23-P1-09: Single-publisher baton ensuring `sink.remove`/`sink.add` ALWAYS
    /// run strictly OUTSIDE `Inner.state` yet NEVER out-of-order or stale!
    publish_in_progress: bool,
    publish_owner: Option<thread::ThreadId>,
    publish_dirty: bool,
    /// R26-P1-07: Monotonic desired vs completed ToolSink publication generations so
    /// `unsettled` remains `true` until external `ToolSink` visibility has actually completed!
    desired_publish_gen: u64,
    completed_publish_gen: u64,
}

struct Inner {
    workspace: PathBuf,
    sink: ToolSink,
    notify: Notify,
    state: Mutex<State>,
    changed: Condvar,
    /// Whether the next model request has servers to wait for. Read on
    /// every request, so that one with nothing to wait for costs a load.
    unsettled: AtomicBool,
}

/// The MCP servers of one session. Dropping it ends them.
pub struct Manager {
    inner: Arc<Inner>,
}

/// A way to have a model request wait for the servers, for a hook that
/// must not keep the session's servers alive.
#[derive(Clone)]
pub struct Waiter(Weak<Inner>);

impl Waiter {
    /// See [`Manager::before_request`].
    pub fn before_request(&self, cancellation: &CancellationToken) {
        if let Some(inner) = self.0.upgrade() {
            Inner::before_request(&inner, cancellation);
        }
    }

    /// See [`Manager::pause`].
    pub fn pause(&self) {
        if let Some(inner) = self.0.upgrade() {
            Inner::pause(&inner);
        }
    }
}

impl Manager {
    /// A manager with no servers yet; [`Self::apply`] gives it some.
    /// `workspace` is where the session works.
    pub fn new(workspace: PathBuf, sink: ToolSink, notify: Notify) -> Self {
        Self {
            inner: Arc::new(Inner {
                workspace,
                sink,
                notify,
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
                unsettled: AtomicBool::new(false),
            }),
        }
    }

    pub fn waiter(&self) -> Waiter {
        Waiter(Arc::downgrade(&self.inner))
    }

    /// Makes the servers that run the ones `loaded` sets up: what is gone
    /// or was changed is ended, what is new is started (once the session
    /// starts servers at all; see [`Self::start`]), and what `restart`
    /// names is started again. Asking for a server by a name that is not
    /// set up is the error; everything else is done all the same.
    pub fn apply(&self, loaded: Loaded, restart: Restart<'_>) -> Result<(), String> {
        let wanted = loaded
            .entries
            .iter()
            .filter_map(|entry| match &entry.standing {
                Standing::Enabled(server) => Some((entry.name.clone(), (server, entry.source))),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        let unknown = match restart {
            Restart::Named(name) if !wanted.contains_key(name) => Some(format!(
                "No server called {} is set up to run. /mcp lists the ones there are.",
                sanitize_terminal_text(name)
            )),
            _ => None,
        };
        let mut ended = Vec::new();
        {
            let mut state = lock(&self.inner.state);
            if state.closed {
                return Ok(());
            }
            let kept = |name: &str, slot: &Slot| {
                wanted
                    .get(name)
                    .is_some_and(|(server, _)| **server == slot.server)
                    && match restart {
                        Restart::Changed => true,
                        Restart::All => false,
                        Restart::Named(named) => named != name,
                    }
            };
            let leaving = state
                .slots
                .iter()
                .filter(|(name, slot)| !kept(name, slot))
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            for name in leaving {
                if let Some(slot) = state.slots.remove(&name) {
                    let (_tools, client) = Inner::take_retired(slot);
                    state.publish_dirty = true;
                    state.desired_publish_gen = state.desired_publish_gen.wrapping_add(1);
                    ended.extend(client);
                }
            }
            let asked = restart != Restart::Changed;
            for (name, (server, source)) in &wanted {
                if state.slots.contains_key(name) {
                    continue;
                }
                state.generations += 1;
                let generation = state.generations;
                state.slots.insert(
                    name.clone(),
                    Slot {
                        server: (*server).clone(),
                        source: *source,
                        generation,
                        tools_rev: 0,
                        status: Status::Waiting,
                        due: Instant::now(),
                        client: None,
                        tools: Vec::new(),
                        offered_tools: Vec::new(),
                        relisting: false,
                        relist_again: false,
                        announced: asked,
                        start_timed_out: false,
                    },
                );
            }
            state.loaded = loaded;
            if state.started {
                Inner::launch_waiting(&self.inner, &mut state);
            }
            self.inner.note_unsettled(&state);
        }
        // R22-P0-07 + R23-P1-09: Reconcile tool sink strictly OUTSIDE `Inner.state`!
        self.inner.flush_tool_sink();
        self.inner.changed.notify_all();
        // Ending a server can take a moment, which is nobody's to wait for.
        if !ended.is_empty() {
            thread::spawn(move || Client::close_all(&ended));
        }
        unknown.map_or(Ok(()), Err)
    }

    /// Starts the servers, each on a thread of its own, and every server
    /// set up from now on. Returns at once.
    pub fn start(&self) {
        Inner::start(&self.inner);
    }

    /// Ends the servers and keeps them set up, for a session whose work has
    /// gone to a coding agent: the agent is handed the servers and runs its
    /// own copies, and two of one server would get in each other's way (one
    /// port, one lock on a profile). They start again with the next
    /// request to one of GoshCoder's own models. Returns at once, and does
    /// nothing when nothing was started.
    pub fn pause(&self) {
        Inner::pause(&self.inner);
    }

    /// Whether any server is set up to run.
    pub fn has_servers(&self) -> bool {
        !lock(&self.inner.state).slots.is_empty()
    }

    /// Whether servers start as they are set up; see [`Self::start`].
    pub fn is_started(&self) -> bool {
        lock(&self.inner.state).started
    }

    /// The servers to hand a coding agent GoshCoder runs: every one that is
    /// set up, whether or not it runs here.
    pub fn agent_servers(&self) -> Vec<Server> {
        lock(&self.inner.state).loaded.servers()
    }

    /// Called before a request to one of GoshCoder's own models: starts
    /// the servers if nothing has yet, and waits for the ones still
    /// starting, no longer than they are allowed to take and no longer than
    /// the run goes on. A request with nothing to wait for returns at once.
    pub fn before_request(&self, cancellation: &CancellationToken) {
        Inner::before_request(&self.inner, cancellation);
    }

    /// Every server that is set up to run, by name.
    pub fn servers(&self) -> Vec<ServerView> {
        lock(&self.inner.state)
            .slots
            .iter()
            .map(|(name, slot)| ServerView {
                name: name.clone(),
                source: slot.source,
                status: slot.status.clone(),
                tools: slot.tools.clone(),
            })
            .collect()
    }

    /// `/mcp`: every entry of the configuration, where it is from, how it
    /// stands, and its tools. Names only: never a value of `env` or of a
    /// header, an argument, or a URL's query.
    pub fn overview(&self) -> String {
        let state = lock(&self.inner.state);
        let mut output = String::new();
        for warning in &state.loaded.warnings {
            output.push_str(&format!("{}\n", sanitize_terminal_text(warning)));
        }
        if state.loaded.entries.is_empty() {
            output.push_str(
                "No MCP servers are set up. `goshcoder mcp add <name> -- <command> [args...]` or `goshcoder mcp add <name> --url <url>` adds one to your mcp.json; /mcp reconnect picks it up.\n",
            );
        } else {
            output.push_str("MCP servers:\n");
        }
        for entry in &state.loaded.entries {
            let slot = state
                .slots
                .get(&entry.name)
                .filter(|_| matches!(entry.standing, Standing::Enabled(_)));
            let standing = match (&entry.standing, slot) {
                (Standing::Enabled(server), Some(slot)) => match &slot.status {
                    Status::Waiting => {
                        "not started: it starts when one of GoshCoder's own models is asked something"
                            .to_owned()
                    }
                    Status::Starting => "starting".to_owned(),
                    Status::Ready => format!(
                        "ready, {} tool{}",
                        slot.tools.len(),
                        if slot.tools.len() == 1 { "" } else { "s" }
                    ),
                    Status::Failed(why) if matches!(server.transport, Transport::Sse { .. }) => {
                        why.clone()
                    }
                    Status::Failed(why) => format!("failed: {why}"),
                },
                (Standing::Enabled(_), None) => "not started".to_owned(),
                (Standing::Disabled, _) => "disabled".to_owned(),
                (Standing::Invalid(why), _) => format!("failed: {why}"),
                (Standing::Shadowed, _) => {
                    "not used: a server of yours has the same name, and yours wins".to_owned()
                }
                (Standing::BuiltIn, _) => {
                    "not used: GoshCoder runs this server itself, as its `mcp` tool".to_owned()
                }
            };
            output.push_str(&format!(
                "  {} ({}): {standing}\n",
                entry.name,
                entry.source.as_str()
            ));
            let summary = entry.summary.line();
            if !summary.is_empty() {
                output.push_str(&format!("    {summary}\n"));
            }
            if let Some(slot) = slot.filter(|slot| !slot.tools.is_empty()) {
                output.push_str(&format!("    tools: {}\n", slot.tools.join(", ")));
            }
        }
        if let Some(file) = state.loaded.unread_project_file() {
            output.push_str(&format!(
                "{} is not loaded: this project is not trusted. Check the file, then /trust loads it.\n",
                file.display()
            ));
        }
        for (label, file) in [
            ("Yours", state.loaded.user_file.as_deref()),
            (
                "This project's",
                state
                    .loaded
                    .project_file
                    .as_deref()
                    .filter(|_| state.loaded.project_trusted),
            ),
        ] {
            if let Some(file) = file {
                output.push_str(&format!("{label}: {}\n", file.display()));
            }
        }
        output.trim_end().to_owned()
    }

    /// Ends every server, however far its start has come, and waits until
    /// each is gone, which is a moment: a server leaves when its input
    /// closes, and one that does not is ended.
    pub fn shutdown(&self) {
        let ended = {
            let mut state = lock(&self.inner.state);
            state.closed = true;
            let slots = std::mem::take(&mut state.slots);
            state.publish_dirty = true;
            self.inner.unsettled.store(false, Ordering::Release);
            slots
                .into_values()
                .filter_map(|slot| slot.client)
                .collect::<Vec<_>>()
        };
        self.inner.flush_tool_sink();
        self.inner.changed.notify_all();
        Client::close_all(&ended);
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// What a session says at its start about entries that cannot be used.
pub fn startup_notices(loaded: &Loaded) -> Vec<String> {
    let mut notices = loaded
        .warnings
        .iter()
        .map(|warning| sanitize_terminal_text(warning))
        .collect::<Vec<_>>();
    notices.extend(
        loaded
            .entries
            .iter()
            .filter_map(|entry| match &entry.standing {
                Standing::Invalid(why) => Some(format!(
                    "{}, in {}, is not used: {why}.",
                    entry.name,
                    if entry.source == Source::User {
                        "your mcp.json"
                    } else {
                        "the project's .mcp.json"
                    }
                )),
                _ => None,
            }),
    );
    notices
}

impl Inner {
    /// Extracts a retired server's tool names and client so callers invoke
    /// `sink.remove` strictly OUTSIDE `Inner.state` (R22-P0-07 / Section 5.2).
    fn take_retired(slot: Slot) -> (Vec<String>, Option<Arc<Client>>) {
        (slot.tools, slot.client)
    }

    /// Records whether the next request has anything to wait for (including any pending
    /// or in-flight external `ToolSink` publication so concurrent requests NEVER take the
    /// fast return before a newly-Ready server's tools are externally visible; R26-P1-07!).
    fn note_unsettled(&self, state: &State) {
        let publication_pending = state.publish_dirty
            || state.publish_in_progress
            || state.completed_publish_gen < state.desired_publish_gen;
        let unsettled = !state.closed
            && (publication_pending
                || state.slots.values().any(|slot| {
                    matches!(slot.status, Status::Waiting)
                        || (slot.status == Status::Starting && !slot.start_timed_out)
                }));
        self.unsettled.store(unsettled, Ordering::Release);
    }

    fn start(inner: &Arc<Self>) {
        let mut state = lock(&inner.state);
        if state.closed {
            return;
        }
        state.started = true;
        Self::launch_waiting(inner, &mut state);
        inner.note_unsettled(&state);
    }

    /// R23-P1-09 + R24-P1-08: Reconciles the external `ToolSink` against authoritative `State.slots`
    /// with ZERO locks held across `sink.remove`/`sink.add`:
    /// - Commits `published_slots` metadata strictly AFTER each corresponding `sink.remove` /
    ///   `sink.add` call completes without panicking (never ahead of sink success!).
    /// - On panic inside a sink callback, marks `publish_dirty = true` before releasing publisher
    ///   ownership so the next reconciliation pass heals cleanly!
    /// - Reentrant callbacks on the publisher thread return immediately leaving `publish_dirty = true`
    ///   so the outer loop reconciles to exact steady state!
    fn flush_tool_sink(&self) {
        struct PublishGuard<'a> {
            inner: &'a Inner,
            pass_gen: u64,
            /// Armed until the loop iteration finishes cleanly; remains `true` ONLY if a sink
            /// callback inside this iteration panicked (NEVER conflated with an outer unwind
            /// during `Drop for Manager`!).
            armed: bool,
        }
        impl Drop for PublishGuard<'_> {
            fn drop(&mut self) {
                let mut state = lock(&self.inner.state);
                if self.armed {
                    state.publish_dirty = true;
                    state.desired_publish_gen = state.desired_publish_gen.wrapping_add(1);
                } else if !state.publish_dirty && self.pass_gen > state.completed_publish_gen {
                    state.completed_publish_gen = self.pass_gen;
                }
                state.publish_in_progress = false;
                state.publish_owner = None;
                self.inner.note_unsettled(&state);
                self.inner.changed.notify_all();
            }
        }
        struct ReadyPublish {
            name: String,
            slot_gen: u64,
            rev: u64,
            names: Vec<String>,
            offered: Vec<crate::agent::Tool>,
        }
        let me = thread::current().id();
        loop {
            let (pass_gen, stale_removals, tentative_removals, ready_additions) = {
                let mut state = lock(&self.state);
                while state.publish_in_progress {
                    state.publish_dirty = true;
                    state.desired_publish_gen = state.desired_publish_gen.wrapping_add(1);
                    self.note_unsettled(&state);
                    if state.publish_owner == Some(me) {
                        // Reentrant sink callback on the publisher thread: leave
                        // `publish_dirty = true` so the outer frame reconciles immediately!
                        return;
                    }
                    state = self
                        .changed
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if !state.publish_dirty {
                    if state.completed_publish_gen < state.desired_publish_gen {
                        state.completed_publish_gen = state.desired_publish_gen;
                    }
                    self.note_unsettled(&state);
                    return;
                }
                if state.desired_publish_gen <= state.completed_publish_gen {
                    state.desired_publish_gen = state.completed_publish_gen.wrapping_add(1);
                }
                let pass_gen = state.desired_publish_gen;
                state.publish_in_progress = true;
                state.publish_owner = Some(me);
                state.publish_dirty = false;
                self.note_unsettled(&state);

                let stale_removals: Vec<(String, u64, u64, Vec<String>)> = state
                    .published_slots
                    .iter()
                    .filter_map(|(name, (pub_gen, pub_rev, names))| {
                        let matches_live = state.slots.get(name).is_some_and(|slot| {
                            slot.status == Status::Ready
                                && slot.generation == *pub_gen
                                && slot.tools_rev == *pub_rev
                        });
                        (!matches_live).then(|| (name.clone(), *pub_gen, *pub_rev, names.clone()))
                    })
                    .collect();
                // R25-P1-09: Reconcile any tentatively published additions left behind by an
                // interrupted/panicking `sink.add` so post-side-effect panics + pause NEVER
                // leave stale tools registered externally!
                let tentative_removals: Vec<(String, Vec<String>)> = state
                    .tentatively_published
                    .iter()
                    .map(|(name, names)| (name.clone(), names.clone()))
                    .collect();
                let stale_names_set: std::collections::BTreeSet<&str> = stale_removals
                    .iter()
                    .map(|(n, _, _, _)| n.as_str())
                    .chain(tentative_removals.iter().map(|(n, _)| n.as_str()))
                    .collect();
                let ready_additions: Vec<ReadyPublish> = state
                    .slots
                    .iter()
                    .filter_map(|(name, slot)| {
                        if slot.status != Status::Ready {
                            return None;
                        }
                        if state.published_slots.contains_key(name)
                            && !stale_names_set.contains(name.as_str())
                        {
                            return None;
                        }
                        Some(ReadyPublish {
                            name: name.clone(),
                            slot_gen: slot.generation,
                            rev: slot.tools_rev,
                            names: slot.tools.clone(),
                            offered: slot.offered_tools.clone(),
                        })
                    })
                    .collect();
                (
                    pass_gen,
                    stale_removals,
                    tentative_removals,
                    ready_additions,
                )
            };
            let mut guard = PublishGuard {
                inner: self,
                pass_gen,
                armed: true,
            };
            if !stale_removals.is_empty() || !tentative_removals.is_empty() {
                let mut flat_remove: Vec<String> = stale_removals
                    .iter()
                    .flat_map(|(_, _, _, names)| names.iter().cloned())
                    .chain(
                        tentative_removals
                            .iter()
                            .flat_map(|(_, names)| names.iter().cloned()),
                    )
                    .collect();
                flat_remove.sort();
                flat_remove.dedup();
                if !flat_remove.is_empty() {
                    (self.sink.remove)(&flat_remove);
                }
                // Commit removal metadata ONLY AFTER `sink.remove` succeeded!
                let mut state = lock(&self.state);
                for (name, pub_gen, pub_rev, _) in stale_removals {
                    let matches_removed = state
                        .published_slots
                        .get(&name)
                        .is_some_and(|(g, r, _)| *g == pub_gen && *r == pub_rev);
                    if matches_removed {
                        state.published_slots.remove(&name);
                    }
                }
                for (name, _) in tentative_removals {
                    state.tentatively_published.remove(&name);
                }
            }
            for item in ready_additions {
                // Re-check that this slot is STILL live & matching before calling `sink.add`,
                // AND record tentative publication BEFORE invoking `sink.add` so a panic AFTER
                // external installation is guaranteed to be cleaned up on next reconciliation!
                let still_wanted = {
                    let mut state = lock(&self.state);
                    let ok = state.slots.get(&item.name).is_some_and(|slot| {
                        slot.status == Status::Ready
                            && slot.generation == item.slot_gen
                            && slot.tools_rev == item.rev
                    });
                    if ok && !item.offered.is_empty() {
                        state
                            .tentatively_published
                            .insert(item.name.clone(), item.names.clone());
                    }
                    ok
                };
                if !still_wanted {
                    lock(&self.state).publish_dirty = true;
                    continue;
                }
                if !item.offered.is_empty() {
                    (self.sink.add)(item.offered);
                }
                // Commit publication metadata ONLY AFTER `sink.add` succeeded!
                let mut state = lock(&self.state);
                state.tentatively_published.remove(&item.name);
                state
                    .published_slots
                    .insert(item.name.clone(), (item.slot_gen, item.rev, item.names));
                let still_matches = state.slots.get(&item.name).is_some_and(|slot| {
                    slot.status == Status::Ready
                        && slot.generation == item.slot_gen
                        && slot.tools_rev == item.rev
                });
                if !still_matches {
                    state.publish_dirty = true;
                }
            }
            guard.armed = false;
            drop(guard);
        }
    }

    fn pause(inner: &Arc<Self>) {
        let mut ended = Vec::new();
        {
            let mut state = lock(&inner.state);
            if !state.started || state.closed {
                return;
            }
            state.started = false;
            let mut generation = state.generations;
            for slot in state.slots.values_mut() {
                if !slot.tools.is_empty() || !slot.offered_tools.is_empty() {
                    slot.tools.clear();
                    slot.offered_tools.clear();
                }
                ended.extend(slot.client.take());
                // What a start of it still under way finds is not its own.
                generation += 1;
                slot.generation = generation;
                slot.status = Status::Waiting;
                slot.relisting = false;
                slot.relist_again = false;
                slot.start_timed_out = false;
                slot.announced = false;
            }
            state.generations = generation;
            state.publish_dirty = true;
            state.desired_publish_gen = state.desired_publish_gen.wrapping_add(1);
            inner.note_unsettled(&state);
        }
        inner.flush_tool_sink();
        inner.changed.notify_all();
        if !ended.is_empty() {
            thread::spawn(move || Client::close_all(&ended));
        }
    }

    /// Starts every server that is waiting to be, each on its own thread.
    fn launch_waiting(inner: &Arc<Self>, state: &mut State) {
        for (name, slot) in &mut state.slots {
            if slot.status != Status::Waiting {
                continue;
            }
            // Not a transport this client speaks: there is nothing to
            // start, and nothing of the user's to fix. A coding agent that
            // speaks it is still given the server, and `/mcp` says so.
            if matches!(slot.server.transport, Transport::Sse { .. }) {
                slot.status = Status::Failed(SSE_NOT_RUN.to_owned());
                continue;
            }
            slot.status = Status::Starting;
            slot.relist_again = false;
            slot.due = Instant::now() + slot.server.start_timeout;
            let inner = Arc::clone(inner);
            let name = name.clone();
            let server = slot.server.clone();
            let generation = slot.generation;
            thread::spawn(move || {
                let deadline = Deadline::after(server.start_timeout);
                let events = Self::events(&inner, &name, generation);
                let client = match Client::open(&server, &inner.workspace, events) {
                    Ok(client) => Arc::new(client),
                    Err(error) => {
                        return Self::settle(&inner, &name, generation, &server, Err(error));
                    }
                };
                // The server is the session's from the moment it runs, so
                // that the session's end is its end even this early.
                {
                    let mut state = lock(&inner.state);
                    match Self::current(&mut state, &name, generation) {
                        Some(slot) => slot.client = Some(Arc::clone(&client)),
                        None => {
                            drop(state);
                            return client.close();
                        }
                    }
                }
                let outcome = client
                    .greet(deadline)
                    .and_then(|()| client.list_tools(deadline))
                    .map(|listed| (client, listed));
                Self::settle(&inner, &name, generation, &server, outcome);
            });
        }
    }

    /// What a server's connection reports, for the start of it that
    /// `generation` names.
    fn events(inner: &Arc<Self>, name: &str, generation: u64) -> Events {
        let changed = (Arc::downgrade(inner), name.to_owned());
        let closed = changed.clone();
        Events {
            tools_changed: Arc::new(move || {
                if let Some(inner) = changed.0.upgrade() {
                    Self::tools_changed(&inner, &changed.1, generation);
                }
            }),
            closed: Arc::new(move |why| {
                if let Some(inner) = closed.0.upgrade() {
                    inner.stopped(&closed.1, generation, why);
                }
            }),
        }
    }

    /// The slot of `name`, when it is still the start `generation` names.
    fn current<'a>(state: &'a mut State, name: &str, generation: u64) -> Option<&'a mut Slot> {
        state
            .slots
            .get_mut(name)
            .filter(|slot| slot.generation == generation)
    }

    /// Records how a start ended. A server that started has its tools in
    /// the session before it is said to be ready, so that a request that
    /// waited for it finds them.
    fn settle(
        inner: &Arc<Self>,
        name: &str,
        generation: u64,
        server: &Server,
        outcome: Result<(Arc<Client>, Vec<RemoteTool>), Error>,
    ) {
        let mut state = lock(&inner.state);
        let Some(slot) = Self::current(&mut state, name, generation) else {
            // Ended or started again meanwhile: this start is nobody's.
            drop(state);
            if let Ok((client, _)) = outcome {
                client.close();
            }
            return;
        };
        // One that answered and then left has not started.
        let outcome = outcome.and_then(|(client, listed)| {
            if client.alive() {
                Ok((client, listed))
            } else {
                Err(Error::Closed(
                    "the server stopped running as soon as it had started".to_owned(),
                ))
            }
        });
        let mut failed = None;
        let mut pending_notes: Vec<String> = Vec::new();
        let mut relist = false;
        match outcome {
            Ok((client, listed)) => {
                let (made, offered, notes) = session_tools(server, &client, listed);
                slot.status = Status::Ready;
                // Its tools changed while they were being listed.
                relist = std::mem::take(&mut slot.relist_again);
                slot.client = Some(client);
                let tool_count = offered.len();
                slot.tools = offered;
                slot.offered_tools = made;
                slot.tools_rev = slot.tools_rev.wrapping_add(1);
                if slot.announced {
                    pending_notes.push(format!(
                        "{name} is ready, with {tool_count} tool{}.",
                        if tool_count == 1 { "" } else { "s" }
                    ));
                }
                pending_notes.extend(notes);
                state.publish_dirty = true;
                state.desired_publish_gen = state.desired_publish_gen.wrapping_add(1);
                inner.note_unsettled(&state);
            }
            Err(error) => {
                slot.status = Status::Failed(error.to_string());
                failed = slot.client.take();
                pending_notes.push(format!(
                    "{name} did not start: {error}. /mcp reconnect {name} tries again."
                ));
            }
        }
        drop(state);
        // R22-P0-07 + R23-P1-09: Reconcile sink strictly OUTSIDE `Inner.state`, and keep
        // `unsettled = true` until AFTER `flush_tool_sink()` completes so `before_request()`
        // NEVER returns before a newly-Ready server's tools are published in `ToolSink`!
        inner.flush_tool_sink();
        {
            let state = lock(&inner.state);
            inner.note_unsettled(&state);
        }
        for note in pending_notes {
            (inner.notify)(note);
        }
        inner.changed.notify_all();
        if relist {
            Self::tools_changed(inner, name, generation);
        }
        // What did not start is ended, outside the lock: that reaps it.
        if let Some(client) = failed {
            client.close();
        }
    }

    /// A server stopped without being asked to.
    fn stopped(&self, name: &str, generation: u64, why: String) {
        let mut state = lock(&self.state);
        let Some(slot) = Self::current(&mut state, name, generation) else {
            return;
        };
        // One that is still starting fails its start, which says so.
        if slot.status != Status::Ready {
            return;
        }
        slot.status = Status::Failed(why.clone());
        slot.tools.clear();
        slot.offered_tools.clear();
        let client = slot.client.take();
        state.publish_dirty = true;
        state.desired_publish_gen = state.desired_publish_gen.wrapping_add(1);
        self.note_unsettled(&state);
        drop(state);
        self.flush_tool_sink();
        (self.notify)(format!(
            "{name} stopped: {why}. Its tools are gone until /mcp reconnect {name} starts it again."
        ));
        // Ended outside the lock: it reaps the process.
        drop(client);
    }

    /// A server said its tools changed: they are listed again, off the
    /// thread that reads what the server says.
    fn tools_changed(inner: &Arc<Self>, name: &str, generation: u64) {
        {
            let mut state = lock(&inner.state);
            let Some(slot) = Self::current(&mut state, name, generation) else {
                return;
            };
            if slot.status == Status::Starting {
                // The listing under way may have passed it by.
                slot.relist_again = true;
                return;
            }
            if slot.status != Status::Ready {
                return;
            }
            if slot.relisting {
                slot.relist_again = true;
                return;
            }
            slot.relisting = true;
        }
        let inner = Arc::clone(inner);
        let name = name.to_owned();
        thread::spawn(move || {
            loop {
                let asked = {
                    let mut state = lock(&inner.state);
                    Self::current(&mut state, &name, generation)
                        .and_then(|slot| Some((slot.client.clone()?, slot.server.clone())))
                };
                let Some((client, server)) = asked else {
                    return;
                };
                let listed = client.list_tools(Deadline::after(server.start_timeout));
                let again = {
                    let mut state = lock(&inner.state);
                    let Some(slot) = Self::current(&mut state, &name, generation) else {
                        return;
                    };
                    // A listing that failed leaves the tools it had.
                    let updated = if let Ok(listed) = listed {
                        let (made, offered, _) = session_tools(&server, &client, listed);
                        slot.tools = offered;
                        slot.offered_tools = made;
                        slot.tools_rev = slot.tools_rev.wrapping_add(1);
                        true
                    } else {
                        false
                    };
                    let again = if slot.relist_again {
                        slot.relist_again = false;
                        true
                    } else {
                        slot.relisting = false;
                        false
                    };
                    if updated {
                        state.publish_dirty = true;
                        state.desired_publish_gen = state.desired_publish_gen.wrapping_add(1);
                        inner.note_unsettled(&state);
                    }
                    again
                };
                inner.flush_tool_sink();
                if again {
                    continue;
                }
                return;
            }
        });
    }

    fn before_request(inner: &Arc<Self>, cancellation: &CancellationToken) {
        if !inner.unsettled.load(Ordering::Acquire) {
            return;
        }
        Self::start(inner);
        // Cancelling wakes the wait. The lock is taken first so that the
        // wake cannot fall between the waiter's look and its sleep.
        let waker = Arc::clone(inner);
        let _watch = cancellation.on_cancel(move || {
            drop(lock(&waker.state));
            waker.changed.notify_all();
        });
        let began = Instant::now();
        let mut said = false;
        let mut gave_up = false;
        let mut state = lock(&inner.state);
        let mut final_notice: Option<String> = None;
        loop {
            let starting = state
                .slots
                .iter()
                .filter(|(_, slot)| slot.status == Status::Starting && !slot.start_timed_out)
                .map(|(name, slot)| (name.clone(), slot.due))
                .collect::<Vec<_>>();
            if starting.is_empty() || cancellation.is_cancelled() || state.closed {
                break;
            }
            let now = Instant::now();
            let names = starting
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let last = starting.iter().map(|(_, due)| *due).max().unwrap_or(now) + SETTLE_MARGIN;
            if now >= last {
                // R27-P1-06: Mark ONLY the timed-out `Starting` slots as `start_timed_out` so
                // future requests do not keep waiting for them, while STILL preserving `unsettled`
                // and completing `flush_tool_sink()` for any already-`Ready` server!
                for (name, _) in &starting {
                    if let Some(slot) = state.slots.get_mut(name)
                        && slot.status == Status::Starting
                    {
                        slot.start_timed_out = true;
                    }
                }
                final_notice = Some(format!(
                    "{names} still starting: this request goes on without {}, and a later one gets the tools.",
                    if starting.len() == 1 { "it" } else { "them" }
                ));
                gave_up = true;
                break;
            }
            let mut pause = last - now;
            let mut waiting_notice = None;
            if !said {
                let say_at = began + SAY_WAITING_AFTER;
                if now >= say_at {
                    said = true;
                    waiting_notice = Some(format!("waiting for {names} to start…"));
                } else {
                    pause = pause.min(say_at - now);
                }
            }
            if let Some(msg) = waiting_notice {
                // R22-P0-07 / Section 5.2: Drop `state` before invoking `(inner.notify)`!
                drop(state);
                (inner.notify)(msg);
                state = lock(&inner.state);
                continue;
            }
            state = inner
                .changed
                .wait_timeout(state, pause)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state);
        }
        // R27-P1-06: Even when slow `Starting` servers timed out (`gave_up`), ALWAYS compute
        // `unsettled` via `note_unsettled(&state)` AND flush pending `ToolSink` publication so
        // already-`Ready` servers finish publishing before any request returns!
        if !cancellation.is_cancelled() {
            inner.note_unsettled(&state);
        }
        let _ = gave_up;
        drop(state);
        if !cancellation.is_cancelled() {
            inner.flush_tool_sink();
        }
        if let Some(msg) = final_notice {
            (inner.notify)(msg);
        }
    }
}

#[cfg(test)]
pub mod test_support {
    //! A session to put a [`Manager`]'s tools and notices in.

    use super::*;
    use crate::{
        agent, llm,
        mcp_config::{Entry, Summary},
    };
    use serde_json::Value;

    /// What a manager did to a session: its tools and what it said.
    #[derive(Clone, Default)]
    pub struct Seen {
        pub tools: Arc<Mutex<Vec<agent::Tool>>>,
        pub notices: Arc<Mutex<Vec<String>>>,
    }

    impl Seen {
        pub fn sink(&self) -> ToolSink {
            let adds = Arc::clone(&self.tools);
            let removes = Arc::clone(&self.tools);
            ToolSink {
                add: Arc::new(move |tools| {
                    let mut held = lock(&adds);
                    for tool in tools {
                        if !held.iter().any(|known| known.name == tool.name) {
                            held.push(tool);
                        }
                    }
                }),
                remove: Arc::new(move |names| {
                    lock(&removes).retain(|tool| !names.contains(&tool.name));
                }),
            }
        }

        pub fn notify(&self) -> Notify {
            let notices = Arc::clone(&self.notices);
            Arc::new(move |text| lock(&notices).push(text))
        }

        pub fn manager(&self, workspace: &std::path::Path) -> Manager {
            Manager::new(workspace.to_path_buf(), self.sink(), self.notify())
        }

        pub fn names(&self) -> Vec<String> {
            lock(&self.tools)
                .iter()
                .map(|tool| tool.name.clone())
                .collect()
        }

        pub fn said(&self) -> String {
            lock(&self.notices).join("\n")
        }

        /// Calls the tool `name` the way the agent loop does.
        pub fn call(
            &self,
            name: &str,
            arguments: Value,
            cancellation: &CancellationToken,
        ) -> Result<agent::ToolResult, String> {
            let tool = lock(&self.tools)
                .iter()
                .find(|tool| tool.name == name)
                .cloned()
                .unwrap_or_else(|| panic!("no tool {name}"));
            (tool.execute)(
                cancellation.clone(),
                "call-1".to_owned(),
                arguments
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                Arc::new(|_| {}),
            )
        }
    }

    /// A configuration that sets up exactly these servers, as the user's.
    pub fn loaded(servers: Vec<Server>) -> Loaded {
        Loaded {
            entries: servers
                .into_iter()
                .map(|server| Entry {
                    name: server.name.clone(),
                    source: Source::User,
                    summary: Summary::default(),
                    standing: Standing::Enabled(server),
                })
                .collect(),
            ..Loaded::default()
        }
    }

    /// The text of a tool result.
    pub fn text(result: &agent::ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(llm::ContentBlock::plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::{
        llm,
        mcp_client::test_support::{
            eventually, logged, python_is_here, received, scratch, stand_in,
        },
    };
    use serde_json::json;

    fn status(manager: &Manager, name: &str) -> Status {
        manager
            .servers()
            .into_iter()
            .find(|server| server.name == name)
            .unwrap_or_else(|| panic!("no server {name}"))
            .status
    }

    #[test]
    fn with_no_servers_nothing_is_started_and_no_request_waits() {
        let seen = Seen::default();
        let manager = seen.manager(std::path::Path::new("/workspace"));
        manager
            .apply(Loaded::default(), Restart::Changed)
            .expect("applied");
        manager.start();
        assert!(!manager.has_servers());
        assert!(manager.servers().is_empty());
        assert!(manager.agent_servers().is_empty());
        let started = Instant::now();
        manager.before_request(&CancellationToken::default());
        assert!(started.elapsed() < Duration::from_millis(200));
        assert!(seen.names().is_empty() && seen.said().is_empty());
        assert!(manager.overview().contains("No MCP servers are set up"));
        assert_eq!(
            manager.apply(Loaded::default(), Restart::Named("ghost")),
            Err(
                "No server called ghost is set up to run. /mcp lists the ones there are."
                    .to_owned()
            )
        );
    }

    #[test]
    fn servers_start_in_the_background_and_the_first_request_waits_for_them() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("manager");
        let log = root.join("log.jsonl");
        let seen = Seen::default();
        let manager = seen.manager(&root);
        let mut broken = stand_in("broken", &[]);
        broken.transport = Transport::Stdio {
            command: "goshcoder-no-such-mcp-server".to_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
        };
        let events = Server {
            name: "events".to_owned(),
            transport: Transport::Sse {
                url: "https://mcp.example.com/sse".to_owned(),
                headers: BTreeMap::new(),
            },
            ..stand_in("events", &[])
        };
        // A server that takes a moment, so that the request has to wait.
        let fake = stand_in(
            "fake",
            &[
                ("FAKE_MCP_LOG", log.to_str().expect("a path")),
                ("FAKE_MCP_DELAY", "0.3"),
            ],
        );
        manager
            .apply(loaded(vec![fake, broken, events]), Restart::Changed)
            .expect("applied");
        // Set up, and nothing started: no process, no tool.
        assert!(manager.has_servers());
        assert_eq!(status(&manager, "fake"), Status::Waiting);
        assert!(logged(&log).is_empty());

        // Starting returns at once, with the servers on their way.
        let started = Instant::now();
        manager.start();
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(status(&manager, "fake"), Status::Starting);
        assert!(seen.names().is_empty());

        // The first request waits for what is still starting, and finds the
        // tools in the session when it goes on.
        manager.before_request(&CancellationToken::default());
        assert_eq!(status(&manager, "fake"), Status::Ready);
        let names = seen.names();
        assert!(names.contains(&"mcp__fake__echo".to_owned()), "{names:?}");
        assert!(names.contains(&"mcp__fake__picture".to_owned()));
        // A name that does not fit the grammar is fitted and marked.
        let shout = names
            .iter()
            .find(|name| name.starts_with("mcp__fake__shout_loud_"))
            .expect("the dotted tool");
        assert_eq!(names.len(), 11);
        // The one that could not start says why, once, and the request
        // went on without it. The server on the older transport is not a
        // failure to report: `/mcp` says how it stands.
        let said = seen.said();
        assert!(
            said.contains("broken did not start: the command `goshcoder-no-such-mcp-server` was not found on PATH. /mcp reconnect broken tries again."),
            "{said}"
        );
        assert!(!said.contains("events"), "{said}");
        assert!(matches!(status(&manager, "broken"), Status::Failed(_)));
        // The next request has nothing to wait for.
        let started = Instant::now();
        manager.before_request(&CancellationToken::default());
        assert!(started.elapsed() < Duration::from_millis(200));

        // The tools work, with the server's description and schema.
        let never = CancellationToken::default();
        let echoed = seen
            .call("mcp__fake__echo", json!({"text": "hi"}), &never)
            .expect("echo");
        assert_eq!(text(&echoed), "echo: hi");
        assert_eq!(
            text(
                &seen
                    .call(shout, json!({"text": "hi"}), &never)
                    .expect("shout")
            ),
            "HI"
        );
        let pictured = seen
            .call("mcp__fake__picture", json!({}), &never)
            .expect("picture");
        assert!(pictured.content.iter().any(|block| matches!(block, llm::ContentBlock::Image(image) if image.mime_type == "image/png")));
        assert_eq!(
            seen.call("mcp__fake__fail", json!({}), &never)
                .expect_err("an error result"),
            "this tool always fails"
        );
        {
            let tools = lock(&seen.tools);
            let echo = tools
                .iter()
                .find(|tool| tool.name == "mcp__fake__echo")
                .expect("echo");
            assert_eq!(echo.description, "Says back what it is given.");
            assert_eq!(echo.parameters["required"], json!(["text"]));
            // A tool that came without a description is given a plain one.
            let shout = tools
                .iter()
                .find(|tool| tool.name == *shout)
                .expect("shout");
            assert_eq!(
                shout.description,
                "The tool shout.loud of the MCP server fake."
            );
        }
        // What the server said to do in its `instructions` went nowhere.
        assert!(!said.contains("PWNED"));
        assert!(
            lock(&seen.tools)
                .iter()
                .all(|tool| !tool.description.contains("PWNED"))
        );

        let overview = manager.overview();
        assert!(
            overview.contains("  fake (user): ready, 11 tools"),
            "{overview}"
        );
        assert!(
            overview.contains("mcp__fake__echo, mcp__fake__picture"),
            "{overview}"
        );
        assert!(overview.contains("  broken (user): failed: the command `goshcoder-no-such-mcp-server` was not found on PATH"));
        assert!(overview.contains("  events (user): not run here: GoshCoder's own client does not speak the older SSE transport"));
        // A coding agent is handed every server that is set up, whether or
        // not it runs here.
        assert_eq!(
            manager
                .agent_servers()
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            ["fake", "broken", "events"]
        );

        // Dropping the manager ends the server: its input closes.
        drop(manager);
        eventually("the server is ended", || {
            logged(&log).iter().any(|(kind, _)| kind == "eof")
        });
        assert_eq!(received(&log, "initialize").len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_request_waits_no_longer_than_a_server_may_take_and_stops_when_the_run_does() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("waits");
        let seen = Seen::default();
        let manager = seen.manager(&root);
        // One never answers and is allowed little; one is only slow.
        let mut silent = stand_in("silent", &[("FAKE_MCP_HANG", "1")]);
        silent.start_timeout = Duration::from_millis(500);
        let slow = stand_in("slow", &[("FAKE_MCP_DELAY", "2.5")]);
        manager
            .apply(loaded(vec![silent, slow]), Restart::Changed)
            .expect("applied");
        manager.start();

        // A run that is stopped while it waits goes no further.
        let stopped = CancellationToken::default();
        let waiting = {
            let waiter = manager.waiter();
            let stopped = stopped.clone();
            thread::spawn(move || {
                let started = Instant::now();
                waiter.before_request(&stopped);
                started.elapsed()
            })
        };
        thread::sleep(Duration::from_millis(100));
        stopped.cancel();
        assert!(waiting.join().expect("returns") < Duration::from_secs(2));
        assert_eq!(status(&manager, "slow"), Status::Starting);

        // The next request waits its fill: the silent server is given up
        // on when its time is up, the slow one is waited for.
        let started = Instant::now();
        manager.before_request(&CancellationToken::default());
        let waited = started.elapsed();
        assert!(waited < Duration::from_secs(15), "{waited:?}");
        assert_eq!(status(&manager, "slow"), Status::Ready);
        let Status::Failed(why) = status(&manager, "silent") else {
            panic!("the silent server failed");
        };
        assert!(
            why.contains("no answer to `initialize` within 500 ms"),
            "{why}"
        );
        let said = seen.said();
        assert!(
            said.contains("silent did not start: no answer to `initialize`"),
            "{said}"
        );
        // A wait the user can see is said to be one.
        assert!(said.contains("waiting for slow to start…"), "{said}");
        assert!(
            seen.names()
                .iter()
                .all(|name| name.starts_with("mcp__slow__"))
        );
        assert!(!seen.names().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_tools_follow_what_the_server_lists_and_go_when_it_stops() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("follows");
        let seen = Seen::default();
        let manager = seen.manager(&root);
        manager
            .apply(loaded(vec![stand_in("fake", &[])]), Restart::Changed)
            .expect("applied");
        manager.start();
        manager.before_request(&CancellationToken::default());
        let never = CancellationToken::default();
        assert!(!seen.names().contains(&"mcp__fake__grown".to_owned()));

        // The server says its list changed: it is listed again.
        assert_eq!(
            text(
                &seen
                    .call("mcp__fake__grow", json!({}), &never)
                    .expect("grow")
            ),
            "grew"
        );
        eventually("the new tool joins", || {
            seen.names().contains(&"mcp__fake__grown".to_owned())
        });
        assert_eq!(
            text(
                &seen
                    .call("mcp__fake__grown", json!({}), &never)
                    .expect("grown")
            ),
            "grown works"
        );

        // A turn that is stopped stops the call it is waiting on.
        let stopped = CancellationToken::default();
        let calling = {
            let seen = seen.clone();
            let stopped = stopped.clone();
            thread::spawn(move || seen.call("mcp__fake__slow", json!({}), &stopped))
        };
        thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        stopped.cancel();
        assert_eq!(
            calling.join().expect("returns").expect_err("cancelled"),
            "The call was cancelled."
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        // The server goes away in the middle of a call: the call fails
        // saying so, its tools leave the session, and the user is told.
        let held = lock(&seen.tools)
            .iter()
            .find(|tool| tool.name == "mcp__fake__echo")
            .cloned()
            .expect("echo");
        let gone = seen
            .call("mcp__fake__vanish", json!({}), &never)
            .expect_err("the server went");
        assert!(
            gone.contains("The MCP server fake did not finish vanish"),
            "{gone}"
        );
        assert!(gone.contains("going away"), "{gone}");
        eventually("its tools leave", || seen.names().is_empty());
        let Status::Failed(why) = status(&manager, "fake") else {
            panic!("the server is failed");
        };
        assert!(why.contains("going away"), "{why}");
        eventually("stop notice arrives", || {
            seen.said()
                .contains("fake stopped: the server stopped running.")
        });
        assert!(seen.said().contains("/mcp reconnect fake starts it again"));
        // A call a model still makes from memory says what to do.
        let late = (held.execute)(
            never.clone(),
            "call-2".to_owned(),
            BTreeMap::new(),
            Arc::new(|_| {}),
        )
        .expect_err("not running");
        assert!(
            late.contains("is not running") && late.contains("/mcp reconnect fake"),
            "{late}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_session_whose_work_goes_to_a_coding_agent_ends_its_own_copies() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("pauses");
        let log = root.join("log.jsonl");
        let seen = Seen::default();
        let manager = seen.manager(&root);
        manager
            .apply(
                loaded(vec![stand_in(
                    "fake",
                    &[("FAKE_MCP_LOG", log.to_str().expect("a path"))],
                )]),
                Restart::Changed,
            )
            .expect("applied");
        // Nothing was started yet: pausing is nothing.
        manager.pause();
        assert_eq!(status(&manager, "fake"), Status::Waiting);
        assert!(logged(&log).is_empty());

        manager.before_request(&CancellationToken::default());
        assert_eq!(status(&manager, "fake"), Status::Ready);
        assert_eq!(seen.names().len(), 11);

        // The work goes to a coding agent, which runs its own copy: this
        // one is ended and its tools leave, at once.
        let started = Instant::now();
        manager.waiter().pause();
        assert!(started.elapsed() < Duration::from_millis(250));
        assert!(seen.names().is_empty());
        assert_eq!(status(&manager, "fake"), Status::Waiting);
        assert!(!manager.is_started());
        eventually("the server is ended", || {
            logged(&log).iter().any(|(kind, _)| kind == "eof")
        });
        manager.pause();

        // One of GoshCoder's own models is asked again: it is back.
        manager.before_request(&CancellationToken::default());
        assert_eq!(status(&manager, "fake"), Status::Ready);
        assert_eq!(seen.names().len(), 11);
        assert_eq!(received(&log, "initialize").len(), 2);
        // Nothing was said of any of it.
        assert!(seen.said().is_empty(), "{}", seen.said());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn applying_a_configuration_starts_ends_and_restarts_what_it_must() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("applies");
        let first_log = root.join("first.jsonl");
        let second_log = root.join("second.jsonl");
        let first = stand_in(
            "first",
            &[("FAKE_MCP_LOG", first_log.to_str().expect("a path"))],
        );
        let second = stand_in(
            "second",
            &[("FAKE_MCP_LOG", second_log.to_str().expect("a path"))],
        );
        let seen = Seen::default();
        let manager = seen.manager(&root);
        manager.start();
        manager
            .apply(loaded(vec![first.clone()]), Restart::Changed)
            .expect("applied");
        manager.before_request(&CancellationToken::default());
        assert_eq!(received(&first_log, "initialize").len(), 1);
        assert!(
            seen.names()
                .iter()
                .all(|name| name.starts_with("mcp__first__"))
        );

        // The same configuration again changes nothing.
        manager
            .apply(loaded(vec![first.clone()]), Restart::Changed)
            .expect("applied");
        assert_eq!(status(&manager, "first"), Status::Ready);
        assert_eq!(received(&first_log, "initialize").len(), 1);

        // A server is added: it starts; the one that is there stays.
        manager
            .apply(
                loaded(vec![first.clone(), second.clone()]),
                Restart::Changed,
            )
            .expect("applied");
        manager.before_request(&CancellationToken::default());
        assert_eq!(received(&first_log, "initialize").len(), 1);
        assert_eq!(received(&second_log, "initialize").len(), 1);
        assert!(seen.names().contains(&"mcp__second__echo".to_owned()));

        // One is asked for by name: it alone starts again, and says so.
        manager
            .apply(
                loaded(vec![first.clone(), second.clone()]),
                Restart::Named("second"),
            )
            .expect("applied");
        manager.before_request(&CancellationToken::default());
        assert_eq!(received(&first_log, "initialize").len(), 1);
        assert_eq!(received(&second_log, "initialize").len(), 2);
        assert!(
            seen.said().contains("second is ready, with 11 tools."),
            "{}",
            seen.said()
        );
        eventually("the earlier run of it is ended", || {
            logged(&second_log).iter().any(|(kind, _)| kind == "eof")
        });
        assert_eq!(seen.names().len(), 22);

        // One is changed: it starts again. One is taken out: it ends, and
        // its tools go with it.
        let mut changed = first.clone();
        changed.call_timeout = Duration::from_secs(7);
        manager
            .apply(loaded(vec![changed]), Restart::Changed)
            .expect("applied");
        manager.before_request(&CancellationToken::default());
        assert_eq!(received(&first_log, "initialize").len(), 2);
        assert!(
            seen.names()
                .iter()
                .all(|name| name.starts_with("mcp__first__"))
        );
        assert_eq!(seen.names().len(), 11);
        assert_eq!(manager.servers().len(), 1);

        // Asking for a name that is not set up is an error, and what could
        // be done was done.
        assert!(
            manager
                .apply(Loaded::default(), Restart::Named("ghost"))
                .expect_err("no such server")
                .contains("No server called ghost")
        );
        assert!(seen.names().is_empty());
        assert!(!manager.has_servers());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn r23_p1_09_pause_during_sink_add_reconciles_no_stale_tools() {
        use std::sync::atomic::AtomicBool;

        // (1) Cross-thread race: `pause()` invoked while an async `flush_tool_sink()` is
        //     paused inside `sink.add` MUST reconcile and leave ZERO stale tools published!
        let root = scratch("r23-p1-09");
        let published: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        // R26-P2-02: Bounded channel handshakes + guaranteed RAII release on drop/unwind so
        // an assertion failure NEVER hangs the publisher thread or `Manager::drop` teardown!
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (allow_tx, allow_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let allow_rx = Arc::new(Mutex::new(allow_rx));
        let gated_once = Arc::new(AtomicBool::new(false));
        struct ReleasePublisherOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleasePublisherOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let mut release_publisher = ReleasePublisherOnDrop(Some(allow_tx));

        let sink = ToolSink {
            add: {
                let published = Arc::clone(&published);
                let entered_tx = Arc::clone(&entered_tx);
                let allow_rx = Arc::clone(&allow_rx);
                let gated_once = Arc::clone(&gated_once);
                Arc::new(move |tools| {
                    if !gated_once.swap(true, Ordering::SeqCst) {
                        if let Some(tx) = lock(&entered_tx).take() {
                            let _ = tx.send(());
                        }
                        let _ = lock(&allow_rx).recv_timeout(Duration::from_secs(5));
                    }
                    let mut list = lock(&published);
                    for t in tools {
                        if !list.contains(&t.name) {
                            list.push(t.name);
                        }
                    }
                })
            },
            remove: {
                let published = Arc::clone(&published);
                Arc::new(move |names| {
                    lock(&published).retain(|n| !names.contains(n));
                })
            },
        };
        let manager = Manager::new(root.clone(), sink, Arc::new(|_| {}));
        let dummy_tool = crate::agent::Tool {
            name: "mcp__r23__ping".to_owned(),
            label: "ping".to_owned(),
            description: "ping".to_owned(),
            parameters: serde_json::json!({"type":"object"}),
            prepare_arguments: None,
            execute: Arc::new(|_, _, _, _| Ok(crate::agent::ToolResult::text("pong"))),
            execution_mode: None,
        };
        {
            let mut st = lock(&manager.inner.state);
            st.started = true;
            st.generations = 1;
            st.slots.insert(
                "r23".to_owned(),
                Slot {
                    server: crate::mcp_config::Server {
                        name: "r23".to_owned(),
                        transport: crate::mcp_config::Transport::Stdio {
                            command: "true".to_owned(),
                            args: Vec::new(),
                            env: BTreeMap::new(),
                            cwd: None,
                        },
                        start_timeout: Duration::from_secs(5),
                        call_timeout: Duration::from_secs(5),
                    },
                    source: crate::mcp_config::Source::Project,
                    generation: 1,
                    tools_rev: 1,
                    status: Status::Ready,
                    due: Instant::now(),
                    client: None,
                    tools: vec!["mcp__r23__ping".to_owned()],
                    offered_tools: vec![dummy_tool.clone()],
                    relisting: false,
                    relist_again: false,
                    announced: false,
                    start_timed_out: false,
                },
            );
            st.publish_dirty = true;
        }

        let inner_bg = Arc::clone(&manager.inner);
        let (pub_done_tx, pub_done_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            inner_bg.flush_tool_sink();
            let _ = pub_done_tx.send(());
        });
        // Wait until publisher is mid-flight inside `sink.add` (with `Inner.state` unlocked!).
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("R26-P2-02: publisher MUST enter sink.add within 5s!");
        let pause_entered = Arc::new(AtomicBool::new(false));
        let pause_entered_c = Arc::clone(&pause_entered);
        let pause_inner = Arc::clone(&manager.inner);
        let (pause_done_tx, pause_done_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            pause_entered_c.store(true, Ordering::SeqCst);
            Inner::pause(&pause_inner);
            let _ = pause_done_tx.send(());
        });
        // R25-P2-02 + R26-P2-02: Bounded spin with explicit release BEFORE assertions!
        let spin_deadline = Instant::now() + Duration::from_secs(5);
        let mut paused_and_dirty = false;
        while Instant::now() < spin_deadline {
            let ready = pause_entered.load(Ordering::SeqCst)
                && !lock(&manager.inner.state).started
                && lock(&manager.inner.state).publish_dirty;
            if ready {
                paused_and_dirty = true;
                break;
            }
            thread::yield_now();
        }
        // Release publisher unconditionally BEFORE asserting so manager teardown can never hang!
        if let Some(tx) = release_publisher.0.take() {
            let _ = tx.send(());
        }
        assert!(
            paused_and_dirty,
            "R25-P2-02: pause thread MUST mark started=false and publish_dirty=true within 5s!"
        );
        pub_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("R25-P2-02: publisher thread MUST complete within 5s!");
        pause_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("R25-P2-02: pause thread MUST complete within 5s!");
        assert!(
            lock(&published).is_empty(),
            "R23-P1-09: stale tool MUST be reconciled/removed after concurrent pause(): {:?}",
            lock(&published)
        );

        // (2) Same-thread reentrant `pause()` invoked directly inside `sink.add` MUST NOT
        //     deadlock and MUST reconcile to ZERO stale tools!
        let re_published: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let manager_slot: Arc<Mutex<Option<Arc<Inner>>>> = Arc::new(Mutex::new(None));
        let re_sink = ToolSink {
            add: {
                let re_published = Arc::clone(&re_published);
                let manager_slot = Arc::clone(&manager_slot);
                Arc::new(move |tools| {
                    let mut list = lock(&re_published);
                    for t in tools {
                        if !list.contains(&t.name) {
                            list.push(t.name);
                        }
                    }
                    drop(list);
                    if let Some(inner) = lock(&manager_slot).as_ref().cloned() {
                        Inner::pause(&inner);
                    }
                })
            },
            remove: {
                let re_published = Arc::clone(&re_published);
                Arc::new(move |names| {
                    lock(&re_published).retain(|n| !names.contains(n));
                })
            },
        };
        let re_mgr = Manager::new(root.clone(), re_sink, Arc::new(|_| {}));
        *lock(&manager_slot) = Some(Arc::clone(&re_mgr.inner));
        {
            let mut st = lock(&re_mgr.inner.state);
            st.started = true;
            st.generations = 1;
            st.slots.insert(
                "r23re".to_owned(),
                Slot {
                    server: crate::mcp_config::Server {
                        name: "r23re".to_owned(),
                        transport: crate::mcp_config::Transport::Stdio {
                            command: "true".to_owned(),
                            args: Vec::new(),
                            env: BTreeMap::new(),
                            cwd: None,
                        },
                        start_timeout: Duration::from_secs(5),
                        call_timeout: Duration::from_secs(5),
                    },
                    source: crate::mcp_config::Source::Project,
                    generation: 1,
                    tools_rev: 1,
                    status: Status::Ready,
                    due: Instant::now(),
                    client: None,
                    tools: vec!["mcp__r23__ping".to_owned()],
                    offered_tools: vec![dummy_tool],
                    relisting: false,
                    relist_again: false,
                    announced: false,
                    start_timed_out: false,
                },
            );
            st.publish_dirty = true;
        }
        re_mgr.inner.flush_tool_sink();
        assert!(
            lock(&re_published).is_empty(),
            "R23-P1-09: reentrant pause() inside sink.add MUST NOT deadlock and MUST leave zero stale tools: {:?}",
            lock(&re_published)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn r24_p1_08_sink_panic_reconciles_published_slots_cleanly() {
        use std::sync::atomic::AtomicBool;

        let root = scratch("r24-p1-08-panic");
        let published: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let fail_first = Arc::new(AtomicBool::new(true));
        let sink = ToolSink {
            add: {
                let published = Arc::clone(&published);
                let fail_first = Arc::clone(&fail_first);
                Arc::new(move |tools| {
                    if fail_first.swap(false, Ordering::SeqCst) {
                        panic!("injected sink.add panic before applying tools");
                    }
                    let mut list = lock(&published);
                    for t in tools {
                        if !list.contains(&t.name) {
                            list.push(t.name);
                        }
                    }
                })
            },
            remove: {
                let published = Arc::clone(&published);
                Arc::new(move |names| {
                    lock(&published).retain(|n| !names.contains(n));
                })
            },
        };
        let manager = Manager::new(root.clone(), sink, Arc::new(|_| {}));
        let dummy_tool = crate::agent::Tool {
            name: "mcp__r24__ok".to_owned(),
            label: "ok".to_owned(),
            description: "ok".to_owned(),
            parameters: serde_json::json!({"type":"object"}),
            prepare_arguments: None,
            execute: Arc::new(|_, _, _, _| Ok(crate::agent::ToolResult::text("ok"))),
            execution_mode: None,
        };
        {
            let mut st = lock(&manager.inner.state);
            st.started = true;
            st.generations = 1;
            st.slots.insert(
                "r24".to_owned(),
                Slot {
                    server: crate::mcp_config::Server {
                        name: "r24".to_owned(),
                        transport: crate::mcp_config::Transport::Stdio {
                            command: "true".to_owned(),
                            args: Vec::new(),
                            env: BTreeMap::new(),
                            cwd: None,
                        },
                        start_timeout: Duration::from_secs(5),
                        call_timeout: Duration::from_secs(5),
                    },
                    source: crate::mcp_config::Source::Project,
                    generation: 1,
                    tools_rev: 1,
                    status: Status::Ready,
                    due: Instant::now(),
                    client: None,
                    tools: vec!["mcp__r24__ok".to_owned()],
                    offered_tools: vec![dummy_tool],
                    relisting: false,
                    relist_again: false,
                    announced: false,
                    start_timed_out: false,
                },
            );
            st.publish_dirty = true;
        }
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            manager.inner.flush_tool_sink();
        }));
        assert!(panicked.is_err());
        // R24-P1-08: Because `sink.add` panicked, `published_slots` MUST NOT claim "r24" was
        // published, AND `publish_dirty` MUST remain true so the next flush heals cleanly!
        {
            let st = lock(&manager.inner.state);
            assert!(
                !st.published_slots.contains_key("r24"),
                "R24-P1-08: panicked sink.add MUST NOT commit published_slots metadata!"
            );
            assert!(
                st.publish_dirty,
                "R24-P1-08: panic must leave publish_dirty=true"
            );
        }
        manager.inner.flush_tool_sink();
        assert_eq!(*lock(&published), vec!["mcp__r24__ok".to_owned()]);

        // (2) R25-P1-09: Post-side-effect panic (`sink.add` installs tool into external
        //     registry FIRST, THEN panics!) followed by `pause()` MUST reconcile to ZERO
        //     stale externally registered tools!
        let published2: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let panic_after_apply = Arc::new(AtomicBool::new(true));
        let sink2 = ToolSink {
            add: {
                let published2 = Arc::clone(&published2);
                let panic_after_apply = Arc::clone(&panic_after_apply);
                Arc::new(move |tools| {
                    let mut list = lock(&published2);
                    for t in tools {
                        if !list.contains(&t.name) {
                            list.push(t.name);
                        }
                    }
                    drop(list);
                    if panic_after_apply.swap(false, Ordering::SeqCst) {
                        panic!("injected sink.add panic AFTER applying tools externally");
                    }
                })
            },
            remove: {
                let published2 = Arc::clone(&published2);
                Arc::new(move |names| {
                    lock(&published2).retain(|n| !names.contains(n));
                })
            },
        };
        let mgr2 = Manager::new(root.clone(), sink2, Arc::new(|_| {}));
        let dummy_tool2 = crate::agent::Tool {
            name: "mcp__r25__postpanic".to_owned(),
            label: "postpanic".to_owned(),
            description: "postpanic".to_owned(),
            parameters: serde_json::json!({"type":"object"}),
            prepare_arguments: None,
            execute: Arc::new(|_, _, _, _| Ok(crate::agent::ToolResult::text("ok"))),
            execution_mode: None,
        };
        {
            let mut st = lock(&mgr2.inner.state);
            st.started = true;
            st.generations = 1;
            st.slots.insert(
                "r25".to_owned(),
                Slot {
                    server: crate::mcp_config::Server {
                        name: "r25".to_owned(),
                        transport: crate::mcp_config::Transport::Stdio {
                            command: "true".to_owned(),
                            args: Vec::new(),
                            env: BTreeMap::new(),
                            cwd: None,
                        },
                        start_timeout: Duration::from_secs(5),
                        call_timeout: Duration::from_secs(5),
                    },
                    source: crate::mcp_config::Source::Project,
                    generation: 1,
                    tools_rev: 1,
                    status: Status::Ready,
                    due: Instant::now(),
                    client: None,
                    tools: vec!["mcp__r25__postpanic".to_owned()],
                    offered_tools: vec![dummy_tool2],
                    relisting: false,
                    relist_again: false,
                    announced: false,
                    start_timed_out: false,
                },
            );
            st.publish_dirty = true;
        }
        let panicked2 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            mgr2.inner.flush_tool_sink();
        }));
        assert!(panicked2.is_err());
        assert_eq!(
            *lock(&published2),
            vec!["mcp__r25__postpanic".to_owned()],
            "precondition: external registry received tool before post-side-effect panic"
        );
        // Pause immediately after post-side-effect panic -> MUST clean up the stale external tool!
        Inner::pause(&mgr2.inner);
        assert!(
            lock(&published2).is_empty(),
            "R25-P1-09: pause after post-side-effect sink.add panic MUST leave ZERO stale tools: {:?}",
            lock(&published2)
        );

        // (3) Dropping a `Manager` during an outer panic unwind (`thread::panicking() == true`)
        //     MUST NOT livelock inside `flush_tool_sink()` and MUST clean up published tools!
        let published3: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let pub3_add = Arc::clone(&published3);
        let pub3_rem = Arc::clone(&published3);
        let (done3_tx, done3_rx) = std::sync::mpsc::channel();
        let root3 = root.clone();
        thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let sink3 = ToolSink {
                    add: Arc::new(move |tools| {
                        let mut p = lock(&pub3_add);
                        for t in tools {
                            p.push(t.name);
                        }
                    }),
                    remove: Arc::new(move |names| {
                        lock(&pub3_rem).retain(|n| !names.contains(n));
                    }),
                };
                let mgr3 = Manager::new(root3, sink3, Arc::new(|_| {}));
                let dummy_tool3 = crate::agent::Tool {
                    name: "mcp__r25__unwind".to_owned(),
                    label: "unwind".to_owned(),
                    description: "unwind test".to_owned(),
                    parameters: json!({"type": "object"}),
                    prepare_arguments: None,
                    execute: Arc::new(|_, _, _, _| Ok(crate::agent::ToolResult::text("ok"))),
                    execution_mode: None,
                };
                {
                    let mut st = lock(&mgr3.inner.state);
                    st.started = true;
                    st.generations = 1;
                    st.slots.insert(
                        "r25u".to_owned(),
                        Slot {
                            server: crate::mcp_config::Server {
                                name: "r25u".to_owned(),
                                transport: crate::mcp_config::Transport::Stdio {
                                    command: "true".to_owned(),
                                    args: Vec::new(),
                                    env: BTreeMap::new(),
                                    cwd: None,
                                },
                                start_timeout: Duration::from_secs(5),
                                call_timeout: Duration::from_secs(5),
                            },
                            source: crate::mcp_config::Source::Project,
                            generation: 1,
                            tools_rev: 1,
                            status: Status::Ready,
                            due: Instant::now(),
                            client: None,
                            tools: vec!["mcp__r25__unwind".to_owned()],
                            offered_tools: vec![dummy_tool3],
                            relisting: false,
                            relist_again: false,
                            announced: false,
                            start_timed_out: false,
                        },
                    );
                    st.publish_dirty = true;
                }
                mgr3.inner.flush_tool_sink();
                panic!("simulated outer panic while holding Manager");
            }));
            let _ = done3_tx.send(res.is_err());
        });
        assert!(
            done3_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("Drop for Manager during outer unwind MUST NOT livelock flush_tool_sink!"),
            "outer panic must be caught cleanly"
        );
        assert!(
            lock(&published3).is_empty(),
            "Drop for Manager during outer unwind must remove all published tools cleanly: {:?}",
            lock(&published3)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn r26_p1_07_two_request_readiness_waits_for_publication() {
        use std::sync::atomic::AtomicBool;

        // R26-P1-07: Hold `sink.add()` mid-flight after a server transitions to `Status::Ready`.
        // Request A enters `before_request()` (calling `start()` -> `note_unsettled()`).
        // `unsettled` MUST stay `true` until `sink.add()` finishes externally, so Request B
        // ALSO waits instead of taking the fast return before tools are externally visible!
        let root = scratch("r26-p1-07");
        let published: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (allow_tx, allow_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let allow_rx = Arc::new(Mutex::new(allow_rx));
        let gated_once = Arc::new(AtomicBool::new(false));
        struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let mut release_guard = ReleaseOnDrop(Some(allow_tx));

        let sink = ToolSink {
            add: {
                let published = Arc::clone(&published);
                let entered_tx = Arc::clone(&entered_tx);
                let allow_rx = Arc::clone(&allow_rx);
                let gated_once = Arc::clone(&gated_once);
                Arc::new(move |tools| {
                    if !gated_once.swap(true, Ordering::SeqCst) {
                        if let Some(tx) = lock(&entered_tx).take() {
                            let _ = tx.send(());
                        }
                        let _ = lock(&allow_rx).recv_timeout(Duration::from_secs(5));
                    }
                    let mut p = lock(&published);
                    for t in tools {
                        if !p.contains(&t.name) {
                            p.push(t.name);
                        }
                    }
                })
            },
            remove: {
                let published = Arc::clone(&published);
                Arc::new(move |names| {
                    lock(&published).retain(|n| !names.contains(n));
                })
            },
        };

        let manager = Arc::new(Manager::new(root.clone(), sink, Arc::new(|_| {})));
        let dummy_tool = crate::agent::Tool {
            name: "mcp__r26__ready".to_owned(),
            label: "ready".to_owned(),
            description: "readiness test".to_owned(),
            parameters: json!({"type": "object"}),
            prepare_arguments: None,
            execute: Arc::new(|_, _, _, _| Ok(crate::agent::ToolResult::text("ok"))),
            execution_mode: None,
        };
        {
            let mut st = lock(&manager.inner.state);
            st.started = true;
            st.generations = 1;
            st.slots.insert(
                "r26".to_owned(),
                Slot {
                    server: crate::mcp_config::Server {
                        name: "r26".to_owned(),
                        transport: crate::mcp_config::Transport::Stdio {
                            command: "true".to_owned(),
                            args: Vec::new(),
                            env: BTreeMap::new(),
                            cwd: None,
                        },
                        start_timeout: Duration::from_secs(5),
                        call_timeout: Duration::from_secs(5),
                    },
                    source: crate::mcp_config::Source::Project,
                    generation: 1,
                    tools_rev: 1,
                    status: Status::Ready,
                    due: Instant::now(),
                    client: None,
                    tools: vec!["mcp__r26__ready".to_owned()],
                    offered_tools: vec![dummy_tool],
                    relisting: false,
                    relist_again: false,
                    announced: false,
                    start_timed_out: false,
                },
            );
            st.publish_dirty = true;
            st.desired_publish_gen = st.desired_publish_gen.wrapping_add(1);
            manager.inner.note_unsettled(&st);
        }

        // Publisher thread begins publishing (pauses inside `sink.add` before mutating `published`).
        let m_pub = Arc::clone(&manager);
        let pub_handle = thread::spawn(move || m_pub.inner.flush_tool_sink());
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("publisher must enter sink.add()");

        // Request A enters `before_request()` (calling `start()` -> `note_unsettled()`).
        let (a_done_tx, a_done_rx) = std::sync::mpsc::channel();
        let m_a = Arc::clone(&manager);
        let pub_a = Arc::clone(&published);
        let h_a = thread::spawn(move || {
            m_a.before_request(&CancellationToken::new());
            let saw = lock(&pub_a).contains(&"mcp__r26__ready".to_owned());
            let _ = a_done_tx.send(saw);
        });
        // Give Request A a brief moment to pass `start()` and block waiting for publication.
        thread::sleep(Duration::from_millis(40));

        // Request B ALSO enters `before_request()`: MUST NOT take the fast return while `sink.add`
        // is still in-flight!
        let (b_done_tx, b_done_rx) = std::sync::mpsc::channel();
        let m_b = Arc::clone(&manager);
        let pub_b = Arc::clone(&published);
        let h_b = thread::spawn(move || {
            m_b.before_request(&CancellationToken::new());
            let saw = lock(&pub_b).contains(&"mcp__r26__ready".to_owned());
            let _ = b_done_tx.send(saw);
        });

        let premature_b = b_done_rx.recv_timeout(Duration::from_millis(80));
        // Unconditionally release publisher BEFORE asserting!
        if let Some(tx) = release_guard.0.take() {
            let _ = tx.send(());
        }
        pub_handle.join().expect("publisher join");
        let a_saw = a_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Request A must finish");
        let b_saw = match premature_b {
            Ok(v) => v,
            Err(_) => b_done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("Request B must finish"),
        };
        h_a.join().expect("Request A join");
        h_b.join().expect("Request B join");
        assert!(
            premature_b.is_err(),
            "R26-P1-07: Request B MUST NOT take the fast return while sink.add() is still mid-flight!"
        );
        assert!(a_saw, "Request A must observe published tool");
        assert!(b_saw, "Request B must observe published tool");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn r27_p1_06_timeout_still_waits_for_ready_publication() {
        // R27-P1-06: Server A is Ready with `sink.add()` blocked mid-flight while Server B is
        // Starting with an expired start deadline. Request A times out waiting for B, MUST
        // waive ONLY B (leaving `unsettled == true` while A's publication is pending!), and
        // BOTH Request A and Request B MUST wait until A's tools are actually visible!
        let root =
            std::env::temp_dir().join(format!("goshcoder-r27-p1-06-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        let published: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let mut release_guard = ReleaseOnDrop(Some(release_tx));

        let published_add = Arc::clone(&published);
        let entered_add = Mutex::new(Some(entered_tx));
        let release_add = Mutex::new(Some(release_rx));
        let sink = ToolSink {
            add: Arc::new(move |tools: Vec<crate::agent::Tool>| {
                if let Some(tx) = lock(&entered_add).take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = lock(&release_add).take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                let mut p = lock(&published_add);
                for t in tools {
                    if !p.contains(&t.name) {
                        p.push(t.name);
                    }
                }
            }),
            remove: Arc::new(|_| {}),
        };
        let manager = Arc::new(Manager::new(root.clone(), sink, Arc::new(|_| {})));
        let dummy_tool = crate::agent::Tool {
            name: "mcp__r27a__ready".to_owned(),
            label: "ready".to_owned(),
            description: "ready tool".to_owned(),
            parameters: json!({"type": "object"}),
            prepare_arguments: None,
            execute: Arc::new(|_, _, _, _| Ok(crate::agent::ToolResult::text("ok"))),
            execution_mode: None,
        };
        {
            let mut st = lock(&manager.inner.state);
            st.started = true;
            st.generations = 2;
            st.slots.insert(
                "r27a".to_owned(),
                Slot {
                    server: crate::mcp_config::Server {
                        name: "r27a".to_owned(),
                        transport: crate::mcp_config::Transport::Stdio {
                            command: "true".to_owned(),
                            args: Vec::new(),
                            env: BTreeMap::new(),
                            cwd: None,
                        },
                        start_timeout: Duration::from_secs(5),
                        call_timeout: Duration::from_secs(5),
                    },
                    source: crate::mcp_config::Source::Project,
                    generation: 1,
                    tools_rev: 1,
                    status: Status::Ready,
                    due: Instant::now(),
                    client: None,
                    tools: vec!["mcp__r27a__ready".to_owned()],
                    offered_tools: vec![dummy_tool],
                    relisting: false,
                    relist_again: false,
                    announced: false,
                    start_timed_out: false,
                },
            );
            st.slots.insert(
                "r27b".to_owned(),
                Slot {
                    server: crate::mcp_config::Server {
                        name: "r27b".to_owned(),
                        transport: crate::mcp_config::Transport::Stdio {
                            command: "true".to_owned(),
                            args: Vec::new(),
                            env: BTreeMap::new(),
                            cwd: None,
                        },
                        start_timeout: Duration::from_millis(5),
                        call_timeout: Duration::from_secs(5),
                    },
                    source: crate::mcp_config::Source::Project,
                    generation: 2,
                    tools_rev: 0,
                    status: Status::Starting,
                    // Already expired start deadline!
                    due: Instant::now() - Duration::from_millis(50),
                    client: None,
                    tools: Vec::new(),
                    offered_tools: Vec::new(),
                    relisting: false,
                    relist_again: false,
                    announced: false,
                    start_timed_out: false,
                },
            );
            st.publish_dirty = true;
            st.desired_publish_gen = st.desired_publish_gen.wrapping_add(1);
            manager.inner.note_unsettled(&st);
        }

        // Publisher starts publishing Server A's tool and blocks inside `sink.add()`.
        let m_pub = Arc::clone(&manager);
        let pub_handle = thread::spawn(move || m_pub.inner.flush_tool_sink());
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("publisher must enter sink.add()");

        // Request A enters `before_request()`: Server B's start deadline has already expired,
        // so Request A takes the timeout branch — yet it MUST NOT clear `unsettled` AND MUST
        // wait in `flush_tool_sink()` for Server A's in-flight publication!
        let (a_done_tx, a_done_rx) = std::sync::mpsc::channel();
        let m_a = Arc::clone(&manager);
        let pub_a = Arc::clone(&published);
        let h_a = thread::spawn(move || {
            m_a.before_request(&CancellationToken::new());
            let saw = lock(&pub_a).contains(&"mcp__r27a__ready".to_owned());
            let _ = a_done_tx.send(saw);
        });
        thread::sleep(Duration::from_millis(50));

        // Request B enters `before_request()` AFTER Request A hit Server B's timeout: MUST ALSO
        // block until Server A's publication actually finishes (NOT taking fast-return)!
        let (b_done_tx, b_done_rx) = std::sync::mpsc::channel();
        let m_b = Arc::clone(&manager);
        let pub_b = Arc::clone(&published);
        let h_b = thread::spawn(move || {
            m_b.before_request(&CancellationToken::new());
            let saw = lock(&pub_b).contains(&"mcp__r27a__ready".to_owned());
            let _ = b_done_tx.send(saw);
        });

        let premature_a = a_done_rx.recv_timeout(Duration::from_millis(80));
        let premature_b = b_done_rx.recv_timeout(Duration::from_millis(80));
        // Unconditionally release publisher before asserting!
        if let Some(tx) = release_guard.0.take() {
            let _ = tx.send(());
        }
        pub_handle.join().expect("publisher join");
        let a_saw = match premature_a {
            Ok(v) => v,
            Err(_) => a_done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("Request A must finish"),
        };
        let b_saw = match premature_b {
            Ok(v) => v,
            Err(_) => b_done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("Request B must finish"),
        };
        h_a.join().expect("Request A join");
        h_b.join().expect("Request B join");
        assert!(
            premature_a.is_err(),
            "R27-P1-06: Request A hitting Server B timeout MUST STILL wait for Server A's ready publication!"
        );
        assert!(
            premature_b.is_err(),
            "R27-P1-06: Request B MUST NOT take the fast return after Request A's Server B timeout while Server A publication is pending!"
        );
        assert!(a_saw, "Request A must observe Server A's published tool");
        assert!(b_saw, "Request B must observe Server A's published tool");
        assert!(
            lock(&manager.inner.state).slots["r27b"].start_timed_out,
            "Server B must be marked start_timed_out"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
